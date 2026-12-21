import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { createFilesExport } from "../files.mjs";
import { projectFixture } from "./workspace-fixture.mjs";

const fixture = await projectFixture("files-history");
const adapter = createFilesExport({
    slot: "tool", module_id: "opencode_tools", contract_version: "v1",
    composition: "ordered_many", module_config: {},
});

const read = (cwd, path, hostCall, signal = new AbortController().signal) => adapter.invoke("invoke", {
    cwd, call: { id: "file", name: "read", args: { path }, raw_arguments: null },
    attribution: { agent: { session_id: "read-session" } },
}, { signal, hostCall });

test("ordinary OpenCode reads never request a conversation when native instruction discovery does not need it", async t => {
    const cwd = await fixture(t);
    await mkdir(`${cwd}/nested`);
    await writeFile(`${cwd}/AGENTS.md`, "Root instructions already present in context.\n");
    await writeFile(`${cwd}/nested/a.txt`, "alpha\n");
    const calls = [];
    const hostCall = async (...args) => {
        calls.push(args);
        return { message_id: "owner", conversation: { messages: [] } };
    };
    const { result: file } = await read(cwd, "nested/a.txt", hostCall);
    assert.equal(file.ok, true, file.error);
    assert.match(file.output, /alpha/);
    assert.deepEqual(file.metadata["opencode/synthetic"], []);
    const { result: directory } = await read(cwd, "nested", hostCall);
    assert.equal(directory.ok, true, directory.error);
    assert.match(directory.output, /a.txt/);
    assert.deepEqual(calls, []);
});

test("nested instructions use exactly the same bound history, deduplication and host rejection", async t => {
    const cwd = await fixture(t);
    await mkdir(`${cwd}/nested`);
    const path = `${cwd}/nested/AGENTS.md`;
    await writeFile(path, "Nested project style.\n");
    await writeFile(`${cwd}/nested/a.txt`, "alpha\n");
    const calls = [];
    const messages = [];
    const hostCall = async (...args) => {
        calls.push(args);
        return { message_id: "owner", conversation: { messages } };
    };
    const { result: first } = await read(cwd, "nested/a.txt", hostCall);
    assert.equal(first.ok, true, first.error);
    const events = first.metadata["opencode/synthetic"];
    assert.equal(events.length, 1);
    assert.equal(events[0].text, `Instructions from: ${path}\nNested project style.\n`);
    messages.push({ parts: [], metadata: { "opencode/synthetic": events } });
    const { result: again } = await read(cwd, "nested/a.txt", hostCall);
    assert.equal(again.ok, true, again.error);
    assert.equal(again.output, first.output);
    assert.deepEqual(again.metadata["opencode/synthetic"], []);
    assert.deepEqual(calls, [["host.conversation.read", {}], ["host.conversation.read", {}]]);
    const unavailable = new Error("history temporarily unavailable");
    await assert.rejects(read(cwd, "nested/a.txt", async () => { throw unavailable; }),
        error => error === unavailable);
});

test("a pre-canceled attributed read preserves the original cancellation error", async t => {
    const cwd = await fixture(t);
    await writeFile(`${cwd}/a.txt`, "alpha\n");
    const controller = new AbortController();
    const stopped = new Error("read stopped");
    controller.abort(stopped);
    await assert.rejects(read(cwd, "a.txt", () => controller.signal.throwIfAborted(),
        controller.signal), error => error === stopped);
});
