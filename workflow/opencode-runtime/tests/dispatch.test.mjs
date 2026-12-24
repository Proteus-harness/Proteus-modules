import { test } from "node:test";
import { getEventListeners } from "node:events";
import { createHook } from "node:async_hooks";
import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import { setImmediate as yieldTurn } from "node:timers/promises";
import { toolBarrier } from "../dispatch.mjs";

test("parallel calls overlap and serial calls fence both earlier and later calls",async()=>{
    const dispatch=toolBarrier([{name:"parallel",supports_parallel_tool_calls:true},{name:"serial",supports_parallel_tool_calls:false}],new AbortController().signal);
    let active=0,peak=0;
    const trace=[];
    const effect=(id,exclusive=false)=>async()=>{
        if(exclusive) assert.equal(active,0);
        trace.push(`start:${id}`);active++;peak=Math.max(peak,active);
        await yieldTurn();active--;trace.push(`end:${id}`);return id;
    };
    const results=await Promise.all([
        dispatch({name:"parallel"},effect("a")),dispatch({name:"parallel"},effect("b")),
        dispatch({name:"serial"},effect("fence",true)),dispatch({name:"parallel"},effect("later")),
    ]);
    assert.equal(peak,2);
    assert.ok(trace.indexOf("start:fence")>trace.indexOf("end:a"));
    assert.ok(trace.indexOf("start:fence")>trace.indexOf("end:b"));
    assert.ok(trace.indexOf("start:later")>trace.indexOf("end:fence"));
    assert.deepEqual(results,["a","b","fence","later"]);
});

test("cancellation while waiting never starts another effect",async()=>{
    const controller=new AbortController(),dispatch=toolBarrier([],controller.signal);
    let release;const running=dispatch({name:"first"},()=>new Promise(resolve=>{release=resolve;}));
    let late=false;const waiting=dispatch({name:"second"},()=>{late=true;});
    await yieldTurn();controller.abort(new Error("turn canceled"));release();await running;
    await assert.rejects(waiting,/turn canceled/);assert.equal(late,false);
});


for (const queuedParallel of [false, true]) {
    test(`cancel releases a queued ${queuedParallel ? "parallel" : "serial"} call before the active tool finishes`, async () => {
        const controller = new AbortController();
        const dispatch = toolBarrier([
            { name: "read", supports_parallel_tool_calls: queuedParallel },
        ], controller.signal);
        let start;
        const ready = new Promise(resolve => { start = resolve; });
        let release;
        const running = dispatch({ name: "edit" }, () => new Promise(resolve => {
            release = resolve;
            start();
        }));
        await ready;
        let started = false;
        const waiting = dispatch({ name: "read" }, () => { started = true; });
        const observed = waiting.then(() => "started", error => error);
        const reason = new Error("user stopped this step");
        try {
            controller.abort(reason);
            assert.equal(await Promise.race([observed, yieldTurn("still waiting")]), reason);
            assert.equal(started, false);
            assert.equal(getEventListeners(controller.signal, "abort").length, 0);
            await assert.rejects(dispatch({ name: "read" }, () => { started = true; }), error => error === reason);
        } finally {
            release("completed original tool");
            assert.equal(await running, "completed original tool");
            await observed;
        }
        assert.equal(started, false);
    });
}

test("the step's cancellation listener closes when the last waiter starts", async () => {
    const controller = new AbortController();
    const dispatch = toolBarrier([], controller.signal);
    let release;
    const running = dispatch({ name: "edit" }, () => new Promise(resolve => { release = resolve; }));
    const next = dispatch({ name: "read" }, () => "next");
    await yieldTurn();
    try {
        assert.ok(getEventListeners(controller.signal, "abort").length <= 1);
    } finally {
        release("running");
        assert.deepEqual(await Promise.all([running, next]), ["running", "next"]);
    }
    assert.equal(getEventListeners(controller.signal, "abort").length, 0);
});

test("consecutive fences take ownership of earlier parallel work only once", async () => {
    const controller = new AbortController();
    const dispatch = toolBarrier([{ name: "parallel", supports_parallel_tool_calls: true }], controller.signal);
    const count = 128;
    let promises = 0;
    const countPromises = createHook({
        init(_id, type) { if (type === "PROMISE") promises++; },
    });
    let release;
    const gate = new Promise(resolve => { release = resolve; });
    const requests = [];
    let serial = 0;
    let measured;
    countPromises.enable();
    try {
        for (let i = 0; i < count; i++) {
            requests.push(dispatch({ name: "parallel" }, () => gate));
        }
        for (let i = 0; i < count; i++) {
            requests.push(dispatch({ name: "serial" }, () => {
                assert.equal(serial++, i);
            }));
        }
        measured = promises;
    } finally {
        countPromises.disable();
        release();
    }
    await Promise.all(requests);
    assert.equal(serial, count);
    assert.ok(measured < count * 16, "Promise objects while scheduling: " + measured);
});

test("parallel rejection and later fences still preserve progress and ordering", async () => {
    const dispatch = toolBarrier([{ name: "parallel", supports_parallel_tool_calls: true }], new AbortController().signal);
    const queued = [];
    const push = (name, value, fail = false) => dispatch({ name }, async () => {
        await yieldTurn();
        queued.push(value);
        if (fail) throw new Error("expected tool error");
        return value;
    });
    const requests = [
        push("parallel", "earlier", true), push("serial", "first"), push("serial", "second", true),
        push("parallel", "later"), push("serial", "third"), push("serial", "fourth"),
    ];
    const results = await Promise.allSettled(requests);
    assert.deepEqual(queued, ["earlier", "first", "second", "later", "third", "fourth"]);
    assert.deepEqual(results.map(r => r.status),
        ["rejected", "fulfilled", "rejected", "fulfilled", "fulfilled", "fulfilled"]);
});

test("a serial fence does not retain a consumed fast tool result while another stays active", () => {
    const source = new URL("../dispatch.mjs", import.meta.url).href;
    const child = spawnSync(process.execPath, ["--expose-gc", "--input-type=module", "--eval", `
        import assert from "node:assert/strict";
        import { setImmediate as turn } from "node:timers/promises";
        import { toolBarrier } from ${JSON.stringify(source)};
        const dispatch = toolBarrier([{name:"parallel", supports_parallel_tool_calls:true}], new AbortController().signal);
        const gate = Promise.withResolvers();
        let kept;
        let serialStarts = 0;
        const slow = dispatch({ name: "parallel" }, () => gate.promise);
        let fast = dispatch({ name: "parallel" }, () => {
            const result = { output: "tool result λ🧭".repeat(500_000) };
            kept = new WeakRef(result);
            return result;
        });
        const serial = dispatch({ name: "serial" }, () => ++serialStarts);
        try {
            assert.ok((await fast).output.startsWith("tool result "));
            fast = undefined;
            let collected = false;
            for (let attempt = 0; attempt < 5; attempt++) {
                await turn();
                gc();
                if (kept.deref() === undefined) { collected = true; break; }
            }
            console.log("earlier result collected before slow tool finishes:", collected);
            assert.equal(serialStarts, 0);
            assert.ok(collected);
        } finally {
            gate.resolve("slow result");
            assert.equal(await slow, "slow result");
            assert.equal(await serial, 1);
        }
    `], { encoding: "utf8", timeout: 5000 });
    assert.ifError(child.error);
    assert.equal(child.status, 0, child.stdout + child.stderr);
});

test("a finished serial task's value is not retained by an active step fence", t => {
    const source = new URL("../dispatch.mjs", import.meta.url).href;
    const child = spawnSync(process.execPath, ["--expose-gc", "--input-type=module", "--eval", `
        import assert from "node:assert/strict";
        import { setImmediate as turn } from "node:timers/promises";
        import { toolBarrier } from ${JSON.stringify(source)};
        const dispatch = toolBarrier([{name:"parallel", supports_parallel_tool_calls:true}], new AbortController().signal);
        const ready = Promise.withResolvers();
        const gate = Promise.withResolvers();
        let kept;
        let serial = dispatch({ name: "serial" }, () => {
            const result = { output: "earlier tool result", body: new Uint8Array(1024 * 1024) };
            kept = new WeakRef(result);
            return result;
        });
        const active = dispatch({ name: "parallel" }, () => {
            ready.resolve();
            return gate.promise;
        });
        async function consume(task) {
            const result = await task;
            assert.equal(result.output, "earlier tool result");
            assert.equal(result.body.byteLength, 1024 * 1024);
        }
        await consume(serial);
        serial = undefined;
        await ready.promise;
        let collected = false;
        try {
            for (let attempt = 0; attempt < 5; attempt++) {
                await turn();
                gc();
                if (kept.deref() === undefined) { collected = true; break; }
            }
            console.log("serial result collected while a later call is active:", collected);
            assert.ok(collected);
        } finally {
            gate.resolve("parallel completed");
            assert.equal(await active, "parallel completed");
            assert.equal(await dispatch({ name: "serial" }, () => "next serial"), "next serial");
        }
    `], { encoding: "utf8", timeout: 5000 });
    assert.ifError(child.error);
    t.diagnostic(child.stdout.trim());
    assert.equal(child.status, 0, child.stdout + child.stderr);
});
