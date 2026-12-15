//! Project-check processes shared by workflow diagnostics and command-hook tests.
use std::path::{Path, PathBuf};

use proteus_core::{core::AppConfig, process_adapters::ProcessComponentConfig};
use serde_json::json;

pub fn file(path: &str) -> PathBuf {
    PathBuf::from(
        std::env::var_os("PROTEUS_TEST_HARNESS_ROOT").expect("run python3 scripts/test.py"),
    )
    .join(path)
}

pub fn hook_process(module: &str, launch: serde_json::Value) -> ProcessComponentConfig {
    serde_json::from_value(json!({
        "command": "node",
        "args": [file("examples/modules/hook-process/worker.mjs")],
        "exports": {"hook": {(module): launch}},
    }))
    .expect("hook fixture component")
}

pub async fn project_check(controller: &str, failures: Option<(bool, bool)>) -> AppConfig {
    let profile = file("examples/configs/proteus.project-check.example.toml");
    let mut config = AppConfig::load(Some(&profile))
        .await
        .expect("project-check example profile");
    let mut env = json!({
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONPATH": file("examples/modules"),
    });
    // The Stop hook exercises the unmodified tools, without failure flags.
    if let Some((git_failure, test_failure)) = failures {
        env["PROJECT_CHECK_GIT_FAILURE"] = json!(git_failure.to_string());
        env["PROJECT_CHECK_TEST_FAILURE"] = json!(test_failure.to_string());
    }
    config.components = serde_json::from_value(json!({
        (controller): {
            "command": env!("CARGO_BIN_EXE_proteus-reference-module"),
            "exports": {
                "workflow": {"coding.project_check": {}},
                "policy": {"ask_write": {}},
            },
        },
        "project-check-tools": {
            "command": "python3",
            "args": [Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/project_check_tools.py")],
            "env": env,
            "exports": {"tool": {"project-check-fixture-tools": {}}},
        },
    }))
    .expect("project-check fixture components");
    config
}
