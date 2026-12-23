import { setTimeout as sleep } from "node:timers/promises";

// Only the ordinary sampling envelope is shared. Workflows select the model,
// prompt, tool surface and limits, then compute their own token estimate.
export function samplingInput(runtime, messages, tools, { model, instructions, toolCount, limits, reason }) {
    const request = {
        operation: "Complete",
        model,
        instructions,
        messages,
        tools,
        tool_choice: toolCount ? "Auto" : "None",
        response_format: "Text",
        sampling: { temperature: null, top_p: null },
        reasoning: runtime.reasoning,
        limits,
        cache: {
            cache_instructions: true,
            cache_context: true,
            routing_key: runtime.conversation?.session_id ?? null,
        },
        client_metadata: {},
        metadata: null,
    };
    return { messages, request, window_tokens: limits.max_input_tokens, token_estimate: null, reason };
}

/** Read one attempt. Only a response or the retry decision may leave this frame. */
async function attemptResponse(request, hostCall, signal, nextRetryDelay, retry) {
    signal.throwIfAborted();
    await hostCall("host.events.emit", { event: { ModelRequestPrepared: { model: request.model } } });
    signal.throwIfAborted();
    const cursor = await hostCall("host.model.stream.start", { request });
    for (;;) {
        signal.throwIfAborted();
        const item = await hostCall("host.model.stream.next", cursor);
        signal.throwIfAborted();
        if (item.type === "message_completed") continue;
        if (item.type === "response") return { response: item.response };
        if (item.type !== "error") throw new Error("Unknown model stream item " + item.type);

        const failure = item.failure;
        const kind = failure.kind;
        const retryable = kind === "stream_disconnected" || (kind != null && Object.hasOwn(kind, "retryable"));
        const delay = retryable ? await nextRetryDelay(failure, retry) : undefined;
        if (delay !== undefined) return { delay };
        const error = new Error(failure.message);
        error.modelFailure = failure;
        throw error;
    }
}

/**
 * Pi and OpenCode dispatch tools only after a terminal response. A failed
 * sampling attempt has made no tool effects; the request already includes
 * tool results from earlier accepted steps. Keep this retry inside sampling.
 * The owning workflow chooses the retry budget and delay.
 */
export async function receiveModelResponse(request, { hostCall, signal }, nextRetryDelay) {
    for (let retry = 1; ; retry++) {
        const result = await attemptResponse(request, hostCall, signal, nextRetryDelay, retry);
        if (Object.hasOwn(result, "response")) return result.response;
        // The completed attempt frame need not keep its cursor or failed payload alive.
        signal.throwIfAborted();
        await sleep(result.delay, undefined, { signal });
    }
}
