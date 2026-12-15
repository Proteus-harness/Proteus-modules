import { join } from "node:path";
import { fileURLToPath } from "node:url";

export const commandFixture = fileURLToPath(new URL("./command.mjs", import.meta.url));
export const command = (mode = "allow", value) => ({
  type: "command", command: process.execPath,
  args: [commandFixture, mode, ...(value === undefined ? [] : [value])],
});
export const hookGroup = (handler, matcher) => ({ matcher, hooks: [handler] });
export const hookDocument = (handler = command(), event = "PreToolUse", matcher = "Write") => ({
  hooks: { [event]: [hookGroup(handler, matcher)] },
});

export const hookSettings = (directory, sdkRoot, options) => ({
  config_path: join(directory, "hooks.json"), sdk_root: sdkRoot, plugin_root: directory,
  mode: "strict_subset", events: ["PreToolUse", "Stop"],
  tool_mappings: { write_file: { name: "Write", arguments: { path: "file_path" } } },
  ...options,
});
