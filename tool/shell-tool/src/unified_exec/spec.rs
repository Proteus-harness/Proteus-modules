//! Model-visible terminal specifications and process tool entrypoints.
use super::CaptureStore;
use super::{EXEC_SPEC_TIMEOUT_MS, WRITE_SPEC_TIMEOUT_MS, exec_with_profile, write_stdin_impl};
use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::json;
use std::sync::Arc;

pub(crate) struct ExecCommandTool {
    pub(crate) managed_context: bool,
    pub(crate) capture: Option<Arc<CaptureStore>>,
}

impl ToolModule for ExecCommandTool {
    fn supports_terminal_control(&self) -> bool {
        true
    }

    fn terminal_control(
        &self,
        request: proteus_contracts::contracts::ToolTerminalRequest,
        context: proteus_contracts::process_module::ToolModuleInvocationContext,
    ) -> Result<proteus_contracts::contracts::ToolTerminalResponse, ProcessModuleError> {
        super::terminal::control(request, context)
            .map_err(|error| ProcessModuleError::new(format!("{error:#}")))
    }

    fn spec_json(&self) -> String {
        let mut spec = json!({
            "name": "exec_command",
            "description": "Runs a shell command (sh -lc) with closed stdin and stdout/stderr pipes by default. Set `tty: true` for a PTY with interactive stdin, including commands that ask the user for a password in the native terminal view. Waits up to `yield_time_ms` for output; if the process is still running, returns a Session ID for follow-up interaction via `write_stdin`. Non-escalated commands require bwrap and run with no network access, a private PID namespace, and a read-only filesystem outside the workspace; execution fails closed when bwrap is unavailable or disabled. The sandbox network is isolated per session: a localhost server started in a sandboxed session is unreachable from other tool calls and from the user's machine; start servers that must stay reachable with `with_escalated_permissions: true`. Set `with_escalated_permissions: true` with a short `justification` to request an unsandboxed run (requires user approval). Non-escalated workdirs must stay inside the workspace. Live sessions belong to the current runtime session/thread/workspace, expire after 30 minutes idle, and are killed if their initial exec_command is cancelled before it returns a Session ID. At most 16 live sessions: the least recently used one is killed to make room, so close finished sessions via write_stdin (Ctrl-C/Ctrl-D). Safety: RunsCommands.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "cmd": { "type": "string", "description": "Shell command to execute." },
                    "tty": { "type": "boolean", "description": "Allocate a PTY and keep stdin open for interactive input; defaults to false (pipes with closed stdin)." },
                    "workdir": {
                        "type": "string",
                        "description": crate::WORKDIR_DESCRIPTION
                    },
                    "yield_time_ms": {
                        "type": "integer",
                        "description": "How long to wait (in milliseconds) for output before yielding; 250-30000, default 10000."
                    },
                    "max_output_tokens": {
                        "type": "integer",
                        "description": "Approximate cap on returned output tokens; excess is truncated in the middle."
                    },
                    "with_escalated_permissions": {
                        "type": "boolean",
                        "description": crate::ESCALATION_DESCRIPTION
                    },
                    "justification": {
                        "type": "string",
                        "description": "One sentence explaining why escalated permissions are needed."
                    }
                },
                "required": ["cmd"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "RunsCommands",
            "supports_parallel_tool_calls": true,
            "timeout_ms": EXEC_SPEC_TIMEOUT_MS,
            "metadata": {
                "category": "terminal",
                "tags": ["terminal", "interactive", "session", "repl"],
                "aliases": ["interactive shell", "repl", "long-running command"]
            }
        });
        if self.managed_context {
            spec["description"] = "Runs a Bash command (/bin/bash -lc) in the workspace with closed stdin and output pipes. Set `tty: true` for interactive input. If still running after `yield_time_ms`, use the returned session ID with `write_stdin`. In chat, $PROTEUS_CONTEXT contains index.jsonl, meter.json and archive/blocks/. $PROTEUS_ARCHIVES holds project sessions. Save working memory by atomically replacing $PROTEUS_MEMORY in this session's work/ directory. Sandboxed commands require bwrap, a workspace workdir and isolated PID and network namespaces. Persistent writes are limited to the workspace and that work/ directory. Request an unsandboxed command with `with_escalated_permissions: true` and a short `justification` only when needed, subject to approval. Safety: RunsCommands.".into();
            spec["input_schema"]["properties"]["cmd"]["description"] =
                "Bash command to execute.".into();
        }
        #[cfg(target_os = "linux")]
        {
            let hint = " To see a local picture, use the standalone command `view-image [--crop X Y W H] [--max-edge N] 'relative/path.png'` (PNG/JPEG/WebP/GIF; one preview, sandboxed and noninteractive; no pipes). Only view task images safe to send to the model.";
            let description = spec["description"].as_str().unwrap();
            spec["description"] = format!("{description}{hint}").into();
        }
        if self.capture.is_some() {
            let description = spec["description"].as_str().unwrap().to_owned();
            spec["description"] = format!("{description} This binding explicitly retains a bounded raw output prefix in ephemeral local storage. Capture admission failure prevents command launch. After launch, capture overflow or storage failure does not change the command's outcome. Results include a source capture handle for read_exec_capture; incomplete streams are never declared complete.").into();
        }
        spec.to_string()
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        match exec_with_profile(
            self.managed_context,
            call_json.as_str(),
            context_json.as_str(),
            self.capture.as_ref(),
            host,
        ) {
            Ok(result_json) => Ok(result_json),
            Err(error) => Err(ProcessModuleError::new(format!("{error:#}"))),
        }
    }
}

pub(crate) struct WriteStdinTool {
    pub(crate) capture: Option<Arc<CaptureStore>>,
}

impl ToolModule for WriteStdinTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "write_stdin",
            "description": "Writes characters to a running exec_command session owned by the current runtime session/thread/workspace and returns output produced within `yield_time_ms`. Send \"\\u0003\" (Ctrl-C) to interrupt or \"\\u0004\" (Ctrl-D) to close PTY stdin; empty `chars` polls for more output. Without tty=true, only empty polls and Ctrl-C are accepted; other input fails because stdin is closed. Cancelling a poll ends only that wait and leaves the session live for a later turn; Ctrl-C or Ctrl-D terminates it. Cancelling the initial exec_command before it returns a session ID kills and removes the session. Safety: RunsCommands.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "integer",
                        "description": "Live handle returned by exec_command in the current thread. Handles expire on shell worker restart or inactivity. Do not reuse handles from restored chat history."
                    },
                    "chars": {
                        "type": "string",
                        "description": "Bytes to write to stdin (may be empty to poll for output)."
                    },
                    "yield_time_ms": {
                        "type": "integer",
                        "description": "How long to wait (in milliseconds) for output before yielding; non-empty writes: 250-30000, default 250; empty polls: 5000-300000. Omit for 5000, rising to 15000 then 30000 after consecutive silent waits (including exec_command). Input or output resets the default."
                    },
                    "max_output_tokens": {
                        "type": "integer",
                        "description": "Approximate cap on returned output tokens; excess is truncated in the middle."
                    }
                },
                "required": ["session_id"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "RunsCommands",
            "supports_parallel_tool_calls": true,
            "timeout_ms": WRITE_SPEC_TIMEOUT_MS,
            "metadata": {
                "category": "terminal",
                "tags": ["terminal", "interactive", "session", "stdin"],
                "aliases": ["send input", "interrupt process", "poll output"]
            }
        });
        spec.to_string()
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        match write_stdin_impl(
            call_json.as_str(),
            context_json.as_str(),
            self.capture.as_ref(),
            host,
        ) {
            Ok(result_json) => Ok(result_json),
            Err(error) => Err(ProcessModuleError::new(format!("{error:#}"))),
        }
    }
}
