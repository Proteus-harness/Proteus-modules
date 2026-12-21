import { piContextChunk } from "../../components/pi-runtime-js/prompt-chunk.mjs";
import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { DefaultResourceLoader, loadProjectContextFiles } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/resource-loader.js";
import { SettingsManager } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/core/settings-manager.js";
import { CONFIG_DIR_NAME } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/config.js";
import { resolvePath } from "../../tool/pi-tools/node_modules/@earendil-works/pi-coding-agent/dist/utils/paths.js";

export async function context(params, { signal } = {}) {
    signal?.throwIfAborted();
    const cwd = params.task.cwd;
    const agentDir = process.env.PI_CODING_AGENT_DIR ?? join(homedir(), ".pi", "agent");
    const promptDirs = [join(resolvePath(cwd), CONFIG_DIR_NAME), resolvePath(agentDir)];
    const hasPrompts = promptDirs.some(dir => ["SYSTEM.md", "APPEND_SYSTEM.md"].some(file => existsSync(join(dir, file))));
    let loader, files;
    if (hasPrompts) {
        // Keep native precedence, diagnostics and BOM stripping when a
        // prompt file is present. Packages and plugins are still disabled.
        loader = new DefaultResourceLoader({
            cwd, agentDir, settingsManager: SettingsManager.inMemory(),
            noExtensions: true,
            noSkills: true,
            noPromptTemplates: true,
            noThemes: true,
        });
        await loader.reload();
        files = loader.getAgentsFiles().agentsFiles;
    } else {
        // reload() also discovers package resources this export never uses.
        // The pinned native helper owns AGENTS precedence in both paths.
        files = loadProjectContextFiles({ cwd, agentDir });
    }
    signal?.throwIfAborted();
    const chunks = files.map(file => piContextChunk("project", file.path, file.content));
    if (loader) {
        const system = loader.getSystemPrompt();
        if (system !== undefined) chunks.push(piContextChunk("system", loader.getSystemPromptSource()?.path ?? null, system));
        const appendSources = loader.getAppendSystemPromptSources();
        for (const [index, content] of loader.getAppendSystemPrompt().entries())
            chunks.push(piContextChunk("append", appendSources[index]?.path ?? null, content));
    }
    return {
        result: {
            summary: null,
            token_estimate: null,
            chunks,
        },
    };
}
