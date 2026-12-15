export {
    convertToLlm,
    createCompactionSummaryMessage,
} from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/messages.js";
export {
    prepareCompaction,
    compact,
    shouldCompact,
    estimateContextTokens,
    DEFAULT_COMPACTION_SETTINGS,
} from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/compaction/compaction.js";
import { OPENAI_CODEX_MODELS } from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/providers/openai-codex.models.js";
import { OPENCODE_GO_MODELS } from "../../tool/pi-tools/node_modules/@earendil-works/pi-ai/dist/providers/opencode-go.models.js";

import { catalogsByProvider, defaultCatalog } from "./catalogs.mjs";

const catalogs = catalogsByProvider(OPENAI_CODEX_MODELS, OPENCODE_GO_MODELS);

// Loop limits and compaction must use the explicitly bound provider catalog.
// Export ID and model name never select or substitute a runtime provider.
export function resolveModel(ref, catalogProvider = defaultCatalog) {
    const model = catalogs[catalogProvider]?.[ref?.model];
    if (!model) throw new Error("Requested model absent from selected Pi provider catalog: " + catalogProvider + "/" + ref?.model);
    return model;
}
