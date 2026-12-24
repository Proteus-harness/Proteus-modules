import { randomUUID } from "node:crypto";

const zero = () => ({ input: 0, output: 0, reasoning: 0, cache: { read: 0, write: 0 } });
export const textPart = (text) => ({ part_id: randomUUID(), provenance: "runtime", scope: "request", payload: { Text: { text } } });
const requestPart = (part, payload) => ({ ...part, part_id: randomUUID(), scope: "request", payload });
const changed = (part, payload) => JSON.stringify(part.payload) === JSON.stringify(payload)
  ? part : requestPart(part, payload);

// Bookkeeping projection only. Unknown/provider parts remain canonical and immutable.
export function project(native, durable, session, model = {}, observations = []) {
  // A durable-only projection already visits exactly the shared history.
  // Only a distinct request history needs the durable membership index.
  const ids = native === durable ? null : new Set(durable.map((message) => message.id));
  const results = new Map();
  const owners = new Map();
  const links = new Map();
  const originals = new Map();
  const messages = [];
  const info = (message, index) => ({
    id: message.id, role: message.role.toLowerCase(), sessionID: session,
    time: { created: index + 1 }, agent: "proteus", model: { providerID: model.provider, modelID: model.model },
    providerID: model.provider, modelID: model.model, tokens: zero(),
    summary: message.parts.length > 0 && message.parts.every((part) => part.provenance === "compactor"),
  });
  for (const message of native) for (const part of message.parts) {
    if (part.payload.ToolResult) results.set(part.payload.ToolResult.result.call_id, part.payload.ToolResult.result);
    if (part.payload.ToolCall) owners.set(part.payload.ToolCall.call.id, message.id);
  }
  for (const [index, message] of native.entries()) {
    if ((ids && !ids.has(message.id)) || !["User", "Assistant"].includes(message.role)) continue;
    const base = { sessionID: session, messageID: message.id };
    const parts = [];
    const metadata = info(message, index);
    if (metadata.summary) metadata.role = "assistant";
    else if (message.role === "Assistant") parts.push({ ...base, id: `${message.id}:step`, type: "step-start" });
    for (const part of message.parts) {
      let projected;
      if (part.payload.Text) projected = { ...base, id: part.part_id, type: "text", text: part.payload.Text.text };
      if (part.payload.Image) projected = { ...base, id: part.part_id, type: "file", mime: part.payload.Image.image.mime_type, url: "" };
      if (part.payload.ToolCall) {
        const call = part.payload.ToolCall.call;
        const result = results.get(call.id);
        projected = { ...base, id: call.id, type: "tool", callID: call.id, tool: call.name,
          state: { status: !result ? "running" : result.ok ? "completed" : "error", input: structuredClone(call.args),
            output: result?.ok ? result.output : undefined, error: result?.error, metadata: result?.metadata ?? {} } };
      }
      if (projected) { parts.push(projected); links.set(part, projected); }
    }
    const projected = { info: metadata, parts };
    messages.push(projected);
    originals.set(message.id, projected);
  }
  if (results.size) {
    // A parallel batch can return one result for every tool in the same
    // owner. Index dense owners once rather than rescanning for each result.
    const toolIndexes = new Map();
    function toolLink(owner, callId) {
      if (!owner || owner.parts.length < 16) {
        return owner?.parts.find((part) => part.type === "tool" && part.callID === callId);
      }
      let index = toolIndexes.get(owner);
      if (!index) {
        index = new Map();
        for (const part of owner.parts) {
          // Preserve the first-match behavior of the previous lookup.
          if (part.type === "tool" && !index.has(part.callID)) index.set(part.callID, part);
        }
        toolIndexes.set(owner, index);
      }
      return index.get(callId);
    }
    for (const message of native) for (const part of message.parts) {
      const result = part.payload.ToolResult?.result;
      if (result) {
        const owner = originals.get(owners.get(result.call_id));
        const link = toolLink(owner, result.call_id);
        if (link) links.set(part, link);
      }
    }
  }
  // Find the most recent applicable usage without copying the retained
  // observation suffix. The last checkpoint still fences older usage.
  let lastUsage;
  for (let index = observations.length - 1; index >= 0; index--) {
    const fact = observations[index];
    if (fact.kind === "history_compacted") break;
    if (lastUsage === undefined && fact.kind === "usage") lastUsage = fact;
  }
  if (lastUsage) {
    const lastAssistant = messages.findLast((message) => message.info.role === "assistant" && !message.info.summary);
    // Only aggregate canonical usage is available; upstream consumes its sum.
    if (lastAssistant) lastAssistant.info.tokens.output = lastUsage.last_tokens;
  }

  function restore() {
    const retained = new Set(messages.map((message) => message.info.id));
    const linked = new Set(links.values());
    const output = [];
    let next = 0;
    const synthetic = () => {
      while (next < messages.length && !originals.has(messages[next].info.id)) {
        const message = messages[next++];
        output.push({ id: randomUUID(), role: "User", phase: null, name: null, tool_call_id: null, metadata: null,
          parts: message.parts.filter((part) => part.type === "text").map((part) => textPart(part.text)) });
      }
    };
    for (const message of native) {
      const projected = originals.get(message.id);
      if (projected) { synthetic(); if (!retained.has(message.id)) continue; next++; }
      const parts = [];
      const added = projected?.parts.filter((part) => part.type === "text" && !linked.has(part)).map((part) => textPart(part.text)) ?? [];
      for (const part of message.parts) {
        if (part.payload.ToolCall) parts.push(...added.splice(0));
        const result = part.payload.ToolResult?.result;
        const owner = result && owners.get(result.call_id);
        if (result && originals.has(owner) && !retained.has(owner)) continue;
        const edit = links.get(part);
        if (part.payload.Text && edit?.type === "text") {
          const original = part.payload.Text;
          if (typeof original.text === "string" && typeof edit.text === "string" &&
            Object.keys(part.payload).length === 1 && Object.keys(original).length === 1) {
            // The canonical envelope contains only a string. Compare values
            // instead of encoding both copies of potentially large text.
            parts.push(original.text === edit.text ? part : requestPart(part, { Text: { text: edit.text } }));
          } else parts.push(changed(part, { Text: { text: edit.text } }));
        } else if (part.payload.ToolCall && edit?.type === "tool") {
          const call = part.payload.ToolCall.call;
          const altered = JSON.stringify(call.args) !== JSON.stringify(edit.state.input);
          if (!altered && Object.keys(part.payload).length === 1 && Object.keys(part.payload.ToolCall).length === 1) {
            // The canonical envelope only holds the call. When its args
            // serialize identically, no remaining field has changed.
            parts.push(part);
          } else {
            const payload = { ToolCall: { call: { ...call, args: edit.state.input, raw_arguments: altered ? null : call.raw_arguments } } };
            // Changed args prove an edit. Keep the old envelope comparison
            // only for an unexpected wrapper with equivalent args.
            parts.push(altered ? requestPart(part, payload) : changed(part, payload));
          }
        } else if (result && edit?.type === "tool" && edit.state.status === "completed" &&
          typeof edit.state.output === "string" && edit.state.output !== result.output) {
          // The output inequality above already proves the payload changed.
          // Do not serialize the tool output and attachments being discarded.
          parts.push(requestPart(part, { ToolResult: { result: { ...result, output: edit.state.output, content: [] } } }));
        } else parts.push(part);
      }
      parts.push(...added);
      if (parts.length || !message.parts.length) output.push({ ...message, parts });
    }
    synthetic();
    return output;
  }
  return { messages, restore, summaryBase: { info: info({ id: "msg_dcp_base", role: "User", parts: [] }, 0), parts: [] } };
}
