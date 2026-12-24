import { test } from "node:test";
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { workerWire } from "../../../tests/fixtures/worker-wire.mjs";

function startWorker(t) {
    const runtime = new URL("../component.mjs", import.meta.url);
    const child = spawn(process.execPath, ["--input-type=module", "--eval", `
        import { runComponent } from ${JSON.stringify(runtime.href)};
        let finishRead, failRead, serializations = 0;
        await runComponent(binding => ({
            manifest: binding,
            invoke(method, payload, context) {
                if (method === "fail") throw new Error("handler failed");
                if (method === "non-json-result") return { processed: 5n };
                if (method === "non-json-error") throw Object.assign(new Error("handler failed"), { data: { processed: 5n } });
                if (method === "success") return { processed: 5 };
                if (method === "slow-read") return new Promise(resolve => { finishRead = resolve; });
                if (method === "slow-failure") return new Promise((_, reject) => { failRead = reject; });
                if (method === "failure-is-pending") return Boolean(failRead);
                if (method === "finish-failure") {
                    const reject = failRead;
                    failRead = undefined;
                    const error = new Error("late provider error");
                    error.data = { toJSON() { serializations++; return { detail: "x".repeat(1024 * 1024) }; } };
                    reject(error);
                    return null;
                }
                if (method === "read-is-pending") return Boolean(finishRead);
                if (method === "finish-read") {
                    const complete = finishRead;
                    finishRead = undefined;
                    complete({ toJSON() { serializations++; return { history: "x".repeat(1024 * 1024) }; } });
                    return null;
                }
                if (method === "serialization-count") return serializations;
                return context.hostCall("lookup", { key: payload.key });
            },
        }));
    `], { stdio: ["pipe", "pipe", "inherit"] });
    t.after(() => child.kill());
    const unexpected = [];
    const { write, register } = workerWire(child, frame => unexpected.push(frame));
    const read = id => new Promise(resolve => register(id, resolve));
    return { child, write, read, unexpected, closed: once(child, "close") };
}

test("parallel requests retain their callback identities across cancellation", { timeout: 10000 }, async t => {
    const { child, write, read, unexpected, closed } = startWorker(t);
    const binding = { slot: "tool", module_id: "fixture" };
    const first = read("h:7:0");
    write({ jsonrpc: "2.0", id: "h:7:0", method: "initialize", params: {
        protocol_version: "proteus.component/v1", component_id: "fixture",
        exports: [{ ...binding, contract_version: "v1", composition: "ordered_many", module_config: {}, host_features: [] }],
    } });
    assert.ok((await first).result);
    function invoke(id, method) {
        const result = read(id);
        write({ jsonrpc: "2.0", id, method, params: {
            export: binding, lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 },
            params: { key: id, history: "x".repeat(16384) },
        } });
        return result;
    }
    const a = read("m:7:1"), b = read("m:7:2");
    const canceled = invoke("h:7:1", "read"), completed = invoke("h:7:2", "read");
    assert.deepEqual((await a).params, { invocation_id: "h:7:1", params: { key: "h:7:1" } });
    assert.deepEqual((await b).params, { invocation_id: "h:7:2", params: { key: "h:7:2" } });
    write({ jsonrpc: "2.0", method: "$/cancelRequest", params: { invocation_id: "h:7:1", cause: "user" } });
    assert.equal((await canceled).error.code, -32800);
    write({ jsonrpc: "2.0", id: "m:7:1", result: "late" });
    write({ jsonrpc: "2.0", id: "m:7:2", result: "ok" });
    assert.equal((await completed).result, "ok");
    assert.equal((await invoke("h:7:3", "fail")).error.message, "handler failed");
    const next = read("m:7:3");
    const pending = invoke("h:7:4", "read");
    await next;
    child.stdin.end();
    assert.deepEqual((await pending).error, { code: -32800, message: "Component stdin closed" });
    // Wait for stdout to drain so a duplicate reply cannot escape the check.
    assert.deepEqual(await closed, [0, null]);
    assert.deepEqual(unexpected, []);
});

test("fatal protocol errors close the reader even if stdin stays open", { timeout: 10000 }, async t => {
    const { write, read, unexpected, closed } = startWorker(t);
    const first = read("h:7:0");
    write({ jsonrpc: "2.0", id: "h:7:0", method: "initialize", params: {} });
    assert.equal((await first).error.code, -32602);
    assert.deepEqual(await closed, [1, null]);
    assert.deepEqual(unexpected, []);
});

for (const method of ["non-json-result", "non-json-error"]) {
    test(`one non-serializable ${method} does not stop a shared worker`, { timeout: 10000 }, async t => {
        const { child, write, read, unexpected, closed } = startWorker(t);
        const binding = { slot: "tool", module_id: "fixture" };
        const response = id => Promise.race([
            read(id),
            closed.then(status => assert.fail(`worker stopped before ${id}: ${status}`)),
        ]);
        const ready = response("h:7:0");
        write({ jsonrpc: "2.0", id: "h:7:0", method: "initialize", params: {
            protocol_version: "proteus.component/v1", component_id: "fixture",
            exports: [{ ...binding, contract_version: "v1", composition: "ordered_many", module_config: {}, host_features: [] }],
        } });
        assert.ok((await ready).result);
        function invoke(id, method) {
            const reply = response(id);
            write({ jsonrpc: "2.0", id, method, params: {
                export: binding, lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 },
                params: {},
            } });
            return reply;
        }
        assert.deepEqual(await invoke("h:7:1", method), {
            jsonrpc: "2.0", id: "h:7:1",
            error: { code: -32603, message: "Component invocation response is not JSON-serializable" },
        });
        assert.deepEqual(await invoke("h:7:2", "success"), {
            jsonrpc: "2.0", id: "h:7:2", result: { processed: 5 },
        });
        child.stdin.end();
        assert.deepEqual(await closed, [0, null]);
        assert.deepEqual(unexpected, []);
    });
}

test("neither late read results nor late failure data are serialized after cancellation", { timeout: 10000 }, async t => {
    const { child, write, read, unexpected, closed } = startWorker(t);
    const binding = { slot: "tool", module_id: "fixture" };
    const ready = read("h:7:0");
    write({ jsonrpc: "2.0", id: "h:7:0", method: "initialize", params: {
        protocol_version: "proteus.component/v1", component_id: "fixture",
        exports: [{ ...binding, contract_version: "v1", composition: "ordered_many", module_config: {}, host_features: [] }],
    } });
    assert.ok((await ready).result);
    function invoke(id, method) {
        const reply = read(id);
        write({ jsonrpc: "2.0", id, method, params: {
            export: binding, lineage: { root_invocation_id: id, parent_invocation_id: null, depth: 0 }, params: {},
        } });
        return reply;
    }

    const canceled = invoke("h:7:1", "slow-read");
    assert.equal((await invoke("h:7:2", "read-is-pending")).result, true);
    // The synthetic asynchronous read completes later without observing the signal.
    write({ jsonrpc: "2.0", method: "$/cancelRequest", params: { invocation_id: "h:7:1", cause: "user" } });
    assert.equal((await invoke("h:7:3", "finish-read")).result, null);
    const reply = await canceled;
    const count = (await invoke("h:7:4", "serialization-count")).result;
    assert.equal(count, 0, "the worker serialized a result already discarded by the host");
    assert.equal(reply.error?.code, -32800);
    assert.equal(Object.hasOwn(reply, "result"), false);

    const completed = invoke("h:7:5", "slow-read");
    assert.equal((await invoke("h:7:6", "read-is-pending")).result, true);
    assert.equal((await invoke("h:7:7", "finish-read")).result, null);
    assert.equal((await completed).result.history.length, 1024 * 1024);
    assert.equal((await invoke("h:7:8", "serialization-count")).result, 1);
    // A cancellation after a terminal success must not change that answer
    // or affect the next invocation on the same process.
    write({ jsonrpc: "2.0", method: "$/cancelRequest", params: { invocation_id: "h:7:5", cause: "user" } });
    assert.deepEqual((await invoke("h:7:9", "success")).result, { processed: 5 });
    const canceledFailure = invoke("h:7:10", "slow-failure");
    assert.equal((await invoke("h:7:11", "failure-is-pending")).result, true);
    write({ jsonrpc: "2.0", method: "$/cancelRequest", params: { invocation_id: "h:7:10", cause: "timeout" } });
    assert.equal((await invoke("h:7:12", "finish-failure")).result, null);
    const late = await canceledFailure;
    const afterFailure = (await invoke("h:7:13", "serialization-count")).result;
    t.diagnostic(`late canceled error detail encodes: ${afterFailure - 1}`);
    assert.equal(afterFailure, 1, "the worker serialized error data after cancellation");
    assert.deepEqual(late.error, { code: -32800, message: "Invocation canceled: timeout" });
    assert.deepEqual((await invoke("h:7:14", "success")).result, { processed: 5 });
    child.stdin.end();
    assert.deepEqual(await closed, [0, null]);
    assert.deepEqual(unexpected, []);
});
