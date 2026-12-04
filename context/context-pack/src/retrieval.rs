use super::*;
use crate::search_queries::extract_search_queries;

use std::{
    borrow::Cow,
    collections::{HashMap, hash_map::RandomState},
    hash::{BuildHasher, Hash, Hasher},
};
const SEARCH_SOURCE_PREFIX: &str = "repo_aware:search:";
fn search_path(chunk: &ContextChunk) -> Cow<'_, str> {
    chunk
        .path
        .as_deref()
        .map(Path::to_string_lossy)
        .unwrap_or_default()
}
type SearchKey<'a> = (&'a str, &'a str, &'a str);
// Splitting between fields as well as within them preserves the old
// path + newline + content + newline + source equality, even for LF in a path.
fn key_lines((path, content, source): SearchKey<'_>) -> impl Iterator<Item = &str> {
    path.split('\n')
        .chain(content.split('\n'))
        .chain(source.split('\n'))
}
fn remember_search_key(
    bucket: &mut Vec<usize>,
    chunks: &[ContextChunk],
    key: SearchKey<'_>,
) -> bool {
    if bucket.iter().any(|&index| {
        let prior = &chunks[index];
        let path = search_path(prior);
        let source = prior
            .source
            .strip_prefix(SEARCH_SOURCE_PREFIX)
            .expect("accepted search chunk carries its prefix");
        key_lines((&path, &prior.content, source)).eq(key_lines(key))
    }) {
        return false;
    }
    bucket.push(chunks.len());
    true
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
    let mut seen = HashMap::<u64, Vec<usize>>::new();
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
            let path = search_path(&chunk);
            let key = (&*path, chunk.content.as_str(), chunk.source.as_str());
            let mut hash = seed.build_hasher();
            for line in key_lines(key) {
                line.hash(&mut hash);
            }
            // Hash only picks a bucket: the actual lines still decide equality.
            let bucket = seen.entry(hash.finish()).or_default();
            if !remember_search_key(bucket, &chunks, key) {
                continue;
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
fn search_dedup_uses_exact_lines_after_a_fingerprint_collision() {
    let prior = ContextChunk::new(format!("{SEARCH_SOURCE_PREFIX}raw\nsource"), "body")
        .with_path("src\npart".into());
    let mut chunks = vec![prior];
    let mut bucket = vec![0];
    assert!(remember_search_key(
        &mut bucket,
        &chunks,
        ("src", "part\nbody!", "raw\nsource")
    ));
    assert_eq!(bucket, [0, 1]);
    chunks.push(
        ContextChunk::new(format!("{SEARCH_SOURCE_PREFIX}raw\nsource"), "part\nbody!")
            .with_path("src".into()),
    );
    assert!(!remember_search_key(
        &mut bucket,
        &chunks,
        ("src", "part\nbody", "raw\nsource")
    ));
    assert!(!remember_search_key(
        &mut bucket,
        &chunks,
        ("src\npart", "body!", "raw\nsource")
    ));
    assert_eq!(bucket, [0, 1]);
}
