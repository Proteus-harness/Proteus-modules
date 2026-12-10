use super::*;
use crate::search_queries::extract_search_queries;

use std::{
    collections::{
        HashMap,
        hash_map::{Entry, RandomState},
    },
    ffi::OsStr,
    hash::BuildHasher,
};
const SEARCH_SOURCE_PREFIX: &str = "repo_aware:search:";
fn search_path(chunk: &ContextChunk) -> &OsStr {
    chunk
        .path
        .as_deref()
        .map(Path::as_os_str)
        .unwrap_or_default()
}

// Compare real fields, not their concatenation: a newline in a path or
// result body must not move the boundary between two fields.
type SearchKey<'a> = (&'a OsStr, &'a str, &'a str);

enum SearchBucket {
    One(usize),
    Collisions(Vec<usize>),
}

impl SearchBucket {
    fn indices(&self) -> &[usize] {
        match self {
            Self::One(index) => std::slice::from_ref(index),
            Self::Collisions(indices) => indices,
        }
    }

    fn remember(&mut self, chunks: &[ContextChunk], key: SearchKey<'_>) -> bool {
        if self.indices().iter().any(|&index| {
            let prior = &chunks[index];
            let path = search_path(prior);
            let source = prior
                .source
                .strip_prefix(SEARCH_SOURCE_PREFIX)
                .expect("accepted search chunk carries its prefix");
            (path, prior.content.as_str(), source) == key
        }) {
            return false;
        }
        // Distinct tuples with the same hash need extra indices. A sole
        // result or repeated exact key needs no per-bucket allocation.
        match self {
            Self::One(index) => *self = Self::Collisions(vec![*index, chunks.len()]),
            Self::Collisions(indices) => indices.push(chunks.len()),
        }
        true
    }
}

pub(super) fn memory_chunks(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<ContextChunk>> {
    let mut chunks = recall_memory(input, host, provider_id, limit)?;
    for chunk in &mut chunks {
        chunk.source = format!("repo_aware:{}", chunk.source);
        chunk.score = Some(0.7);
        chunk.metadata = metadata("memory", "memory recall", chunk.metadata.take());
    }
    Ok(chunks)
}

pub(super) fn search_chunks(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: Option<&str>,
    max_results: usize,
) -> anyhow::Result<Vec<ContextChunk>> {
    let Some(provider_id) = provider_id.filter(|_| max_results > 0) else {
        return Ok(Vec::new());
    };
    let queries = extract_search_queries(&input.task.text);
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let per_query_limit = max_results.div_ceil(queries.len()).max(1);
    let mut chunks = Vec::new();
    let mut seen = HashMap::<u64, SearchBucket>::new();
    let seed = RandomState::new();
    for query in queries {
        let results = search_best_effort(
            input,
            host,
            provider_id,
            SearchQuery::new(query, input.task.cwd.clone(), per_query_limit)
                .with_use_case("repo_aware_context"),
            "repo_aware_context",
        )?;
        for mut chunk in results {
            let key = (
                search_path(&chunk),
                chunk.content.as_str(),
                chunk.source.as_str(),
            );
            // Hash only picks a bucket: the exact tuple still decides equality.
            match seen.entry(seed.hash_one(key)) {
                Entry::Vacant(slot) => {
                    slot.insert(SearchBucket::One(chunks.len()));
                }
                Entry::Occupied(mut slot) => {
                    if !slot.get_mut().remember(&chunks, key) {
                        continue;
                    }
                }
            }
            chunk.source = format!("{SEARCH_SOURCE_PREFIX}{}", chunk.source);
            chunk.score = chunk.score.or(Some(0.55));
            chunk.metadata = metadata(
                "search",
                "search result",
                metadata_with(chunk.metadata.take(), "query", json!(query)),
            );
            chunks.push(chunk);
            if chunks.len() >= max_results {
                return Ok(chunks);
            }
        }
    }
    Ok(chunks)
}

pub(super) fn external_provider_chunks(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: &str,
) -> anyhow::Result<Vec<ContextChunk>> {
    provider_chunks(input, host, provider_id, Value::Null)
}

fn provider_chunks(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: &str,
    query: Value,
) -> anyhow::Result<Vec<ContextChunk>> {
    let request = ProcessContextProviderInput {
        provider_id: provider_id.to_owned(),
        task: input.task.clone(),
        metadata: query,
    };
    host.context_provider_chunks(request)
        .map_err(|error| anyhow::anyhow!("{}", error.message))
}

pub(super) fn search_best_effort(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: &str,
    query: SearchQuery,
    provider: &str,
) -> anyhow::Result<Vec<ContextChunk>> {
    match provider_chunks(input, host, provider_id, serde_json::to_value(query)?) {
        Ok(chunks) => Ok(chunks),
        Err(error) => Ok(vec![
            ContextChunk::new(
                format!("{provider}:search_error"),
                format!("Workspace search was skipped: {error}"),
            )
            .with_score(0.05)
            .with_metadata(metadata(
                "search",
                "search backend error; turn should continue without search context",
                json!({"error": error.to_string()}),
            )),
        ]),
    }
}

pub(super) fn recall_memory(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<ContextChunk>> {
    let Some(provider_id) = provider_id else {
        return Ok(Vec::new());
    };
    let query = MemoryQuery::new(input.task.text.clone(), limit);
    provider_chunks(input, host, provider_id, serde_json::to_value(query)?)
}

#[test]
fn search_dedup_respects_field_boundaries_after_a_fingerprint_collision() {
    let source = format!("{SEARCH_SOURCE_PREFIX}raw\nsource");
    let mut chunks = vec![ContextChunk::new(source.clone(), "body").with_path("src\npart".into())];
    let mut bucket = SearchBucket::One(0);
    // These two distinct hits used to share a key after LF-joining the fields.
    let alias = (OsStr::new("src"), "part\nbody", "raw\nsource");
    assert!(!bucket.remember(&chunks, (OsStr::new("src\npart"), "body", "raw\nsource")));
    assert!(matches!(bucket, SearchBucket::One(0)));
    assert!(bucket.remember(&chunks, alias));
    chunks.push(ContextChunk::new(source, "part\nbody").with_path("src".into()));
    assert!(!bucket.remember(&chunks, alias));
    assert!(!bucket.remember(&chunks, (OsStr::new("src\npart"), "body", "raw\nsource")));
    let another = (OsStr::new("third"), "body", "raw\nsource");
    assert!(bucket.remember(&chunks, another));
    chunks.push(
        ContextChunk::new(format!("{SEARCH_SOURCE_PREFIX}raw\nsource"), "body")
            .with_path("third".into()),
    );
    assert!(!bucket.remember(&chunks, another));
    assert_eq!(bucket.indices(), [0, 1, 2]);
}
