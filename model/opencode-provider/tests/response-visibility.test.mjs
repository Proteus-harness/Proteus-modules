import test from 'node:test';
import assert from 'node:assert/strict';
import { NativeResponseCollector } from '../response.mjs';

test('a blank block is retained in the message but not streamed as visible content', () => {
    for (const [type, tag] of [['text', 'TextDelta'], ['reasoning', 'ReasoningDelta']]) {
        const c = new NativeResponseCollector('fixture');
        const push = (id, kind, text) => c.accept({ type: type + '-' + kind, id, text }, true)
            .map(event => event[tag].text);
        assert.deepEqual(push('blank', 'delta', '\u0085'), []);
        assert.deepEqual(push('blank', 'end'), []);
        assert.deepEqual(push('first', 'delta', '\t'), []);
        assert.deepEqual(push('first', 'delta', ' A '), ['\t A ']);
        assert.deepEqual(push('first', 'end', '\t A !'), ['!']);
        // An end event authoritatively replaces the unseen spaces.
        assert.deepEqual(push('second', 'delta', '  '), []);
        assert.deepEqual(push('second', 'end', 'B'), ['\nB']);
        c.accept({ type: 'finish', reason: { normalized: 'stop' } }, true);
        assert.deepEqual(c.finish().messages[0].parts.map(p => Object.values(p.payload)[0].text),
            ['\u0085', '\t A !', 'B']);
    }
});
