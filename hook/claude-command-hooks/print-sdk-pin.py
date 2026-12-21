#!/usr/bin/env python3
"""Print a candidate Claude hook SDK pin from one committed Core tree."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import subprocess

DIRECTORY = "examples/modules/hook-process"
REPOSITORY = "https://github.com/Proteus-harness/Proteus-core"
SDK_FILES = {"worker.mjs", "hooks.mjs", "ports.mjs", "command.mjs", "validation.mjs"}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--core", required=True, type=Path)
    parser.add_argument("--revision", required=True)
    args = parser.parse_args()
    revision = args.revision
    if not re.fullmatch(r"[0-9a-f]{40}", revision):
        parser.error("--revision must be the full lowercase Core commit SHA")

    template = json.loads(Path(__file__).with_name("sdk-pin.json").read_text(encoding="utf-8"))
    hashes = template.get("sha256")
    if (template.get("directory") != DIRECTORY or template.get("repository") != REPOSITORY
            or not isinstance(hashes, dict) or set(hashes) != SDK_FILES):
        raise SystemExit("Unexpected hook SDK pin template; review the Core/Modules contract")

    def git(*arguments):
        return subprocess.check_output(["git", "--no-replace-objects", "-C", str(args.core), *arguments],
                                       stderr=subprocess.PIPE)
    try:
        if git("rev-parse", "--verify", revision + "^{commit}").strip() != revision.encode("ascii"):
            raise SystemExit("--revision must identify the commit itself")
        updated = {}
        for name in hashes:
            path = f"{DIRECTORY}/{name}"
            entry = git("ls-tree", "-z", "--full-tree", revision, "--", path)
            metadata, _, listed_path = entry.partition(b"\t")
            if listed_path != path.encode("ascii") + b"\0" or not metadata.startswith(
                    (b"100644 blob ", b"100755 blob ")):
                raise SystemExit(f"{path} must be a regular tracked Core SDK file at {revision}")
            blob = git("cat-file", "blob", f"{revision}:{path}")
            if not blob:
                raise SystemExit(f"{path} is empty at Core {revision}")
            updated[name] = hashlib.sha256(blob).hexdigest()
    except subprocess.CalledProcessError as error:
        raise SystemExit(f"Could not read the complete hook SDK from Core {revision}") from error
    template["revision"] = revision
    template["sha256"] = updated
    print(json.dumps(template, indent=2))


if __name__ == "__main__":
    main()
