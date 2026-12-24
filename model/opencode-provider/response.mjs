import { savedPart } from './part-fields.mjs';
import { randomUUID } from 'node:crypto';
import { canonicalTokenUsage } from '../../components/model-runtime-js/token-usage.mjs';
import { hasVisibleText, reasoningDelta, textDelta } from '../../components/model-runtime-js/visible-delta.mjs';
import { assistantMessage, ModelParts } from '../../components/module-runtime-js/canonical.mjs';

// Native starts count before validation; other events must produce output first.
const streamStarts = new Map([
    ['text-start', 'text'], ['text-delta', 'text'],
    ['reasoning-start', 'reasoning'], ['reasoning-delta', 'reasoning'],
    ['tool-input-start', 'tool'], ['tool-call', 'tool'],
]);

import { canonicalFinish } from '../../components/model-runtime-js/opencode/finish.mjs';

import { decodedFunctionCall } from '../../components/model-runtime-js/tool-call.mjs';

function malformed(message, code = 'OPENCODE_MALFORMED_OUTPUT') {
    const error = new Error(message);
    error.code = code;
    return error;
}

function optionalTokenCount(value) {
    if (value === undefined) return null;
    if (!Number.isInteger(value) || value < 0 || value > 0xffff_ffff)
        throw malformed('Invalid native model token count');
    return value;
}

function canonicalUsage(usage) {
    if (!usage) return null;
    // Validate optional counters even when the required pair is incomplete.
    const input = optionalTokenCount(usage.inputTokens);
    const output = optionalTokenCount(usage.outputTokens);
    const cacheRead = optionalTokenCount(usage.cacheReadInputTokens);
    const cacheWrite = optionalTokenCount(usage.cacheWriteInputTokens);
    const reasoning = optionalTokenCount(usage.reasoningTokens);
    if (input === null || output === null) return null;
    return canonicalTokenUsage(input, output, cacheRead, cacheWrite, reasoning);
}

function isJson(value, seen = new Set()) {
    if (value === null || typeof value === 'string' || typeof value === 'boolean') return true;
    if (typeof value === 'number') return Number.isFinite(value);
    if (typeof value !== 'object' || seen.has(value)) return false;
    seen.add(value);
    const valid = (Array.isArray(value) || Object.getPrototypeOf(value) === Object.prototype || Object.getPrototypeOf(value) === null)
        && Object.values(value).every(item => isJson(item, seen));
    seen.delete(value);
    return valid;
}

// Unlike LLMResponse.reduce, keep one mutable content copy and no event log.
// Provider metadata is retained separately from visible text and tool inputs.
const terminalOnly = Symbol();
const acceptedWithoutFrames = Symbol();

export class NativeResponseCollector {
    #seenText = false;
    #seenReasoning = false;
    #lastBlock;

    constructor(messageId) {
        this.messageId = messageId;
        this.started = false;
        this.blocks = new Map();
        this.usage = undefined;
        this.providerMetadata = undefined;
        this.response = undefined;
        this.failure = undefined;
    }

    block(event, type) {
        if (typeof event.id !== 'string' || !event.id) throw malformed('Native content block lacks an id');
        let block = this.#lastBlock;
        if (!block || block.type !== type || block.id !== event.id) {
            const key = `${type}:${event.id}`;
            block = this.blocks.get(key);
            if (!block) {
                block = { type, id: event.id, text: '', partId: randomUUID() };
                this.blocks.set(key, block);
            }
            this.#lastBlock = block;
        }
        if (event.providerMetadata !== undefined) block.providerMetadata = event.providerMetadata;
        return block;
    }

    text(event, type, projectDelta) {
        const block = this.block(event, type);
        if (block.ended) throw malformed('Native content continued after its end');
        const ended = event.type.endsWith('-end');
        if (!ended && !event.type.endsWith('-delta')) {
            if (block.started) throw malformed('Duplicate native content start');
            block.started = true;
            return [];
        }
        const suffix = event.text;
        if (suffix !== undefined && typeof suffix !== 'string') throw malformed('Native text must be a string');
        const previous = block.text;
        if (suffix !== undefined) block.text = ended ? suffix : previous + suffix;
        if (ended) block.ended = true;
        // Visibility advances even when the caller suppresses this delta.
        let delta;
        if (!block.visible) {
            if (!suffix || !hasVisibleText(suffix)) return [];
            const seen = type === 'text' ? this.#seenText : this.#seenReasoning;
            if (type === 'text') this.#seenText = true;
            else this.#seenReasoning = true;
            block.visible = true;
            if (projectDelta) delta = seen ? '\n' + block.text : block.text;
        } else if (projectDelta && suffix) {
            // An authoritative correction belongs to MessageCompleted, not a second delta.
            if (!ended) delta = suffix;
            else if (suffix.length > previous.length && suffix.startsWith(previous)) delta = suffix.slice(previous.length);
        }
        if (!delta) return [];
        return type === 'text'
            ? [textDelta(this.messageId, delta)]
            : [reasoningDelta(this.messageId, delta)];
    }

    tool(event, mode = undefined) {
        if (event.providerExecuted) throw malformed('Provider-executed tools are unsupported by this model slot');
        const block = this.block(event, 'tool-call');
        if (typeof event.name !== 'string' || !event.name || (block.name !== undefined && block.name !== event.name))
            throw malformed('Native tool name changed or is missing');
        if (block.call) throw malformed('Native tool call continued after completion');
        block.name = event.name;
        if (event.namespace !== undefined) block.namespace = event.namespace;
        if (event.providerExecuted !== undefined) block.providerExecuted = event.providerExecuted;
        if (event.type === 'tool-input-start') {
            if (block.started) throw malformed('Duplicate native tool input start');
            block.started = true;
            if (mode === terminalOnly) return acceptedWithoutFrames;
            return [{ ToolCallDelta: { call_id: event.id, name: event.name, args_delta: '' } }];
        }
        if (event.type === 'tool-input-delta') {
            if (block.inputEnded || typeof event.text !== 'string') throw malformed('Invalid native tool input delta');
            if (mode === terminalOnly) return acceptedWithoutFrames;
            return [{ ToolCallDelta: { call_id: event.id, name: event.name, args_delta: event.text } }];
        }
        if (event.type === 'tool-input-end') { block.inputEnded = true; return []; }
        if (!isJson(event.input)) throw malformed('Native tool input is not JSON');
        block.call = decodedFunctionCall(event.id, event.name, event.input);
        delete block.text;
        if (mode === terminalOnly) return acceptedWithoutFrames;
        return [{ ToolCallFinished: { call: block.call } }];
    }

    #releaseAssembly() {
        this.blocks.clear();
        this.#lastBlock = undefined;
        this.usage = undefined;
        this.providerMetadata = undefined;
    }

    #fail(error) {
        this.failure = error;
        // A rejected event or premature EOF ends assembly immediately, even
        // if upstream retains the callback while unwinding.
        this.#releaseAssembly();
        return error;
    }

    acceptFinal(event) {
        this.accept(event, false, terminalOnly);
    }

    accept(event, stream, mode = undefined) {
        const entered = event.type;
        if (!this.started && streamStarts.has(entered)) this.started = true;
        const projectTextDeltas = stream || !this.started;
        if (this.failure) throw this.failure;
        if (this.response) throw malformed('Native events continued after finish');
        let events;
        try {
            const type = event.type;
            const start = streamStarts.get(type);
            if (start === 'text' || type === 'text-end') events = this.text(event, 'text', projectTextDeltas);
            else if (start === 'reasoning' || type === 'reasoning-end') events = this.text(event, 'reasoning', projectTextDeltas);
            else if (type === 'provider-error' || type === 'error') {
                const error = malformed('Native model provider reported an error', 'OPENCODE_PROVIDER_ERROR');
                error.classification = event.classification;
                throw error;
            } else if (type === 'tool-input-error') throw malformed('Native model tool input could not be decoded');
            else if (start === 'tool' || type === 'tool-input-delta' || type === 'tool-input-end') events = this.tool(event, mode);
            else if (type === 'step-start') return [];
            else if (type === 'step-finish' || type === 'finish') {
                if (event.usage !== undefined) this.usage = event.usage;
                if (event.providerMetadata !== undefined) this.providerMetadata = event.providerMetadata;
                if (type === 'step-finish') return [];
                this.response = this.buildResponse(event.reason);
                // Only canonical counters and selected native metadata belong to the
                // finished response; do not retain the raw event usage object.
                this.#releaseAssembly();
                if (mode === terminalOnly) {
                    this.started = true;
                    return acceptedWithoutFrames;
                }
                events = [];
                if (this.response.usage) events.push({ Usage: { usage: this.response.usage } });
                events.push({ MessageCompleted: { message: this.response.messages[0] } });
                events.push({ Done: { finish_reason: this.response.finish_reason } });
            } else throw malformed('Unsupported native model output: ' + type);
        } catch (error) {
            throw this.#fail(error);
        }
        if (events === acceptedWithoutFrames || events.length) this.started = true;
        return events;
    }

    buildResponse(reason) {
        const finish_reason = canonicalFinish(reason?.normalized);
        if (!finish_reason) throw malformed('Native model has no valid finish reason');
        const content = new ModelParts();
        // Map preserves first appearance even when later deltas revisit a block.
        for (const block of this.blocks.values()) {
            let payload;
            if (block.type === 'text') payload = { Text: { text: block.text } };
            else if (block.type === 'reasoning') payload = { Reasoning: { text: block.text, signature: null } };
            else {
                if (!block.call) throw malformed('Native model finished with incomplete tool input');
                payload = { ToolCall: { call: block.call } };
            }
            const extra = savedPart(block);
            content.push(block.partId, payload, extra);
        }
        const end_turn = finish_reason === 'Stop' ? true : finish_reason === 'ToolCalls' ? false : null;
        if (end_turn !== null && end_turn !== (content.calls.length === 0))
            throw malformed('Native finish reason does not match tool calls');
        return { messages: [assistantMessage(this.messageId, content.parts, { opencode_native: { parts: content.native } })],
            tool_calls: content.calls, finish_reason, usage: canonicalUsage(this.usage), end_turn,
            provider_metadata: { finish_reason: reason,
                ...(this.providerMetadata !== undefined ? { providerMetadata: this.providerMetadata } : {}),
                ...(this.usage?.providerMetadata !== undefined ? { usage: this.usage.providerMetadata } : {}),
            } };
    }

    // A transport or host callback can fail after the terminal was built.
    get completedMessages() { return this.response?.messages ?? []; }

    closeIncomplete() {
        if (!this.response && !this.failure)
            this.#fail(malformed('Native model stream ended before finish', 'OPENCODE_PREMATURE_EOF'));
    }

    finish() {
        this.closeIncomplete();
        if (this.failure) throw this.failure;
        return this.response;
    }
}
