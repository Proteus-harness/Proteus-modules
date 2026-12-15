import { canonical } from "../../components/module-runtime-js/canonical.mjs";

export const message = (role, text) => canonical(role, { Text: { text } }, role === "User" ? "user" : "model");

const response = (message, tool_calls, finish_reason, input_tokens, output_tokens) => ({
    messages: [message],
    tool_calls,
    finish_reason,
    usage: { input_tokens, output_tokens },
});

export const reply = (text, inputTokens = 100, outputTokens = 8) =>
    response(message("Assistant", text), [], "Stop", inputTokens, outputTokens);

export const toolReply = (call, inputTokens = 100, outputTokens = 8) =>
    response(canonical("Assistant", { ToolCall: { call } }, "model"), [call], "ToolCalls", inputTokens, outputTokens);
