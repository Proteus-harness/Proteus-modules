import assert from "node:assert/strict";

export function checkpointedRead() {
    let tracked = [];
    return {
        checkpoint({ tool_results }, check) {
            tracked = tool_results;
            check?.(tracked);
            return { revision: null };
        },
        execute({ call }, check) {
            assert.equal(tracked[0].execution_call.id, call.id);
            check?.(call);
            return { call_id: call.id, ok: true, output: "test result", error: null, content: [], metadata: null };
        },
    };
}
