import assert from 'node:assert/strict';
import test from 'node:test';
import { LanguageModel } from '../../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js';
import { toNativeRequest } from '../messages.mjs';

const patch = '*** Begin Patch\n*** Add File: fixture.txt\n+привет 🦀\n*** End Patch';
const row = (role, id, payload, metadata) => ({ role, id, parts: [{ payload }], metadata });
const user = row('User', 'u', { Text: { text: 'Continue the session' } });
const call = (args = { input: patch }, { surface = 'freeform', id = 'patch1', name = 'apply_patch', raw, role = 'Assistant', metadata } = {}) =>
    row(role, id + '-call', { ToolCall: { call: { id, name, surface, args, raw_arguments: raw ?? null } } }, metadata);
const result = (id = 'patch1', role = 'Tool', ok = true) =>
    row(role, id + '-result', { ToolResult: { result: { call_id: id, ok, output: 'Saved fixture.txt',
        error: ok ? null : 'Patch failed', content: [] } } });
const request = (messages, tools = []) => ({ response_format: 'Text', tool_choice: 'None',
    messages, instructions: [], tools, limits: {}, sampling: {}, cache: {} });
const parts = message => Array.isArray(message.content) ? message.content : [message.content];
const model = id => LanguageModel.make({ id: 'fixture', provider: 'synthetic', route: { id, providerMetadataKey: 'synthetic' } });
const project = (message, route = 'openai-chat', tools) => toNativeRequest(request(message, tools), model(route));
const expectInvalid = (promise, message = /requires decoded function calls/) =>
    assert.rejects(promise, error => error.code === 'OPENCODE_UNSUPPORTED_REQUEST' && message.test(error.message));

for (const route of ['openai-chat', 'openai-compatible-chat']) {
    test('completed historical Codex freeform is a function message for ' + route, async () => {
        const history = [call(), result(), user];
        const retained = JSON.stringify(history);
        const projected = await project(history, route);
        const [assistant, tool, next] = projected.messages;
        assert.equal(assistant.role, 'assistant');
        assert.deepEqual(parts(assistant), [{ type: 'tool-call', id: 'patch1', name: 'apply_patch', input: { input: patch } }]);
        assert.equal(tool.role, 'tool');
        assert.equal(parts(tool)[0].type, 'tool-result');
        assert.equal(parts(tool)[0].id, 'patch1');
        assert.equal(parts(tool)[0].name, 'apply_patch');
        assert.equal(parts(tool)[0].result.type, 'content');
        assert.equal(next.id, 'u');
        assert.deepEqual(projected.tools, []);
        assert.equal(JSON.stringify(history), retained);
    });
}

test('completed failed freeform keeps the actual failure result', async () => {
    const projected = await project([call(), result('patch1', 'Tool', false), user]);
    assert.equal(parts(projected.messages[1])[0].result.value.error.message, 'Patch failed');
});

test('pending, orphan-before, wrong-role and reused-id-without-result remain rejected', async () => {
    for (const history of [
        [call(), user], [result(), call(), user], [call(), result('unrelated'), user],
        [call(), result('patch1', 'Assistant'), user], [call(), user, result()],
        [call(), call({}, { surface: 'function', name: 'other' }), result(), user],
        [call(undefined, { role: 'User' }), result(), user],
    ]) await expectInvalid(project(history));
});

test('wrong/malformed shapes, OpenCode native data and Responses routes stay rejected', async () => {
    for (const malformed of [
        call({ wrong: patch }), call({ input: 17 }), call({ input: patch, extra: true }),
        call(undefined, { raw: patch }), call(undefined, { metadata: { opencode_native: { parts: [] } } }),
        call(undefined, { surface: 'unknown' }),
    ]) await expectInvalid(project([malformed, result(), user]));
    await expectInvalid(project([call(), result(), user], 'openai-responses'));
    await expectInvalid(project([call(), result(), user], 'anthropic-messages'));
});

test('normal function history and live declarations keep their rules', async () => {
    const known = call({ regular: true }, { surface: 'function' });
    const projected = await project([known, result(), user], 'openai-responses');
    assert.deepEqual(parts(projected.messages[0])[0].input, { regular: true });
    await expectInvalid(project([user], 'openai-chat', [{
        name: 'apply_patch', description: '', input_schema: {},
        surface: { kind: 'freeform', format: { type: 'text' } },
    }]), /Unsupported native tool surface/);
});
