import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { appendModelReply, preparedHistory } from "../../../components/module-runtime-js/canonical.mjs";
import { receiveModelResponse } from "../../../components/module-runtime-js/model-stream.mjs";

const request = {model: {provider:"lab", model:"flash"}, messages: [{tool_result:"append already accepted"}]};
function transport(failure, signal) {
    const attempts = [];
    const hostCall = async (method, params) => {
        if (method === "host.events.emit") return {};
        if (method === "host.model.stream.start") {
            attempts.push(structuredClone(params.request));
            return {stream_id:String(attempts.length)};
        }
        assert.equal(method, "host.model.stream.next");
        return {type:"error", failure};
    };
    return {ctx:{hostCall, signal}, attempts};
}

test("exhaustion preserves the typed failure and retries only the same sampling request", async () => {
    const failure = {kind:"stream_disconnected", message:"lost", completed_messages:[{id:"last-completed"}]};
    const {ctx, attempts} = transport(failure, new AbortController().signal);
    await assert.rejects(receiveModelResponse(request, ctx, (_, n) => n <= 2 ? 0 : undefined),
        error => error.modelFailure === failure);
    assert.deepEqual(attempts, [request, request, request]);
});

test("other failures bypass the reconnect schedule", async () => {
    for (const kind of ["other", "interrupted", "session_budget_exceeded", "context_window_exceeded"]) {
        const failure = {kind, message:"terminal", completed_messages:[]};
        const {ctx, attempts} = transport(failure, new AbortController().signal);
        await assert.rejects(receiveModelResponse(request, ctx, () => assert.fail("unexpected retry")),
            error => error.modelFailure === failure);
        assert.deepEqual(attempts, [request]);
    }
});

test("user cancellation interrupts backoff without a new model call", async () => {
    const controller = new AbortController();
    const failure = {kind:{retryable:{retry_delay_ms:null}}, message:"reset", completed_messages:[]};
    const {ctx, attempts} = transport(failure, controller.signal);
    await assert.rejects(receiveModelResponse(request, ctx, () => {
        setImmediate(() => controller.abort());
        return 60000;
    }), {name:"AbortError"});
    assert.deepEqual(attempts, [request]);
});

test("a model reply follows a prepared prefix exactly once, even without a durable ACK", () => {
    const prefix = Object.freeze([{id:"user"}]);
    const answer = {messages:[{id:"answer"}]};
    const prepared = () => preparedHistory({compactions:[]}, prefix, {messages:prefix}, "before_sampling");
    for (const current of [prefix, [...prefix]]) {
        const progress = prepared();
        const working = appendModelReply(current, progress, answer);
        assert.notEqual(working, prefix);
        if (current !== prefix) assert.equal(working, current);
        assert.equal(progress.history_replacement, prefix);
        assert.deepEqual(progress.new_messages, answer.messages);
        assert.deepEqual(working, [...prefix, ...progress.new_messages]);
    }
    const pending = prepared();
    assert.equal(appendModelReply(prefix, pending, answer, true), prefix);
    assert.deepEqual(pending.new_messages, answer.messages);
});

test("a discarded sampling result is no longer referenced during retry backoff", () => {
    // Force collection in an isolated native Node process. Reachability, not
    // V8 heap capacity or the worker's RSS, is the assertion.
    const native = new URL("../../../components/module-runtime-js/model-stream.mjs", import.meta.url);
    const child = spawnSync(process.execPath, ["--expose-gc", "--input-type=module", "--eval", `
        import assert from "node:assert/strict";
        import { setImmediate as turn } from "node:timers/promises";
        import { receiveModelResponse } from ${JSON.stringify(native.href)};
        const stopped = new AbortController();
        const backoff = Promise.withResolvers();
        let partial, starts = 0;
        const request = {model: {provider:"fixture",model:"ordinary"}, messages:[]};
        const outcome = assert.rejects(receiveModelResponse(request, {
            signal: stopped.signal,
            async hostCall(method) {
                if (method === "host.events.emit") return {};
                if (method === "host.model.stream.start") return { stream_id: String(++starts) };
                assert.equal(method, "host.model.stream.next");
                const row = { id:"completed-assistant", role:"Assistant", phase:null, name:null,
                    tool_call_id:null, metadata:null, parts:[{
                        part_id:"answer-part", provenance:"model", scope:"conversation",
                        payload:{Text:{text:Buffer.alloc(8 * 1024 * 1024, 65).toString("utf8")}}
                    }],
                };
                partial = new WeakRef(row);
                return {type:"error", failure:{kind:"stream_disconnected",message:"retry",
                    completed_messages:[row]}};
            },
        }, () => {
            backoff.resolve();
            return 60_000;
        }), {name:"AbortError"});
        try {
            await backoff.promise;
            await turn();
            let collected = false;
            for (let i = 0; i < 4; i++) {
                await turn();
                gc();
                if (partial.deref() === undefined) { collected = true; break; }
            }
            assert.ok(collected, "discarded completed messages were retained during retry");
            assert.equal(starts, 1);
        } finally {
            stopped.abort();
            await outcome;
        }
    `], { encoding: "utf8", timeout: 5000 });
    assert.ifError(child.error);
    assert.equal(child.status, 0, child.stderr);
});

test("retry preserves callback order and the accepted response over existing tool results", async () => {
    const localRequest = { model: request.model, messages: [{ role:"Tool", output:"already executed" }] };
    const reply = { messages: [{ id:"final-assistant", role:"Assistant", text:"done" }] };
    const calls = [];
    let attempt = 0;
    const items = [
        [{type:"message_completed", message:{id:"discarded"}}, {
            type:"error", failure:{kind:{retryable:{retry_delay_ms:0}}, message:"retry", completed_messages:[{id:"discarded"}]},
        }],
        [{type:"message_completed", message:reply.messages[0]}, {type:"response", response:reply}],
    ];
    const continued = await receiveModelResponse(localRequest, {
        signal: new AbortController().signal,
        async hostCall(method, params) {
            calls.push(method);
            if (method === "host.events.emit") return {};
            if (method === "host.model.stream.start") {
                assert.equal(params.request, localRequest);
                assert.equal(params.request.messages[0].output, "already executed");
                return { cursor: attempt++ };
            }
            assert.equal(method, "host.model.stream.next");
            return items[params.cursor].shift();
        },
    }, (failure, retry) => {
        assert.equal(retry, 1);
        assert.equal(failure.completed_messages[0].id, "discarded");
        return 0;
    });
    assert.equal(continued, reply);
    assert.deepEqual(calls, Array.from({length:2}, () => [
        "host.events.emit", "host.model.stream.start", "host.model.stream.next", "host.model.stream.next",
    ]).flat());
});

test("a native timeout aborts backoff without retrying", async () => {
    const timeout = AbortSignal.timeout(20);
    const failure = {kind:"stream_disconnected", message:"reset", completed_messages:[{id:"discarded"}]};
    const {ctx, attempts} = transport(failure, timeout);
    await assert.rejects(receiveModelResponse(request, ctx, () => 60_000),
        error => error.name === "AbortError" && error.cause === timeout.reason &&
            timeout.reason.name === "TimeoutError");
    assert.deepEqual(attempts, [request]);
});
