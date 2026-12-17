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

test('final-only folds keep acceptance, failures and the complete response without outgoing frames', () => {
    const collector = new NativeResponseCollector('fixture');
    const start = { type: 'text-end', id: 'block', text: 'end without a start packet' };
    assert.equal(collector.acceptFinal(start), undefined);
    assert.equal(collector.started, true);
    const stream = collector.accept({ type: 'text-delta', id: 'streamed', text: 'next' }, true);
    assert.deepEqual(stream.map(event => event.TextDelta.text), ['\nnext']);
    assert.equal(collector.acceptFinal({ type: 'finish', reason: { normalized: 'stop' } }), undefined);
    const [message] = collector.finish().messages;
    assert.deepEqual(message.parts.map(part => part.payload.Text.text), [start.text, 'next']);
    assert.deepEqual(collector.completedMessages, [message]);
    assert.throws(() => collector.acceptFinal({ type: 'step-start' }), /continued after finish/);

    const malformed = new NativeResponseCollector('fixture');
    assert.throws(() => malformed.acceptFinal({ type: 'text-delta', id: '' }), /lacks an id/);
    assert.equal(malformed.started, true, 'recognized start is recorded before validation');
    assert.throws(() => malformed.finish(), /lacks an id/);

    const ignored = new NativeResponseCollector('fixture');
    ignored.acceptFinal({ type: 'step-start' });
    ignored.acceptFinal({ type: 'text-end', id: 'blank', text: '\t ' });
    assert.equal(ignored.started, false, 'blank end packet is not visible output');
    assert.throws(() => ignored.finish(), /ended before finish/);
});
