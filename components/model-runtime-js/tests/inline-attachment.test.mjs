import { test } from "node:test";
import assert from "node:assert/strict";
import { inlineFileMatch, inlineFilePart } from "../opencode/inline-attachment.mjs";

test("large inline attachment projection does not regex-scan the body", () => {
    const data = "QUJD".repeat(1 << 20);
    const { uri } = inlineFilePart({ mime_type: "image/png", data });
    const expected = /^data:([^;]+);base64,(.*)$/s.exec(uri);
    const exec = RegExp.prototype.exec;
    let largeInputs = 0;
    RegExp.prototype.exec = function (input) {
        if (typeof input === "string" && input.length > 1024 * 1024) largeInputs++;
        return exec.call(this, input);
    };
    let actual;
    try { actual = inlineFileMatch(uri); }
    finally { RegExp.prototype.exec = exec; }
    assert.deepEqual(actual, expected);
    assert.equal(largeInputs, 0);
});

test("inline attachment boundary matches the previous wire parser", () => {
    for (const uri of [
        "data:image/png;base64,", "data:label\nextra;base64,first\r\nlast", "data:;base64,abc",
        "data:image/png;BASE64,abc", "data:image/png;other;base64,abc", "data:image/png;base64,one;two",
        "https://example.invalid/file", null, {}, new String("data:label;base64,value"),
    ]) {
        assert.deepEqual(inlineFileMatch(uri), /^data:([^;]+);base64,(.*)$/s.exec(uri));
    }
});
