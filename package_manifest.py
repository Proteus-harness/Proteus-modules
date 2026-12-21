"""Shared source-package metadata, validation and single-file publication."""
from contextlib import contextmanager
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import tempfile
import tomllib


@dataclass(frozen=True)
class Package:
    identity: str
    binary: str
    version: str
    manifest: Path
    implementation: Path
    exports: dict
    requirements: tuple[str, ...] = ()
    model_connections: tuple[dict, ...] = ()
    # Human-facing source catalog copy; not part of the installed manifest.
    description: str = ""


def model_connections(path, exports):
    """Author-owned creation presets; packages remain independent of providers."""
    if not path.is_file():
        return ()
    entries = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(entries, list):
        raise ValueError(f"Invalid model connection presets: {path}")
    identities = set()
    fields = {"id", "title", "description", "module_id", "module_config", "env_allowlist"}
    for entry in entries:
        if (not isinstance(entry, dict) or set(entry) - {"auth"} != fields
                or not all(isinstance(entry[key], str) and entry[key].strip()
                           for key in ("id", "title", "description", "module_id"))
                or any(entry[key] != entry[key].strip() or any(ord(char) < 32 or ord(char) == 127 for char in entry[key])
                       for key in ("id", "module_id"))
                or entry["id"] in identities or entry["module_id"] == "*"
                or not isinstance(entry["module_config"], dict)
                or not isinstance(entry["env_allowlist"], list)
                or not all(isinstance(name, str) and re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name)
                           for name in entry["env_allowlist"])):
            raise ValueError(f"Invalid model connection preset: {path}")
        auth = entry.get("auth")
        if auth is not None:
            if (not isinstance(auth, dict) or set(auth) != {"command", "credential_file_key"}
                    or not isinstance(auth["command"], list) or not 1 <= len(auth["command"]) <= 16
                    or not all(isinstance(arg, str) and arg and len(arg) <= 1024
                               and not any(ord(char) < 32 or ord(char) == 127 for char in arg)
                               for arg in auth["command"])
                    or not isinstance(auth["credential_file_key"], str)
                    or not auth["credential_file_key"]
                    or any(ord(char) < 32 or ord(char) == 127 for char in auth["credential_file_key"])):
                raise ValueError(f"Invalid model connection authentication: {path}")
        if not any(value in exports.get("model", []) for value in ("*", entry["module_id"])):
            raise ValueError(f"Model connection preset is not exported: {path}")
        identities.add(entry["id"])
    return tuple(entries)


def file_sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def installed_manifest(identity, version, binary, exports, digest, *, connections=None):
    return {"id": identity, "version": version, "command": [f"bin/{binary}"], "exports": exports, "sha256": digest,
            **({"model_connections": connections} if connections is not None else {})}


@contextmanager
def atomic_output(directory, destination, mode, *, encoding=None):
    """Publish one file only after both writing and closing it succeed."""
    directory.mkdir(parents=True, exist_ok=True)
    temporary = tempfile.NamedTemporaryFile(mode, encoding=encoding, prefix=f".{destination.name}.", dir=directory, delete=False)
    try:
        with temporary:
            yield temporary
        os.replace(temporary.name, destination)
    finally:
        Path(temporary.name).unlink(missing_ok=True)


def write_json(value, stream):
    """Write the package JSON representation to an already-owned stream."""
    json.dump(value, stream, ensure_ascii=False, indent=2)
    stream.write("\n")


def atomic_json(value, destination):
    with atomic_output(destination.parent, destination, "w", encoding="utf-8") as stream:
        write_json(value, stream)


def package_index(root):
    """Validate the workspace package identities without reading their payloads."""
    found = {}
    for exports in sorted((root / "components").glob("*/exports.json")):
        manifest = exports.with_name("Cargo.toml")
        spec = tomllib.loads(manifest.read_text(encoding="utf-8"))["package"]
        metadata = spec["metadata"]["proteus"]
        identity = metadata["id"]
        if identity in found:
            raise SystemExit(f"Duplicate module package: {identity}")
        requirements = metadata.get("requirements", [])
        if (not isinstance(requirements, list)
                or not all(isinstance(value, str) and value.strip() for value in requirements)):
            raise SystemExit(f"Invalid build requirements for module package: {identity}")
        description = spec.get("description")
        found[identity] = (manifest, spec["name"], spec["version"],
                           root / metadata["implementation"], tuple(dict.fromkeys(requirements)),
                           description.strip() if isinstance(description, str) else "")
    if not found:
        raise SystemExit(f"No module packages in {root}")
    return found


def load_package(identity, indexed):
    manifest, binary, version, implementation, requirements, description = indexed
    exports = json.loads(manifest.with_name("exports.json").read_text(encoding="utf-8"))
    return Package(identity, binary, version, manifest.resolve(), implementation, exports,
                   requirements, model_connections(manifest.with_name("model-connections.json"), exports),
                   description=description)
