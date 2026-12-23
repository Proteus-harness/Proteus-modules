import test from "node:test";
import assert from "node:assert/strict";
import { receiveModelResponse } from "../model-stream.mjs";

test("Stop before the preparation event is acknowledged does not start sampling", async () => {
    const controller = new AbortController();
    const reason = new Error("stop while preparing");
    const calls = [];
    await assert.rejects(receiveModelResponse({ model: {} }, {
        signal: controller.signal,
        async hostCall(method) {
            calls.push(method);
            if (method === "host.events.emit") controller.abort(reason);
            return {};
        },
    }, () => assert.fail("unexpected retry")), error => error === reason);
    assert.deepEqual(calls, ["host.events.emit"]);
});

test("Stop before a queued terminal stream reply is handled rejects that reply", async () => {
    const controller = new AbortController();
    const reason = new Error("stop while reading");
    const hostCall = async method => {
        if (method === "host.model.stream.next") {
            controller.abort(reason);
            return { type: "response", response: { finish_reason: "tool_calls", tool_calls: [{ id: "late" }] } };
        }
        return {};
    };
    await assert.rejects(receiveModelResponse({ model: {} }, {
        hostCall, signal: controller.signal,
    }, () => assert.fail("unexpected retry")), error => error === reason);
});
