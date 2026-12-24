import test from 'node:test';
import assert from 'node:assert/strict';
import { NativeResponseCollector } from '../response.mjs';

test('native usage preserves zero and rejects malformed optional fields on partial usage', () => {
    const finish = usage => ({ type: 'finish', reason: { normalized: 'stop' }, usage });
    const collector = new NativeResponseCollector('synthetic');
    const events = collector.accept(finish({
        inputTokens: 0,
        outputTokens: 0xffff_ffff,
        cacheReadInputTokens: 0,
        reasoningTokens: undefined,
        providerMetadata: { raw: 'retained' },
    }), true);
    const response = collector.finish();
    assert.deepEqual(response.usage, {
        input_tokens: 0, output_tokens: 0xffff_ffff, cached_input_tokens: 0,
        cache_creation_input_tokens: null, reasoning_output_tokens: null,
    });
    assert.deepEqual(events[0], { Usage: { usage: response.usage } });
    assert.deepEqual(response.provider_metadata.usage, { raw: 'retained' });

    const malformed = { code: 'OPENCODE_MALFORMED_OUTPUT', message: 'Invalid native model token count' };
    for (const value of [null, -1, 1.5, 0x1_0000_0000, '12']) {
        const partial = new NativeResponseCollector('synthetic');
        assert.throws(() => partial.accept(finish({ outputTokens: 0, reasoningTokens: value }), true), malformed);
        assert.throws(() => partial.finish(), malformed);
    }
});

test('finish reasons require exact native enum strings', () => {
    const invalid = { code: 'OPENCODE_MALFORMED_OUTPUT', message: 'Native model has no valid finish reason' };
    for (const normalized of [['stop'], ['length'], { kind: 'stop' }, 1, 'future']) {
        const collector = new NativeResponseCollector('synthetic');
        const event = { type: 'finish', reason: { normalized } };
        assert.throws(() => collector.accept(event, true), invalid);
        assert.throws(() => collector.finish(), invalid);
    }
});

test('terminal responses release raw assembly state but retain canonical usage and provider metadata', t => {
    for (const stream of [true, false]) {
        const collector = new NativeResponseCollector('synthetic');
        const accept = event => stream ? collector.accept(event, true) : collector.acceptFinal(event);
        const usageMetadata = { raw: 'keep usage metadata' };
        const providerMetadata = { raw: 'keep provider metadata' };
        // A native usage object may carry fields not represented in model/v1.
        // Simulate retained adapter details on a real terminal assembly path.
        const usage = {
            inputTokens: 17, outputTokens: 5, providerMetadata: usageMetadata,
            adapterDetails: Buffer.alloc(1024 * 1024),
        };
        accept({ type: 'step-finish', usage, providerMetadata });
        accept({ type: 'text-delta', id: 'text', text: 'complete response' });
        const frames = accept({ type: 'finish', reason: { normalized: 'stop' } });
        const result = collector.finish();
        assert.equal(result.usage.input_tokens, 17);
        assert.equal(result.usage.output_tokens, 5);
        assert.equal(result.provider_metadata.usage, usageMetadata);
        assert.equal(result.provider_metadata.providerMetadata, providerMetadata);
        assert.equal(result.messages[0].parts[0].payload.Text.text, 'complete response');
        if (stream) {
            assert.deepEqual(frames.map(frame => Object.keys(frame)[0]), ['Usage', 'MessageCompleted', 'Done']);
            assert.equal(frames[0].Usage.usage, result.usage);
        } else assert.equal(frames, undefined);

        const retained = collector.usage?.adapterDetails.byteLength ?? 0;
        t.diagnostic(`non-wire usage bytes retained: ${retained}; stream=${stream}`);
        assert.equal(retained, 0);
        assert.equal(collector.usage, undefined);
        assert.equal(collector.providerMetadata, undefined);
        assert.equal(collector.blocks.size, 0);
        assert.equal(collector.finish(), result);
    }
});
