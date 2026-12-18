// The DTOs and host method are shared; each workflow owns when it emits them.
const emit = (hostCall, event) => hostCall("host.events.emit", { event });

export async function buildContext(hostCall, task) {
    await emit(hostCall, { TaskReceived: { task } });
    const context = await hostCall("host.context.build", { task });
    await emit(hostCall, { ContextBuilt: {
        chunks: context.chunks.length, token_estimate: context.token_estimate,
    } });
    return context;
}

export const modelResponseReceived = (hostCall, finish_reason) =>
    emit(hostCall, { ModelResponseReceived: { finish_reason } });
export const turnFinished = (hostCall, output) => emit(hostCall, { TurnFinished: { output } });
