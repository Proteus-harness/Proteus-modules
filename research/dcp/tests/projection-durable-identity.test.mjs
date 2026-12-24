import assert from "node:assert/strict";
import { test } from "node:test";
import { project } from "../src/messages.mjs";

test("DCP projects its own durable history without a redundant membership index", t => {
    let idReads = 0;
    const rows = Array.from({ length: 50_000 }, (_, index) => ({
        get id() {
            idReads++;
            return `row-${index}`;
        },
        role: "User",
        parts: [{ part_id: `part-${index}`, provenance: "model", scope: "conversation", payload: { Text: { text: "original" } } }],
    }));
    const view = project(rows, rows, "durable");
    assert.equal(view.messages.length, rows.length);
    assert.equal(view.messages[0].info.id, "row-0");
    assert.equal(view.messages.at(-1).parts[0].text, "original");
    t.diagnostic(`durable projection ID reads: ${idReads}`);
    assert.equal(idReads, 3 * rows.length);
});

test("DCP still filters a distinct request history by durable IDs", () => {
    const row = (id, role, text) => ({
        id, role,
        parts: [{ part_id: id, provenance: "model", scope: "conversation", payload: { Text: { text } } }],
    });
    const stored = [row("kept", "User", "stored"), row("system", "System", "rule")];
    const request = [row("extra", "User", "request-only"), row("kept", "User", "edited"), stored[1]];
    const view = project(request, stored, "durable");
    assert.deepEqual(view.messages.map(({ info, parts }) => [info.id, parts[0].text]), [["kept", "edited"]]);
    assert.deepEqual(view.restore(), request);
    assert.deepEqual(project(stored, stored, "durable").messages.map(({ info }) => info.id), ["kept"]);
});
