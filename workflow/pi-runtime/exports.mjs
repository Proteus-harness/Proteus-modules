import { workflow } from "./loop.mjs";
import { preparation, preparationFromJsonLine } from "./compaction.mjs";
import { context } from "./context.mjs";

import { bind } from "./binding.mjs";

// The direct API stays synchronous, including validation and method errors.
const direct = { workflow, context, preparation };
const jsonLine = { workflow, context, preparation: preparationFromJsonLine };

export function createExport(binding) {
    return bind(binding, direct);
}

export function createJsonLineExport(binding) {
    return bind(binding, jsonLine);
}
