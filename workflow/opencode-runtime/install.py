#!/usr/bin/env python3
"""Install the pinned OpenCode adapters into an existing Proteus prefix."""
import argparse
import importlib.util
import json
from pathlib import Path
from runpy import run_path

# Load shared code from this installer's checkout, not the caller's data path.
_manifest_spec = importlib.util.spec_from_file_location(
    "_proteus_package_manifest", Path(__file__).resolve().parents[2] / "package_manifest.py")
_package_manifest = importlib.util.module_from_spec(_manifest_spec)
_manifest_spec.loader.exec_module(_package_manifest)


def _read_module_metadata(source):
    exports = json.loads((source / "module-exports.json").read_text(encoding="utf-8"))
    version = json.loads((source / "package.json").read_text(encoding="utf-8"))["version"]
    connections = _package_manifest.model_connections(source / "model-connections.json", exports)
    return version, exports, connections


def _publish_module_manifest(prefix, metadata):
    version, exports, connections = metadata
    prefix = prefix.resolve()
    binary = prefix / "bin/proteus-opencode-module"
    digest = _package_manifest.file_sha256(binary)
    manifest = _package_manifest.installed_manifest(
        "opencode-runtime", version, binary.name, exports, digest, connections=connections)
    destination = prefix / "share/modules/opencode-runtime/module.json"
    _package_manifest.atomic_json(manifest, destination)
    return destination


def write_module_manifest(prefix, source=None):
    """Describe creation options without npm, network or runtime startup."""
    source = source or Path(__file__).resolve().parent
    return _publish_module_manifest(prefix, _read_module_metadata(source))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", type=Path, required=True)
    args = parser.parse_args()
    source = Path(__file__).resolve().parent
    # Refuse incompatible creation options before npm or any live file copies.
    # Reuse this validated metadata after the corresponding launcher is installed.
    metadata = _read_module_metadata(source)
    modules = source.parents[1]
    runtime = run_path(str(modules / "components/module-runtime-js/_install.py"))
    runtime["prepare_dependencies"](source)
    prefix = args.prefix.resolve()
    files = ("package.json", "package-lock.json", "NOTICE", "LICENSE.upstream", "README.md")
    seeds = [f"{provider}.a177c5468699a3ce48b27bc417847a0804af1564.json"
             for provider in ("opencode-go", "opencode")]
    binary = runtime["install_runtime"](
        source, prefix, "opencode", "workflow/opencode-runtime",
        files=files, scripts=True,
        components=("components/module-runtime-js", "components/model-runtime-js", "model/opencode-provider"),
        recursive=True,
        extra=[("model/opencode-provider/catalog-seeds", seeds)],
        launcher='''#!/usr/bin/env python3
import os
prefix = os.path.dirname(os.path.dirname(os.path.realpath(__file__, strict=True)))
root = os.path.join(prefix, "share/opencode-runtime/workflow/opencode-runtime")
os.execv(os.path.join(root, "node_modules/node-linux-x64/bin/node"),
         ["node", os.path.join(root, "worker.mjs")])
'''
    )
    _publish_module_manifest(prefix, metadata)
    print(binary)


if __name__ == "__main__":
    main()
