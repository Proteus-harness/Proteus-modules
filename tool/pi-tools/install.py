#!/usr/bin/env python3
"""Install the pinned Node component into an existing Proteus prefix."""
import argparse
from pathlib import Path
from runpy import run_path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", required=True, type=Path)
    args = parser.parse_args()
    source = Path(__file__).resolve().parent
    modules = source.parents[1]
    runtime = run_path(str(modules / "components/module-runtime-js/_install.py"))
    runtime["prepare_dependencies"](source, omit_dev=True)
    prefix = args.prefix.resolve()
    files = ("adapter.mjs", "package-entry.mjs", "worker.mjs", "package.json",
             "package-lock.json", "README.md", "NOTICE", "LICENSE.upstream")
    launcher = runtime["install_runtime"](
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
