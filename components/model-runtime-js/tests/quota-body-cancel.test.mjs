import { test } from "node:test";
import assert from "node:assert/strict";
import { setImmediate as turn } from "node:timers/promises";
import { createGoQuotaReader } from "../opencode-go-quota.mjs";

test("abandoning a Go quota read stops draining a late response body", async t => {
    const caller = new AbortController();
    const canceled = new Error("quota caller left");
    const started = Promise.withResolvers();
    const pending = Promise.withResolvers();
    const chunk = new Uint8Array(8192);
    let reads = 0, closes = 0, transport;
    t.mock.method(globalThis, "fetch", async (url, { signal }) => {
        if (url.endsWith("/current-budgets")) return new Response("[]");
        assert.ok(url.endsWith("/usage"));
        transport = signal;
        return { ok: true, body: { getReader: () => ({
            read() {
                if (++reads === 1) {
                    started.resolve();
                    return pending.promise;
                }
                return Promise.resolve(reads <= 64 ? { done: false, value: chunk } : { done: true });
            },
            async cancel() { closes++; },
        }) } };
    });

    const read = createGoQuotaReader();
    const result = read(async () => "synthetic-key", caller.signal);
    const rejection = assert.rejects(result, error => error === canceled);
    await started.promise;
    caller.abort(canceled);
    await rejection;
    assert.ok(transport.aborted);
    // A racing transport can hand back an already-buffered read after Stop.
    pending.resolve({ done: false, value: chunk });
    await turn();
    t.diagnostic(`abandoned body reads: ${reads}; closes: ${closes}`);
    assert.equal(closes, 1);
    assert.equal(reads, 1);
});
