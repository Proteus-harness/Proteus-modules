// The DTOs and host method are shared; each workflow owns when it emits them.
const emit = (hostCall, event) => hostCall("host.events.emit", { event });

export const taskReceived = (hostCall, task) => emit(hostCall, { TaskReceived: { task } });
export const contextBuilt = (hostCall, context) => emit(hostCall, {
    ContextBuilt: { chunks: context.chunks.length, token_estimate: context.token_estimate },
});
export const modelResponseReceived = (hostCall, finish_reason) =>
    emit(hostCall, { ModelResponseReceived: { finish_reason } });
export const turnFinished = (hostCall, output) => emit(hostCall, { TurnFinished: { output } });
