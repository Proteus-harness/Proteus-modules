use super::*;
use crate::tool::SearchTool;
use proteus_contracts::{
    contracts::ExecutionAttribution,
    domain::{ToolSafety, ToolSpec, new_call_id, new_execution_id, new_session_id},
    process_module::ToolModule,
};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, symlink},
    path::PathBuf,
};

struct Host(bool);

impl ToolModuleHost for Host {
    fn is_cancelled(&self) -> ProcessModuleResult<bool> {
        Ok(self.0)
    }
}

#[test]
fn archive_scope_requires_explicit_binding_and_real_chat() {
    crate::config_schema().validate().unwrap();
    assert!(SearchTool::configured(&json!({"project_archive":"true"})).is_err());
    let call = ToolCall::new(
        new_call_id(),
        "search",
        json!({"scope":"archive", "query":"sample"}),
    );
    let context = ToolModuleInvocationContext {
        cwd: PathBuf::from("/"),
        attribution: ExecutionAttribution::detached(new_execution_id()),
        skills: Default::default(),
        config: json!({"project_archive":true}),
    };
    for config in [
        json!({}),
        json!({"project_archive":false}),
        json!({"project_archive":true}),
    ] {
        let enabled = config["project_archive"] == true;
        let tool = SearchTool::configured(&config).unwrap();
        let spec: ToolSpec = serde_json::from_str(&tool.spec_json()).unwrap();
        assert_eq!(spec.safety, ToolSafety::ReadOnly);
        assert_eq!(
            spec.input_schema["properties"].get("scope").is_some(),
            enabled
        );
        let error = tool
            .invoke_json(
                serde_json::to_string(&call).unwrap(),
                serde_json::to_string(&context).unwrap(),
                &mut Host(false),
            )
            .unwrap_err();
        assert!(error.message.contains(if enabled {
            "requires a chat session"
        } else {
            "unavailable search scope"
        }));
    }
}

#[test]
fn rejects_path_overrides_and_unbounded_requests() {
    for bad in [
        json!({"query":"abcd","cwd":"/"}),
        json!({"query":"abcd","starts_with":["../"]}),
        json!({"query":"abcd","ends_with":["memory.json"]}),
        json!({"query":"abcd","session":"elsewhere"}),
        json!({"query":"abcd","max_results":51}),
        json!({"query":"abcd","max_results":-1}),
        json!({"query":" "}),
        json!({"query":"a\nb"}),
        json!({"query":"界".repeat(86)}),
    ] {
        assert!(parameters(&bad).is_err(), "{bad}");
    }
    assert_eq!(parameters(&json!({"query":"[.*]"})).unwrap(), ("[.*]", 20));
}

fn mkdir(path: &Path) {
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(path)
        .unwrap();
}

fn blocks(project: &Path) -> PathBuf {
    let path = project
        .join(new_session_id().to_string())
        .join("archive/blocks");
    mkdir(&path);
    path
}

const NAME: &str = "1234567890abcdef12345678.txt";

#[test]
fn searches_only_this_projects_block_text_without_following_aliases() {
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("a");
    let other = blocks(&store.path().join("b"));
    let secret = other.join(NAME);
    fs::write(&secret, "needle unrelated").unwrap();
    let first = blocks(&project);
    let second = blocks(&project);
    fs::write(first.join(NAME), "start\nneedle first").unwrap();
    fs::write(second.join(NAME), "needle second").unwrap();
    fs::write(first.join("index.json"), "needle index").unwrap();
    fs::write(first.join("notes.txt"), "needle other text").unwrap();
    fs::write(
        first.join("ABCD00000000000000000000.txt"),
        "needle invalid block",
    )
    .unwrap();
    let work = first.parent().unwrap().parent().unwrap().join("work");
    mkdir(&work);
    fs::write(work.join("memory.json"), "needle memory").unwrap();
    fs::write(work.join(NAME), "needle work").unwrap();
    symlink(&secret, first.join("000000000000000000000000.txt")).unwrap();
    fs::hard_link(&secret, first.join("111111111111111111111111.txt")).unwrap();
    let alias = project.join(new_session_id().to_string());
    symlink(other.parent().unwrap().parent().unwrap(), alias).unwrap();
    let nested = project.join(new_session_id().to_string());
    mkdir(&nested);
    symlink(other.parent().unwrap(), nested.join("archive")).unwrap();
    let (hits, partial) = scan(&project, "needle", 10, &Host(false)).unwrap();
    assert!(partial);
    assert_eq!(hits.len(), 2);
    for (dir, expected, line) in [(&first, "needle first", 2), (&second, "needle second", 1)] {
        let hit = hits.iter().find(|h| h.content == expected).unwrap();
        assert_eq!(
            hit.path.as_ref().unwrap(),
            &dir.strip_prefix(&project).unwrap().join(NAME)
        );
        assert_eq!(hit.metadata["line"], line);
    }
    let aliased_project = store.path().join("alias");
    symlink(&project, &aliased_project).unwrap();
    assert!(scan(&aliased_project, "needle", 10, &Host(false)).is_err());
}

#[test]
fn literal_matches_keep_unicode_and_obey_cancel_result_and_byte_limits() {
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("a");
    let file = blocks(&project).join(NAME);
    let side = "界".repeat(2000);
    fs::write(&file, format!("normal text\n{side}[.*]{side}\n[.*]")).unwrap();
    let (hits, partial) = scan(&project, "[.*]", 1, &Host(false)).unwrap();
    assert_eq!(hits.len(), 1);
    assert!(partial);
    assert!(hits[0].content.contains("[.*]"));
    assert!(hits[0].content.len() < 350);
    assert_eq!(hits[0].metadata["line"], 2);
    assert!(scan(&project, "normal", 5, &Host(true)).is_err());
    let prefix = "x".repeat(BLOCK_BYTES as usize - 8);
    fs::write(file, format!("needle\n{prefix}界needle")).unwrap();
    let (hits, partial) = scan(&project, "needle", 5, &Host(false)).unwrap();
    assert!(partial);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].content, "needle");
}

#[test]
fn sparse_archive_matches_skip_per_line_literal_setup() {
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("project");
    let file = blocks(&project).join(NAME);
    let body = format!(
        "{}\r\nпервый needle needle\r\n{}last needle\r",
        "ordinary row\n".repeat(16_384),
        "another row\r\n".repeat(16_384),
    );
    fs::write(file, body).unwrap();

    LITERAL_PROBES.with(|probes| probes.set(0));
    let (hits, partial) = scan(&project, "needle", 5, &Host(false)).unwrap();
    assert!(!partial);
    assert_eq!(
        hits.iter()
            .map(|hit| (hit.content.as_str(), hit.metadata["line"].as_u64().unwrap()))
            .collect::<Vec<_>>(),
        [("первый needle needle", 16_386), ("last needle\r", 32_771)]
    );
    assert!(hits.iter().all(|hit| hit.metadata["excerpt"] == false));
    assert_eq!(LITERAL_PROBES.with(std::cell::Cell::get), 2);
}

#[test]
fn stop_during_archive_block_read_does_not_finish_reading_the_block() {
    struct StopOnRead;
    impl ToolModuleHost for StopOnRead {
        fn is_cancelled(&self) -> ProcessModuleResult<bool> {
            Ok(ARCHIVE_BYTES_READ.get() >= 64 * 1024)
        }
    }
    let store = tempfile::tempdir().unwrap();
    let project = store.path().join("project");
    let file = blocks(&project).join(NAME);
    fs::write(
        file,
        format!("{}needle\n", "ordinary archive row\n".repeat(50_000)),
    )
    .unwrap();
    ARCHIVE_BYTES_READ.set(0);

    // Limit 1 means the old scan completed immediately after the full read,
    // without reaching a subsequent directory cancellation check.
    let error = scan(&project, "needle", 1, &StopOnRead).unwrap_err();
    assert_eq!(error.to_string(), "search was canceled");
    assert!((64 * 1024..=128 * 1024).contains(&ARCHIVE_BYTES_READ.get()));
}
