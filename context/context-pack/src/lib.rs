//! Context-builder reference process modules.

use std::path::{Component, Path, PathBuf};

mod budget;
mod codex;
mod config;
mod config_schema;
mod git;
pub use config_schema::config_schema;
mod retrieval;
mod search_queries;
mod workspace_files;

use budget::apply_byte_budget;
use config::{CodexContextConfig, RepoAwareContextConfig, SimpleContextConfig};
use proteus_contracts::{
    contracts::ProcessContextProviderInput,
    domain::{
        AgentTask, ContextBundle, ContextChunk, ContextRenderMode, ENVIRONMENT_CONTEXT_TAG,
        EXEC_SHELL, MemoryQuery,
    },
    process_module::{
        ContextBuilderModule, ContextBuilderModuleHostMut, ContextBuilderModuleInput,
        ContextBuilderModuleObject, ModuleRegistry, ProcessModuleError,
    },
};
use retrieval::{
    external_provider_chunks, memory_chunks, recall_memory, search_best_effort, search_chunks,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use workspace_files::{
    read_bounded_workspace_utf8_file, render_workspace_tree, safe_relative_path,
};

const SIMPLE_MODULE_ID: &str = "simple";
const REPO_AWARE_MODULE_ID: &str = "repo_aware";
const CODEX_CONTEXT_MODULE_ID: &str = "codex_context";

#[derive(Default)]
pub struct SimpleContextBuilderModule;

#[derive(Default)]
pub struct RepoAwareContextBuilderModule;

#[derive(Default)]
pub struct CodexContextBuilderModule;

impl ContextBuilderModule for SimpleContextBuilderModule {
    fn build_json(
        &self,
        input_json: String,
        host: &mut ContextBuilderModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        build_json(input_json, host, build_simple_context)
    }
}

impl ContextBuilderModule for RepoAwareContextBuilderModule {
    fn build_json(
        &self,
        input_json: String,
        host: &mut ContextBuilderModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        build_json(input_json, host, build_repo_aware_context)
    }
}

impl ContextBuilderModule for CodexContextBuilderModule {
    fn build_json(
        &self,
        input_json: String,
        host: &mut ContextBuilderModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        build_json(input_json, host, build_codex_context)
    }
}

fn build_simple_context(
    task: AgentTask,
    host: &mut ContextBuilderModuleHostMut<'_>,
    config: SimpleContextConfig,
) -> anyhow::Result<ContextBundle> {
    let mut chunks = vec![
        ContextChunk::new("task", String::new())
            .with_score(1.0)
            .with_metadata(json!({})),
    ];

    chunks.extend(recall_memory(
        &task,
        host,
        config.memory_provider.as_deref(),
        5,
    )?);

    if let Some(provider_id) = config
        .search_provider
        .as_deref()
        .filter(|_| config.max_search_results > 0)
    {
        chunks.extend(search_best_effort(
            &task,
            host,
            provider_id,
            &task.text,
            config.max_search_results,
            "simple_context",
        )?);
    }

    chunks[0].content = task.text;
    let token_estimate = token_estimate(&chunks);
    Ok(ContextBundle::new(chunks).with_token_estimate(token_estimate))
}

fn build_repo_aware_context(
    task: AgentTask,
    host: &mut ContextBuilderModuleHostMut<'_>,
    config: RepoAwareContextConfig,
) -> anyhow::Result<ContextBundle> {
    build_ordered_context(task, host, ProjectProfile::Repo(&config))
}

fn build_codex_context(
    task: AgentTask,
    host: &mut ContextBuilderModuleHostMut<'_>,
    config: CodexContextConfig,
) -> anyhow::Result<ContextBundle> {
    build_ordered_context(task, host, ProjectProfile::Codex(&config))
}

#[derive(Clone, Copy)]
enum ProjectProfile<'a> {
    Repo(&'a RepoAwareContextConfig),
    Codex(&'a CodexContextConfig),
}

fn build_ordered_context(
    task: AgentTask,
    host: &mut ContextBuilderModuleHostMut<'_>,
    profile: ProjectProfile<'_>,
) -> anyhow::Result<ContextBundle> {
    use ProjectProfile::{Codex, Repo};

    // Read common fields without merging the two strict schemas or copying their data.
    macro_rules! setting {
        ($field:ident) => {
            match profile {
                Repo(config) => &config.$field,
                Codex(config) => &config.$field,
            }
        };
    }

    let mut chunks = Vec::new();
    if let Repo(_) = profile {
        // Reserve the first tie-break position, but keep the task intact for providers.
        chunks.push(chunk(
            "repo_aware:task",
            None,
            String::new(),
            1.0,
            "task",
            "current user task",
        ));
    }

    let providers = setting!(providers);
    let cwd = &task.cwd;
    for provider in providers {
        let start = chunks.len();
        match (provider.as_str(), profile) {
            ("project_instructions", _) => chunks.extend(project_instruction_chunks(
                cwd,
                profile,
                project_instruction_root,
            )?),
            ("environment", Repo(_)) => chunks.push(environment_chunk(cwd)),
            ("environment", Codex(_)) => {
                chunks.push(environment_chunk(cwd).with_render_mode(ContextRenderMode::Verbatim))
            }
            // In repo_aware, git_diff remains an external provider.
            ("git_diff", Codex(config)) => chunks.extend(codex::git_diff_chunks(cwd, config)?),
            ("manifest", _) => chunks.extend(manifest_chunks(
                cwd,
                setting!(manifest_files),
                *setting!(max_bytes_per_file),
            )?),
            ("git_status", _) => chunks.extend(git_status_chunks(cwd)?),
            ("repo_tree", _) => chunks.extend(repo_tree_chunks(
                cwd,
                *setting!(repo_tree_max_entries),
                *setting!(repo_tree_max_depth),
                setting!(repo_tree_skip_entries),
            )?),
            ("memory", _) => chunks.extend(memory_chunks(
                &task,
                host,
                setting!(memory_provider).as_deref(),
                *setting!(memory_limit),
            )?),
            ("search", _) => chunks.extend(search_chunks(
                &task,
                host,
                setting!(search_provider).as_deref(),
                *setting!(max_search_results),
            )?),
            (external, _) => chunks.extend(external_provider_chunks(&task, host, external)?),
        }
        if let Codex(_) = profile {
            // Discard overwritten metadata before asking for the next provider.
            retag_context_chunks(
                &mut chunks[start..],
                REPO_AWARE_MODULE_ID,
                CODEX_CONTEXT_MODULE_ID,
            );
        }
    }

    let id = match profile {
        Repo(_) => {
            chunks[0].content = task.text;
            REPO_AWARE_MODULE_ID
        }
        Codex(_) => CODEX_CONTEXT_MODULE_ID,
    };
    let chunks = apply_byte_budget(chunks, *setting!(max_context_bytes))?;
    Ok(project_context_bundle(id, providers.len(), chunks))
}

fn project_instruction_chunks(
    cwd: &Path,
    profile: ProjectProfile<'_>,
    resolve_root: impl FnOnce(&Path) -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Vec<ContextChunk>> {
    let root = resolve_root(cwd)?;
    let mut chunks = project_instruction_chunks_from_root(cwd, &root, profile)?;
    if let ProjectProfile::Codex(_) = profile {
        for chunk in &mut chunks {
            codex::shape_codex_project_instructions(chunk, &root);
        }
    }
    Ok(chunks)
}

fn project_instruction_root(cwd: &Path) -> anyhow::Result<PathBuf> {
    let cwd = cwd.canonicalize()?;
    if let Some(root) = git::output(&cwd, &["rev-parse", "--show-toplevel"], 4096)?
        && let Ok(root) = PathBuf::from(root).canonicalize()
        && cwd.starts_with(&root)
    {
        return Ok(root);
    }
    Ok(cwd)
}

fn project_instruction_chunks_from_root(
    cwd: &Path,
    root: &Path,
    profile: ProjectProfile<'_>,
) -> anyhow::Result<Vec<ContextChunk>> {
    use ProjectProfile::{Codex, Repo};

    let root = root.canonicalize()?;
    let (files, mut limit) = match profile {
        Repo(c) => (&c.project_instruction_files, c.max_bytes_per_file),
        Codex(c) => (&c.project_instruction_files, c.project_doc_max_bytes),
    };
    let mut chunks = Vec::new();
    for dir in project_instruction_dirs(&root, cwd)? {
        if matches!(profile, Codex(_)) && limit == 0 {
            break;
        }
        for relative in files.iter().filter_map(|file| safe_relative_path(file)) {
            let path = dir.join(relative);
            // Repo's limit is per file. Only Codex spends a shared budget,
            // including any bytes dropped from an incomplete UTF-8 suffix.
            let read = match profile {
                Repo(_) => {
                    read_bounded_workspace_utf8_file(&root, &path, limit)?.map(|text| (text, 0))
                }
                Codex(_) => {
                    workspace_files::read_bounded_workspace_utf8_prefix(&root, &path, limit)?
                        .map(|prefix| (prefix.content, prefix.bytes_read))
                }
            };
            let Some((content, spent)) = read.filter(|(text, _)| !text.trim().is_empty()) else {
                continue;
            };
            limit = limit.saturating_sub(spent);
            let display_path = path.strip_prefix(&root).unwrap_or(&path).to_path_buf();
            chunks.push(chunk(
                "repo_aware:project_instructions",
                Some(display_path),
                content,
                0.95,
                "project_instructions",
                "project instruction file",
            ));
            break;
        }
    }
    Ok(chunks)
}

fn project_instruction_dirs(root: &Path, cwd: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let root = root.canonicalize()?;
    let cwd = cwd.canonicalize()?;
    if !cwd.starts_with(&root) {
        return Ok(vec![cwd]);
    }

    let mut dirs = vec![root.clone()];
    let mut current = root.clone();
    let relative = cwd.strip_prefix(&root)?;
    for component in relative.components() {
        if let Component::Normal(part) = component {
            current.push(part);
            if current.is_dir() {
                dirs.push(current.clone());
            }
        }
    }
    Ok(dirs)
}

fn manifest_chunks(
    cwd: &Path,
    manifest_files: &[String],
    max_bytes_per_file: usize,
) -> anyhow::Result<Vec<ContextChunk>> {
    let mut chunks = Vec::new();
    for file in manifest_files {
        let Some(relative_path) = safe_relative_path(file) else {
            continue;
        };
        let path = cwd.join(&relative_path);
        let Some(content) = read_bounded_workspace_utf8_file(cwd, &path, max_bytes_per_file)?
        else {
            continue;
        };
        chunks.push(chunk(
            "repo_aware:manifest",
            Some(relative_path),
            content,
            0.8,
            "manifest",
            "project manifest file",
        ));
    }
    Ok(chunks)
}

fn environment_chunk(cwd: &Path) -> ContextChunk {
    let content = format!(
        "{ENVIRONMENT_CONTEXT_TAG}\n  <cwd>{}</cwd>\n  <operating_system>{}</operating_system>\n  <architecture>{}</architecture>\n  <shell>{EXEC_SHELL}</shell>\n</environment_context>",
        cwd.display(),
        std::env::consts::OS,
        std::env::consts::ARCH,
    );
    chunk(
        "repo_aware:environment",
        None,
        content,
        0.95,
        "environment",
        "runtime environment (os/arch/shell/cwd)",
    )
}

fn git_status_chunks(cwd: &Path) -> anyhow::Result<Vec<ContextChunk>> {
    let Some(content) = git::output(cwd, &["status", "--short", "--branch"], 65536)? else {
        return Ok(Vec::new());
    };
    if content.is_empty() {
        return Ok(Vec::new());
    }

    Ok(vec![chunk(
        "repo_aware:git_status",
        None,
        content,
        0.75,
        "git_status",
        "current git status",
    )])
}

fn repo_tree_chunks(
    cwd: &Path,
    max_entries: usize,
    max_depth: usize,
    skip_entries: &[String],
) -> anyhow::Result<Vec<ContextChunk>> {
    let tree = render_workspace_tree(cwd, max_entries, max_depth, skip_entries)?;
    if tree.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![chunk(
        "repo_aware:repo_tree",
        None,
        tree,
        0.65,
        "repo_tree",
        "bounded workspace tree",
    )])
}

fn chunk(
    source: &str,
    path: Option<PathBuf>,
    content: String,
    score: f32,
    provider: &str,
    reason: &str,
) -> ContextChunk {
    let mut chunk = ContextChunk::new(source, content)
        .with_score(score)
        .with_metadata(metadata(provider, reason, Value::Null));
    if let Some(path) = path {
        chunk = chunk.with_path(path);
    }
    chunk
}

fn metadata(provider: &str, reason: &str, extra: Value) -> Value {
    let mut metadata = json!({
        "provider": provider,
        "reason": reason,
    });
    if let (Value::Object(metadata), Value::Object(extra)) = (&mut metadata, extra) {
        metadata.extend(extra);
    }
    metadata
}

fn metadata_with(metadata: Value, key: &str, value: Value) -> Value {
    let mut object = match metadata {
        Value::Object(object) => object,
        _ => serde_json::Map::new(),
    };
    object.insert(key.to_owned(), value);
    Value::Object(object)
}

fn retag_context_chunks(chunks: &mut [ContextChunk], from_prefix: &str, to_prefix: &str) {
    for chunk in chunks {
        if let Some(rest) = chunk.source.strip_prefix(from_prefix) {
            chunk.source = format!("{to_prefix}{rest}");
        }
        chunk.metadata = metadata_with(chunk.metadata.take(), "context_profile", json!(to_prefix));
    }
}

fn project_context_bundle(
    profile: &str,
    configured_sources: usize,
    chunks: Vec<ContextChunk>,
) -> ContextBundle {
    let summary = format!(
        "{profile} context: {configured_sources} configured source entries, {} retained chunks",
        chunks.len()
    );
    let token_estimate = token_estimate(&chunks);
    ContextBundle::new(chunks)
        .with_summary(summary)
        .with_token_estimate(token_estimate)
}

fn token_estimate(chunks: &[ContextChunk]) -> u32 {
    chunks
        .iter()
        .map(|chunk| chunk.content.len() / 4 + 1)
        .sum::<usize>() as u32
}

fn config_or_default<T: DeserializeOwned>(value: Value) -> serde_json::Result<T> {
    // Missing and null profiles use the same field defaults as a partial object.
    serde_json::from_value(if value.is_null() {
        Value::Object(Default::default())
    } else {
        value
    })
}

fn build_json<T: DeserializeOwned>(
    input_json: String,
    host: &mut ContextBuilderModuleHostMut<'_>,
    build: impl FnOnce(
        AgentTask,
        &mut ContextBuilderModuleHostMut<'_>,
        T,
    ) -> anyhow::Result<ContextBundle>,
) -> Result<String, ProcessModuleError> {
    (|| -> anyhow::Result<_> {
        let ContextBuilderModuleInput { task, config, .. } = serde_json::from_str(&input_json)?;
        drop(input_json);
        let config = config_or_default(config)?;
        let bundle = build(task, host, config)?;
        Ok(serde_json::to_string(&bundle)?)
    })()
    .map_err(|error| ProcessModuleError::new(error.to_string()))
}

pub fn register_modules(registry: &mut dyn ModuleRegistry) -> Result<(), ProcessModuleError> {
    let simple: ContextBuilderModuleObject = Box::new(SimpleContextBuilderModule);
    if let Err(error) = registry.register_context(String::from(SIMPLE_MODULE_ID), simple) {
        return Err(error);
    }

    let repo_aware: ContextBuilderModuleObject = Box::new(RepoAwareContextBuilderModule);
    if let Err(error) = registry.register_context(String::from(REPO_AWARE_MODULE_ID), repo_aware) {
        return Err(error);
    }

    let codex_context: ContextBuilderModuleObject = Box::new(CodexContextBuilderModule);
    registry.register_context(String::from(CODEX_CONTEXT_MODULE_ID), codex_context)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod context_summary_tests {
    use super::*;

    #[test]
    fn summary_distinguishes_configured_entries_from_retained_chunks() {
        for profile in [REPO_AWARE_MODULE_ID, CODEX_CONTEXT_MODULE_ID] {
            for (configured, retained) in [(0, 0), (4, 0), (4, 1), (1, 3)] {
                let chunks = vec![ContextChunk::new("sample", "Ёж 🦀"); retained];
                let bundle = project_context_bundle(profile, configured, chunks.clone());
                let expected = format!(
                    "{profile} context: {configured} configured source entries, {retained} retained chunks"
                );
                assert_eq!(bundle.summary.as_deref(), Some(expected.as_str()));
                assert_eq!(bundle.chunks, chunks);
                assert_eq!(bundle.token_estimate, Some(token_estimate(&chunks)));
            }
        }
    }
}
