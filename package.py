#!/usr/bin/env python3
"""Build and deliver independent backend processes, without Core or Desktop."""
import argparse
from contextlib import contextmanager
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
from typing import NamedTuple
import zipfile

ROOT = Path(__file__).resolve().parent

# The packager can also be loaded by absolute file path outside this checkout.
_manifest_spec = importlib.util.spec_from_file_location(
    "_proteus_package_manifest", ROOT / "package_manifest.py")
_package_manifest = importlib.util.module_from_spec(_manifest_spec)
_manifest_spec.loader.exec_module(_package_manifest)
Package = _package_manifest.Package
atomic_json = _package_manifest.atomic_json
file_sha256 = _package_manifest.file_sha256
model_connections = _package_manifest.model_connections
package_index = _package_manifest.package_index
load_package = _package_manifest.load_package


class VerifiedArtifact(NamedTuple):
    """Expected bytes of a path; publication still verifies its staged copy."""
    path: Path
    sha256: str


def index_path(profile, root=ROOT):
    return root / "dist/.artifacts" / f"{profile}.json"


def _read_artifact_index(path):
    index = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(index, dict) or not isinstance(index.get("packages"), dict):
        raise ValueError("Invalid module artifact index")
    return index


@contextmanager
def _artifact_index_lock(destination):
    """Serialize receipt writers; closing the sidecar releases the OS lock."""
    destination.parent.mkdir(parents=True, exist_ok=True)
    # Keep the lock inode stable across atomic replacements and between builds.
    with destination.with_suffix(".lock").open("a+b") as stream:
        if os.name == "nt":
            import msvcrt
            stream.seek(0)
            msvcrt.locking(stream.fileno(), msvcrt.LK_LOCK, 1)
            try:
                yield
            finally:
                stream.seek(0)
                msvcrt.locking(stream.fileno(), msvcrt.LK_UNLCK, 1)
            return
        import fcntl
        fcntl.flock(stream.fileno(), fcntl.LOCK_EX)
        yield


def artifact_record(package, executable):
    return {"manifest": str(package.manifest), "executable": str(executable),
            "binary": package.binary, "exports": package.exports, "version": package.version,
            "sha256": file_sha256(executable)}


def _collect_cargo_artifacts(stdout, selected, root, diagnostics):
    """Observe Cargo stdout without launching a build or publishing records."""
    manifests = {package.manifest: package for package in selected}
    binaries = {package.binary for package in selected}
    outputs = {package.identity: [] for package in selected}
    finished = []
    targets = set()
    invalid = False
    for line in stdout:
        line = line.removesuffix("\n").removesuffix("\r")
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


def _build_artifacts(selected, profile="release", target_dir=None, env=None, root=ROOT):
    command = ["cargo", "build", "--locked", "--profile", profile,
               "--message-format=json-render-diagnostics"]
    for package in selected:
        command += ["-p", package.binary]
    command += ["--bin", selected[0].binary] if len(selected) == 1 else ["--bins"]
    if target_dir is not None:
        command += ["--target-dir", str(Path(target_dir).resolve())]
    print("+ " + " ".join(command), file=sys.stderr, flush=True)
    # Only the artifact observations outlive a successful build. Read the
    # pipe by line, rather than carrying Cargo's complete transcript in RAM.
    with subprocess.Popen(command, cwd=root, env=env, stdout=subprocess.PIPE,
                          encoding="utf-8") as process:
        try:
            outputs, finished, targets, invalid = _collect_cargo_artifacts(
                process.stdout, selected, root, sys.stderr)
            status = process.wait()
        except BaseException:
            # The output reader can stop before Cargo exits (for example on a
            # closed diagnostics pipe). Do not wait for an unobserved build.
            if process.poll() is None:
                process.terminate()
                try:
                    process.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait()
            raise
    if status:
        raise subprocess.CalledProcessError(status, command)
    if invalid or len(finished) != 1 or finished[0] is not True:
        raise SystemExit("Cargo did not report a successful module build")
    for identity, paths in outputs.items():
        if len(paths) != 1 or not paths[0].is_file():
            raise SystemExit(f"{identity}: expected one existing Cargo executable, received {paths}")
    destination = index_path(profile, root)
    records = {package.identity: artifact_record(package, outputs[package.identity][0])
               for package in selected}
    with _artifact_index_lock(destination):
        try:
            index = _read_artifact_index(destination)
        except FileNotFoundError:
            index = {"packages": {}}
        except ValueError:
            # There is no usable inventory to merge. Publish only observations
            # from this successful build, under the normal writer lock.
            index = {"packages": {}}
        index["last_build"] = {"selected": [package.identity for package in selected],
                               "artifact_targets": sorted(targets)}
        index["packages"].update(records)
        atomic_json(index, destination)
    return {identity: VerifiedArtifact(outputs[identity][0], record["sha256"])
            for identity, record in records.items()}


def _reuse_artifacts(selected, profile="release", root=ROOT, *, verify_source=True):
    """Check metadata, and check bytes here if no staged output will verify them."""
    path = index_path(profile, root)
    try:
        index = _read_artifact_index(path)["packages"]
    except FileNotFoundError:
        raise SystemExit(f"No recorded {profile} module artifacts; run package.py without --no-build") from None
    except ValueError:
        raise SystemExit(f"Invalid {profile} module artifact index; rebuild modules without --no-build") from None
    outputs = {}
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
        if verify_source and file_sha256(executable) != digest:
            raise SystemExit(f"{package.identity}: recorded artifact bytes have changed; "
                             "rebuild that package without --no-build")
        outputs[package.identity] = VerifiedArtifact(executable, digest)
    return outputs


def provenance_files(root):
    """Look for shipped notices, without building paths for unrelated source files."""
    names = {"LICENSE", "NOTICE", "UPSTREAM.md", "PROVENANCE.md"}
    # Python 3.11 has no Path.walk(); os.walk gives us the same filtered
    # enumeration on every supported interpreter. Do not follow directory links.
    for directory, _, files in os.walk(root):
        for name in files:
            if name in names:
                yield Path(directory) / name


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
    with staged[metadata].open("w", encoding="utf-8") as stream:
        manifest = _package_manifest.installed_manifest(
            package.identity, package.version, package.binary, package.exports, digest,
            connections=package.model_connections or None)
        _package_manifest.write_json(manifest, stream)
    return staged


def install(package, binary, destination, root=ROOT, *, expected_sha256=None):
    _publish_packages([(package, binary, expected_sha256)], destination, root)


def _publish_packages(artifacts, destination, root, *, archives=False):
    """All files or ZIPs in one request share the same publication boundary."""
    stage = _stage_archive if archives else _stage_module
    if not archives:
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
        staged = {}
        for package, binary, expected_sha256 in artifacts:
            files = stage(
                package, binary, destination, root,
                lambda target: temporary_for(target, "stage"), expected_sha256,
            )
            if conflict := staged.keys() & files.keys():
                raise SystemExit(f"Overlapping module outputs: {sorted(map(str, conflict))}")
            staged.update(files)

        # A single ZIP already has a single rename; it needs no recovery copy.
        if len(staged) == 1:
            (target, temporary), = staged.items()
            os.replace(temporary, target)
            return (target,)

        # Complete every fallible copy/serialization before changing live files.
        backups = {}
        for target in staged:
            backup = None
            if target.is_symlink():
                # A ZIP can replace a link. Retain the link, never its referent.
                backup = temporary_for(target, "rollback")
                backup.unlink()
                shutil.copy2(target, backup, follow_symlinks=False)
            elif target.exists():
                backup = temporary_for(target, "rollback")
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
            return tuple(staged)
    finally:
        for temporary in temporaries:
            if temporary not in retained:
                try:
                    temporary.unlink(missing_ok=True)
                except OSError as error:
                    print(f"Could not remove package temporary {temporary}: {error}", file=sys.stderr)


def archive(package, binary, output, root=ROOT, *, expected_sha256=None):
    path, = _publish_packages([(package, binary, expected_sha256)], output, root, archives=True)
    return path


def _stage_archive(package, binary, output, root, allocate, expected_sha256):
    with tempfile.TemporaryDirectory(prefix="proteus-module-package-") as directory:
        stage = Path(directory).resolve()

        def payload_file(_target):
            with tempfile.NamedTemporaryFile(dir=stage, delete=False) as stream:
                return Path(stream.name)

        staged = _stage_module(package, binary, stage, root, payload_file, expected_sha256)
        destination = output / f"{package.identity}.zip"
        if destination.parent != output:
            raise SystemExit(f"Expected a single ZIP filename for {package.identity}")
        temporary = allocate(destination)
        with (temporary.open("w+b") as stream,
              zipfile.ZipFile(stream, "w", zipfile.ZIP_DEFLATED, compresslevel=5) as zipped):
            # ZIP stores local calendar time, not UTC. Normalize only disposable copies.
            stamp = time.mktime((2000, 1, 2, 12, 0, 0, 0, 0, -1))
            for target, path in sorted(staged.items()):
                os.utime(path, (stamp, stamp))
                zipped.write(path, target.relative_to(stage))
        return {destination: temporary}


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
    # A published package always verifies the staged copy against this
    # receipt. A path printed for another consumer has no such copy.
    outputs = (_reuse_artifacts(selected, args.profile, root=root, verify_source=args.print_artifacts)
               if args.no_build else _build_artifacts(selected, args.profile, args.target_dir, root=root))
    if args.print_artifacts:
        print(json.dumps({identity: str(artifact.path) for identity, artifact in outputs.items()}))
        return
    artifacts = [(item, *outputs[item.identity]) for item in selected]
    destination = args.bundle or args.install
    for path in _publish_packages(artifacts, destination or args.output or root / "dist", root, archives=not destination):
        if not destination:
            print(path)


if __name__ == "__main__":
    # Cargo's decoded diagnostics can be localized even in a C build shell.
    sys.stderr.reconfigure(encoding="utf-8")
    try:
        main()
    except subprocess.CalledProcessError as error:
        raise SystemExit(error.returncode)
