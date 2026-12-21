import { setImmediate as yieldIO } from "node:timers/promises";
import { LanguageModel } from "@opencode/ai";
import { nativeModelRef } from "./native-identity.mjs";
import { nativeSystemPrompt } from "./system-prompt.mjs";
import { isAssistantDisplayRecord } from "../../components/model-runtime-js/context.mjs";
import { compactionToolContent, nativeToolDefinition } from "../../components/model-runtime-js/opencode/tools.mjs";

export function textParts(message) {
    const parts = message.parts;
    const single = Array.isArray(parts) && parts.length === 1 ? parts[0]?.payload?.Text?.text : undefined;
    if (typeof single === "string") return single;
    const fragments = [];
    message.parts.forEach(({ payload }) => {
        if (payload.Text) fragments.push(payload.Text.text);
        else if (payload.Context) fragments.push(payload.Context.chunk.content ?? "");
        else if (payload.FileRef) fragments.push(payload.FileRef.content ?? `[File: ${payload.FileRef.path}]`);
        else if (payload.Reasoning || payload.ReasoningSummary) fragments.push((payload.Reasoning ?? payload.ReasoningSummary).text);
        else if (!isAssistantDisplayRecord(message, payload) && !(payload.Opaque || payload.ToolCall || payload.ToolResult || payload.Image))
            throw new Error(`Unsupported OpenCode compaction part ${Object.keys(payload).join(",")}`);
    });
    return fragments.join("\n");
}

const projectionBatch = 1024;

/** Canonical -> native durable message shapes. No private database or HTTP. */
export async function nativeContext(input, messages, config = {}, contextRow, signal) {
    signal?.throwIfAborted();
    const request = input.request;
    const ref = nativeModelRef(request.model);
    const { providerID, id: modelID } = ref;
    const limits = config.models?.[`${providerID}/${modelID}`] ?? {};
    ref.variant = request.reasoning?.effort;
    const model = LanguageModel.make({ id: modelID, provider: providerID,
        route: { id: modelID, providerMetadataKey: providerID } });
    const resolved = { ref, model, capabilities: { input: ["text", "image", "pdf"] },
        limit: { context: limits.context ?? input.window_tokens ?? 0,
            input: limits.input ?? request.limits?.max_input_tokens ?? 0,
            output: limits.output ?? request.limits?.max_output_tokens ?? 0 },
        cost: { input: 0, output: 0, cache: { read: 0, write: 0 } },
        ...((limits.native_compaction ?? ((providerID === "openai" || providerID === "openai-codex") && /^gpt-/.test(modelID))) ? { compaction: { type: "native" } } : {}),
    };
    const results = new Map();
    let position = 0;
    {
        // Index the last result between a call and the next occurrence of its
        // id. Consuming the reverse match prevents reuse by an older call.
        const pending = new Map();
        for (let row = messages.length - 1; row >= 0; row--) {
            if (signal && (messages.length - 1 - row) % projectionBatch === 0 && row !== messages.length - 1) {
                await yieldIO();
                signal.throwIfAborted();
            }
            if (!(row in messages)) continue;
            const parts = messages[row].parts;
            for (let part = parts.length - 1; part >= 0; part--, position++) {
                if (!(part in parts)) continue;
                const { payload } = parts[part];
                if (payload.ToolResult) {
                    const result = payload.ToolResult.result;
                    if (!pending.has(result.call_id)) pending.set(result.call_id, result);
                }
                const call = payload.ToolCall?.call;
                if (call && pending.has(call.id)) {
                    results.set(position, pending.get(call.id));
                    pending.delete(call.id);
                }
            }
        }
    }
    const native = [];
    function project(message, offset = 0) {
        const previous = message.metadata?.opencode_compaction;
        if (previous) { native.push({ ...previous, id: message.id, type: "compaction", status: "completed" }); return; }
        const common = { id: message.id, metadata: message.metadata ?? undefined };
        if (message.role === "User") {
            const parts = message.parts;
            const single = Array.isArray(parts) && parts.length === 1 ? parts[0]?.payload : undefined;
            const files = [];
            let text;
            if (typeof single?.Text?.text === "string" && !single.Image) {
                // A normal text-only row has no attachments to inspect.
                text = single.Text.text;
            } else {
                parts.forEach(({ payload }) => {
                    if (!payload.Image) return;
                    const image = payload.Image.image;
                    if (typeof image.data !== "string") throw new Error("OpenCode compaction cannot read a non-inline image through a model callback");
                    files.push({ mime: image.mime_type, data: image.data, source: { type: "inline" } });
                });
                text = textParts(message);
            }
            native.push({ ...common, type: "user", text, files });
        } else if (message.role === "System" || message.role === "Developer") {
            native.push({ ...common, type: "system", text: textParts(message) });
        } else if (message.role === "Assistant") {
            const content = [];
            message.parts.forEach(({ payload }, index) => {
                if (payload.Text) { content.push({ type: "text", text: payload.Text.text }); return; }
                if (payload.Reasoning || payload.ReasoningSummary) {
                    content.push({ type: "reasoning", text: (payload.Reasoning ?? payload.ReasoningSummary).text });
                    return;
                }
                if (payload.Opaque || isAssistantDisplayRecord(message, payload)) return;
                if (!payload.ToolCall) throw new Error("Unsupported assistant part in OpenCode compaction");
                const call = payload.ToolCall.call, result = results.get(offset - index - 1);
                const toolContent = result ? compactionToolContent(result) : [];
                content.push({ type: "tool", id: call.id, name: call.name,
                    state: result ? result.ok ? { status: "completed", input: call.args, content: toolContent } :
                        { status: "error", input: call.args, content: toolContent, error: { message: result.error ?? result.output } } :
                        { status: "pending", input: call.args } });
            });
            native.push({ ...common, type: "assistant", model: message.metadata?.opencode_model ?? ref, content,
                ...(message.metadata?.opencode_tokens ? { tokens: message.metadata.opencode_tokens } : {}) });
        } else if (message.role !== "Tool") throw new Error(`Unsupported canonical role ${message.role}`);
    }
    // Insert while projecting: no second history vector or new tool-result pass.
    let index = 0;
    for (const message of messages) {
        if (signal && index !== 0 && index % projectionBatch === 0) {
            await yieldIO();
            signal.throwIfAborted();
        }
        if (contextRow?.anchor === index++) project(contextRow.msg);
        project(message, position);
        position -= message.parts.length;
    }
    const tools = { definitions: (request.tools ?? []).map(tool => nativeToolDefinition(tool, true)) };
    const system = await nativeSystemPrompt(request.model, tools.definitions.map(tool => tool.name));
    signal?.throwIfAborted();
    const context = { session: { id: "proteus-compaction" }, agent: { id: "build", info: { system } },
        model: resolved, initial: (request.instructions ?? []).map(part => part.text).join("\n\n"),
        messages: native, tools };
    // Core supplies a complete active-prompt estimate independently of native
    // durable assistant usage. Represent that measurement as an empty native
    // anchor: the real estimator and due/previous-checkpoint rules still run.
    if (input.token_estimate != null && native.at(-1)?.type !== "compaction") {
        native.push({ id: "proteus-prompt-measurement", type: "assistant", model: ref, content: [],
            tokens: { input: input.token_estimate, output: 0, reasoning: 0, cache: { read: 0, write: 0 } } });
    }
    return context;
}
