#!/usr/bin/env python3
"""Install the pinned Node component into an existing Proteus prefix."""
import argparse
from pathlib import Path
from runpy import run_path
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", required=True, type=Path)
    args = parser.parse_args()
    source = Path(__file__).resolve().parent
    subprocess.run(["npm", "ci", "--ignore-scripts", "--omit=dev", "--no-audit", "--no-fund"], cwd=source, check=True)
    prefix = args.prefix.resolve()
    modules = source.parents[1]
    install = run_path(str(modules / "components/module-runtime-js/_install.py"))["install_runtime"]
    files = ("adapter.mjs", "package-entry.mjs", "worker.mjs", "package.json",
             "package-lock.json", "README.md", "NOTICE", "LICENSE.upstream")
    launcher = install(
        source, prefix, "pi", "tool/pi-tools", files=files,
        components=("workflow/pi-runtime", "components/module-runtime-js", "components/pi-runtime-js",
                    "components/model-runtime-js", "model/pi-provider"),
        launcher='''#!/usr/bin/env python3
import os
from pathlib import Path
worker = Path(__file__).resolve().parent.parent / "share/pi-runtime/tool/pi-tools/worker.mjs"
os.execvp("node", ["node", str(worker)])
'''
    )
    print(launcher)


if __name__ == "__main__":
    main()
