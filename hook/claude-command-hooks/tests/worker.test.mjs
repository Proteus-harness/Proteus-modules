import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { workerWire } from "../../../tests/fixtures/worker-wire.mjs";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import { command, hookGroup, hookSettings } from "./fixtures/command-hooks.mjs";

const sdk = process.env.PROTEUS_HOOK_SDK_ROOT;
const entry = fileURLToPath(new URL("../src/entry.mjs", import.meta.url));

test("pinned process worker routes this adapter and cancels only the addressed command", {
  skip: !sdk && "Set PROTEUS_HOOK_SDK_ROOT to the pinned Core SDK", timeout: 10_000,
}, async (t) => {
  const directory = await mkdtemp(join(tmpdir(), "proteus-command-wire-"));
  const bindings = [];
  for (const [id, mode, value] of [["check", "deny", "wire veto"], ["slow", "sleep", "5000"]]) {
    const config = join(directory, `${id}.json`);
    await writeFile(config, JSON.stringify({ hooks: {
      PreToolUse: [hookGroup(command(mode, value), "Write")],
      Stop: [hookGroup(command("exit2", "verify before finishing"))],
    } }));
    bindings.push({
      slot: "hook", module_id: id, contract_version: "v1", composition: "ordered_many", host_features: [],
      module_config: { entry, settings: hookSettings(directory, sdk, { config_path: config, allow_execution: true }) },
    });
  }
  const child = spawn(process.execPath, [join(sdk, "worker.mjs")], { cwd: directory, stdio: ["pipe", "pipe", "pipe"] });
  const closed = once(child, "close");
  let stderr = "";
  let unexpected;
  child.stderr.setEncoding("utf8").on("data", chunk => { stderr += chunk; });
  const { write, register, closeReader } = workerWire(child, value => { unexpected = value; });
  t.after(async () => {
    child.stdin.end();
    const kill = setTimeout(() => child.kill("SIGKILL"), 1000);
    await closed;
    clearTimeout(kill);
    closeReader();
  });
  const send = (id, method, params) => new Promise(resolve => {
    register(id, resolve);
    write({ jsonrpc: "2.0", id, method, params });
  });
  const event = { event: "before_tool", spec: null, blocked: null, call: {
    id: "00000000-0000-0000-0000-000000000005", name: "write_file", args: { path: "wire.txt" },
    surface: "function", raw_arguments: null,
  } };
  const invoke = (number, module, selected = event) => {
    const id = `h:7:${number}`;
    return send(id, "hook.invoke", {
      export: { slot: "hook", module_id: module },
      lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 },
      params: { cwd: directory, attribution: { execution_id: "00000000-0000-0000-0000-000000000001", agent: null }, conversation: null, event: selected },
    });
  };
  const initialized = await send("h:7:0", "initialize", { protocol_version: "proteus.component/v1", component_id: "claude-port-test", exports: bindings });
  assert.equal(initialized.error, undefined, stderr);
  assert.equal(initialized.result.exports.length, 2);
  assert.equal(initialized.result.exports[0].contract_version, "v1");
  const slow = invoke(1, "slow");
  const quick = await invoke(2, "check");
  assert.deepEqual(quick.result.result, { action: "block_tool", reason: "wire veto" });
  write({ jsonrpc: "2.0", method: "$/cancelRequest", params: { invocation_id: "h:7:1", cause: "user" } });
  assert.equal((await slow).error.code, -32800);
  const stopped = await invoke(3, "check", { event: "before_stop", task: {}, history: [], output: { text: "candidate" }, attempt: 0, continuation: null });
  assert.deepEqual(stopped.result.result, { action: "continue_turn", reason: "verify before finishing" });
  assert.equal(unexpected, undefined, "adapter must not emit host callbacks or corrupt protocol stdout");
});
