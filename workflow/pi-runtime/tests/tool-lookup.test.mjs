import test from "node:test";
import assert from "node:assert/strict";
import { toolLookup } from "../../../components/module-runtime-js/tool-lookup.mjs";

test("repeated Pi calls reuse one visible tool-name index", () => {
    let probes = 0;
    const tools = Array.from({ length: 512 }, (_, i) => ({
        get name() { probes++; return "tool-" + i; },
    }));
    const first = tools.at(-1);
    tools.push({ name: "tool-511", duplicate: true });
    const pick = toolLookup(tools);
    for (let i = 0; i < 4096; i++) assert.equal(pick("tool-511"), first);
    assert.equal(pick("absent"), undefined);
    assert.equal(probes, 512);
});

test("small built-in set still returns first matching exact name", () => {
    const first = { name: "read" }, second = { name: "read" };
    const pick = toolLookup([{ name: "shell" }, first, second]);
    assert.equal(pick("read"), first);
    assert.equal(pick("Read"), undefined);
});
