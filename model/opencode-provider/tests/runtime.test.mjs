import test from 'node:test';
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';
import { createNativeRuntime } from '../runtime.mjs';
import { nativeCatalog, flash, second } from '../../../workflow/opencode-runtime/tests/model-fixture.mjs';
import { bundledSnapshots, startLoopback } from './provider-fixture.mjs';

const snapshots = await bundledSnapshots();
const signal = () => new AbortController().signal;

test('real pinned OpenCode metadata exposes Go without config aliases or credentials', async () => {
    const runtime = createNativeRuntime({ provider: 'opencode-go' }, { loadSnapshots: async () => snapshots });
    const catalog = await runtime.catalog(signal());
    assert.ok(catalog.models.length > 32);
    const flash = catalog.models.find(item => item.id === 'deepseek-v4.1-flash');
    assert.equal(flash.display_name, 'DeepSeek V4.1 Flash');
    assert.deepEqual(flash.reasoning_efforts, ['low', 'high', 'max']);
    const description = await runtime.describe(flash.id, signal());
    assert.equal(description.adapter_id, 'opencode');
    assert.equal(description.capabilities.max_input_tokens, 1_000_000);
    assert.equal(description.capabilities.max_output_tokens, 384_000);
    assert.equal(description.capabilities.supports_freeform_tools, false);
    const { model, modelInfo } = await runtime.resolve(flash.id, 'high', { type: 'key', key: 'synthetic-key' }, signal());
    assert.ok(model);
    assert.equal(modelInfo.settings.baseURL, 'https://opencode.ai/zen/go/v1');
    assert.equal(modelInfo.package, '@opencode/ai/providers/openai-compatible');
    await assert.rejects(runtime.resolve(flash.id, 'xhigh', { type: 'key', key: 'synthetic-key' }, signal()), /Unsupported/);
    await assert.rejects(runtime.describe('missing', signal()), /unavailable/);
});

test('concurrent readers coalesce and refresh replaces only an expired snapshot', async () => {
    let calls = 0, clock = 0;
    const runtime = createNativeRuntime({ provider: 'opencode-go' }, {
        now: () => clock, cacheMs: 10,
        loadSnapshots: async () => { calls++; await new Promise(resolve => setImmediate(resolve)); return snapshots; },
    });
    await Promise.all([runtime.catalog(signal()), runtime.catalog(signal()), runtime.describe('deepseek-v4.1-flash', signal())]);
    assert.equal(calls, 1);
    clock = 11; await runtime.catalog(signal()); assert.equal(calls, 2);
});

test('canceling one reader preserves another; canceling all aborts lookup and permits retry', async () => {
    let calls = 0, aborts = 0;
    const runtime = createNativeRuntime({ provider: 'opencode-go' }, { loadSnapshots: async abortSignal => {
        calls++;
        return new Promise((resolve, reject) => {
            const ready = setImmediate(() => resolve(snapshots));
            abortSignal.addEventListener('abort', () => { aborts++; clearImmediate(ready); reject(abortSignal.reason); }, { once: true });
        });
    } });
    const first = new AbortController(), second = new AbortController();
    const canceled = runtime.catalog(first.signal), retained = runtime.catalog(second.signal);
    first.abort(); await assert.rejects(canceled); assert.ok((await retained).models.length); assert.equal(aborts, 0);
    assert.equal(calls, 1);
    const failing = createNativeRuntime({ provider: 'opencode-go' }, { loadSnapshots: async abortSignal => {
        return new Promise((resolve, reject) => abortSignal.addEventListener('abort', () => reject(abortSignal.reason), { once: true }));
    } });
    const controller = new AbortController(), request = failing.catalog(controller.signal);
    await new Promise(resolve => setImmediate(resolve)); controller.abort(); await assert.rejects(request);
});

test('a late catalog result is not traversed after its last reader cancels', async () => {
    const loading = Promise.withResolvers(), started = Promise.withResolvers();
    let loads = 0, staleReads = 0;
    const fresh = { info: { id: 'fixture' }, models: [], environment: ['fresh'] };
    const runtime = createNativeRuntime({ provider: 'fixture' }, { loadSnapshots: async () => {
        if (++loads > 1) return [fresh];
        started.resolve();
        return loading.promise;
    } });
    const owner = new AbortController(), old = runtime.environment(owner.signal);
    await started.promise;
    owner.abort();
    await assert.rejects(old, { name: 'AbortError' });
    assert.deepEqual(await runtime.environment(), ['fresh']);
    loading.resolve([{ info: { id: 'fixture' }, get models() { staleReads++; return []; } }]);
    await new Promise(resolve => setImmediate(resolve));
    assert.equal(staleReads, 0);
    assert.deepEqual(await runtime.environment(), ['fresh']);
    assert.equal(loads, 2);
});

test('catalog errors never become unsupported feature or fake fallback entries', async () => {
    const runtime = createNativeRuntime({ provider: 'opencode-go' }, { loadSnapshots: async () => { throw new Error('synthetic failure'); } });
    await assert.rejects(runtime.catalog(signal()), /synthetic failure/);
    const missing = createNativeRuntime({ provider: 'missing' }, { loadSnapshots: async () => snapshots });
    await assert.rejects(missing.catalog(signal()), /absent/);
});

test('oversized metadata is served without retaining it in the owned cache', async () => {
    const source = snapshots.find(item => item.info.id === 'opencode-go');
    const large = { ...source, info: { ...source.info, description: 'x'.repeat(4 * 1024 * 1024) } };
    let calls = 0;
    const runtime = createNativeRuntime({ provider: 'opencode-go' }, { loadSnapshots: async () => { calls++; return [large]; } });
    assert.ok((await runtime.catalog(signal())).models.length);
    assert.ok((await runtime.catalog(signal())).models.length);
    assert.equal(calls, 2);
});

test('chat catalog filters native non-chat and zero-token metadata without model ID heuristics', async () => {
    const source = snapshots.find(item => item.info.id === 'opencode-go');
    const base = source.models.find(item => item.id === 'deepseek-v4.1-flash');
    const models = [base,
        { ...base, id: 'image', capabilities: { ...base.capabilities, output: ['image'] } },
        { ...base, id: 'audio', capabilities: { ...base.capabilities, input: ['audio'] } },
        { ...base, id: 'decision', limit: { context: 0, output: 0 } },
        { ...base, id: 'other-provider', providerID: 'elsewhere' },
        { ...base, id: 'deprecated-chat', status: 'deprecated', limit: { context: 1000, input: 900, output: 100 } },
    ];
    const runtime = createNativeRuntime({ provider: 'opencode-go' }, { loadSnapshots: async () => [{ ...source, models }] });
    const catalog = await runtime.catalog(signal());
    assert.deepEqual(catalog.models.map(model => model.id), [base.id, 'deprecated-chat']);
    assert.equal(catalog.models[1].hidden, true);
    assert.equal((await runtime.describe('deprecated-chat', signal())).capabilities.max_input_tokens, 900);
    for (const id of ['image', 'audio', 'decision']) await assert.rejects(runtime.describe(id, signal()), /canonical chat/);
    await assert.rejects(runtime.describe('other-provider', signal()), /unavailable/);
});

test('actual configured ModelsDev refreshes HTTP metadata after the owned TTL and coalesces readers', async t => {
    let calls = 0, version = 1, clock = 0;
    const models_url = await startLoopback(t, (req, res) => {
        calls++; assert.equal(req.url, '/api.json');
        const catalog = nativeCatalog();
        if (version === 1) delete catalog['opencode-go'].models[second];
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(catalog));
    });
    const runtime = createNativeRuntime({ provider: 'opencode-go', models_url },
        { now: () => clock, cacheMs: 10 });
    const first = await Promise.all([runtime.catalog(signal()), runtime.catalog(signal())]);
    assert.deepEqual(first[0].models.map(model => model.id), [flash]);
    assert.deepEqual(first[0].models[0].reasoning_efforts, ['low', 'high']);
    assert.equal(calls, 1);
    version = 2;
    const sibling = createNativeRuntime({ provider: 'opencode-go', models_url }, { now: () => clock, cacheMs: 10 });
    assert.deepEqual((await sibling.catalog(signal())).models.map(model => model.id), [flash, second]);
    assert.equal(calls, 2);
    assert.deepEqual(await runtime.catalog(signal()), first[0]); assert.equal(calls, 2);
    clock = 11;
    assert.deepEqual((await runtime.catalog(signal())).models.map(model => model.id), [flash, second]);
    assert.equal(calls, 3);
});

test('fresh native HTTP catalog process acquires no session database or migration bootstrap', async t => {
    let calls = 0;
    const models_url = await startLoopback(t, (_req, res) => { calls++; res.end(JSON.stringify(nativeCatalog())); });
    const moduleURL = new URL('../runtime.mjs', import.meta.url).href;
    const config = { provider: 'opencode-go', models_url };
    const source = `import {createNativeRuntime} from ${JSON.stringify(moduleURL)};
        const runtime = createNativeRuntime(${JSON.stringify(config)});
        console.log(JSON.stringify(await runtime.catalog(new AbortController().signal)));`;
    const { stdout, stderr } = await promisify(execFile)(process.execPath, ['--input-type=module', '-e', source], { timeout: 10000 });
    assert.equal(calls, 1);
    assert.equal(JSON.parse(stdout).models.length, 2);
    assert.doesNotMatch(stdout + stderr, /database schema bootstrap|migrations:/i);
});

test('an expired live catalog cannot reappear during a real in-flight refresh after clock rollback', async t => {
    const started = Promise.withResolvers(), release = Promise.withResolvers();
    let clock = 0, calls = 0;
    const models_url = await startLoopback(t, async (_req, res) => {
        const call = ++calls;
        const source = nativeCatalog();
        if (call === 1) delete source['opencode-go'].models[second];
        else {
            started.resolve();
            await release.promise;
        }
        res.writeHead(200, { 'Content-Type': 'application/json' });
        res.end(JSON.stringify(source));
    });
    const runtime = createNativeRuntime({ provider: 'opencode-go', models_url },
        { now: () => clock, cacheMs: 10 });
    assert.deepEqual((await runtime.catalog(signal())).models.map(model => model.id), [flash]);
    clock = 10;
    const refreshing = runtime.catalog(signal());
    try {
        await started.promise;
        clock = 5;
        const sibling = runtime.catalog(signal());
        const beforeRefresh = await Promise.race([
            sibling.then(() => 'stale'),
            new Promise(resolve => setImmediate(resolve, 'waiting')),
        ]);
        release.resolve();
        const result = await Promise.all([refreshing, sibling]);
        assert.equal(beforeRefresh, 'waiting');
        assert.deepEqual(result.map(catalog => catalog.models.map(model => model.id)),
            [[flash, second], [flash, second]]);
        assert.deepEqual(await runtime.catalog(signal()), result[0]);
        assert.equal(calls, 2);
    } finally {
        release.resolve();
        await refreshing.catch(() => {});
    }
});

test('the expired catalog object is collectible before a slow refresh returns', async () => {
    const moduleURL = new URL('../runtime.mjs', import.meta.url).href;
    const source = `
        import assert from 'node:assert/strict';
        import { setImmediate as next } from 'node:timers/promises';
        import { createNativeRuntime } from ${JSON.stringify(moduleURL)};
        let clock = 0, weak, calls = 0;
        const loading = Promise.withResolvers(), started = Promise.withResolvers();
        const runtime = createNativeRuntime({ provider: 'fixture' }, {
            now: () => clock, cacheMs: 10,
            async loadSnapshots() {
                if (++calls === 1) {
                    const retired = { info: { id: 'fixture', description: Buffer.alloc(2 * 1024 * 1024, 65).toString() },
                        models: [], environment: ['old'] };
                    weak = new WeakRef(retired);
                    return [retired];
                }
                started.resolve();
                return loading.promise;
            },
        });
        assert.deepEqual(await runtime.environment(), ['old']);
        await next();
        gc();
        assert.ok(weak.deref(), 'unexpired snapshot should stay cached');
        clock = 10;
        const pending = runtime.environment();
        await started.promise;
        try {
            let collected = false;
            for (let i = 0; i < 6; i++) {
                await next();
                gc();
                if (weak.deref() === undefined) { collected = true; break; }
            }
            assert.ok(collected, 'expired live catalog was retained while refresh was pending');
        } finally {
            loading.resolve([{ info: { id: 'fixture' }, models: [], environment: ['new'] }]);
            assert.deepEqual(await pending, ['new']);
            assert.deepEqual(await runtime.environment(), ['new']);
            assert.equal(calls, 2);
        }
    `;
    await promisify(execFile)(process.execPath, ['--expose-gc', '--input-type=module', '-e', source],
        { timeout: 10000 });
});
