import { test } from "node:test";
import assert from "node:assert/strict";
import { performance } from "node:perf_hooks";
import { createNativeRuntime } from "../runtime.mjs";

function fixture(dependencies = {}) {
    let loads = 0;
    const runtime = createNativeRuntime({ provider: "fixture" }, {
        cacheMs: 10,
        async loadSnapshots() {
            const id = "revision-" + ++loads;
            return [{ info: { id: "fixture" }, models: [{ id, providerID: "fixture", enabled: true,
                capabilities: { input: ["text"], output: ["text"] }, limit: { context: 100, output: 10 },
                variants: [], name: id }] }];
        },
        ...dependencies,
    });
    return () => runtime.catalog().then(catalog => catalog.models[0].id);
}

async function clocks(action) {
    const date = Date.now;
    const time = performance.now;
    const clock = { wall: 100_000, elapsed: 100 };
    Date.now = () => clock.wall;
    performance.now = () => clock.elapsed;
    try { await action(clock); }
    finally {
        Date.now = date;
        performance.now = time;
    }
}

test("a wall-clock rewind cannot retain a live catalog beyond its elapsed lifetime", async () => {
    await clocks(async clock => {
        const revision = fixture();
        assert.equal(await revision(), "revision-1");
        clock.wall -= 86_400_000;
        clock.elapsed = 109;
        assert.equal(await revision(), "revision-1");
        clock.elapsed = 110;
        assert.equal(await revision(), "revision-2");
    });
});

test("a wall-clock jump cannot force a premature catalog refresh", async () => {
    await clocks(async clock => {
        const revision = fixture();
        assert.equal(await revision(), "revision-1");
        clock.wall += 86_400_000;
        clock.elapsed = 102;
        assert.equal(await revision(), "revision-1");
        clock.elapsed = 110;
        assert.equal(await revision(), "revision-2");
    });
});

test("an explicit clock injection still controls catalog expiry", async () => {
    let now = 20;
    const revision = fixture({ now: () => now });
    assert.equal(await revision(), "revision-1");
    now = 29;
    assert.equal(await revision(), "revision-1");
    now = 30;
    assert.equal(await revision(), "revision-2");
});


test("a clock correction does not split a pending flight or cancel its remaining reader", async () => {
    await clocks(async clock => {
        let loads = 0;
        const pending = Promise.withResolvers();
        const runtime = createNativeRuntime({ provider: "fixture" }, {
            async loadSnapshots() { loads++; return pending.promise; },
        });
        const caller = new AbortController();
        const beforeJump = runtime.catalog(caller.signal);
        clock.wall += 86_400_000;
        const afterJump = runtime.catalog();
        caller.abort();
        await assert.rejects(beforeJump, { name: "AbortError" });
        pending.resolve([{ info: { id: "fixture" }, models: [] }]);
        assert.deepEqual(await afterJump, { models: [] });
        assert.equal(loads, 1);
    });
});
