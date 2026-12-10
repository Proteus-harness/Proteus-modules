import { strict as assert } from "node:assert";
import { test } from "node:test";
import { configSchema, validateConfig } from "../compaction-config.mjs";

test("the pure compaction form describes the accepted keys in wire order", () => {
    assert.deepEqual(configSchema.fields.map(({ key }) => key), ["auto", "buffer", "keep", "models"]);
    const configured = {
        auto: false, buffer: 0, keep: 4,
        models: { "fixture/model": { context: 24000, input: 12000, output: 5000 } },
    };
    assert.equal(validateConfig(configured), configured);
    assert.ok(configSchema.fields.every(field => field.default === null && !field.required));
});

test("compaction types and nested limits remain strict", () => {
    for (const value of [null, [], 1]) {
        assert.throws(() => validateConfig(value), /Invalid OpenCode compaction config/);
    }
    for (const [value, error] of [
        [{ stray: true }, "Unknown OpenCode compaction config stray"],
        [{ auto: 0 }, "auto must be boolean"],
        [{ buffer: -1 }, "buffer must be a nonnegative integer"],
        [{ keep: 1.5 }, "keep must be a nonnegative integer"],
        [{ models: [] }, "models must be a map"],
        [{ models: { fixture: null } }, "model limits must be an object"],
        [{ models: { fixture: { stray: 0 } } }, "Unknown model compaction field stray"],
        [{ models: { fixture: { output: -1 } } }, "model output must be a nonnegative integer"],
    ]) {
        assert.throws(() => validateConfig(value), { message: error });
    }
});

test("changing a form descriptor does not change validation", () => {
    const field = configSchema.fields[0];
    const originalKey = field.key;
    try {
        field.key = "form_only";
        assert.doesNotThrow(() => validateConfig({ auto: true }));
        assert.throws(() => validateConfig({ form_only: true }), { message: "Unknown OpenCode compaction config form_only" });
    } finally {
        field.key = originalKey;
    }
});
