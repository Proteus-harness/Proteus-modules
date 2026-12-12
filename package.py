#!/usr/bin/env python3
"""Build and deliver independent backend processes, without Core or Desktop."""
import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import zipfile

ROOT = Path(__file__).resolve().parent

# The packager can also be loaded by absolute file path outside this checkout.
_manifest_spec = importlib.util.spec_from_file_location(
    "_proteus_package_manifest", ROOT / "package_manifest.py")
_package_manifest = importlib.util.module_from_spec(_manifest_spec)
_manifest_spec.loader.exec_module(_package_manifest)
Package = _package_manifest.Package
atomic_json = _package_manifest.atomic_json
model_connections = _package_manifest.model_connections
packages = _package_manifest.packages
package_index = _package_manifest.package_index
load_package = _package_manifest.load_package


def index_path(profile, root=ROOT):
    return root / "dist/.artifacts" / f"{profile}.json"


def file_sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def artifact_record(package, executable):
    return {"manifest": str(package.manifest), "executable": str(executable),
            "binary": package.binary, "exports": package.exports, "version": package.version,
            "sha256": file_sha256(executable)}


def cargo_lines(text):
    """Split LF-delimited Cargo JSON without splitting Unicode string data."""
    batch = 64 * 1024
    start = 0
    size = len(text)
    while start < size:
        limit = min(start + batch, size)
        end = text.rfind("\n", start, limit)
        if end != -1:
            for line in text[start:end].split("\n"):
                yield line.removesuffix("\r")
            start = end + 1
            continue
        # Oversized events still need only one complete-line copy.
        end = text.find("\n", limit)
        if end == -1:
            yield text[start:]
            return
        line_end = end - 1 if text[end - 1] == "\r" else end
        yield text[start:line_end]
        start = end + 1


def _collect_cargo_artifacts(stdout, selected, root, diagnostics):
    """Observe Cargo stdout without launching a build or publishing records."""
    manifests = {package.manifest: package for package in selected}
    binaries = {package.binary for package in selected}
    outputs = {package.identity: [] for package in selected}
    finished = []
    targets = set()
    invalid = False
    for line in cargo_lines(stdout):
        try:
            record = json.loads(line)
        except ValueError:
            print(line, file=diagnostics)
            invalid = True
            continue
        if not isinstance(record, dict):
            invalid = True
            continue
        reason = record.get("reason")
        if reason == "compiler-message":
            print(record["message"].get("rendered", ""), end="", file=diagnostics)
        elif reason == "build-finished":
            finished.append(record.get("success"))
        elif reason == "compiler-artifact":
            target = record.get("target", {})
            target_name = target.get("name", "")
            targets.add(target_name)
            manifest = record.get("manifest_path")
            if not isinstance(manifest, str):
                continue
            # Audit every target, but only a selected binary name can match.
            if isinstance(target_name, str) and target_name and target_name not in binaries:
                continue
            manifest = Path(manifest)
            package = manifests.get((root / manifest).resolve())
            if (package is not None and target.get("name") == package.binary
                    and target.get("kind") == ["bin"] and record.get("profile", {}).get("test") is False):
                executable = record.get("executable")
                if isinstance(executable, str) and executable:
                    outputs[package.identity].append((root / executable).resolve())
                else:
                    invalid = True
    return outputs, finished, targets, invalid


def build(selected, profile="release", target_dir=None, env=None, root=ROOT, *, digests=None):
    command = ["cargo", "build", "--locked", "--profile", profile,
               "--message-format=json-render-diagnostics"]
    for package in selected:
        command += ["-p", package.binary]
    command += ["--bin", selected[0].binary] if len(selected) == 1 else ["--bins"]
    if target_dir is not None:
        command += ["--target-dir", str(Path(target_dir).resolve())]
    print("+ " + " ".join(command), file=sys.stderr, flush=True)
    result = subprocess.run(command, cwd=root, env=env, stdout=subprocess.PIPE, text=True)
    outputs, finished, targets, invalid = _collect_cargo_artifacts(
        result.stdout, selected, root, sys.stderr)
    if result.returncode:
        raise subprocess.CalledProcessError(result.returncode, command, output=result.stdout)
    # Only a failed Cargo process needs the full transcript. Release it before hashing artifacts.
    del result
    if invalid or len(finished) != 1 or finished[0] is not True:
        raise SystemExit("Cargo did not report a successful module build")
    resolved = {}
    for identity, paths in outputs.items():
        if len(paths) != 1 or not paths[0].is_file():
            raise SystemExit(f"{identity}: expected one existing Cargo executable, received {paths}")
        resolved[identity] = paths[0]
    destination = index_path(profile, root)
    index = json.loads(destination.read_text()) if destination.exists() else {"packages": {}}
    index["last_build"] = {"selected": [package.identity for package in selected],
                           "artifact_targets": sorted(targets)}
    records = {package.identity: artifact_record(package, resolved[package.identity])
               for package in selected}
    index["packages"].update(records)
    atomic_json(index, destination)
    if digests is not None:
        digests.update({identity: record["sha256"] for identity, record in records.items()})
    return resolved


def reuse(selected, profile="release", root=ROOT, *, digests=None):
    """Verify recorded bytes and metadata, without checking source freshness."""
    path = index_path(profile, root)
    if not path.is_file():
        raise SystemExit(f"No recorded {profile} module artifacts; run package.py without --no-build")
    index = json.loads(path.read_text())["packages"]
    outputs = {}
    verified = {}
    for package in selected:
        record = index.get(package.identity, {})
        executable = Path(record.get("executable", ""))
        if (record.get("manifest") != str(package.manifest) or record.get("binary") != package.binary
                or not executable.is_absolute() or not executable.is_file()):
            raise SystemExit(f"No reusable artifact for {package.identity}; build that package first")
        digest = record.get("sha256")
        if not isinstance(digest, str) or len(digest) != 64:
            raise SystemExit(f"{package.identity}: recorded artifact has no valid SHA-256; "
                             "rebuild that package without --no-build")
        if record.get("version") != package.version or record.get("exports") != package.exports:
            raise SystemExit(f"{package.identity}: version or exports differ from the recorded build; "
                             "rebuild that package without --no-build")
        if file_sha256(executable) != digest:
            raise SystemExit(f"{package.identity}: recorded artifact bytes have changed; "
                             "rebuild that package without --no-build")
        outputs[package.identity] = executable
        verified[package.identity] = digest
    if digests is not None:
        digests.update(verified)
    return outputs


def provenance_files(root):
    """Look for shipped notices, without building paths for unrelated source files."""
    names = {"LICENSE", "NOTICE", "UPSTREAM.md", "PROVENANCE.md"}
    if not hasattr(Path, "walk"):
        yield from (path for path in root.rglob("*") if path.name in names)
        return
    for directory, _, files in root.walk():
        for name in files:
            if name in names:
                yield directory / name


def _stage_module(package, binary, destination, root, allocate, expected_sha256):
    """Prepare the same checked payload for a live install or an archive."""
    module = destination / "share/modules" / package.identity
    executable = destination / "bin" / package.binary
    metadata = module / "module.json"
    sources = {module / "licenses/LICENSE": root / "LICENSE"}
    # Preserve upstream provenance beside the exact implementation being shipped.
    for source in sorted(provenance_files(package.implementation)):
        if source.is_file():
            sources[module / "licenses" / source.relative_to(package.implementation)] = source
    sources[executable] = binary

    # A selected update must not follow an existing link into another package.
    for target in [*sources, metadata]:
        try:
            relative = target.relative_to(destination)
        except ValueError:
            raise SystemExit(f"Module output is outside the runtime root: {target}") from None
        if ".." in relative.parts:
            raise SystemExit(f"Module output is outside the runtime root: {target}")
        current = destination
        for part in relative.parts:
            current /= part
            if current.is_symlink():
                raise SystemExit(f"Module output must not use a symlink: {current}")
        if target.exists() and not target.is_file():
            raise SystemExit(f"Module output is not a regular file: {target}")

    staged = {}
    for target, source in sources.items():
        temporary = allocate(target)
        shutil.copy2(source, temporary)
        staged[target] = temporary
    # Hash the staged bytes consumed by the final install or ZIP.
    digest = file_sha256(staged[executable])
    if expected_sha256 is not None and digest != expected_sha256:
        raise SystemExit(f"{package.identity}: artifact changed before publication; "
                         "rebuild that package without --no-build")
    staged[metadata] = allocate(metadata)
    with staged[metadata].open("w") as stream:
        manifest = {"id": package.identity, "version": package.version,
                    "command": [f"bin/{package.binary}"], "exports": package.exports,
                    "sha256": digest}
        if package.model_connections:
            manifest["model_connections"] = package.model_connections
        json.dump(manifest, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
    return staged


def install(package, binary, destination, root=ROOT, *, expected_sha256=None):
    """Stage one module, then publish with rollback on caught failures."""
    destination = destination.resolve()
    temporaries = []
    retained = set()

    def temporary_for(target, purpose):
        target.parent.mkdir(parents=True, exist_ok=True)
        descriptor, name = tempfile.mkstemp(prefix=f".{target.name}.{purpose}-", dir=target.parent)
        temporary = Path(name)
        temporaries.append(temporary)
        os.close(descriptor)
        return temporary

    try:
        staged = _stage_module(
            package, binary, destination, root,
            lambda target: temporary_for(target, "stage"), expected_sha256,
        )

        # Complete every fallible copy/serialization before changing live files.
        backups = {}
        for target in staged:
            backup = temporary_for(target, "rollback") if target.exists() else None
            if backup is not None:
                shutil.copy2(target, backup)
            backups[target] = backup
        # Keep every recovery copy until all publication succeeds, including if
        # another interruption occurs while rolling back an earlier failure.
        retained.update(backup for backup in backups.values() if backup is not None)
        # This is exception rollback, not a cross-file crash transaction or lock.
        attempted = []
        try:
            for target, temporary in staged.items():
                attempted.append(target)
                os.replace(temporary, target)
        except BaseException as error:
            failed_backups = set()
            for target in reversed(attempted):
                backup = backups[target]
                try:
                    if backup is None:
                        target.unlink(missing_ok=True)
                    else:
                        os.replace(backup, target)
                except OSError as rollback_error:
                    if backup is not None:
                        failed_backups.add(backup)
                        recovery = f"previous file retained at {backup}"
                    else:
                        recovery = "new output could not be removed"
                    error.add_note(f"Rollback failed for {target}: {rollback_error}; {recovery}")
            # Once recovery has completed, only failed restores need their copy.
            # If recovery itself is interrupted, retain all remaining backups.
            retained.intersection_update(failed_backups)
            raise
        else:
            retained.clear()
    finally:
        for temporary in temporaries:
            if temporary not in retained:
                try:
                    temporary.unlink(missing_ok=True)
                except OSError as error:
                    print(f"Could not remove install temporary {temporary}: {error}", file=sys.stderr)


def archive(package, binary, output, root=ROOT, *, expected_sha256=None):
    with tempfile.TemporaryDirectory(prefix="proteus-module-package-") as directory:
        stage = Path(directory).resolve()

        def allocate(_target):
            with tempfile.NamedTemporaryFile(dir=stage, delete=False) as stream:
                return Path(stream.name)

        staged = _stage_module(package, binary, stage, root, allocate, expected_sha256)
        output.mkdir(parents=True, exist_ok=True)
        destination = output / f"{package.identity}.zip"
        descriptor, temporary = tempfile.mkstemp(prefix=f".{destination.name}.", dir=output)
        os.close(descriptor)
        try:
            with zipfile.ZipFile(temporary, "w", zipfile.ZIP_DEFLATED, compresslevel=5) as zipped:
                # ZIP stores local calendar time, not UTC. Normalize only disposable copies.
                stamp = time.mktime((2000, 1, 2, 12, 0, 0, 0, 0, -1))
                for target, path in sorted(staged.items()):
                    os.utime(path, (stamp, stamp))
                    zipped.write(path, target.relative_to(stage))
            os.replace(temporary, destination)
        finally:
            Path(temporary).unlink(missing_ok=True)
        return destination


def main(argv=None, *, root=ROOT):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", action="append", metavar="ID", help="select only this package (repeatable)")
    parser.add_argument("--profile", default="release", help="Cargo profile (default: release)")
    parser.add_argument("--target-dir", type=Path)
    parser.add_argument("--no-build", action="store_true", help="reuse verified artifacts without Cargo; no source freshness check")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--bundle", type=Path, help="install selected packages into a runtime root")
    modes.add_argument("--install", type=Path, help="update exactly one package in an existing runtime root")
    modes.add_argument("--print-artifacts", action="store_true", help="print selected binary paths as JSON; do not package")
    modes.add_argument("--output", type=Path, help="ZIP directory (default: dist)")
    args = parser.parse_args(argv)
    available = package_index(root)
    requested = args.package or list(available)
    if len(set(requested)) != len(requested) or any(name not in available for name in requested):
        parser.error("--package must name distinct known packages: " + ", ".join(available))
    if args.install and (not args.package or len(requested) != 1):
        parser.error("--install requires exactly one --package")
    selected = [load_package(name, available[name]) for name in requested]
    digests = {}
    outputs = (reuse(selected, args.profile, root=root, digests=digests) if args.no_build else
               build(selected, args.profile, args.target_dir, root=root, digests=digests))
    if args.print_artifacts:
        print(json.dumps({identity: str(path) for identity, path in outputs.items()}))
    elif args.bundle or args.install:
        for package in selected:
            install(package, outputs[package.identity], args.bundle or args.install,
                    root=root, expected_sha256=digests[package.identity])
    else:
        for package in selected:
            print(archive(package, outputs[package.identity], args.output or root / "dist",
                          root=root, expected_sha256=digests[package.identity]))


if __name__ == "__main__":
    try:
        main()
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.returncode)
