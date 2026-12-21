import { test } from "node:test";
import { getEventListeners } from "node:events";
import { createHook } from "node:async_hooks";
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
