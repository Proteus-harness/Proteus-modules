import { test } from "node:test";
import assert from "node:assert/strict";
import { validateEnvelope } from "../src/platform/persisted-state.mjs";

function block(blockId) {
  return { blockId, runId: 1, active: true, deactivatedByUser: false, mode: "range",
    compressedTokens: 12, summaryTokens: 3, durationMs: 1, createdAt: 1,
    topic: "context", startId: "a", endId: "b", anchorMessageId: "a",
    compressMessageId: "c", summary: "summary",
    includedBlockIds: [], consumedBlockIds: [], parentBlockIds: [],
    directMessageIds: ["a", "b"], directToolIds: [], effectiveMessageIds: ["a", "b"], effectiveToolIds: [] };
}

function persisted(count) {
  const blocksById = Object.fromEntries(Array.from({ length: count }, (_, i) => [i + 1, block(i + 1)]));
  return { version: 1, state: { manualMode: false, lastUpdated: "2026-12-23T00:00:00Z",
    stats: { pruneTokenCounter: 0, totalPruneTokens: 0 },
    nudges: { contextLimitAnchors: [], turnNudgeAnchors: [], iterationNudgeAnchors: [] },
    prune: { tools: {}, messages: { byMessageId: {}, blocksById, activeBlockIds: [],
      activeByAnchorMessageId: {}, nextBlockId: count + 1, nextRunId: 2 } } } };
}

test("DCP validates the persisted block table without materializing rows twice", t => {
  const data = persisted(8192);
  const table = data.state.prune.messages.blocksById;
  let rows = 0;
  for (const method of ["values", "entries"]) {
    const enumerate = Object[method];
    t.mock.method(Object, method, value => {
      const result = enumerate(value);
      if (value === table) rows += result.length;
      return result;
    });
  }
  assert.equal(validateEnvelope(data), data.state);
  t.diagnostic(`temporary table rows: ${rows}`);
  assert.equal(rows, 0);
});

test("DCP still rejects invalid block records and mismatched IDs", () => {
  const data = persisted(2);
  const table = data.state.prune.messages.blocksById;
  const saved = table["2"];
  for (const bad of [null, { ...saved, blockId: 1 }, { ...saved, durationMs: -1 },
    { ...saved, unexpected: true }]) {
    table["2"] = bad;
    assert.throws(() => validateEnvelope(data), /invalid DCP persisted state/);
  }
  table["2"] = saved;
  assert.equal(validateEnvelope(data), data.state);
  assert.equal(validateEnvelope(persisted(0)).prune.messages.nextBlockId, 1);
});
