import { getEventListeners } from "node:events";
import test from 'node:test';
import assert from 'node:assert/strict';
import { metadataReads } from '../../../components/model-runtime-js/metadata-read.mjs';

function consume(reader) {
    return reader.wait().finally(() => reader.release());
}

test('dismissed catalog readers do not accumulate continuations on a shared load', async t => {
    const join = metadataReads('lookup canceled', 'last catalog caller canceled');
    let continuations = 0;
    class TrackedPromise extends Promise {
        then(resolve, reject) {
            continuations++;
            return super.then(resolve, reject);
        }
    }
    let complete, producerSignal, isCurrent, loads = 0;
    const source = new TrackedPromise(resolve => { complete = resolve; });
    const load = (controller, current) => {
        loads++;
        producerSignal = controller.signal;
        isCurrent = current;
        return source;
    };
    const persistent = consume(join('catalog', new AbortController().signal, load));
    for (let reopen = 0; reopen < 6; reopen++) {
        const panel = new AbortController();
        const shown = consume(join('catalog', panel.signal, load));
        const reason = new Error('settings panel closed');
        panel.abort(reason);
        await assert.rejects(shown, error => error === reason);
        assert.equal(producerSignal.aborted, false);
    }
    const finalPanel = consume(join('catalog', new AbortController().signal, load));
    // Give Promise assimilation time to register the second live reader too.
    await Promise.resolve();
    const duringLoad = continuations;
    const catalog = { models: ['fixture-model'] };
    assert.equal(isCurrent(), true);
    complete(catalog);
    assert.equal(await persistent, catalog);
    assert.equal(await finalPanel, catalog);
    assert.equal(loads, 1);
    t.diagnostic(`shared producer continuation registrations before settlement: ${duringLoad}`);
    // One finalizer and one distribution callback, regardless of readers.
    assert.equal(duringLoad, 2);
});

test('last dismissal aborts only its own load; a late old completion cannot retire a new load', async () => {
    const join = metadataReads('lookup canceled', 'last caller canceled');
    const sources = [];
    const load = (controller, current) => new Promise(resolve => sources.push({ controller, current, resolve }));
    const panel = new AbortController();
    const dismissed = consume(join('catalog', panel.signal, load));
    panel.abort(new Error('refresh dismissed'));
    await assert.rejects(dismissed, /refresh dismissed/);
    assert.equal(sources[0].controller.signal.reason.message, 'last caller canceled');
    assert.equal(sources[0].current(), false);

    const active = consume(join('catalog', undefined, load));
    assert.equal(sources.length, 2);
    assert.equal(sources[1].current(), true);
    sources[0].resolve('old');
    await Promise.resolve();
    const second = consume(join('catalog', undefined, load));
    assert.equal(sources.length, 2);
    assert.equal(sources[1].current(), true);
    sources[1].resolve('new');
    assert.deepEqual(await Promise.all([active, second]), ['new', 'new']);
});

test('shared failure reaches each live caller and a subsequent refresh starts cleanly', async () => {
    const join = metadataReads('lookup canceled', 'last caller canceled');
    const failure = new Error('catalog service unavailable');
    let reject, loads = 0;
    const load = () => {
        loads++;
        return new Promise((_resolve, fail) => { reject = fail; });
    };
    const first = consume(join('catalog', undefined, load));
    const second = consume(join('catalog', undefined, load));
    const check = [first, second].map(result => assert.rejects(result, error => error === failure));
    reject(failure);
    await Promise.all(check);
    const next = consume(join('catalog', undefined, () => Promise.resolve('restored')));
    assert.equal(await next, 'restored');
    assert.equal(loads, 1);
});

function read(join, key, signal, start) {
    const handle = join(key, signal, start);
    return handle.wait().finally(() => handle.release());
}
function countedFlight() {
    const pending = Promise.withResolvers();
    const original = pending.promise.finally.bind(pending.promise);
    let subscriptions = 0;
    pending.promise.finally = callback => {
        const remaining = original(callback);
        const then = remaining.then.bind(remaining);
        remaining.then = (...args) => { ++subscriptions; return then(...args); };
        return remaining;
    };
    return { ...pending, get subscriptions() { return subscriptions; } };
}

test("canceling 128 transient readers does not accumulate reactions on a live shared metadata flight", async () => {
    const join = metadataReads("canceled", "abandoned");
    const native = countedFlight();
    let starts = 0;
    const start = () => { ++starts; return native.promise; };
    const surviving = read(join, "same-key", new AbortController().signal, start);
    for (let i = 0; i < 128; i++) {
        const controller = new AbortController();
        const reason = new Error("reader canceled");
        const canceled = read(join, "same-key", controller.signal, start);
        controller.abort(reason);
        await assert.rejects(canceled, error => error === reason);
        assert.equal(getEventListeners(controller.signal, "abort").length, 0);
    }
    assert.equal(starts, 1);
    const subscriptionCount = native.subscriptions;
    const value = { catalog: ["kept"] };
    native.resolve(value);
    assert.equal(await surviving, value);
    assert.equal(subscriptionCount, 1);
});

test("the last reader aborts the native work, with no unhandled rejection", async () => {
    const join = metadataReads("canceled", "abandoned");
    let native;
    const start = controller => {
        native = controller.signal;
        return new Promise((_, reject) => native.addEventListener("abort", () => reject(native.reason), { once: true }));
    };
    const a = new AbortController(), b = new AbortController();
    const first = read(join, "same-key", a.signal, start), second = read(join, "same-key", b.signal, start);
    a.abort();
    await assert.rejects(first, error => error === a.signal.reason);
    assert.equal(native.aborted, false);
    b.abort();
    await assert.rejects(second, error => error === b.signal.reason);
    assert.equal(native.reason.message, "abandoned");
    await new Promise(setImmediate);
});

test("live readers share the original native error, then a fresh load is possible", async () => {
    const join = metadataReads("canceled", "abandoned");
    const native = Promise.withResolvers();
    const start = () => native.promise;
    const signal = new AbortController().signal;
    const a = read(join, "key", signal, start), b = read(join, "key", signal, start);
    const reason = new Error("native metadata failed");
    const outcomes = Promise.allSettled([a, b]);
    native.reject(reason);
    for (const state of await outcomes) assert.equal(state.reason, reason);
    assert.equal(await read(join, "key", signal, async () => "fresh"), "fresh");
});

test("finishing an older flight cannot detach the current flight or steal its subscribers", async () => {
    const join = metadataReads("canceled", "abandoned");
    const old = Promise.withResolvers(), latest = Promise.withResolvers();
    const signal = new AbortController().signal;
    let theOldIsCurrent, theLatestIsCurrent;
    const a = read(join, "old", signal, (_, current) => {
        theOldIsCurrent = current;
        return old.promise;
    });
    const b = read(join, "new", signal, (_, current) => {
        theLatestIsCurrent = current;
        return latest.promise;
    });
    assert.equal(theOldIsCurrent(), false);
    assert.equal(theLatestIsCurrent(), true);
    old.resolve("old");
    assert.equal(await a, "old");
    assert.equal(theLatestIsCurrent(), true);
    const c = read(join, "new", signal, () => { throw Error("new flight was lost"); });
    latest.resolve("new");
    assert.deepEqual(await Promise.all([b, c]), ["new", "new"]);
});

test("releasing before wait still observes the abandoned native rejection", async () => {
    const join = metadataReads("canceled", "abandoned");
    let native;
    const unused = join("key", new AbortController().signal, controller => {
        native = controller.signal;
        return new Promise((_, reject) => native.addEventListener("abort", () => reject(native.reason), { once: true }));
    });
    unused.release();
    assert.equal(native.reason.message, "abandoned");
    await new Promise(setImmediate);
});

test("already queued fulfillment still wins a held reader's late pre-aborted wait", async () => {
    const join = metadataReads("canceled", "abandoned");
    const native = Promise.withResolvers();
    const original = native.promise.finally.bind(native.promise);
    const controller = new AbortController();
    let held, outcome;
    native.promise.finally = callback => {
        const remaining = original(callback);
        // Run just before the subscriber reaction, while the native promise
        // is fulfilled and that reaction is queued, but before it runs.
        remaining.then(() => {
            outcome = Promise.allSettled([held.wait().finally(() => held.release())]);
        }, () => {});
        return remaining;
    };
    const start = () => native.promise;
    const first = read(join, "key", new AbortController().signal, start);
    held = join("key", controller.signal, start);
    controller.abort(new Error("late cancellation"));
    const result = { catalog: ["ready"] };
    native.resolve(result);
    assert.equal(await first, result);
    const [second] = await outcome;
    assert.equal(second.status, "fulfilled");
    assert.equal(second.value, result);
});

test("a pre-aborted held wait rejects first while its native flight is still unresolved", async () => {
    const join = metadataReads("canceled", "abandoned");
    const native = Promise.withResolvers();
    const controller = new AbortController();
    const start = () => native.promise;
    const first = read(join, "key", new AbortController().signal, start);
    const held = join("key", controller.signal, start);
    const reason = new Error("early cancellation");
    controller.abort(reason);
    const outcome = assert.rejects(held.wait().finally(() => held.release()), error => error === reason);
    native.resolve("ordinary result");
    await outcome;
    assert.equal(await first, "ordinary result");
});

test('returning to a quota profile reuses its live read without letting another profile replace the cache', async () => {
    const join = metadataReads('lookup canceled', 'last caller canceled');
    const sources = [];
    const load = (controller, current) => new Promise(resolve => sources.push({ controller, current, resolve }));
    const first = consume(join('profile-a', undefined, load));
    const middlePanel = new AbortController();
    const middle = consume(join('profile-b', middlePanel.signal, load));
    const returned = consume(join('profile-a', undefined, load));
    const starts = sources.length;
    const eligible = sources.map(source => source.current());
    // Finish each launched provider request, even when the old code starts one extra.
    sources.forEach((source, index) => source.resolve(index === 1 ? 'B' : 'A'));
    assert.deepEqual(await Promise.all([first, middle, returned]), ['A', 'B', 'A']);
    assert.equal(starts, 2, 'one active network read for each profile');
    assert.deepEqual(eligible, [true, false], 'the most recently requested profile owns the cache');
});

test('abandoning an older profile neither aborts the current one nor rejoins the abandoned load', async () => {
    const join = metadataReads('lookup canceled', 'last caller canceled');
    const sources = [];
    const load = (controller, current) => new Promise(resolve => sources.push({ controller, current, resolve }));
    const panel = new AbortController();
    const abandoned = consume(join('profile-a', panel.signal, load));
    const other = consume(join('profile-b', undefined, load));
    panel.abort(new Error('profile changed'));
    await assert.rejects(abandoned, /profile changed/);
    assert.equal(sources[0].controller.signal.aborted, true);
    assert.equal(sources[1].controller.signal.aborted, false);
    const renewed = consume(join('profile-a', undefined, load));
    assert.equal(sources.length, 3);
    sources[0].resolve('old A');
    await Promise.resolve();
    const follower = consume(join('profile-a', undefined, load));
    assert.equal(sources.length, 3);
    sources[1].resolve('B');
    sources[2].resolve('new A');
    assert.deepEqual(await Promise.all([other, renewed, follower]), ['B', 'new A', 'new A']);
});
