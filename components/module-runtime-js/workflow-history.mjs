// Only workflow/v1 data. Each loop decides when a checkpoint replaces its history.
export function initialProgress(runtime) {
    return runtime.continuation?.history ?? { new_messages: [], history_replacement: null, compactions: [] };
}

export function checkpointInput(history, tool_results = [], preparation_target = null) {
    return { history, tool_results, preparation_target };
}

export function failedRun(error, progress) {
    const failure = {
        message: String(error?.message ?? error ?? "Workflow failed without an error reason"),
        history: progress.new_messages.length || progress.history_replacement ? progress : null,
        model_failure: error?.modelFailure ?? null,
    };
    return { status: "error", failure };
}
