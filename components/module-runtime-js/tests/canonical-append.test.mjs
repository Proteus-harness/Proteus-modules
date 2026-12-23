import test from "node:test";
import assert from "node:assert/strict";
import { appendModelReply } from "../canonical.mjs";

test("a large model batch appends without exceeding the JavaScript argument limit", () => {
    const messages = Array.from({ length: 150_000 }, (_, id) => ({ id }));
    const prefix = [{ id: "compacted prefix" }];
    const prior = { id: "earlier accepted response" };
    const progress = { history_replacement: prefix, new_messages: [prior] };
    const working = appendModelReply(prefix, progress, { messages });
    assert.equal(prefix.length, 1);
    assert.equal(working[0], prefix[0]);
    assert.equal(progress.new_messages[0], prior);
    for (const destination of [working, progress.new_messages]) {
        assert.equal(destination.length, messages.length + 1);
        for (let i = 0; i < messages.length; i++) assert.equal(destination[i + 1], messages[i]);
    }
});

test("a borrowed history stays unchanged until the workflow handles the ACK", () => {
    const working = Object.freeze([{ id: "borrowed history" }]);
    const progress = { history_replacement: null, new_messages: [] };
    const row = { id: "new" };
    assert.equal(appendModelReply(working, progress, { messages: [row] }, true), working);
    assert.equal(working.length, 1);
    assert.equal(progress.new_messages[0], row);
});
