import { test } from "node:test";
import assert from "node:assert/strict";
import { canonicalAnswer } from "../../../model/pi-provider/response.mjs";
import { assistant, finishedStream } from "../../../components/pi-runtime-js/messages.mjs";

test("Pi completed replies preserve the explicit turn boundary independently of stopReason", async () => {
    const model = { provider: "fixture", api: "example", id: "local" };
    const pairs = [["stop", "Stop"], ["length", "Length"], ["toolUse", "ToolCalls"]];
    for (const [stopReason, expected] of pairs) for (const endTurn of [false, true, undefined]) {
        const native = { role: "assistant", stopReason, model: model.id, content: [],
            usage: { input: 4, output: 2, cacheRead: 0, cacheWrite: 0 },
            ...(endTurn === undefined ? {} : { endTurn }) };
        const reply = canonicalAnswer(native, "recorded");
        assert.equal(reply.finish_reason, expected);
        const stream = finishedStream(assistant(reply, model));
        const result = await stream.result();
        assert.equal(result.stopReason, stopReason);
        assert.equal(Object.hasOwn(result, "endTurn"), endTurn !== undefined);
        assert.equal(result.endTurn, endTurn);
        for await (const event of stream) assert.equal(event.message, result);
        assert.equal(canonicalAnswer(result, "round-trip").end_turn, reply.end_turn);
    }
});
