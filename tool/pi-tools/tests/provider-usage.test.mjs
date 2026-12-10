import { test } from "node:test";
import assert from "node:assert/strict";
import { canonicalAnswer } from "../../../model/pi-provider/response.mjs";
import { assistant } from "../../../components/pi-runtime-js/messages.mjs";

test("Pi usage round-trips a known reasoning count without counting it twice", () => {
    const model = { provider: "local", api: "fixture", id: "fixture" };
    for (const reasoning of [undefined, 0, 4]) {
        const usage = {
            input: 8, cacheRead: 2, cacheWrite: 1, output: 7, totalTokens: 18,
            cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
        };
        if (reasoning !== undefined) usage.reasoning = reasoning;
        const native = {
            role: "assistant", api: model.api, provider: model.provider, model: model.id,
            timestamp: 0, stopReason: "stop", content: [], usage,
        };
        const packed = canonicalAnswer(native, "recorded");
        const projected = assistant(packed, model);
        assert.equal(projected.usage.totalTokens, 18);
        assert.equal(Object.hasOwn(projected.usage, "reasoning"), reasoning !== undefined);
        assert.equal(projected.usage.reasoning, reasoning);
        assert.deepEqual(canonicalAnswer(projected, "round-trip").usage, packed.usage);
    }
});
