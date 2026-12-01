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
    boundary = args.index("--") if "--" in args else len(args)
    cargo_args = iter(args[:boundary])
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
    packages, broad = explicit_packages(args)
    reference = full or REFERENCE_MODULE in packages
    model = MODEL_PACK in packages
    if broad or not packages or packages & CORE_SOURCE_FIXTURES:
        metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--format-version=1"],
            cwd=ROOT, env=env, text=True,
        ))
        core = next(package for package in metadata["packages"] if package["name"] == "proteus-core")
        harness = Path(core["manifest_path"]).parents[2]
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
    elif model:
        if not env.get("PROTEUS_TEST_SESSION_STORAGE_MODULE"):
            binaries = json.loads(subprocess.check_output(
                [sys.executable, str(ROOT / "package.py"), "--profile", "dev",
                 "--package", "session-storage", "--print-artifacts"],
                cwd=ROOT, env=env, text=True,
            ))
            env["PROTEUS_TEST_SESSION_STORAGE_MODULE"] = binaries["session-storage"]
    return subprocess.call(["cargo", "test", "--locked", *args], cwd=ROOT, env=env)


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
