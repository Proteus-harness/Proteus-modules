import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { temporaryDirectory } from "./fixtures/temp-directory.mjs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { inspectConfig } from "../src/config.mjs";
import { command, hookDocument as source, hookSettings } from "./fixtures/command-hooks.mjs";

async function inspect(t, document, overrides = {}) {
  const directory = await temporaryDirectory(t, "proteus-hook-config-");
  const path = join(directory, "hooks.json");
  await writeFile(path, typeof document === "string" || Buffer.isBuffer(document) ? document : JSON.stringify(document));
  const settings = hookSettings(directory, process.env.PROTEUS_HOOK_SDK_ROOT ?? join(directory, "sdk"), {
    allow_execution: false, ...overrides,
  });
  return { ...await inspectConfig(settings), settings, directory };
}

test("inspection parses unchanged command configuration without executing it", async t => {
  const directory = await temporaryDirectory(t, "proteus-no-execution-");
  const marker = join(directory, "must-not-exist");
  const literal = `echo unchanged > '${marker}'`;
  const result = await inspect(t, source({ type: "command", command: literal }));
  assert.equal(result.report.compatible, true);
  assert.ok(result.report.hooks.length > 0);
  await assert.rejects(readFile(marker), { code: "ENOENT" });
  const execResult = await inspect(t, source(command("marker", marker)));
  assert.equal(execResult.report.compatible, true);
  await assert.rejects(readFile(marker), { code: "ENOENT" });
});

test("a UTF-8 signature does not hide otherwise valid imported hooks", async t => {
  const doc = source({ type: "command", command: "printf 'Привет 🦀'" });
  const plain = await inspect(t, doc);
  const marked = await inspect(t, "\uFEFF" + JSON.stringify(doc));
  assert.equal(plain.report.compatible, true);
  assert.deepEqual(marked.report, plain.report);
});

test("invalid UTF-8 is reported instead of silently altering an imported command", async t => {
  const doc = JSON.stringify(source({ type: "command", command: "printf 'REPLACE_ME'" }));
  const [start, end] = doc.split("REPLACE_ME");
  const malformed = Buffer.concat([Buffer.from(start), Buffer.from([0xe2, 0x82]), Buffer.from(end)]);
  const result = await inspect(t, malformed);
  assert.equal(result.report.compatible, false);
  assert.equal(result.plan.handlers.length, 0);
  assert.ok(result.report.diagnostics.some(item =>
    item.level === "error" && item.path === "config_path" && /valid UTF-8/.test(item.message)));
});

test("known unsupported selected hook behavior is reported, not silently skipped", async t => {
  for (const hook of [
    { type: "prompt", prompt: "review" },
    { ...command(), async: true },
    { ...command(), asyncRewake: true },
    { ...command(), if: "Write(*.ts)" },
    { ...command(), onFailure: "continue" },
    { ...command(), shell: "powershell" },
    { ...command(), unexpected: true },
  ]) {
    const { report } = await inspect(t, source(hook));
    assert.equal(report.compatible, false, JSON.stringify(hook));
    assert.ok(report.diagnostics.some((item) => item.level === "error"));
  }
});

test("unselected event diagnostics do not pretend that its behavior was ported", async t => {
  const document = source();
  document.hooks.SessionStart = [{ hooks: [{ type: "command", command: "not executed" }] }];
  const { report } = await inspect(t, document);
  assert.equal(report.compatible, true);
  assert.ok(report.diagnostics.some((item) => /SessionStart/.test(JSON.stringify(item))));
});

test("missing files, invalid JSON and relative explicit paths never auto-discover hooks", async t => {
  const malformed = await inspect(t, "{");
  assert.equal(malformed.report.compatible, false);
  for (const changes of [
    { config_path: "hooks.json" },
    { config_path: "/no-such-proteus-config-849943/hooks.json" },
    { sdk_root: "relative-sdk" },
    { plugin_root: "relative-plugin" },
    { mode: "compatible" },
    { events: ["SessionStart"] },
    { events: [] },
    { events: ["PreToolUse", "PreToolUse"] },
  ]) {
    const { report } = await inspect(t, source(), changes);
    assert.equal(report.compatible, false, JSON.stringify(changes));
  }
});

test("unbounded commands, timeouts and ambiguous argument maps are rejected", async t => {
  for (const hook of [
    { ...command(), command: "" },
    { ...command(), command: "x".repeat(65_537) },
    { ...command(), timeout: 0 },
    { ...command(), timeout: -1 },
    { ...command(), timeout: 601 },
    { ...command(), args: "not-an-array" },
    { ...command(), args: [3] },
    { ...command(), command: "-not-an-executable" },
    { ...command(), command: "OVERRIDE=value" },
    { ...command(), args: ["$CLAUDE_PLUGIN_DATA/file"] },
    { ...command(), args: ["${CLAUDE_PLUGIN_DATA}/file"] },
  ]) {
    assert.equal((await inspect(t, source(hook))).report.compatible, false, JSON.stringify(hook).slice(0, 200));
  }
  const { report } = await inspect(t, source(), {
    tool_mappings: { write_file: { name: "Write", arguments: { path: "file_path", other: "file_path" } } },
  });
  assert.equal(report.compatible, false);
});

test("Stop matcher does not falsely filter a lifecycle event", async t => {
  const { report } = await inspect(t, { hooks: { Stop: [{ matcher: "never", hooks: [command("stop")] }] } });
  assert.equal(report.compatible, true);
  assert.ok(report.diagnostics.some((item) => /matcher/i.test(JSON.stringify(item))));
});

test("bounded inspection rejects oversized files and respects disableAllHooks", async t => {
  const oversized = await inspect(t, " ".repeat(1_048_577));
  assert.equal(oversized.report.compatible, false);
  assert.ok(oversized.report.diagnostics.some(item => /1 MiB/.test(item.message)));
  const disabled = await inspect(t, { disableAllHooks: true, ...source() });
  assert.equal(disabled.report.compatible, true);
  assert.equal(disabled.plan.handlers.length, 0);
});

test("explicit null configuration does not receive an implicit default", async t => {
  assert.equal((await inspect(t, source({ ...command(), timeout: null }))).report.compatible, false);
  for (const changes of [
    { tool_mappings: null },
    { tool_mappings: { write_file: { name: "Write", arguments: null } } },
  ]) {
    assert.equal((await inspect(t, source(), changes)).report.compatible, false);
  }
  assert.equal((await inspect(t, source(), {
    tool_mappings: { write_file: { name: "Write" } },
  })).report.compatible, true, "omitted optional fields still have their documented defaults");
});

test("inspection rejects FIFO paths without waiting for a writer", { skip: process.platform === "win32" }, async t => {
  const directory = await temporaryDirectory(t, "proteus-hook-fifo-");
  const fifo = join(directory, "config.pipe");
  execFileSync("mkfifo", [fifo]);
  // A child deadline keeps this regression bounded even if nonblocking open breaks.
  const moduleUrl = new URL("../src/config.mjs", import.meta.url).href;
  const probe = `import {readJson} from ${JSON.stringify(moduleUrl)};
    try { await readJson(process.argv[1]); process.exitCode = 2; }
    catch (error) { console.log(error.message); }`;
  const result = spawnSync(process.execPath, ["--input-type=module", "-e", probe, fifo], { encoding: "utf8", timeout: 2000 });
  assert.equal(result.error, undefined);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /regular file/);
});

test("inspection rejects certain Stop overlap and reports possible tool overlap", async t => {
  const stop = await inspect(t, { hooks: { Stop: [{ hooks: [command("stop"), command("stop")] }] } });
  assert.equal(stop.report.compatible, false);
  assert.ok(stop.report.diagnostics.some(item => item.level === "error" && /overlap|multiple/i.test(item.message)));
  const tool = await inspect(t, { hooks: { PreToolUse: [
    { matcher: "Write", hooks: [command()] },
    { matcher: "Read", hooks: [command()] },
  ] } });
  assert.equal(tool.report.compatible, true);
  assert.ok(tool.report.diagnostics.some(item => item.level === "warning" && /overlap/i.test(item.message)));
});

test("committed validate-bash recipe is inspectable without fetching or running upstream code", async t => {
  const recipePath = fileURLToPath(new URL("../examples/validate-bash.hooks.json", import.meta.url));
  const original = await readFile(recipePath, "utf8");
  const recipe = JSON.parse(original);
  const result = await inspect(t, recipe, {
    config_path: recipePath, events: ["PreToolUse"],
    tool_mappings: { shell: { name: "Bash", arguments: { command: "command" } } },
  });
  assert.equal(result.report.compatible, true);
  assert.equal(result.plan.handlers.length, 1);
  assert.equal(result.plan.handlers[0].hook.command, recipe.hooks.PreToolUse[0].hooks[0].command);
  assert.equal(result.plan.handlers[0].matches("Bash"), true);
  assert.equal(result.plan.handlers[0].matches("MyBash"), false);
  assert.deepEqual(result.plan.mappings.get("shell"), { name: "Bash", arguments: [["command", "command"]] });
  assert.equal(await readFile(recipePath, "utf8"), original);
});
