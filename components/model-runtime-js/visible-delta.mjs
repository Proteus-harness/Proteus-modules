// Common model/v1 display primitives. Providers own block and stream lifecycles.
export function hasVisibleText(text) {
    return /\P{White_Space}/u.test(text);
}

export function textDelta(message_id, text) {
    return { TextDelta: { message_id, phase: null, text } };
}

export function reasoningDelta(message_id, text) {
    return { ReasoningDelta: { message_id, text } };
}
