import test from 'node:test';
import assert from 'node:assert/strict';
import { LanguageModel } from '../../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js';
import { toNativeRequest } from '../messages.mjs';
import { canonicalAnswer } from '../../pi-provider/response.mjs';

const marker = 'synthetic-local-reasoning-envelope';
const note = { type: 'thinking', thinking: '[Reasoning redacted]', thinkingSignature: marker, redacted: true };
const tool = { type: 'toolCall', id: 'tool-1', name: 'read', arguments: { path: 'notes.txt' } };
const assistant = (content, id = 'assistant') => canonicalAnswer({
    role: 'assistant', api: 'anthropic-messages', provider: 'anthropic', model: 'synthetic-claude',
    content, stopReason: 'stop', usage: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0 },
}, id).messages[0];
const row = (id, role, payload) => ({ id, role, parts: [{ payload }] });
const user = row('user', 'User', { Text: { text: 'Continue the task' } });
const request = messages => ({ messages, response_format: 'Text', tool_choice: 'Auto',
    instructions: [{ text: 'Normal instructions' }], tools: [], limits: {}, sampling: {},
    cache: { cache_instructions: false, cache_context: false, routing_key: null } });
const target = (provider, route) => LanguageModel.make({
    id: 'synthetic', provider, route: { id: route, providerMetadataKey: provider },
});
const openai = route => target('openai', route);
const config = providerID => ({ modelInfo: { providerID } });
const parts = message => Array.isArray(message.content) ? message.content : [message.content];

test('switching from Pi Anthropic to native OpenAI keeps visible history and paired tool results', async () => {
    const history = [row('first', 'User', { Text: { text: 'Read the notes' } }),
        assistant([note, { type: 'text', text: 'Previous answer' }, tool]),
        row('result', 'Tool', { ToolResult: { result: {
            call_id: tool.id, ok: true, output: 'Tool output', error: null, content: [], metadata: null,
        } } }), user];
    const prior = JSON.stringify(history);
    for (const route of ['openai-chat', 'openai-responses']) {
        const projected = await toNativeRequest(request(history), openai(route), config('openai'));
        assert.deepEqual(projected.messages.map(message => message.id), ['first', 'assistant', 'result', 'user']);
        const [text, call] = parts(projected.messages[1]);
        assert.equal(text.text, 'Previous answer');
        assert.deepEqual([call.type, call.id, call.name, call.input], ['tool-call', tool.id, tool.name, tool.arguments]);
        const [result] = parts(projected.messages[2]);
        assert.deepEqual([result.type, result.id, result.name], ['tool-result', tool.id, tool.name]);
        assert.equal(parts(projected.messages[3])[0].text, 'Continue the task');
        assert.doesNotMatch(JSON.stringify(projected), new RegExp(marker));
    }
    assert.equal(JSON.stringify(history), prior);
    assert.match(prior, new RegExp(marker));
});

test('a foreign opaque-only row does not produce an empty assistant turn', async () => {
    const history = [assistant([note]), user];
    const projected = await toNativeRequest(request(history), openai('openai-responses'), config('openai'));
    assert.deepEqual(projected.messages.map(message => message.id), ['user']);
    assert.equal(history[0].parts[0].payload.Opaque.format, 'pi/thinking');
});

test('native Anthropic, ambiguous aliases or unsupported opaque shapes retain the rejection', async () => {
    const rejects = async (history, model, settings) => {
        await assert.rejects(toNativeRequest(request([...history, user]), model, settings), {
            code: 'OPENCODE_UNSUPPORTED_REQUEST', message: 'Unsupported canonical model content: Opaque',
        });
    };
    const source = assistant([note]);
    await rejects([source], target('anthropic', 'anthropic-messages'), config('anthropic'));
    await rejects([source], openai('openai-chat'), config('local-proxy'));
    await rejects([source], openai('openai-compatible-chat'), config('openai'));
    const unknown = structuredClone(source);
    unknown.parts[0].payload.Opaque.format = 'foreign/unknown';
    await rejects([unknown], openai('openai-chat'), config('openai'));
    const notRedacted = structuredClone(source);
    notRedacted.parts[0].payload.Opaque.data.redacted = false;
    await rejects([notRedacted], openai('openai-chat'), config('openai'));
    const owned = structuredClone(source);
    owned.metadata.opencode_native = { parts: [] };
    await rejects([owned], openai('openai-chat'), config('openai'));
});

test('OpenCode-owned native reasoning still reaches its existing Anthropic route', async () => {
    const owned = row('native', 'Assistant', { Reasoning: { text: 'own reasoning', signature: null } });
    owned.metadata = { opencode_native: { parts: [{
        type: 'reasoning', providerMetadata: { anthropic: { redactedData: 'synthetic-native-envelope' } },
    }] } };
    const projected = await toNativeRequest(request([owned, user]), target('anthropic', 'anthropic-messages'), config('anthropic'));
    assert.deepEqual(parts(projected.messages[0])[0].providerMetadata,
        { anthropic: { redactedData: 'synthetic-native-envelope' } });
});
