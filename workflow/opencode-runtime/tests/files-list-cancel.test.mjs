import { test } from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";

const adapter = new URL("../files.mjs?list-cancel-test", import.meta.url);
const locator = new URL("../location.mjs", import.meta.url);
const key = "proteus-test-open-code-files-list-location";
const wrapped = "data:text/javascript," + encodeURIComponent(
    "import { nativeLocation as actual } from " + JSON.stringify(locator.href) + ";\n" +
    "export async function nativeLocation(cwd, signal) {\n" +
    "  await globalThis[Symbol.for(" + JSON.stringify(key) + ")](signal);\n" +
    "  return actual(cwd, signal);\n" +
    "}\n",
);
const hooks = registerHooks({
    resolve(specifier, context, next) {
        // Delay only this test instance; every uncanceled call still uses
        // the actual native location, catalog, and plugin definitions.
        if (context.parentURL === adapter.href && specifier === "./location.mjs")
            return { url: wrapped, shortCircuit: true };
        return next(specifier, context);
    },
});
const { createFilesExport } = await import(adapter.href).finally(() => hooks.deregister());
const files = createFilesExport({ slot: "tool", module_id: "opencode_tools",
    contract_version: "v1", composition: "ordered_many", module_config: {} });
const expected = ["edit", "glob", "grep", "patch", "read", "shell", "write"];

function gatedLocation(t) {
    const active = new Set();
    const entered = [];
    const property = Symbol.for(key);
    globalThis[property] = signal => new Promise((resolve, reject) => {
        entered.push(signal);
        function cleanup() {
            active.delete(release);
            signal?.removeEventListener("abort", cancel);
        }
        function release() { cleanup(); resolve(); }
        function cancel() { cleanup(); reject(signal.reason); }
        active.add(release);
        signal?.addEventListener("abort", cancel, { once: true });
        if (signal?.aborted) cancel();
    });
    const releaseAll = () => { for (const release of active) release(); };
    t.after(() => {
        releaseAll();
        delete globalThis[property];
    });
    return { active, entered, releaseAll };
}

for (const before of [true, false]) {
    test("list cancellation " + (before ? "before location" : "while location is pending"), async t => {
        const gate = gatedLocation(t);
        const stopped = new AbortController(), sibling = new AbortController();
        const reason = new Error("catalog lookup canceled");
        if (before) stopped.abort(reason);
        const canceled = files.invoke("list", null, { signal: stopped.signal });
        const retained = files.invoke("list", null, { signal: sibling.signal });
        const outcomes = Promise.allSettled([canceled, retained]);
        if (!before) stopped.abort(reason);
        const activeAfterCancel = gate.active.size;
        gate.releaseAll();
        const [lost, live] = await outcomes;
        assert.equal(live.status, "fulfilled");
        assert.deepEqual(live.value.result.map(row => row.spec.name).sort(), expected);
        assert.equal(lost.status, "rejected");
        assert.equal(lost.reason, reason);
        assert.equal(activeAfterCancel, 1);
        assert.deepEqual(gate.entered, before ? [sibling.signal] : [stopped.signal, sibling.signal]);
    });
}
