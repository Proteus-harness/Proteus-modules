import { test } from "node:test";
import assert from "node:assert/strict";
import { failedRun, initialProgress } from "../workflow-history.mjs";

test("a nullish adapter rejection does not discard checkpointed progress", async () => {
    const progress = { ...initialProgress({}), new_messages: [{ id: "checkpointed" }] };
    for (const reason of [null, undefined]) {
        const result = await Promise.reject(reason).catch(error => failedRun(error, progress));
        assert.deepEqual(result, { status: "error", failure: {
            message: "Workflow failed without an error reason", history: progress, model_failure: null,
        } });
        assert.equal(result.failure.history, progress);
    }
});

test("normal rejection details survive without fabricating an empty checkpoint", () => {
    const modelFailure = { kind: "stream_disconnected", message: "closed" };
    const error = Object.assign(new Error("sampling failed"), { modelFailure });
    const progress = initialProgress({});
    assert.deepEqual(failedRun(error, progress), { status: "error", failure: {
        message: "sampling failed", history: null, model_failure: modelFailure,
    } });
    assert.equal(failedRun("adapter failed", progress).failure.message, "adapter failed");
});
