import { mkdir, mkdtemp, rm } from "node:fs/promises";
import { resolve } from "node:path";

export async function projectFixture(suite, defaultPrefix = suite) {
    const base = resolve(`../../target/opencode-${suite}-fixtures`);
    process.env.PROTEUS_OPENCODE_RUNTIME_DIR = `${base}/runtime`;
    process.env.OPENCODE_TEST_HOME = base;
    await mkdir(base, { recursive: true });
    return async (t, prefix = defaultPrefix) => {
        const root = await mkdtemp(`${base}/${prefix}-`);
        t.after(() => rm(root, { recursive: true, force: true }));
        await mkdir(`${root}/.git`);
        return root;
    };
}
