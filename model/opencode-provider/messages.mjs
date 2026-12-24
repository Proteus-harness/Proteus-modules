// Pure model/v1 -> @opencode/ai bridge. Agent prompts, model selection,
// authentication and provider variants belong to their own slots.
import { historyFields } from './part-fields.mjs';
import { readFile } from 'node:fs/promises';
import { setImmediate as yieldIo } from 'node:timers/promises';
import { modelToolContent, modelToolContentWithCheckpoints, nativeToolDefinition } from '../../components/model-runtime-js/opencode/tools.mjs';
import { contextText, fileReferenceText, isAssistantDisplayRecord } from '../../components/model-runtime-js/context.mjs';
import { LLM, Media } from '../../workflow/opencode-runtime/node_modules/@opencode/ai/dist/index.js';
import { nativeRoles } from '../../components/model-runtime-js/opencode/roles.mjs';

function unsupported(message) {
    const error = new Error(message);
    error.code = 'OPENCODE_UNSUPPORTED_REQUEST';
    throw error;
}

function nativeExtras(message, index, type) {
    const extra = message.metadata?.opencode_native?.parts?.[index];
    if (!extra) return undefined;
    if (extra.type !== type) unsupported('Native history part type does not match canonical content');
    return historyFields(extra);
}

async function imagePart(image, signal) {
    signal?.throwIfAborted();
    let source;
    if (image.path) {
        const data = await readFile(image.path, { signal });
        signal?.throwIfAborted();
        source = { type: 'bytes', data, mediaType: image.mime_type };
    } else if (typeof image.data === 'string') {
        source = { type: 'base64', data: image.data, mediaType: image.mime_type };
    } else unsupported('Image requires inline data or a local path');
    return { type: 'media', media: new Media.Asset({ source }) };
}

function toolResult(result, content) {
    if (!result.ok) return { type: 'error', value: {
        error: { message: result.error ?? 'Tool failed' }, content,
    } };
    return { type: 'content', value: content };
}

function toolDefinition(tool) {
    const kind = tool.surface?.kind ?? 'function';
    if (kind !== 'function' && kind !== 'workflow_function')
        unsupported('Unsupported native tool surface: ' + kind);
    return nativeToolDefinition(tool);
}

// AbortSignal events arrive via worker stdin. Polling alone cannot observe a
// new cancel while projecting a large all-text history without an I/O turn.
const projectionBatch = 1024;
function projectionCheckpoint(signal) {
    let remaining = projectionBatch;
    return () => {
        if (!signal || --remaining !== 0) return;
        remaining = projectionBatch;
        return yieldIo().then(() => signal.throwIfAborted());
    };
}

async function toolCallNames(messages, checkpoint) {
    const names = new Map();
    let renamed, row = 0, lastRenameRow = 0;
    for (const message of messages) {
        const paused = checkpoint();
        if (paused) await paused;
        for (const part of message.parts) {
            const paused = checkpoint();
            if (paused) await paused;
            if (!part.payload.ToolCall) continue;
            const call = part.payload.ToolCall.call;
            const id = call.id, name = call.name;
            if (names.has(id) && names.get(id) !== name) {
                (renamed ??= new Set()).add(id);
                lastRenameRow = row;
            }
            names.set(id, name);
        }
        row++;
    }
    if (!renamed) return { names };
    // Most histories need only the normal name index. For an ID reused across
    // turns, bind each result to its latest preceding call, not a later tool.
    const previous = new Map(), olderNames = new Map();
    let position = 0;
    row = 0;
    for (const message of messages) {
        const paused = checkpoint();
        if (paused) await paused;
        for (const { payload } of message.parts) {
            const paused = checkpoint();
            if (paused) await paused;
            const call = payload.ToolCall?.call;
            if (call && renamed.has(call.id)) previous.set(call.id, call.name);
            const id = payload.ToolResult?.result?.call_id;
            if (renamed.has(id) && previous.has(id) && previous.get(id) !== names.get(id))
                olderNames.set(position, previous.get(id));
            position++;
        }
        // Beyond the final name change, every renamed ID already has its
        // final name. The complete first scan still checked the suffix.
        if (row++ === lastRenameRow) break;
    }
    return { names, olderNames };
}

async function completedFreeformCalls(messages, checkpoint) {
    const waiting = new Map();
    const completed = new Set();
    let position = 0;
    for (const message of messages) {
        const paused = checkpoint();
        if (paused) await paused;
        if (!Array.isArray(message?.parts)) continue;
        // The Chat SDK closes its pending call group at each user or
        // assistant message, even when a later row reuses that call ID.
        if (message.role === 'User' || message.role === 'Assistant') waiting.clear();
        for (const part of message.parts) {
            const paused = checkpoint();
            if (paused) await paused;
            const call = part?.payload?.ToolCall?.call;
            if (call && typeof call.id === 'string') {
                if (message.role === 'Assistant' && !message.metadata?.opencode_native &&
                    Object.keys(part.payload).length === 1 &&
                    call.surface === 'freeform' && call.id && typeof call.name === 'string' && call.name &&
                    call.raw_arguments == null && typeof call.args?.input === 'string' &&
                    Object.hasOwn(call.args, 'input') && Object.keys(call.args).length === 1)
                    waiting.set(call.id, position);
                else waiting.delete(call.id);
            }
            const id = part?.payload?.ToolResult?.result?.call_id;
            if (message.role === 'Tool' && waiting.has(id) && Object.keys(part.payload).length === 1) {
                completed.add(waiting.get(id));
                waiting.delete(id);
            }
            position++;
        }
    }
    return completed;
}

export async function toNativeRequest(request, model, { signal, modelInfo } = {}) {
    signal?.throwIfAborted();
    if (request.response_format !== 'Text') unsupported('OpenCode model slot currently requires Text response format');
    if (request.tool_choice !== 'None' && request.tool_choice !== 'Auto')
        unsupported('Unsupported OpenCode tool choice');
    // Native SessionModelRequest binds Go routing to the session, including
    // follow-up requests. Keep Core's stable identity rather than inventing a
    // new affinity on each model call or forwarding arbitrary client metadata.
    const sessionID = request.client_metadata?.session_id;
    const hasSession = typeof sessionID === 'string' && sessionID.trim().length > 0;
    if (modelInfo?.providerID === 'opencode-go' && !hasSession) {
        const error = new Error('OpenCode Go requires client_metadata.session_id for stable session routing');
        error.code = 'OPENCODE_MISSING_SESSION';
        throw error;
    }
    const headers = hasSession ? {
        'x-opencode-session-id': sessionID, 'x-opencode-session': sessionID,
        'x-session-affinity': sessionID, 'X-Session-Id': sessionID,
        'x-opencode-client': 'proteus',
    } : undefined;
    let names, historicalFreeform;
    const functionChat = model?.route?.id === 'openai-chat' || model?.route?.id === 'openai-compatible-chat';
    // This narrow foreign-route adaptation is not permission to translate or
    // discard same-provider replay state.
    const foreignOpenAI = modelInfo?.providerID === 'openai' && model?.provider === 'openai'
        && (model.route?.id === 'openai-chat' || model.route?.id === 'openai-responses');
    const checkpoint = projectionCheckpoint(signal);

    const messages = [];
    let position = 0;
    for (const message of request.messages) {
        signal?.throwIfAborted();
        const paused = checkpoint();
        if (paused) await paused;
        if (!Array.isArray(message.parts)) unsupported('Invalid canonical message parts');
        const role = nativeRoles[message.role];
        if (!role) unsupported('Unsupported canonical message role');
        // The SDK accepts a single part; stage an array only once there are two.
        let content;
        let omittedAssistantPart = false;
        const piHeader = foreignOpenAI && message.role === 'Assistant'
            ? message.metadata?.pi_native?.header : undefined;
        const foreignPiReasoning = piHeader?.provider === 'anthropic' && piHeader.api === 'anthropic-messages'
            && !message.metadata?.opencode_native;
        for (let index = 0; index < message.parts.length; index++, position++) {
            const paused = checkpoint();
            if (paused) await paused;
            const payload = message.parts[index].payload;
            if (isAssistantDisplayRecord(message, payload)) {
                omittedAssistantPart = true;
                continue;
            }
            const opaque = payload.Opaque;
            if (foreignPiReasoning && opaque?.format === 'pi/thinking'
                && opaque.data?.type === 'thinking' && opaque.data.redacted === true
                && Object.keys(payload).length === 1) {
                omittedAssistantPart = true;
                continue;
            }
            const toolCall = payload.ToolCall;
            if (toolCall && toolCall.call == null) unsupported('Invalid canonical tool call');
            let native;
            if (payload.Text) native = { type: 'text', text: payload.Text.text };
            else if (payload.Context) native = { type: 'text', text: contextText(payload.Context.chunk) };
            else if (payload.FileRef) {
                const text = fileReferenceText(payload.FileRef);
                if (text === undefined) unsupported('Unsupported canonical model content: ' + Object.keys(payload).join(','));
                native = { type: 'text', text };
            } else if (payload.Image) {
                const image = payload.Image.image;
                signal?.throwIfAborted();
                if (image.path) {
                    // Keep the old whole-history check before any file read.
                    names ??= await toolCallNames(request.messages, checkpoint);
                }
                native = await imagePart(image, signal);
            } else if (payload.Reasoning) native = {
                type: 'reasoning', text: payload.Reasoning.text,
                ...(payload.Reasoning.signature != null ? { encrypted: payload.Reasoning.signature } : {}),
            };
            else if (payload.ReasoningSummary) native = { type: 'reasoning', text: payload.ReasoningSummary.text };
            else if (toolCall) {
                const call = toolCall.call;
                // Chat routes replay completed foreign freeform calls as
                // historical function messages. This is not a live tool
                // declaration and does not replay provider-native state.
                const completedForeign = call.surface === 'freeform' && functionChat &&
                    (historicalFreeform ??= await completedFreeformCalls(request.messages, checkpoint)).has(position);
                if (call.surface !== 'function' && !completedForeign)
                    unsupported('Native OpenCode history requires decoded function calls');
                // Core may retain original provider JSON alongside decoded or
                // coerced args. The canonical args remain authoritative.
                native = { type: 'tool-call', id: call.id, name: call.name, input: call.args };
            } else if (payload.ToolResult) {
                const result = payload.ToolResult.result;
                // When no preceding call exists, keep future matches and the explicit row name.
                names ??= await toolCallNames(request.messages, checkpoint);
                const name = names.olderNames?.get(position) ?? names.names.get(result.call_id) ?? message.name;
                if (!name) unsupported('Tool result has no matching tool name');
                // A single part can carry more blocks than the rest of the request.
                // Keep the small-result path synchronous.
                const blocks = signal && result.content?.length >= projectionBatch
                    ? await modelToolContentWithCheckpoints(result, unsupported, checkpoint)
                    : modelToolContent(result, unsupported);
                native = { type: 'tool-result', id: result.call_id, name, result: toolResult(result, blocks) };
            } else unsupported('Unsupported canonical model content: ' + Object.keys(payload).join(','));
            const extra = nativeExtras(message, index, native.type);
            // nativeExtras owns its filtered object; canonical fields still win on overlap.
            if (extra !== undefined) native = Object.assign(extra, native);
            if (content === undefined) content = native;
            else if (Array.isArray(content)) content.push(native);
            else content = [content, native];
        }
        if (content === undefined && omittedAssistantPart) continue;
        const header = message.metadata?.opencode_native?.header;
        messages.push({ id: message.id, role, content: content ?? [],
            ...(header?.providerMetadata ? { providerMetadata: header.providerMetadata } : {}),
            ...(header?.metadata ? { metadata: header.metadata } : {}),
            ...(header?.native ? { native: header.native } : {}),
        });
    }
    const generation = {};
    if (request.limits.max_output_tokens != null) generation.maxTokens = request.limits.max_output_tokens;
    if (request.sampling.temperature != null) generation.temperature = request.sampling.temperature;
    if (request.sampling.top_p != null) generation.topP = request.sampling.top_p;
    signal?.throwIfAborted();
    return LLM.request({
        model,
        ...(headers ? { http: { headers } } : {}),
        system: request.instructions.map(instruction => ({ type: 'text', text: instruction.text })),
        messages, tools: request.tools.map(toolDefinition),
        toolChoice: request.tool_choice === 'None' ? 'none' : 'auto',
        ...(Object.keys(generation).length ? { generation } : {}),
        cache: request.cache.cache_instructions || request.cache.cache_context ? {
            tools: request.cache.cache_instructions, system: request.cache.cache_instructions,
            ...(request.cache.cache_context ? { messages: { tail: 1 } } : {}),
        } : 'none',
        ...(request.cache.routing_key != null ? { promptCacheKey: request.cache.routing_key } : {}),
    });
}
