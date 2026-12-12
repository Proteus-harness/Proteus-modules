#!/usr/bin/env python3
"""Test implementations against their pinned harness dependency."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parent.parent


REFERENCE_MODULE = "proteus-reference-module"
MODEL_PACK = "model-pack"
# These packages invoke fixtures from the pinned Core source checkout.
CORE_SOURCE_FIXTURES = {MODEL_PACK, "rg-search", REFERENCE_MODULE}


def explicit_packages(args):
    """Read plain Cargo package IDs and flag selections that still need metadata."""
    selectors = {"--workspace", "--all", "--exclude", "--manifest-path"}
    packages = set()
    broad = False
    cargo_args = iter(args)
    for arg in cargo_args:
        if arg.split("=", 1)[0] in selectors:
            broad = True
            continue
        if arg in ("-p", "--package"):
            package = next(cargo_args, "")
        elif arg.startswith("--package="):
            package = arg.split("=", 1)[1]
        elif arg.startswith("-p"):
            package = arg[2:]
        else:
            continue
        if not re.fullmatch(r"[a-zA-Z0-9_][a-zA-Z0-9_-]*", package):
            broad = True
            continue
        packages.add(package)
    return packages, broad


def reference_own_fixture_target(cargo_args):
    """Recognize a sole Reference target whose fixture requirements we know."""
    need_package = True
    targets = {"patch_transaction", "model_exports", "context_preparation_interop",
               "project_check_workflow"}
    target = None
    targets.add("conformance")
    flags = {"--locked", "--offline", "--frozen", "--release", "-r",
             "--no-fail-fast", "-q", "--quiet", "-v", "-vv", "--verbose"}
    args = iter(cargo_args)
    for arg in args:
        if arg in ("-p", "--package"):
            arg = "--package=" + next(args, "")
        elif arg.startswith("-p"):
            arg = "--package=" + arg[2:]
        elif arg in ("--test", "--bin"):
            arg += "=" + next(args, "")
        if arg in flags:
            continue
        option, _, value = arg.partition("=")
        if arg == f"--package={REFERENCE_MODULE}" and need_package:
            need_package = False
        elif target is None and (
            (option == "--test" and value in targets)
            or (option == "--bin" and value == REFERENCE_MODULE)
        ):
            target = value
        else:
            return None
    return None if need_package else target


def pinned_harness_root(env, *, plain_full):
    """Keep the root path, not Cargo's dependency graph, while running fixtures and tests."""
    command = ["cargo", "metadata", "--locked", "--format-version=1"]
    # The pinned Core dependency is unconditional. Limit only a plain host run.
    if plain_full and "CARGO_BUILD_TARGET" not in env:
        command += ["--filter-platform", "host-tuple"]
    metadata = json.loads(subprocess.check_output(command, cwd=ROOT, env=env, text=True))
    core = next(package for package in metadata["packages"] if package["name"] == "proteus-core")
    return Path(core["manifest_path"]).parents[2]


def main(args):
    if not args or args == ["--help"]:
        print("Usage: scripts/test.py full [Cargo options]\n       scripts/test.py -p PACKAGE [Cargo options]")
        return 0 if args else 2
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
    packages, broad = explicit_packages(cargo_args)
    command = ["cargo", "test"]
    if "--locked" not in cargo_args:
        command.append("--locked")
    command.extend(args)
    if packages and not broad and "--no-run" in cargo_args:
        # These fixtures are consumed by running tests, not by rustc.
        return subprocess.call(command, cwd=ROOT, env=env)
    reference_target = reference_own_fixture_target(cargo_args)
    auxiliary_overrides = (
        "PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_MODULE_ARTIFACTS",
        "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_HOOK_SDK_ROOT",
    )
    explicit_auxiliary = any(key in env for key in auxiliary_overrides)
    if reference_target == "patch_transaction" or (
        reference_target in ("model_exports", REFERENCE_MODULE) and not explicit_auxiliary
    ):
        # These targets need no independently prepared runtime fixtures.
        return subprocess.call(command, cwd=ROOT, env=env)
    # Both example-based targets need the pinned Core checkout. Only the
    # project check also needs the independent Storage executable.
    core_example = reference_target in {"context_preparation_interop", "project_check_workflow"} \
        and not explicit_auxiliary
    if reference_target == "conformance" and not explicit_auxiliary:
        # Wire conformance binds to Cargo's own Reference executable.
        return subprocess.call(command, cwd=ROOT, env=env)
    reference = (full or REFERENCE_MODULE in packages) and not core_example
    needs_storage = MODEL_PACK in packages or (core_example and reference_target == "project_check_workflow")
    if broad or not packages or packages & CORE_SOURCE_FIXTURES:
        harness = pinned_harness_root(env, plain_full=full and args == ["--workspace", "--no-fail-fast"])
        env["PROTEUS_TEST_HARNESS_ROOT"] = str(harness)
    if reference:
        binaries = json.loads(subprocess.check_output(
            [sys.executable, str(ROOT / "package.py"), "--profile", "dev", "--print-artifacts"],
            cwd=ROOT, env=env, text=True,
        ))
        env["PROTEUS_TEST_SESSION_STORAGE_MODULE"] = binaries["session-storage"]
        env["PROTEUS_TEST_MODULE_ARTIFACTS"] = str(ROOT / "dist/.artifacts/dev.json")
        # Installer integration tests use the real pinned dependency trees.
        # Fresh CI checkouts have no node_modules to copy into the fixture.
        for relative, options in (("tool/pi-tools", ["--omit=dev"]),
                                  ("workflow/opencode-runtime", [])):
            subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund", *options],
                           cwd=ROOT / relative, env=env, check=True)
        subprocess.run([sys.executable, "-m", "unittest", "discover", "-s", "tests",
                        "-p", "test_*.py"], cwd=ROOT, env=env, check=True)
        env["PROTEUS_HOOK_SDK_ROOT"] = str(harness / "examples/modules/hook-process")
        hook_tests = sorted((ROOT / "hook/claude-command-hooks/tests").glob("*.test.mjs"))
        subprocess.run(["node", "--test", *map(str, hook_tests)], cwd=ROOT, env=env, check=True)
    elif needs_storage and not env.get("PROTEUS_TEST_SESSION_STORAGE_MODULE"):
        binaries = json.loads(subprocess.check_output(
            [sys.executable, str(ROOT / "package.py"), "--profile", "dev",
             "--package", "session-storage", "--print-artifacts"],
            cwd=ROOT, env=env, text=True,
        ))
        env["PROTEUS_TEST_SESSION_STORAGE_MODULE"] = binaries["session-storage"]
    return subprocess.call(command, cwd=ROOT, env=env)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
