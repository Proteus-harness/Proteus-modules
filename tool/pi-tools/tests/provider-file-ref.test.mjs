import { test } from "node:test";
import assert from "node:assert/strict";
import { piMessages } from "../../../components/pi-runtime-js/messages.mjs";

test("Pi accepts materialized file text without resolving the referenced path", () => {
    const row = (parts) => ({ role: "User", parts: parts.map((payload) => ({ payload })) });
    const path = "missing-fixture/file.txt";
    const text = (text) => ({ Text: { text } });
    for (const content of ["", "line 1\nстрока 2"]) {
        const input = row([text("before"), { FileRef: { path, content } }, text("after")]);
        const expected = row([text("before"), text(content), text("after")]);
        assert.deepEqual(piMessages([input], {}), piMessages([expected], {}));
    }
    for (const ref of [{ path }, { path, content: null }, { path, content: 7 }])
        assert.throws(() => piMessages([row([{ FileRef: ref }])], {}), /Unsupported Pi message part: FileRef/);
});
