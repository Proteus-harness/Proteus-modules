import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createNativeRuntime } from '../runtime.mjs';
import { nativeCatalog, flash, second } from '../../../workflow/opencode-runtime/tests/model-fixture.mjs';

test('repeated live model lookups reuse only the current successful slot', async t => {
    const dir = await mkdtemp(join(tmpdir(), 'proteus-model-slot-'));
    t.after(() => rm(dir, { recursive: true, force: true }));
    const file = join(dir,'models.json');
    const input = nativeCatalog();
    await writeFile(file, JSON.stringify(input));
    let clock = 0, searches = 0;
    const runtime = createNativeRuntime({ provider: 'opencode-go', models_file: file }, { now: () => clock, cacheMs: 10 });
    const signal = new AbortController().signal;
    const describe = id => runtime.describe(id, signal);
    const originalFind = Array.prototype.find, originalFindIndex = Array.prototype.findIndex;
    function count(list) {
        if (list.length === 2 && list[0]?.id === flash && list[1]?.id === second && list[1]?.providerID === 'opencode-go') searches++;
    }
    Array.prototype.find = function (...args) { count(this); return originalFind.apply(this, args); };
    Array.prototype.findIndex = function (...args) { count(this); return originalFindIndex.apply(this, args); };
    let firstRound, secondRound, refresh, descriptor, catalog;
    try {
        const initial = await describe(second);
        for (let i = 0; i < 6; i++) assert.deepEqual(await describe(second), initial);
        const res = await runtime.resolve(second, null, { type: 'key', key: 'local-fixture-only' }, signal);
        assert.equal(res.modelInfo.id, second);
        firstRound = searches;
        await assert.rejects(describe('unknown-a'), /unavailable/);
        await assert.rejects(describe('unknown-b'), /unavailable/);
        assert.deepEqual(await describe(second), initial);
        await describe(flash);
        await describe(flash);
        secondRound = searches;
        input['opencode-go'].models[flash].limit.context = 64_000;
        await writeFile(file, JSON.stringify(input));
        clock = 10;
        descriptor = await describe(flash);
        assert.deepEqual(await describe(flash), descriptor);
        refresh = searches;
        catalog = (await runtime.catalog(signal)).models.map(row => row.id);
    } finally {
        Array.prototype.find = originalFind;
        Array.prototype.findIndex = originalFindIndex;
    }
    assert.equal(descriptor.capabilities.max_input_tokens,64_000);
    assert.deepEqual(catalog,[flash, second]);
    t.diagnostic(`catalog scans before switches/misses, after them, after refresh: ${firstRound}/${secondRound}/${refresh}`);
    assert.deepEqual([firstRound, secondRound, refresh], [1, 4, 5]);
});
