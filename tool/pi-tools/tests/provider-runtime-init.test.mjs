import { test } from "node:test";
import assert from "node:assert/strict";
import { setImmediate as yieldIO } from "node:timers/promises";
import { modelExport } from "../../../model/pi-provider/adapter.mjs";
import { ModelRuntime } from "../node_modules/@earendil-works/pi-coding-agent/dist/core/model-runtime.js";
import { model } from "./fixtures/pi-provider.mjs";

const binding = { module_id: "pi_codex", contract_version: "v1", module_config: { implementation: "opencode-go" } };
const params = { model: { provider: "pi_codex", model: model.id } };
const opts = () => ({ signal: new AbortController().signal, hostCall: () => assert.fail("unexpected host callback") });

test("binding a Pi model does not start background model initialization", async t => {
    const create = t.mock.method(ModelRuntime, "create", async () => ({ getModel: () => model }));
    const adapter = modelExport(binding);
    await yieldIO();
    assert.equal(create.mock.callCount(), 0);
    assert.ok(await adapter.invoke("describe", params, opts()));
    assert.equal(create.mock.callCount(), 1);
});

test("ordinary requests share one initialization, but a rejected attempt does not poison the worker", async t => {
    const firstGate = Promise.withResolvers(), secondGate = Promise.withResolvers();
    let attempts = 0;
    const cases = [firstGate, secondGate];
    const failed = new Error("Model runtime initialization interrupted by local I/O");
    t.mock.method(ModelRuntime, "create", options => {
        assert.deepEqual(options, { modelsPath: null, allowModelNetwork: false });
        return cases[attempts++].promise;
    });
    const adapter = modelExport(binding);
    const invoke = () => adapter.invoke("describe", params, opts());
    const failedBatch = Promise.allSettled([invoke(), invoke()]);
    firstGate.reject(failed);
    const errors = await failedBatch;
    assert.equal(attempts, 1);
    assert.deepEqual(errors, [{ status: "rejected", reason: failed }, { status: "rejected", reason: failed }]);
    const data = Promise.allSettled([invoke(), invoke()]);
    secondGate.resolve({ getModel: () => model });
    const completed = await data;
    assert.deepEqual(completed.map(item => item.status), ["fulfilled", "fulfilled"]);
    assert.deepEqual(completed[0].value, completed[1].value);
    assert.deepEqual(await invoke(), completed[0].value);
    assert.equal(attempts, 2);
});
