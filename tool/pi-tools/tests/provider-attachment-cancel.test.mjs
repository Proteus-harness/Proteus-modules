import { test } from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs/promises";
import { syncBuiltinESMExports } from "node:module";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { requestFor, withModelStream } from "./fixtures/pi-provider.mjs";
import { scriptedPiStream } from "./fixtures/pi-native-stream.mjs";

const png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRfcAAAAASUVORK5CYII=";
const image = path => ({ payload: { Image: { image: { mime_type: "image/png", path } } } });

test("Pi stops materializing attachments after Stop without entering native sampling", { timeout: 5000 }, async t => {
    const dir = await fs.mkdtemp(join(tmpdir(), "proteus-pi-attachments-"));
    t.after(() => fs.rm(dir, { recursive: true, force: true }));
    const first = join(dir, "first.png"), second = join(dir, "second.png");
    await Promise.all([first, second].map(path => fs.writeFile(path, Buffer.from(png, "base64"))));
    const request = requestFor("attachment-context");
    request.messages.push(
        { role: "User", parts: [image(first)] },
        { role: "User", parts: [{ payload: { Text: { text: "second attachment" } } }, image(second)] },
    );
    const original = structuredClone(request);
    const readFile = fs.readFile;
    const reads = [], signals = [];
    let gate;
    const spy = t.mock.method(fs, "readFile", async (path, opts) => {
        reads.push(path);
        signals.push(opts?.signal);
        if (gate && path === first) {
            const bytes = gate.completed ? await readFile(path, opts) : undefined;
            gate.entered.resolve();
            await gate.resume.promise;
            if (bytes) return bytes;
        }
        return readFile(path, opts);
    });
    syncBuiltinESMExports();
    try {
        const contexts = [];
        await withModelStream((model, context) => {
            contexts.push(context);
            return scriptedPiStream(async function* () {}, () => ({
                role: "assistant", model: model.id, stopReason: "stop", content: [],
                usage: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
            }));
        }, async adapter => {
            function invoke(signal) {
                return adapter.invoke("stream", { request, stream: false }, {
                    signal, hostCall() { assert.fail("Unexpected host callback"); },
                });
            }
            for (const completed of [false, true]) {
                gate = { completed, entered: Promise.withResolvers(), resume: Promise.withResolvers() };
                reads.length = signals.length = 0;
                const controller = new AbortController();
                const outcome = invoke(controller.signal);
                await gate.entered.promise;
                controller.abort();
                gate.resume.resolve();
                const canceled = await outcome;
                assert.deepEqual({ reads, sampling: contexts.length, terminal: canceled.terminal.kind,
                    reason: canceled.terminal.failure?.kind }, {
                    reads: [first], sampling: 0, terminal: "stream_error", reason: "interrupted",
                });
                assert.deepEqual(signals, [controller.signal]);
            }

            gate = null;
            reads.length = 0;
            const stopped = await invoke(AbortSignal.abort());
            assert.deepEqual(reads, []);
            assert.equal(stopped.terminal.failure?.kind, "interrupted");

            const successful = await invoke(new AbortController().signal);
            assert.equal(successful.terminal.kind, "response");
            assert.deepEqual(reads, [first, second]);
            assert.equal(contexts.length, 1);
            const users = contexts[0].messages.filter(message => message.role === "user");
            const nativeImage = { type: "image", data: png, mimeType: "image/png" };
            assert.deepEqual(users.map(row => row.content), [
                [nativeImage], [{ type: "text", text: "second attachment" }, nativeImage],
            ]);
            assert.deepEqual(request, original);

            const missing = join(dir, "missing.png");
            request.messages[1].parts[1] = image(missing);
            const failed = await invoke(new AbortController().signal);
            assert.equal(failed.terminal.failure?.kind, "other");
            assert.match(failed.terminal.failure?.message, /ENOENT/);
            assert.equal(contexts.length, 1);
        });
    } finally {
        spy.mock.restore();
        syncBuiltinESMExports();
    }
});
