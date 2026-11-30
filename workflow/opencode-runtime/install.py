#!/usr/bin/env python3
"""Install the pinned OpenCode adapters into an existing Proteus prefix."""
import argparse
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import subprocess

# Load shared code from this installer's checkout, not the caller's data path.
_manifest_spec = importlib.util.spec_from_file_location(
    "_proteus_package_manifest", Path(__file__).resolve().parents[2] / "package_manifest.py")
_package_manifest = importlib.util.module_from_spec(_manifest_spec)
_manifest_spec.loader.exec_module(_package_manifest)


def write_module_manifest(prefix, source=None):
    """Describe creation options without npm, network or runtime startup."""
    source = source or Path(__file__).resolve().parent
    prefix = prefix.resolve()
    binary = prefix / "bin/proteus-opencode-module"
    exports = json.loads((source / "module-exports.json").read_text())
    version = json.loads((source / "package.json").read_text())["version"]
    with binary.open("rb") as stream:
        digest = hashlib.file_digest(stream, "sha256").hexdigest()
    manifest = {"id": "opencode-runtime", "version": version,
                "command": ["bin/proteus-opencode-module"], "exports": exports,
                "sha256": digest,
                "model_connections": _package_manifest.model_connections(
                    source / "model-connections.json", exports)}
    destination = prefix / "share/modules/opencode-runtime/module.json"
    _package_manifest.atomic_json(manifest, destination)
    return destination


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, required=True)
    args = parser.parse_args()
    source = Path(__file__).resolve().parent
    subprocess.run(["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"], cwd=source, check=True)
    runtime = args.prefix.resolve() / "share/opencode-runtime"
    destination = runtime / "workflow/opencode-runtime"
    destination.mkdir(parents=True, exist_ok=True)
    for filename in ["package.json", "package-lock.json", "NOTICE", "LICENSE.upstream", "README.md", *[path.name for path in source.glob("*.mjs")]]:
        shutil.copy2(source / filename, destination / filename)
    shutil.copytree(source / "node_modules", destination / "node_modules", dirs_exist_ok=True)
    modules = source.parent.parent
    for relative in ["components/module-runtime-js", "components/model-runtime-js", "model/opencode-provider"]:
        source_dir = modules / relative
        for path in source_dir.rglob("*.mjs"):
            name = path.relative_to(source_dir)
            if "tests" in name.parts:
                continue
            target = runtime / relative / name
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(path, target)
    seed_relative = Path("model/opencode-provider/catalog-seeds")
    seeds = runtime / seed_relative
    seeds.mkdir(parents=True, exist_ok=True)
    for provider in ("opencode-go", "opencode"):
        filename = f"{provider}.a177c5468699a3ce48b27bc417847a0804af1564.json"
        shutil.copy2(modules / seed_relative / filename, seeds / filename)
    binary = args.prefix.resolve() / "bin/proteus-opencode-module"
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text('''#!/usr/bin/env python3
import os
prefix = os.path.dirname(os.path.dirname(os.path.realpath(__file__, strict=True)))
root = os.path.join(prefix, "share/opencode-runtime/workflow/opencode-runtime")
os.execv(os.path.join(root, "node_modules/node-linux-x64/bin/node"),
         ["node", os.path.join(root, "worker.mjs")])
''')
    binary.chmod(0o755)
    write_module_manifest(args.prefix, source)
    print(binary)


if __name__ == "__main__":
    main()
