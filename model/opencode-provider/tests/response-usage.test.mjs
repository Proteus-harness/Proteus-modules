import test from 'node:test';
import assert from 'node:assert/strict';
import { NativeResponseCollector } from '../response.mjs';

test('native usage preserves zero and rejects malformed optional fields on partial usage', () => {
    const finish = usage => ({ type: 'finish', reason: { normalized: 'stop' }, usage });
    const collector = new NativeResponseCollector('synthetic');
    const events = collector.push(finish({
        inputTokens: 0,
        outputTokens: 0xffff_ffff,
        cacheReadInputTokens: 0,
        reasoningTokens: undefined,
        providerMetadata: { raw: 'retained' },
    }));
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
        assert.throws(() => partial.push(finish({ outputTokens: 0, reasoningTokens: value })), malformed);
        assert.throws(() => partial.finish(), malformed);
    }
});
