import { piContextChunk } from "../../components/pi-runtime-js/prompt-chunk.mjs";
import { homedir } from "node:os";
import { join } from "node:path";
import { DefaultResourceLoader, SettingsManager } from "./sdk-context.mjs";

export async function context(params, { signal } = {}) {
    signal?.throwIfAborted();
    const loader = new DefaultResourceLoader({
        cwd: params.task.cwd,
        agentDir: process.env.PI_CODING_AGENT_DIR ?? join(homedir(), ".pi", "agent"),
        // This profile intentionally excludes native packages/extensions/settings.
        // The real loader still owns AGENTS and SYSTEM/APPEND_SYSTEM discovery,
        // precedence, BOM stripping and prompt-file resolution.
        settingsManager: SettingsManager.inMemory(),
        noExtensions: true,
        noSkills: true,
        noPromptTemplates: true,
        noThemes: true,
    });
    await loader.reload();
    signal?.throwIfAborted();
    const chunks = loader.getAgentsFiles().agentsFiles.map(file => piContextChunk("project", file.path, file.content));
    const system = loader.getSystemPrompt();
    if (system !== undefined) chunks.push(piContextChunk("system", loader.getSystemPromptSource()?.path ?? null, system));
    for (const [index, content] of loader.getAppendSystemPrompt().entries())
        chunks.push(piContextChunk("append", loader.getAppendSystemPromptSources()[index]?.path ?? null, content));
    return {
        result: {
            summary: null,
            token_estimate: null,
            chunks,
        },
    };
}
