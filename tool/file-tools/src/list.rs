//! `list_dir` tool: показывает содержимое директории внутри workspace.

use std::path::Path;

use proteus_contracts::process_module::{ProcessModuleError, ToolModule, ToolModuleHostMut};
use serde_json::{Value, json};

use crate::util::{
    err_result, module_error, ok_result, parse_call, parse_invocation_context, workspace_path,
};

pub struct ListDirTool;

impl ToolModule for ListDirTool {
    fn spec_json(&self) -> String {
        let spec = json!({
            "name": "list_dir",
            "description": "List entries (files and subdirectories) inside a workspace directory",
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Directory path relative to workspace. Defaults to workspace root."
                    }
                },
                "required": []
            },
            "surface": { "kind": "function", "strict": false, "output_schema": null },
            "safety": "ReadOnly",
            "supports_parallel_tool_calls": true,
            "timeout_ms": 60000,
            "metadata": {
                "hot": true,
                "category": "filesystem",
                "tags": ["filesystem", "directory", "list", "files"],
                "aliases": ["ls", "list directory", "show folder"]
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
        let call = match parse_call(call_json.as_str()) {
            Ok(c) => c,
            Err(e) => return module_error(e),
        };
        let context = match parse_invocation_context(context_json.as_str()) {
            Ok(context) => context,
            Err(error) => return module_error(error),
        };

        let path_str = call.args.get("path").and_then(Value::as_str).unwrap_or(".");
        let cwd_path = context.cwd.as_path();
        let target_path = match workspace_path(cwd_path, Path::new(path_str)) {
            Ok(p) => p,
            Err(e) => return err_result(&call.id, &call.name, e),
        };

        let metadata = match std::fs::metadata(&target_path) {
            Ok(m) => m,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to inspect {}: {e}", target_path.display()),
                );
            }
        };
        if !metadata.is_dir() {
            return err_result(
                &call.id,
                &call.name,
                format!("path is not a directory: {}", target_path.display()),
            );
        }

        let entries = match std::fs::read_dir(&target_path) {
            Ok(e) => e,
            Err(e) => {
                return err_result(
                    &call.id,
                    &call.name,
                    format!("failed to read directory {}: {e}", target_path.display()),
                );
            }
        };

        let mut rows = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    return err_result(
                        &call.id,
                        &call.name,
                        format!(
                            "failed to enumerate directory {}: {error}",
                            target_path.display()
                        ),
                    );
                }
            };
            let name = entry
                .file_name()
                .into_string()
                .unwrap_or_else(|name| name.to_string_lossy().into_owned());
            let kind = match entry.file_type() {
                Ok(ft) if ft.is_dir() => "dir",
                Ok(ft) if ft.is_symlink() => "symlink",
                Ok(_) => "file",
                Err(_) => "unknown",
            };
            rows.push((kind, name));
        }
        // Kinds are distinct fixed tokens, so (kind, name) has the same
        // ordering as the formatted rows. Equal rows have identical text.
        rows.sort_unstable();
        let count = rows.len();
        let bytes = rows
            .iter()
            .map(|(kind, name)| kind.len() + 1 + name.len())
            .sum::<usize>()
            + count.saturating_sub(1);
        let mut output = String::with_capacity(bytes);
        for (index, (kind, name)) in rows.into_iter().enumerate() {
            if index > 0 {
                output.push('\n');
            }
            output.push_str(kind);
            output.push('\t');
            output.push_str(&name);
        }
        let result_metadata = json!({
            "path": target_path.display().to_string(),
            "entry_count": count,
        });
        ok_result(&call.id, &call.name, output, result_metadata)
    }
}
