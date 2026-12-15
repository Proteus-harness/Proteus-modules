import { homedir } from "node:os";
import { join } from "node:path";
import { Global } from "@opencode/util/global";

export function nativeGlobal(_cwd) {
    const root = process.env.PROTEUS_OPENCODE_RUNTIME_DIR ?? join(
        process.env.XDG_STATE_HOME ?? join(homedir(), ".local/state"), "proteus/opencode-runtime",
    );
    return Global.make(Object.fromEntries(["data", "cache", "config", "state", "tmp", "bin", "log", "repos"].map(name => [name, join(root, name)])));
}
