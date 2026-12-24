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

test('terminal provider failure releases incomplete response buffers before stream cleanup', async () => {
    for (const stream of [true, false]) {
        const collector = new NativeResponseCollector('response');
        const accept = stream
            ? event => collector.accept(event, true)
            : event => collector.acceptFinal(event);
        const text = 'Intermediate explanation and code: пример 🧭.\n'.repeat(2400);
        const reason = 'Reasoning about the displayed example.\n'.repeat(2100);
        for (const fragment of [text.slice(0, text.length / 2), text.slice(text.length / 2)])
            accept({ type: 'text-delta', id: 'visible', text: fragment });
        accept({ type: 'reasoning-delta', id: 'reason', text: reason });
        accept({ type: 'tool-call', id: 'accepted-tool', name: 'read', input: { path: 'guide.md' } });
        accept({ type: 'step-finish', usage: { inputTokens: 60, outputTokens: 50 },
            providerMetadata: { context: 'incomplete step' } });
        const before = [...collector.blocks.values()].reduce((n, block) => n + Buffer.byteLength(block.text ?? ''), 0);
        assert.equal(before, Buffer.byteLength(text) + Buffer.byteLength(reason));
        let terminal;
        assert.throws(() => accept({ type: 'provider-error', classification: 'context-overflow' }), error => {
            terminal = error;
            return error.code === 'OPENCODE_PROVIDER_ERROR' && error.classification === 'context-overflow';
        });

        // The response collector can still be retained by the async stream
        // callback while provider cleanup runs; no partial payload is usable.
        await Promise.resolve();
        const retained = [...collector.blocks.values()].reduce((n, block) => n + Buffer.byteLength(block.text ?? ''), 0);
        assert.equal(collector.started, true);
        assert.deepEqual(collector.completedMessages, []);
        assert.throws(() => collector.finish(), error => error === terminal);
        assert.throws(() => accept({ type: 'step-start' }), error => error === terminal);
        console.log('retained incomplete native text: '+before+' -> '+retained+' bytes; stream='+stream);
        assert.equal(retained, 0);
        assert.equal(collector.blocks.size, 0);
        assert.equal(collector.usage, undefined);
        assert.equal(collector.providerMetadata, undefined);
    }
});

test('premature stream EOF closes and releases partial native output', () => {
    for (const stream of [true, false]) {
        const collector = new NativeResponseCollector('response');
        const accept = stream
            ? event => collector.accept(event, true)
            : event => collector.acceptFinal(event);
        const partial = 'A long incomplete model response, с текстом 🧭.\n'.repeat(25_000);
        accept({ type: 'text-delta', id: 'partial', text: partial });
        accept({ type: 'step-finish', usage: { inputTokens: 10, outputTokens: 3 },
            providerMetadata: { status: 'incomplete' } });
        let eof;
        assert.throws(() => collector.finish(), error => {
            eof = error;
            return error.code === 'OPENCODE_PREMATURE_EOF';
        });
        assert.equal(collector.started, true);
        assert.deepEqual(collector.completedMessages, []);
        const retained = [...collector.blocks.values()].reduce((n, block) => n + Buffer.byteLength(block.text ?? ''), 0);
        console.log('actual premature-EOF incomplete text: ' + Buffer.byteLength(partial) + ' -> ' + retained + '; stream=' + stream);
        assert.equal(retained, 0);
        assert.equal(collector.usage, undefined);
        assert.equal(collector.providerMetadata, undefined);
        assert.throws(() => accept({ type: 'text-delta', id: 'partial', text: 'late callback' }), error => error === eof);
        assert.throws(() => collector.finish(), error => error === eof);
    }
});
