import test from 'node:test';
import assert from 'node:assert/strict';
import { catalogEntry, reasoningFields } from '../catalog-presentation.mjs';

test('bundled reasoning options can replace live options without replacing display metadata', () => {
    const live = catalogEntry({ id: 'sample', name: 'Live name', enabled: true,
        status: 'deprecated', variants: [{ id: 'high' }], settings: { reasoningEffort: 'high' } });
    const bundledOptions = reasoningFields({ variants: [{ id: 'low' }, { id: 'medium' }],
        settings: { reasoningEffort: 'medium' } });
    assert.deepEqual({ ...live, ...bundledOptions }, {
        id: 'sample', display_name: 'Live name', description: null, hidden: true,
        reasoning_efforts: ['low', 'medium'], default_reasoning_effort: 'medium',
    });
});

test('a configured default not among the advertised options stays absent', () => {
    assert.deepEqual(reasoningFields({
        variants: [{ id: 'high' }, { id: 'low' }], settings: { reasoningEffort: 'unknown' },
    }), { reasoning_efforts: ['high', 'low'], default_reasoning_effort: null });
    assert.deepEqual(reasoningFields({ variants: [] }),
        { reasoning_efforts: [], default_reasoning_effort: null });
});
