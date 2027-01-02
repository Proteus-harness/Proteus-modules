//! `write_file` tool: создаёт или перезаписывает файл внутри workspace.

use std::{borrow::Cow, io::Write, path::Path};

use proteus_contracts::{
    contracts::ProcessToolInvokeInput,
    domain::ToolCallSurface,
    process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut},
};
use serde_json::{Value, json};

use crate::util::{
    err_result, ok_result, parse_invocation, required_string, workspace_file_for_atomic_write,
};

const LARGE_WRITE_BYTES: usize = 128 * 1024;

pub struct WriteFileTool;

impl ToolModule for WriteFileTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "write_file",
            "description": "Write UTF-8 content to a file inside the current workspace. Creates missing parent directories and overwrites existing files.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                },
                "required": ["path", "content"]
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "WritesFiles",
            "supports_parallel_tool_calls": false,
            "timeout_ms": 60000,
            "metadata": {
                "category": "filesystem",
                "tags": ["filesystem", "write", "file"],
                "aliases": ["write file", "create file", "overwrite file"],
                "approval": {
                    "cache_scopes": ["workspace_write"]
                }
            }
        });
        String::from(spec.to_string())
    }

    fn invoke_json(
        &self,
        call_json: String,
        context_json: String,
        _host: &mut ToolModuleHostMut<'_>,
    ) -> Result<String, ProcessModuleError> {
        let (mut call, context) = parse_invocation(call_json, context_json)?;

        let path_str = match required_string(&call.args, "path", &call.name) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        let content = match required_string(&call.args, "content", &call.name) {
            Ok(c) => c,
            Err(e) => return err_result(&call.id, &call.name, e),
        };
        if content.len() < LARGE_WRITE_BYTES {
            return write_content(
                &call.id,
                &call.name,
                &context.cwd,
                path_str,
                Cow::Borrowed(content),
            );
        }

        // The decoded JSON call owns this buffer. Move it out so the writer
        // can retire it before committing the staged file.
        let Some(Value::String(content)) = call.args.get_mut("content") else {
            unreachable!("content was validated above");
        };
        let content = std::mem::take(content);
        let path_str = required_string(&call.args, "path", &call.name).expect("validated path");
        write_content(
            &call.id,
            &call.name,
            &context.cwd,
            path_str,
            Cow::Owned(content),
        )
    }
}

/// Reuse the decoded strings for the canonical form. Other tools, opaque
/// arguments and nonstandard calls still use the existing tool adapter.
pub fn native_invoke(input: &ProcessToolInvokeInput) -> Option<Result<String, ProcessModuleError>> {
    let call = &input.call;
    if call.name != "write_file"
        || call.surface != ToolCallSurface::Function
        || call.raw_arguments.is_some()
    {
        return None;
    }
    let args = call.args.as_object()?;
    if args.len() != 2 {
        return None;
    }
    let path_str = args.get("path")?.as_str()?;
    let content = args.get("content")?.as_str()?;
    Some(write_content(
        call.id.as_str(),
        &call.name,
        &input.cwd,
        path_str,
        Cow::Borrowed(content),
    ))
}

fn write_content(
    id: &str,
    name: &str,
    cwd: &Path,
    path_str: &str,
    content: Cow<'_, str>,
) -> Result<String, ProcessModuleError> {
    let mut target = match workspace_file_for_atomic_write(cwd, Path::new(path_str)) {
        Ok(p) => p,
        Err(e) => return err_result(id, name, e),
    };

    let written_path = target.path().to_path_buf();
    let bytes_written = content.len();
    if let Err(e) = target.write_all(content.as_bytes()) {
        return err_result(
            id,
            name,
            format!("failed to write {}: {e}", written_path.display()),
        );
    }

    drop(content);
    if let Err(error) = target.commit() {
        return err_result(id, name, error);
    }

    let metadata = json!({
        "path": written_path.display().to_string(),
        "bytes_written": bytes_written,
    });
    ok_result(
        id,
        name,
        format!("Wrote {bytes_written} bytes to {}", written_path.display()),
        metadata,
    )
}
