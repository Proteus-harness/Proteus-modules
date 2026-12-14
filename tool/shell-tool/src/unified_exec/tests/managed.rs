use super::*;
use crate::managed_context::ExecShell;
use std::{fs, path::PathBuf, process::Command};

#[test]
fn default_and_detached_invocations_never_prepare_context_directories() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().to_str().unwrap();
    let mut ctx = invocation_context(root.path());
    let default = ExecShell::resolve(false, &ctx, cwd).unwrap();
    assert_eq!(default.binary, "sh");
    assert!(default.context.is_none());
    ctx.attribution = ExecutionAttribution::detached(new_execution_id());
    let detached = ExecShell::resolve(true, &ctx, cwd).unwrap();
    assert_eq!(detached.binary, "/bin/bash");
    assert!(detached.context.is_none());
}

#[test]
fn managed_bash_shares_only_this_sessions_work_across_pipes_and_pty() {
    // Isolate PROTEUS_HOME even when this suite runs tests in parallel.
    const FIXTURE: &str = "PROTEUS_TEST_MANAGED_SHELL";
    let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
        let root = tempfile::tempdir().unwrap();
        if SandboxPolicy::detect(root.path().to_str().unwrap())
            .select(false, false)
            .is_err()
        {
            eprintln!("bwrap namespaces unavailable, managed shell integration skipped");
            return;
        }
        for base in ["outside", "workspace"] {
            let fixture = root.path().join(base);
            let state = if base == "workspace" {
                fixture.join("workspace/state")
            } else {
                fixture.join("state")
            };
            let result = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(FIXTURE, &fixture)
                .env("PROTEUS_HOME", state)
                .env("HOME", root.path())
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
            assert!(fixture.join("workspace/checked").is_file());
        }
        return;
    };
    let cwd = root.join("workspace");
    fs::create_dir_all(cwd.join("sub")).unwrap();
    let ctx = invocation_context(&cwd);
    let id = ctx
        .attribution
        .agent
        .as_ref()
        .unwrap()
        .session_id
        .to_string();
    let dir = proteus_working_context::session_dir(&cwd, &id).unwrap();
    let other = proteus_working_context::session_dir(&cwd, "bb").unwrap();
    fs::write(dir.join("index.jsonl"), "current").unwrap();
    fs::write(dir.join("meter.json"), "{}").unwrap();
    fs::write(dir.join("archive/blocks/block"), "block").unwrap();
    fs::write(other.join("index.jsonl"), "previous").unwrap();
    for tty in [false, true] {
        let script = r#"
            set -e
            [[ -n $BASH_VERSION && $0 == /bin/bash ]]
            [[ $PROTEUS_MEMORY == "$PROTEUS_CONTEXT/work/memory.json" ]]
            [[ $(cat "$PROTEUS_CONTEXT/index.jsonl") == current ]]
            [[ $(cat "$PROTEUS_CONTEXT/archive/blocks/block") == block ]]
            [[ $(cat "$PROTEUS_ARCHIVES/bb/index.jsonl") == previous ]]
            [[ ! -w "$PROTEUS_CONTEXT/index.jsonl" && ! -w "$PROTEUS_CONTEXT/meter.json" ]]
            [[ ! -w "$PROTEUS_CONTEXT/archive/blocks" && ! -w "$PROTEUS_ARCHIVES/bb/work" ]]
            [[ ! -w "$PROTEUS_ARCHIVES" && ! -w "$PROTEUS_CONTEXT" ]]
            printf '{"success":true}' > "$PROTEUS_MEMORY.new"
            mv "$PROTEUS_MEMORY.new" "$PROTEUS_MEMORY"
            touch ../checked
            printf 'BASH-OK'
        "#;
        let call = json!({"id":"managed_test","name":"exec_command","args":{
            "cmd":script,"workdir":"sub","tty":tty,"yield_time_ms":5000
        }});
        let response = with_host(Arc::new(AtomicBool::new(false)), |host| {
            exec_with_profile(
                true,
                &call.to_string(),
                &serde_json::to_string(&ctx).unwrap(),
                None,
                host,
            )
        })
        .unwrap();
        let result: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(result["metadata"]["sandbox"], "bwrap", "{result}");
        assert_eq!(result["metadata"]["exit_code"], 0, "{result}");
        assert!(result["output"].as_str().unwrap().contains("BASH-OK"));
        assert_eq!(
            fs::read_to_string(dir.join("work/memory.json")).unwrap(),
            r#"{"success":true}"#
        );
    }
}
