import test from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { workerWire } from "../../../tests/fixtures/worker-wire.mjs";

const binding = { slot: "tool", module_id: "fixture" };
async function started(t) {
    const runtime = new URL("../component.mjs", import.meta.url);
    const child = spawn(process.execPath, ["--input-type=module", "--eval", `
        import { runComponent } from ${JSON.stringify(runtime.href)};
        await runComponent(binding => ({
            manifest: binding,
            invoke(method, args, { signal, hostCall }) {
                if (method === "lookup") {
                    signal.addEventListener("abort", () => process.stderr.write("lookup aborted\\n"), { once: true });
                    return hostCall("read_metadata", { name: "ordinary fixture" });
                }
                if (method === "output-fault")
                    process.stdout.emit("error", Object.assign(new Error("fixture output I/O failure"), { code: "EIO" }));
                return { ready: true };
            },
        }));
    `], { stdio: ["pipe", "pipe", "pipe"] });
    t.after(() => {
        if (child.exitCode == null && child.signalCode == null) child.kill();
    });
    let stderr = "";
    child.stderr.on("data", bytes => { stderr += bytes; });
    const closed = once(child, "close");
    const outbound = Promise.withResolvers();
    const wire = workerWire(child, frame => outbound.resolve(frame));
    function rpc(id, method, params) {
        const answer = new Promise(resolve => wire.register(id, resolve));
        wire.write({ jsonrpc: "2.0", id, method, params });
        return Promise.race([answer, closed.then((status) => assert.fail(`worker stopped before ${id}: ${status}; ${stderr}`))]);
    }

    assert.ok((await rpc("h:8:0", "initialize", {
        protocol_version: "proteus.component/v1", component_id: "fixture",
        exports: [{ ...binding, contract_version: "v1", composition: "ordered_many", module_config: {}, host_features: [] }],
    })).result);
    function invocation(id, method) {
        return { jsonrpc: "2.0", id, method, params: {
            export: binding, lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 }, params: {},
        } };
    }
    wire.write(invocation("h:8:1", "lookup"));
    const call = await Promise.race([outbound.promise, closed.then(status => assert.fail(`worker stopped before callback: ${status}`))]);
    assert.equal(call.method, "read_metadata");
    assert.equal(call.params.invocation_id, "h:8:1");
    return { child, closed, invocation, wire, stderr: () => stderr };
}

test("a lost host stdout reader aborts outstanding worker calls and closes the component", {
    timeout: 5000, skip: process.platform === "win32",
}, async t => {
    const { child, closed, invocation, wire, stderr } = await started(t);
    child.stdout.destroy();
    // Input is still open; a normal response will observe the disconnected peer.
    wire.write(invocation("h:8:2", "ping"));
    assert.deepEqual(await closed, [0, null], stderr());
    assert.match(stderr(), /^lookup aborted\n$/);
});

test("normal stdin EOF still returns the terminal for outstanding calls", { timeout: 5000 }, async t => {
    const { child, closed, wire, stderr } = await started(t);
    const result = new Promise(resolve => wire.register("h:8:1", resolve));
    child.stdin.end();
    const terminal = await result;
    assert.equal(terminal.error?.code, -32800);
    assert.equal(Object.hasOwn(terminal, "result"), false);
    assert.deepEqual(await closed, [0, null], stderr());
    assert.match(stderr(), /^lookup aborted\n$/);
});

test("a non-EPIPE stdout fault still fails visibly and aborts active work", { timeout: 5000 }, async t => {
    const { closed, invocation, wire, stderr } = await started(t);
    wire.write(invocation("h:8:2", "output-fault"));
    assert.deepEqual(await closed, [1, null], stderr());
    assert.match(stderr(), /fixture output I\/O failure/);
    assert.match(stderr(), /lookup aborted/);
});
