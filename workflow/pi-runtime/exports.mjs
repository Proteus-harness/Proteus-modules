import { workflow } from "./loop.mjs";
import { preparation } from "./compaction.mjs";
import { context } from "./context.mjs";

import { bind } from "./binding.mjs";

// The direct API stays synchronous, including validation and method errors.
const direct = { workflow, context, preparation };

export function createExport(binding) {
    return bind(binding, direct);
}
