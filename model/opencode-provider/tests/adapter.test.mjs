import test from 'node:test';
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { Effect } from '../../../workflow/opencode-runtime/node_modules/effect/dist/index.js';
import { LayerNode } from '../../../workflow/opencode-runtime/node_modules/@opencode/util/dist/effect/layer-node.js';
import * as ModelsDev from '../../../workflow/opencode-runtime/node_modules/@opencode/core/dist/models-dev.js';
import { createNativeRuntime } from '../runtime.mjs';
import { modelExport, modelFailure } from '../adapter.mjs';
const snapshots = await Effect.runPromise(Effect.scoped(Effect.gen(function* () {
    return yield* (yield* ModelsDev.Service).get();
}).pipe(Effect.provide(LayerNode.compile(ModelsDev.configured({ fetch: false }))))));
const binding = { slot: 'model', module_id: 'opencode', contract_version: 'v14', module_config: { provider: 'opencode-go' } };
const request = () => ({ model: { provider: 'opencode', model: 'deepseek-v4.1-flash' }, reasoning: { effort: 'high' },
    instructions: [{ text: 'Exact Core instructions' }], tools: [], tool_choice: 'None', response_format: 'Text',
    limits: { max_output_tokens: 256 }, sampling: { temperature: null, top_p: null },
    cache: { cache_instructions: false, cache_context: false, routing_key: null },
    client_metadata: { session_id: 'stable-core-session' },
    messages: [{ id: 'user', role: 'User', parts: [{ payload: { Text: { text: 'hi' } } }] }],
});
async function fixture(t, respond) {
    const received = [], receivedHeaders = [];
    const server = createServer(async (req, res) => {
        let body = ''; for await (const chunk of req) body += chunk;
        received.push(JSON.parse(body)); receivedHeaders.push(req.headers); respond(res);
    });
    await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
    t.after(() => new Promise(resolve => { server.closeAllConnections(); server.close(resolve); }));
    const source = snapshots.find(s => s.info.id === 'opencode-go');
    const selected = { ...source, info: { ...source.info, settings: { ...source.info.settings,
        baseURL: `http://127.0.0.1:${server.address().port}/v1` } } };
    const runtime = createNativeRuntime(binding.module_config, { loadSnapshots: async () => [selected] });
    const adapter = modelExport(binding, { runtime, credential: async () => ({ type: 'key', key: 'synthetic-key' }) });
    return { adapter, received, receivedHeaders };
}
function chunk(res, delta, finish_reason = null, usage) {
    res.write('data: ' + JSON.stringify({ id: 'synthetic', model: 'deepseek-v4.1-flash', object: 'chat.completion.chunk',
        choices: [{ index: 0, delta, finish_reason }], ...(usage ? { usage } : {}) }) + '\n\n');
}
function success(res) {
    res.writeHead(200, { 'Content-Type': 'text/event-stream' });
    chunk(res, { role: 'assistant', reasoning_content: 'think' });
    chunk(res, { content: 'answer' });
    chunk(res, {}, 'stop', { prompt_tokens: 10, completion_tokens: 7, completion_tokens_details: { reasoning_tokens: 2 }, prompt_tokens_details: { cached_tokens: 3 } });
    res.end('data: [DONE]\n\n');
}

test('actual OpenCode resolver and native LLM client preserve model, reasoning, usage and acked streaming', async t => {
    const { adapter, received } = await fixture(t, success), progress = [];
    const result = await adapter.invoke('stream', { request: request(), stream: true }, { signal: new AbortController().signal,
        hostCall: async (method, event) => { assert.equal(method, 'host.model.emit'); progress.push(event); } });
    assert.equal(result.terminal.kind, 'response');
    assert.equal(result.terminal.response.usage.output_tokens, 7);
    assert.equal(result.terminal.response.usage.reasoning_output_tokens, 2);
    assert.equal(result.terminal.response.usage.cached_input_tokens, 3);
    assert.ok(progress.some(row => row.event.ReasoningDelta));
    assert.ok(progress.some(row => row.event.TextDelta));
    assert.equal(result.event_count, progress.length);
    assert.deepEqual(progress.map(row => row.sequence), progress.map((_, index) => index));
    assert.equal(received.length, 1);
    assert.equal(received[0].model, 'deepseek-v4.1-flash');
    assert.equal(received[0].reasoning_effort, 'high');
    assert.equal(received[0].max_tokens ?? received[0].max_completion_tokens, 256);
    assert.ok(received[0].messages.some(row => row.content === 'Exact Core instructions'));
});

test('stream false returns terminal data without progress and without extra requests', async t => {
    const { adapter, received } = await fixture(t, success);
    const result = await adapter.invoke('stream', { request: request(), stream: false }, {
        signal: new AbortController().signal, hostCall: async () => { throw Error('No progress expected'); } });
    assert.equal(result.terminal.kind, 'response'); assert.equal(result.event_count, 0); assert.equal(received.length, 1);
});

test('native compaction is rejected before credential lookup or provider IO', async () => {
    let resolves = 0, credentials = 0, streams = 0;
    const adapter = modelExport(binding, {
        runtime: { resolve: async () => { resolves++; throw Error('unexpected resolve'); } },
        credential: async () => { credentials++; throw Error('unexpected credential lookup'); },
        stream: async () => { streams++; throw Error('unexpected provider call'); },
    });
    const result = await adapter.invoke('stream', { request: { ...request(), operation: 'Compact' }, stream: true }, {
        signal: new AbortController().signal,
        hostCall: async () => { throw Error('unexpected stream event'); },
    });
    assert.equal(result.terminal.kind, 'request_error');
    assert.equal(result.event_count, 0);
    assert.deepEqual([resolves, credentials, streams], [0, 0, 0]);
});

test('Go routing preserves Core session affinity across tool-bearing high-effort requests and resume', async t => {
    const { adapter, received, receivedHeaders } = await fixture(t, success);
    for (const turn of ['first', 'resumed']) {
        const input = request();
        input.tools = [{ name: 'read', description: 'Read a file', input_schema: { type: 'object' } }];
        input.tool_choice = 'Auto';
        input.client_metadata.turn_id = turn;
        const output = await adapter.invoke('stream', { request: input, stream: true }, {
            signal: new AbortController().signal, hostCall: async () => {} });
        assert.equal(output.terminal.kind, 'response');
    }
    assert.equal(received.length, 2);
    for (let i = 0; i < received.length; i++) {
        assert.equal(receivedHeaders[i]['x-opencode-session'], 'stable-core-session');
        assert.equal(receivedHeaders[i]['x-opencode-session-id'], 'stable-core-session');
        assert.equal(receivedHeaders[i]['x-session-affinity'], 'stable-core-session');
        assert.equal(received[i].reasoning_effort, 'high');
        assert.equal(received[i].stream, true);
        assert.equal(received[i].tools[0].function.name, 'read');
    }
});

test('Go requests without canonical session metadata fail before HTTP instead of changing affinity', async t => {
    const { adapter, received } = await fixture(t, success);
    const input = request(); delete input.client_metadata;
    const output = await adapter.invoke('stream', { request: input, stream: false }, {
        signal: new AbortController().signal, hostCall: async () => {} });
    assert.equal(output.terminal.kind, 'request_error');
    assert.match(output.terminal.failure.message, /client_metadata.session_id/);
    assert.equal(received.length, 0);
});

test('reasoning and tool streaming obey zero-based Core callback acknowledgments', async () => {
    const runtime = createNativeRuntime(binding.module_config, { loadSnapshots: async () => snapshots });
    const native = [
        { type: 'reasoning-start', id: 'reason' },
        { type: 'reasoning-delta', id: 'reason', text: 'inspect workspace' },
        { type: 'reasoning-end', id: 'reason' },
        { type: 'tool-input-start', id: 'read-one', name: 'read' },
        { type: 'tool-input-delta', id: 'read-one', name: 'read', text: '{"path":"a"}' },
        { type: 'tool-input-end', id: 'read-one', name: 'read' },
        { type: 'tool-call', id: 'read-one', name: 'read', input: { path: 'a' } },
        { type: 'finish', reason: { normalized: 'tool-calls' },
          usage: { inputTokens: 100, outputTokens: 30, reasoningTokens: 20 } },
    ];
    const adapter = modelExport(binding, { runtime, credential: async () => ({ type: 'key', key: 'synthetic' }),
        stream: async (_request, _signal, accept) => { for (const event of native) await accept(event); } });
    const emitted = [];
    const output = await adapter.invoke('stream', { request: request(), stream: true }, {
        signal: new AbortController().signal,
        hostCall: async (method, row) => {
            assert.equal(method, 'host.model.emit');
            assert.equal(row.sequence, emitted.length, 'Core requires the next zero-based sequence');
            assert.ok(!row.event.Response && !row.event.Error, 'terminal responses use the invoke result');
            emitted.push(row.event);
        },
    });
    assert.equal(output.terminal.kind, 'response');
    assert.equal(output.event_count, emitted.length);
    assert.deepEqual(emitted.map(event => Object.keys(event)[0]), [
        'ReasoningDelta', 'ToolCallDelta', 'ToolCallDelta', 'ToolCallFinished', 'Usage', 'MessageCompleted', 'Done',
    ]);
    assert.equal(output.terminal.response.tool_calls[0].id, 'read-one');
    assert.equal(output.terminal.response.usage.reasoning_output_tokens, 20);
});

test('a rejected callback does not count as an acknowledged delivery', async () => {
    const runtime = createNativeRuntime(binding.module_config, { loadSnapshots: async () => snapshots });
    const adapter = modelExport(binding, { runtime, credential: async () => ({ type: 'key', key: 'synthetic' }),
        stream: async (_request, _signal, accept) => {
            await accept({ type: 'text-delta', id: 'text', text: 'first' });
            await accept({ type: 'text-delta', id: 'text', text: 'second' });
        } });
    let deliveries = 0;
    const output = await adapter.invoke('stream', { request: request(), stream: true }, {
        signal: new AbortController().signal,
        hostCall: async (_method, row) => {
            assert.equal(row.sequence, deliveries);
            if (deliveries === 1) throw new Error('Core rejected callback');
            deliveries++;
        },
    });
    assert.equal(output.terminal.kind, 'stream_error');
    assert.equal(output.event_count, 1);
});

test('unset Core output limit preserves the native SDK request default without a synthetic 4096 cap', async t => {
    const { adapter, received } = await fixture(t, success);
    const input = request(); input.limits.max_output_tokens = null;
    const result = await adapter.invoke('stream', { request: input, stream: false }, {
        signal: new AbortController().signal, hostCall: async () => {} });
    assert.equal(result.terminal.kind, 'response');
    assert.equal(received[0].max_tokens, undefined);
    assert.equal(received[0].max_completion_tokens, undefined);
});

test('native HTTP classifications preserve terminal auth and context failures', async t => {
    for (const [status, message, expected] of [[401, 'invalid API key', 'other'], [400, 'maximum context length exceeded', 'context_window_exceeded'], [429, 'overloaded', 'retryable']]) {
        const { adapter } = await fixture(t, res => {
            res.writeHead(status, { 'Content-Type': 'application/json' }); res.end(JSON.stringify({ error: { message } }));
        });
        const result = await adapter.invoke('stream', { request: request(), stream: true }, {
            signal: new AbortController().signal, hostCall: async () => {} });
        assert.equal(result.terminal.kind, 'request_error');
        const kind = result.terminal.failure.kind;
        assert.equal(typeof kind === 'object' ? Object.keys(kind)[0] : kind, expected, JSON.stringify(result));
        assert.ok(!JSON.stringify(result).includes('synthetic-key'));
    }
});

test('EOF after visible text is a disconnected failure, not success', async t => {
    const { adapter } = await fixture(t, res => {
        res.writeHead(200, { 'Content-Type': 'text/event-stream' }); chunk(res, { content: 'partial' }); res.end();
    });
    const result = await adapter.invoke('stream', { request: request(), stream: true }, {
        signal: new AbortController().signal, hostCall: async () => {} });
    assert.equal(result.terminal.kind, 'stream_error');
    assert.equal(result.terminal.failure.kind, 'stream_disconnected');
});

test('failure diagnostics omit native credential-bearing messages and validate config', () => {
    assert.equal(modelFailure({ reason: { _tag: 'Authentication', message: 'secret' } }).kind, 'other');
    assert.ok(!JSON.stringify(modelFailure({ message: 'secret' })).includes('secret'));
    const failure = modelFailure({ reason: { _tag: 'InvalidRequest', message: 'secret', body: 'secret',
        http: { status: 400, url: 'secret', headers: { secret: 'secret' } } } });
    assert.match(failure.message, /InvalidRequest; HTTP 400/);
    assert.ok(!JSON.stringify(failure).includes('secret'));
    assert.throws(() => modelExport({ ...binding, module_config: { provider: 'opencode-go', unknown: true } }), /Invalid/);
});

test('named Go and Zen expose only a key and their fixed identity, including under aliases', () => {
    for (const provider of ['opencode-go', 'opencode']) {
        const config = { provider, api_key: 'private-fixture-key', models_url: 'https://private-fixture.invalid',
            database_path: '/private-fixture.db', models_file: '/private-fixture.json' };
        const original = structuredClone(config);
        const { fields } = modelExport({ ...binding, module_id: 'personal-alias', module_config: config },
            { runtime: {} }).manifest.config_schema;
        assert.deepEqual(fields.map(field => field.key), ['provider', 'api_key']);
        assert.equal(fields[0].value.options.length, 1);
        assert.equal(fields[0].value.options[0].value, provider);
        assert.equal(fields[0].default, provider);
        assert.ok(fields[0].required && fields[0].advanced);
        assert.ok(fields[1].value.secret && !fields[1].advanced);
        assert.equal(fields[1].default, null);
        assert.doesNotMatch(JSON.stringify(fields), /private-fixture/);
        assert.deepEqual(config, original);
    }
});

test('the custom OpenCode template can still choose another route when it starts on Zen', async () => {
    const { readFile } = await import('node:fs/promises');
    const templates = JSON.parse(await readFile(new URL('../../../workflow/opencode-runtime/model-connections.json', import.meta.url)));
    const custom = templates.find(t => t.id === 'opencode-provider');
    const zen = templates.find(t => t.id === 'opencode-zen');
    assert.equal(custom.module_config.provider, zen.module_config.provider);
    for (const [module_id, module_config] of [['alias', custom.module_config],
        ['opencode-custom', { provider: 'opencode' }], ['alias', { provider: 'my-route' }]]) {
        const { fields } = modelExport({ ...binding, module_id, module_config }, { runtime: {} }).manifest.config_schema;
        assert.deepEqual(fields.map(f => f.key), ['provider', 'api_key']);
        assert.equal(fields[0].value.type, 'string');
        assert.equal(fields[0].default, null);
        assert.ok(fields[0].required && !fields[0].advanced && fields[1].value.secret);
    }
});

test('the compact form leaves adapter validation intact', () => {
    for (const key of ['api_key', 'database_path', 'models_file', 'models_url', 'provider']) {
        assert.throws(() => modelExport({ ...binding, module_config: { provider: 'custom', [key]: false } }), /Invalid/);
    }
    for (const extra of [{ provider: ' ' }, { auth_file: 'bad' }, { route: 'bad' }, { custom_route: 'yes' }]) {
        assert.throws(() => modelExport({ ...binding, module_config: { provider: 'opencode-go', ...extra } }), /Invalid/);
    }
    assert.throws(() => modelExport({ ...binding, module_config: {} }), /Invalid/);
});

test('concrete connection IDs and explicit keys stay export-local without native auth writes', async () => {
    for (const module_id of ['work-go', 'personal-zen']) {
        const config = { provider: 'opencode-go', api_key: 'synthetic-' + module_id };
        let received;
        const adapter = modelExport({ ...binding, module_id, module_config: config }, {
            runtime: { environment() { throw new Error('Explicit key must not read native environment'); } },
            quota: async ({ getAuth }) => { received = await getAuth(); return { plan: 'synthetic' }; },
        });
        assert.equal(adapter.manifest.module_id, module_id);
        const result = await adapter.invoke('quota', null, { signal: new AbortController().signal });
        assert.deepEqual(received, { auth: { apiKey: config.api_key } });
        assert.deepEqual(result, { plan: 'synthetic' });
        assert.ok(!JSON.stringify(adapter.manifest).includes(config.api_key));
    }
    for (const module_id of ['', '*', ' bad', 'bad\nname'])
        assert.throws(() => modelExport({ ...binding, module_id }, { runtime: {} }), /Invalid/);
});

test('only a native completed message survives a subsequent stream failure', async () => {
    const runtime = createNativeRuntime(binding.module_config, { loadSnapshots: async () => snapshots });
    const adapter = modelExport(binding, { runtime, credential: async () => ({ type: 'key', key: 'synthetic-key' }),
        stream: async (_request, _signal, accept) => {
            await accept({ type: 'text-start', id: 'one' });
            await accept({ type: 'text-delta', id: 'one', text: 'complete' });
            await accept({ type: 'text-end', id: 'one' });
            await accept({ type: 'finish', reason: { normalized: 'stop' } });
            throw { reason: { _tag: 'Transport' } };
        } });
    const result = await adapter.invoke('stream', { request: request(), stream: false }, {
        signal: new AbortController().signal, hostCall: async () => {} });
    assert.equal(result.terminal.kind, 'stream_error');
    assert.equal(result.terminal.failure.kind, 'stream_disconnected');
    assert.equal(result.terminal.failure.completed_messages.length, 1);
    assert.equal(result.terminal.failure.completed_messages[0].parts[0].payload.Text.text, 'complete');
});

test('cancellation reports interrupted without retrying or keeping unfinished content', async () => {
    const runtime = createNativeRuntime(binding.module_config, { loadSnapshots: async () => snapshots });
    const controller = new AbortController(); let calls = 0;
    const adapter = modelExport(binding, { runtime, credential: async () => ({ type: 'key', key: 'synthetic-key' }),
        stream: async (_request, signal, accept) => {
            calls++;
            await accept({ type: 'text-delta', id: 'one', text: 'unfinished' });
            controller.abort(); signal.throwIfAborted();
        } });
    const result = await adapter.invoke('stream', { request: request(), stream: true }, {
        signal: controller.signal, hostCall: async () => {} });
    assert.equal(result.terminal.kind, 'stream_error'); assert.equal(result.terminal.failure.kind, 'interrupted');
    assert.deepEqual(result.terminal.failure.completed_messages, []); assert.equal(calls, 1);
});
