import assert from "node:assert/strict";
import test from "node:test";
import { setImmediate } from "node:timers/promises";
import { sessionQueue } from "../src/platform/session-queue.mjs";

test("Stop settles a queued DCP operation before the running transaction releases", async () => {
  const enqueue = sessionQueue();
  const active = new AbortController();
  let unblock, entered;
  const started = new Promise(resolve => { entered = resolve; });
  const order = [];
  const first = enqueue("same", active.signal, async () => {
    order.push("first");
    entered();
    await new Promise(resolve => { unblock = resolve; });
  });
  await started;
  const stopped = new AbortController();
  const reason = new Error("user stopped waiting for the DCP hook");
  const canceled = enqueue("same", stopped.signal, () => { order.push("canceled"); });
  let rejection;
  const reported = canceled.catch(error => { rejection = error; });
  const last = enqueue("same", active.signal, () => { order.push("last"); });
  const otherSession = enqueue("other", active.signal, () => { order.push("other"); });
  stopped.abort(reason);
  try {
    await setImmediate();
    assert.equal(rejection, reason, "cancellation cannot wait for a blocked predecessor");
    assert.deepEqual(order, ["first", "other"]);
    assert.equal(active.signal.aborted, false);
  } finally {
    unblock();
    await Promise.all([first, reported, last, otherSession]);
  }
  assert.deepEqual(order, ["first", "other", "last"]);
});

test("failed and already-stopped transactions do not poison later queued work", async () => {
  const enqueue = sessionQueue();
  const signal = new AbortController().signal;
  const failure = new Error("failed to save state");
  const canceled = new AbortController();
  canceled.abort(new Error("already stopped"));
  const work = enqueue("s", signal, () => { throw failure; });
  const discarded = enqueue("s", canceled.signal, () => assert.fail("canceled operation ran"));
  const next = enqueue("s", signal, () => 42);
  await Promise.all([
    assert.rejects(work, error => error === failure),
    assert.rejects(discarded, error => error === canceled.signal.reason),
    next.then(value => assert.equal(value, 42)),
  ]);
  assert.equal(await enqueue("s", signal, () => 43), 43);
});
