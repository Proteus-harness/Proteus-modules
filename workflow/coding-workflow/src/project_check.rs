use proteus_contracts::{
    domain::{ToolCall, ToolChoice, ToolResult},
    model_standard::{
        CanonicalMessage, CanonicalModelRequest, InstructionBlock, InstructionKind, MessageRole,
    },
    process_module::{
        ProcessModuleError, WorkflowModuleHostMut, WorkflowModuleInput, WorkflowModuleOutput,
    },
};
use serde_json::{Value, json};

use crate::{
    host::{ensure_not_cancelled, execute_tool},
    metadata::with_workflow_phase,
    output_text::into_message_text,
    sampling::sample_prepared,
    scaffold::TurnScaffold,
    validation::into_response_output_message,
};

pub(crate) const PROJECT_CHECK_MODULE_ID: &str = "coding.project_check";

const TEST_TIMEOUT_MS: u64 = 600_000;
const MAX_DIAGNOSTIC_CHARS: usize = 12_000;
const EXPLAIN_FAILURE_INSTRUCTIONS: &str = "\
You explain the result of a deterministic project check. The controller has already \
selected and executed the test command. Explain the likely cause of the failure and \
give concise next diagnostic steps. Do not call tools, do not claim that you changed \
files, and do not invent output that is absent from the supplied diagnostics.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProjectDefinition {
    kind: &'static str,
    marker: &'static str,
    command: &'static str,
}

const PROJECTS: [ProjectDefinition; 4] = [
    ProjectDefinition {
        kind: "rust",
        marker: "Cargo.toml",
        command: "cargo test",
    },
    ProjectDefinition {
        kind: "node",
        marker: "package.json",
        command: "npm test",
    },
    ProjectDefinition {
        kind: "python",
        marker: "pyproject.toml",
        command: "python -m pytest",
    },
    ProjectDefinition {
        kind: "go",
        marker: "go.mod",
        command: "go test ./...",
    },
];

pub(crate) fn run_project_check(
    mut input: WorkflowModuleInput,
    host: &mut WorkflowModuleHostMut<'_>,
) -> Result<WorkflowModuleOutput, ProcessModuleError> {
    super::intents::reject(&input)?;
    let mut turn = TurnScaffold::begin_persistent(host, &mut input)?;
    let report = check_project(host, &input)?;
    finish(host, &input, &mut turn, report)
}

// Only the report survives into the terminal event, not the command
// output, diagnostic request or model response used to build it.
fn check_project(
    host: &mut WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
) -> Result<CheckReport, ProcessModuleError> {
    let git_status = run_tool(host, input, "git-status", "git_status", json!({}))?;
    if !git_status.ok {
        return Ok(blocked_report("git_status", "git status", &git_status));
    }
    let git_dirty = git_status_is_dirty(&git_status.output);
    drop(git_status);

    let root_entries = run_tool(host, input, "list-root", "list_dir", json!({ "path": "." }))?;
    if !root_entries.ok {
        return Ok(blocked_report(
            "project_detection",
            "project root listing",
            &root_entries,
        ));
    }

    let project = detect_project(&root_entries.output);
    drop(root_entries);
    let Some(project) = project else {
        return Ok(CheckReport {
            text: format!(
                "Тип проекта не определён. Поддерживаемые markers: {}.",
                PROJECTS
                    .iter()
                    .map(|project| format!("`{}`", project.marker))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            status: "unsupported",
            stage: "project_detection",
            project: None,
            git_dirty: Some(git_dirty),
            exit_code: None,
            timed_out: None,
            model_calls: 0,
            model_finish_reason: None,
        });
    };

    let test_result = run_tool(
        host,
        input,
        "run-tests",
        "shell",
        json!({
            "command": project.command,
            "timeout_ms": TEST_TIMEOUT_MS,
        }),
    )?;
    let exit_code = test_result
        .metadata
        .get("exit_code")
        .and_then(Value::as_i64);
    let timed_out = test_result
        .metadata
        .get("timed_out")
        .and_then(Value::as_bool);

    let test_report = |status, text| CheckReport {
        text,
        status,
        stage: "tests",
        project: Some(project),
        git_dirty: Some(git_dirty),
        exit_code,
        timed_out,
        model_calls: 0,
        model_finish_reason: None,
    };
    if test_result.ok {
        return Ok(test_report(
            "passed",
            format!(
                "Проверка проекта завершена успешно.\n\n- Тип: `{}` (`{}`)\n- Команда: `{}`\n- Рабочее дерево: {}",
                project.kind,
                project.marker,
                project.command,
                git_state(git_dirty),
            ),
        ));
    }

    if exit_code.is_none() && timed_out.is_none() {
        return Ok(
            blocked_report("tests", "test command", &test_result).with_project(project, git_dirty)
        );
    }

    let Some(model_ref) = input.runtime.model_ref.clone() else {
        return Ok(test_report(
            "failed",
            prefix_report(
                "Проверка проекта завершилась ошибкой.\n",
                test_result.output,
            ),
        ));
    };
    let diagnostic = diagnostic_prompt(input, project, git_dirty, &test_result);
    // The explanation uses only this bounded diagnostic, not the full tool result.
    drop(test_result);
    let mut request = CanonicalModelRequest::new(
        model_ref,
        vec![CanonicalMessage::text(MessageRole::User, diagnostic)],
    )
    .with_instructions(vec![InstructionBlock::new(
        InstructionKind::System,
        EXPLAIN_FAILURE_INSTRUCTIONS,
        100,
    )])
    .with_tool_choice(ToolChoice::None)
    .with_reasoning(input.runtime.reasoning.clone())
    .with_metadata(json!({
        "workflow_module": PROJECT_CHECK_MODULE_ID,
        "workflow_phase": "explain_failure",
    }));
    request.limits.max_input_tokens = input.runtime.max_input_tokens;

    const PHASE: &str = "project_check_explain_failure";
    let response = sample_prepared(host, &request, PHASE)?;
    drop(request);
    let model_finish_reason = match serde_json::to_value(&response.finish_reason) {
        Ok(Value::String(reason)) => Some(reason),
        _ => None,
    };
    let explanation = into_message_text(into_response_output_message(PHASE, response)?);

    let header = format!(
        "Проверка проекта завершилась ошибкой.\n\n- Тип: `{}` (`{}`)\n- Команда: `{}`\n- Exit code: {}\n- Рабочее дерево: {}\n\nОбъяснение модели:\n",
        project.kind,
        project.marker,
        project.command,
        exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "нет".to_owned()),
        git_state(git_dirty),
    );
    let mut report = test_report("failed", prefix_report(&header, explanation));
    report.model_calls = 1;
    report.model_finish_reason = model_finish_reason;
    Ok(report)
}

fn run_tool(
    host: &mut WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    stage: &str,
    name: &str,
    args: Value,
) -> Result<ToolResult, ProcessModuleError> {
    let attempt = input
        .runtime
        .continuation
        .as_ref()
        .map_or(0, |review| review.attempt);
    let call_id = format!(
        "project-check-{}-{attempt}-{stage}",
        input.runtime.execution_id
    );
    let result = execute_tool(host, input, &ToolCall::new(call_id, name, args))?;
    // Stop may arrive while the host is running a check. Never present
    // an abandoned result as a new successful or blocked check report.
    ensure_not_cancelled(host)?;
    Ok(result)
}

fn detect_project(listing: &str) -> Option<ProjectDefinition> {
    let mut best = PROJECTS.len();
    for line in listing.lines() {
        let Some(name) = line
            .strip_prefix("file\t")
            .or_else(|| line.strip_prefix("symlink\t"))
        else {
            continue;
        };
        // Only markers with higher priority can replace the current match.
        if let Some(priority) = PROJECTS.iter().position(|project| name == project.marker) {
            if priority == 0 {
                return Some(PROJECTS[0]);
            }
            best = best.min(priority);
        }
    }
    PROJECTS.get(best).copied()
}

fn git_status_is_dirty(output: &str) -> bool {
    output
        .lines()
        .map(str::trim)
        .any(|line| !line.is_empty() && !line.starts_with("##"))
}

fn git_state(dirty: bool) -> &'static str {
    if dirty {
        "есть изменения"
    } else {
        "чистое"
    }
}

fn prefix_report(header: &str, mut body: String) -> String {
    let len = header.len() + body.len();
    if body
        .capacity()
        .checked_sub(len)
        .is_some_and(|spare| spare <= 8 * 1024)
    {
        // The report body already owns a buffer that fits the header.
        // Do not create another full diagnostic before checkpointing it.
        body.insert_str(0, header);
        body
    } else {
        let mut report = String::with_capacity(len);
        report.push_str(header);
        report.push_str(&body);
        report
    }
}

fn diagnostic_prompt(
    input: &WorkflowModuleInput,
    project: ProjectDefinition,
    git_dirty: bool,
    result: &ToolResult,
) -> String {
    let error = result.error.as_deref().unwrap_or("<none>");
    let (output, suffix) = bounded_text(&result.output, MAX_DIAGNOSTIC_CHARS);
    // Size the prompt from borrowed fragments once. The original task may
    // be much larger than the fixed header and bounded diagnostic excerpt.
    [
        "Original task:\n",
        input.task.text.as_str(),
        "\n\nProject kind: ",
        project.kind,
        "\nMarker: ",
        project.marker,
        "\nCommand: ",
        project.command,
        "\nGit working tree: ",
        git_state(git_dirty),
        "\nTool error: ",
        error,
        "\n\nCommand output:\n",
        output,
        suffix,
    ]
    .concat()
}

fn bounded_text(text: &str, max_chars: usize) -> (&str, &'static str) {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => (&text[..end], "\n[diagnostics truncated]"),
        None => (text, ""),
    }
}

struct CheckReport {
    text: String,
    status: &'static str,
    stage: &'static str,
    project: Option<ProjectDefinition>,
    git_dirty: Option<bool>,
    exit_code: Option<i64>,
    timed_out: Option<bool>,
    model_calls: u8,
    model_finish_reason: Option<String>,
}

impl CheckReport {
    fn with_project(mut self, project: ProjectDefinition, git_dirty: bool) -> Self {
        self.project = Some(project);
        self.git_dirty = Some(git_dirty);
        self
    }
}

fn blocked_report(stage: &'static str, operation: &str, result: &ToolResult) -> CheckReport {
    let mut text = format!(
        "Проверка проекта остановлена на шаге `{stage}`: не удалось выполнить {operation}.\n\n",
    )
    .into_bytes();
    result
        .write_text_or_status(&mut text)
        .expect("writing tool result to a growable buffer");
    // The report is returned and retained; release spare capacity from streaming fragments.
    text.shrink_to_fit();
    CheckReport {
        text: String::from_utf8(text).expect("tool result display is UTF-8"),
        status: "blocked",
        stage,
        project: None,
        git_dirty: None,
        exit_code: None,
        timed_out: None,
        model_calls: 0,
        model_finish_reason: None,
    }
}

fn finish(
    host: &mut WorkflowModuleHostMut<'_>,
    input: &WorkflowModuleInput,
    turn: &mut TurnScaffold,
    report: CheckReport,
) -> Result<WorkflowModuleOutput, ProcessModuleError> {
    let project = report.project.map(|project| {
        json!({
            "kind": project.kind,
            "marker": project.marker,
            "command": project.command,
        })
    });
    let metadata = json!({
        "session_id": input.runtime.conversation.as_ref().map(|c| c.session_id),
        "thread_id": input.runtime.conversation.as_ref().map(|c| c.thread_id),
        "turn_id": input.runtime.conversation.as_ref().map(|c| c.turn_id),
        "execution_id": input.runtime.execution_id,
        "workflow": {
            "source": "process",
            "module_id": PROJECT_CHECK_MODULE_ID,
            "controller": "deterministic",
        },
        "project_check": {
            "status": report.status,
            "stage": report.stage,
            "project": project,
            "git_dirty": report.git_dirty,
            "exit_code": report.exit_code,
            "timed_out": report.timed_out,
            "model_calls": report.model_calls,
            "model_finish_reason": report.model_finish_reason,
        },
    });
    let text = report.text.clone();
    let message = with_workflow_phase(
        CanonicalMessage::text(MessageRole::Assistant, report.text),
        PROJECT_CHECK_MODULE_ID,
        report.stage,
    );
    turn.append_shared_messages([message]);
    turn.finish(host, text, metadata)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_detection_has_a_stable_priority() {
        let project = detect_project("file\tpackage.json\nfile\tCargo.toml\n")
            .expect("supported project marker");

        assert_eq!(project.kind, "rust");
        assert_eq!(project.command, "cargo test");
    }

    #[test]
    fn project_detection_requires_an_exact_root_entry() {
        assert!(detect_project("file\tCargo.toml.backup\ndir\tCargo.toml\n").is_none());
    }

    #[test]
    fn project_detection_upgrades_only_to_an_earlier_marker() {
        let listing = concat!(
            "file\tgo.mod\r\n",
            "symlink\tpyproject.toml\r\n",
            "dir\tCargo.toml\r\n",
            "file\tCargo.toml.backup\r\n",
            "file\tgo.mod\r\n",
            "malformed\r\n",
        );
        assert_eq!(detect_project(listing).unwrap().kind, "python");
    }

    #[test]
    fn diagnostic_bounding_preserves_utf8() {
        assert_eq!(
            bounded_text("абвг", 3),
            ("абв", "\n[diagnostics truncated]")
        );
    }
}
