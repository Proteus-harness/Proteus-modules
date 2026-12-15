import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdir, writeFile } from "node:fs/promises";
import { nativeInitialContext } from "../context.mjs";
import { nativeLocation } from "../location.mjs";
import { projectFixture } from "./workspace-fixture.mjs";

const fixture = await projectFixture("context");

test("actual native instruction plugin loads project AGENTS only and native date/env", async t => {
    const cwd = await fixture(t);
    await writeFile(`${cwd}/AGENTS.md`, "Use project rules.\n");
    await writeFile(`${cwd}/CLAUDE.md`, "must not be loaded by vanilla discovery\n");
    const output = await nativeInitialContext(cwd);
    assert.match(output.text, /^Today's date: /);
    assert.ok(output.text.includes(`  Working directory: ${cwd}`));
    assert.ok(output.text.includes("Is directory a git repo: yes"));
    assert.ok(output.text.endsWith(`Instructions from: ${cwd}/AGENTS.md\nUse project rules.\n`));
    assert.ok(!output.text.includes("must not be loaded"));
    assert.deepEqual(output.values["core/instructions"], [{ path:`${cwd}/AGENTS.md`, content:"Use project rules.\n" }]);
});

test("native project root discovery and instruction order use root to current directory", async t => {
    const root = await fixture(t, "nested");
    const cwd = `${root}/subdir`;
    await mkdir(cwd);
    await writeFile(`${root}/AGENTS.md`, "root-rule");
    await writeFile(`${cwd}/AGENTS.md`, "nested-rule");
    assert.equal((await nativeLocation(cwd)).project.directory, root);
    const output = await nativeInitialContext(cwd);
    const paths = output.values["core/instructions"].map(file => file.path);
    // The native discovery plugin emits cwd first, then walks ancestors.
    assert.deepEqual(paths, [`${cwd}/AGENTS.md`,`${root}/AGENTS.md`]);
    assert.ok(output.text.includes(`Workspace root folder: ${root}`));
});
