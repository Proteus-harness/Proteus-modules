#!/usr/bin/env python3
"""Test implementations against their pinned harness dependency."""
from functools import cache
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent


REFERENCE_MODULE = "proteus-reference-module"
MODEL_PACK = "model-pack"
# The keys we prepare are also the overrides that require a full reference run.
HARNESS = "PROTEUS_TEST_HARNESS_ROOT"
STORAGE = "PROTEUS_TEST_SESSION_STORAGE_MODULE"
ARTIFACTS = "PROTEUS_TEST_MODULE_ARTIFACTS"
HOOK_SDK = "PROTEUS_HOOK_SDK_ROOT"
ALL_FIXTURES = (HARNESS, STORAGE, ARTIFACTS, HOOK_SDK)
# Cargo permits one -r alongside -q or repeated -v before -p. Options that
# take values (-F, -j, -m, -Z) own their suffix; it is not a package selector.
_SHORT_PACKAGE = re.compile(r"-(?:qr?|rq|v*(?:rv*)?)p")
_REFERENCE_FLAGS = {"--locked", "--offline", "--frozen", "--release", "-r",
                    "--no-fail-fast", "-q", "--quiet", "-v", "-vv", "--verbose"}
_REFERENCE_TARGETS = {
    f"--bin={REFERENCE_MODULE}": (),
    "--test=model_exports": (),
    "--test=conformance": (),
    "--test=codex_compaction": (),
    "--test=claude_command_hooks": (HARNESS, HOOK_SDK),
    "--test=context_preparation_interop": (HARNESS,),
    "--test=project_check_workflow": (HARNESS,),
    "--test=topology_journal": (HARNESS,),
}


def selects_member(spec, member, env):
    # Ask Cargo to resolve both selectors. Only one distinct root means the
    # requested version selects this workspace member, not a dependency.
    command = ["cargo", "tree", "--locked", "--offline", "--depth=0", "--prefix=none",
               "--format=member", "-p", member, "-p", spec]
    try:
        roots = subprocess.check_output(command, cwd=ROOT, env=env, stderr=subprocess.DEVNULL)
    except (OSError, subprocess.CalledProcessError):
        return False  # Keep the original plan; cargo test owns diagnostics.
    return roots.strip() == b"member"


def required_fixtures(args, env, *, full, workspace):
    """Select the fixture outputs once, without changing Cargo arguments."""
    selectors = {"--workspace", "--all", "--exclude", "--manifest-path"}
    local = not any(arg.partition("=")[0] == "--manifest-path" for arg in args)
    packages = set()
    broad = False
    selected = []
    tokens = iter(args)
    for arg in tokens:
        if short := _SHORT_PACKAGE.match(arg):
            suffix = arg[short.end():]
            arg = "--package=" + suffix.removeprefix("=") if suffix else "--package"
        if arg == "--package":
            arg += "=" + next(tokens, "")
        option, _, value = arg.partition("=")
        if option in selectors:
            broad = True
        elif option == "--package":
            if local and (spec := re.fullmatch(r"([\w-]+)[@:].+", value)):
                name = spec[1]
                _, members = workspace()
                if name in members and selects_member(value, members[name], env):
                    value = name
                    arg = "--package=" + name
            if re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_-]*", value):
                packages.add(value)
            else:
                broad = True

        # Track package scope even when a target consumes the same token.
        # An option following a bare --test/--bin is its value, not a free flag.
        if selected and selected[-1] in ("--test", "--bin"):
            selected[-1] += "=" + arg
        elif arg not in _REFERENCE_FLAGS:
            selected.append(arg)

    if packages and not broad and "--no-run" in args:
        return ()  # rustc does not use runtime fixtures.
    package = f"--package={REFERENCE_MODULE}"
    if not broad and packages == {REFERENCE_MODULE} and len(selected) == 2 and package in selected:
        selected.remove(package)
        if selected[0] == "--test=patch_transaction":
            return ()  # Independent even when fixture overrides are present.
        if not any(key in env for key in ALL_FIXTURES):
            return _REFERENCE_TARGETS.get(selected[0], ALL_FIXTURES)
    if full or REFERENCE_MODULE in packages:
        return ALL_FIXTURES
    if MODEL_PACK in packages:
        return (HARNESS,) if env.get(STORAGE) else (HARNESS, STORAGE)
    return (HARNESS,) if broad or not packages or "rg-search" in packages else ()


def pinned_workspace(env, *, plain_full):
    """Retain only the pinned root and workspace IDs, not the dependency graph."""
    command = ["cargo", "metadata", "--locked", "--format-version=1"]
    # The pinned Core dependency is unconditional. Limit only a plain host run.
    if plain_full and "CARGO_BUILD_TARGET" not in env:
        command += ["--filter-platform", "host-tuple"]
    metadata = json.loads(subprocess.check_output(command, cwd=ROOT, env=env, text=True))
    core = next(package for package in metadata["packages"] if package["name"] == "proteus-core")
    members = set(metadata.get("workspace_members") or ())
    by_name = {p["name"]: p["id"] for p in metadata["packages"] if p.get("id") in members}
    return Path(core["manifest_path"]).parents[2], by_name


def main(args):
    if not args or args == ["--help"]:
        print("Usage: scripts/test.py full [Cargo options]\n       scripts/test.py -p PACKAGE [Cargo options]")
        return 0 if args else 2
    plain_full = args == ["full"]
    full = args[0] == "full"
    if full:
        args = ["--workspace", "--no-fail-fast", *args[1:]]
    env = os.environ.copy()
    env.setdefault("CARGO_BUILD_JOBS", "2")
    env.setdefault("RUST_TEST_THREADS", "4")
    env.setdefault("PYTHONDONTWRITEBYTECODE", "1")
    for key in ("NO_PROXY", "no_proxy"):
        values = [value for value in env.get(key, "").split(",") if value]
        env[key] = ",".join(dict.fromkeys([*values, "localhost", "127.0.0.1", "::1"]))
    cargo_args = args[:args.index("--")] if "--" in args else args

    # Share one lookup per invocation, including version-qualified selections.
    @cache
    def workspace():
        return pinned_workspace(env, plain_full=plain_full)

    fixtures = required_fixtures(cargo_args, env, full=full, workspace=workspace)
    if HARNESS in fixtures:
        harness, _ = workspace()
        env[HARNESS] = str(harness)
    if STORAGE in fixtures:
        selection = [] if ARTIFACTS in fixtures else ["--package", "session-storage"]
        binaries = json.loads(subprocess.check_output(
            [sys.executable, str(ROOT / "package.py"), "--profile", "dev", *selection, "--print-artifacts"],
            cwd=ROOT, env=env, text=True,
        ))
        env[STORAGE] = binaries["session-storage"]
    if ARTIFACTS in fixtures:
        env[ARTIFACTS] = str(ROOT / "dist/.artifacts/dev.json")
        # Installer integration tests use the real pinned dependency trees.
        # Fresh CI checkouts have no node_modules to copy into the fixture.
        for relative, options in (("tool/pi-tools", ["--omit=dev"]),
                                  ("workflow/opencode-runtime", [])):
            subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund", *options],
                           cwd=ROOT / relative, env=env, check=True)
        subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests",
                        "-p", "test_*.py"], cwd=ROOT, env=env, check=True)
    if HOOK_SDK in fixtures:
        env[HOOK_SDK] = str(harness / "examples/modules/hook-process")
        hook_tests = sorted((ROOT / "hook/claude-command-hooks/tests").glob("*.test.mjs"))
        subprocess.run(["node", "--test", *map(str, hook_tests)], cwd=ROOT, env=env, check=True)

    lock = [] if "--locked" in cargo_args else ["--locked"]
    return subprocess.call(["cargo", "test", *lock, *args], cwd=ROOT, env=env)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
