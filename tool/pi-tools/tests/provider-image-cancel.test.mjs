import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { model, requestFor, withModelStream } from "./fixtures/pi-provider.mjs";
import { scriptedPiStream } from "./fixtures/pi-native-stream.mjs";

const firstImage = "/proteus-fixture/old.png", nextImage = "/proteus-fixture/next.png";
const files = new Map([[firstImage, Buffer.from([1, 2])], [nextImage, Buffer.from([3, 4])]]);
const image = fields => ({ payload: { Image: { image: { mime_type: "image/png", ...fields } } } });
const history = [
    { role: "User", parts: [image({ path: firstImage }), image({ data: "" })] },
    { role: "User", parts: [image({ path: nextImage })] },
];

for (const cancel of ["before-restore", "during-restore", "not-cancelled"]) {
    test("Pi image projection and cancellation: " + cancel, async () => {
        const controller = new AbortController();
        const started = Promise.withResolvers(), release = Promise.withResolvers();
        const reads = [], events = [];
        let requests = 0, images;
        const readFile = fs.readFile;
        fs.readFile = async (path, options) => {
            if (!files.has(path)) return readFile(path, options);
            reads.push([path, options?.signal]);
            if (cancel === "during-restore" && path === firstImage) {
                started.resolve();
                await release.promise;
            }
            options?.signal?.throwIfAborted();
            return files.get(path);
        };
        syncBuiltinESMExports();
        try {
            const result = await withModelStream((_, context) => {
                requests++;
                images = context.messages.flatMap(row =>
                    Array.isArray(row.content) ? row.content.filter(block => block.type === "image") : []);
                return scriptedPiStream(async function* () {
                    yield { type: "start" };
                    yield { type: "text_delta", contentIndex: 0, delta: "ok" };
                }, () => ({
                    role: "assistant", provider: model.provider, api: model.api, model: model.id, timestamp: 0,
                    content: [{ type: "text", text: "ok" }], stopReason: "stop", endTurn: true,
                    usage: { input: 10, cacheRead: 0, cacheWrite: 0, output: 2, totalTokens: 12 },
                }));
            }, async adapter => {
                const request = { ...requestFor("restore-images"), messages: history };
                if (cancel === "before-restore") controller.abort();
                const pending = adapter.invoke("stream", { request, stream: true }, {
                    signal: controller.signal, hostCall: async (method, frame) => events.push({ method, ...frame }),
                });
                if (cancel === "during-restore") {
                    await Promise.race([started.promise, pending.then(() => assert.fail("no first read"))]);
                    controller.abort();
                    release.resolve();
                }
                return pending;
            });
            if (cancel !== "not-cancelled") {
                assert.deepEqual(reads.map(([path]) => path), cancel === "before-restore" ? [] : [firstImage]);
                if (reads.length) assert.equal(reads[0][1], controller.signal);
                assert.equal(requests, 0);
                assert.equal(events.length, 0);
                assert.equal(result.event_count, 0);
                assert.equal(result.terminal.kind, "stream_error");
                assert.equal(result.terminal.failure.kind, "interrupted");
                assert.deepEqual(result.terminal.failure.completed_messages, []);
            } else {
                assert.deepEqual(reads.map(([path]) => path), [firstImage, nextImage]);
                assert.equal(requests, 1);
                assert.deepEqual(images.map(block => [block.mimeType, block.data]), [
                    ["image/png", "AQI="], ["image/png", ""], ["image/png", "AwQ="],
                ]);
                assert.equal(events.length, 1);
                assert.equal(events[0].method, "host.model.emit");
                assert.equal(events[0].sequence, 0);
                assert.equal(events[0].event.TextDelta.text, "ok");
                assert.equal(result.event_count, 1);
                assert.equal(result.terminal.kind, "response");
                assert.equal(result.terminal.response.usage.input_tokens, 10);
            }
        } finally {
            release.resolve();
            fs.readFile = readFile;
            syncBuiltinESMExports();
        }
    });
}
