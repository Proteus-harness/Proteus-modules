use super::*;
use crate::search_queries::extract_search_queries;

pub(super) fn memory_chunks(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<ContextChunk>> {
    let mut chunks = recall_memory(
        input,
        host,
        provider_id,
        MemoryQuery::new(input.task.text.clone(), limit),
    )?;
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
    if max_results == 0 || provider_id.is_none() {
        return Ok(Vec::new());
    }
    let queries = extract_search_queries(&input.task.text);
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let per_query_limit = max_results.div_ceil(queries.len()).max(1);
    let mut chunks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for query in queries {
        let results = search_best_effort(
            input,
            host,
            provider_id,
            SearchQuery::new(query.clone(), input.task.cwd.clone(), per_query_limit)
                .with_use_case("repo_aware_context"),
            "repo_aware_context",
        )?;
        for mut chunk in results {
            let dedupe_key = format!(
                "{}\n{}\n{}",
                chunk
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_default(),
                chunk.content,
                chunk.source
            );
            if !seen.insert(dedupe_key) {
                continue;
            }
            chunk.source = format!("repo_aware:search:{}", chunk.source);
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
    let output = host
        .context_provider_json(provider_id.to_owned(), serde_json::to_string(&request)?)
        .map_err(|error| anyhow::anyhow!("{}", error.message))?;
    Ok(serde_json::from_str(&output)?)
}

pub(super) fn search_best_effort(
    input: &ContextBuilderModuleInput,
    host: &mut ContextBuilderModuleHostMut<'_>,
    provider_id: Option<&str>,
    query: SearchQuery,
    provider: &str,
) -> anyhow::Result<Vec<ContextChunk>> {
    let Some(provider_id) = provider_id else {
        return Ok(Vec::new());
    };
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
    query: MemoryQuery,
) -> anyhow::Result<Vec<ContextChunk>> {
    let Some(provider_id) = provider_id else {
        return Ok(Vec::new());
    };
    provider_chunks(input, host, provider_id, serde_json::to_value(query)?)
}
