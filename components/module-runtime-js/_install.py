"""Private dependency preparation and file delivery for optional Node runtimes."""
import shutil
import subprocess
import tempfile
from pathlib import Path


def prepare_dependencies(source, *, omit_dev=False, env=None):
    command = ["npm", "ci", "--ignore-scripts", "--no-audit", "--no-fund"]
    if omit_dev:
        command.append("--omit=dev")
    subprocess.run(command, cwd=source, env=env, check=True)


def install_runtime(source, prefix, name, entry, *, files, components, launcher,
                    scripts=False, recursive=False, extra=()):
    modules = source.parents[1]
    runtime = prefix / "share" / f"{name}-runtime"
    runtime.parent.mkdir(parents=True, exist_ok=True)
    stage = Path(tempfile.mkdtemp(prefix=f".{name}-runtime-", dir=runtime.parent))
    old = stage / "previous"
    try:
        candidate = stage / "new"
        _copy_runtime(source, modules, candidate, entry, files, components, scripts, recursive, extra)
        if runtime.exists() or runtime.is_symlink():
            runtime.rename(old)
        try:
            candidate.rename(runtime)
        except BaseException:
            if old.exists() or old.is_symlink():
                old.rename(runtime)
            raise
    except BaseException:
        # If rollback also failed, preserve the previous runtime for recovery.
        if not (old.exists() or old.is_symlink()):
            shutil.rmtree(stage)
        raise
    else:
        shutil.rmtree(stage)

    binary = prefix / "bin" / f"proteus-{name}-module"
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text(launcher)
    binary.chmod(0o755)
    return binary


def _copy_runtime(source, modules, runtime, entry, files, components, scripts, recursive, extra):
    package = runtime / entry

    def copy_group(folder, target, names, include_scripts=False):
        target.mkdir(parents=True, exist_ok=True)
        if include_scripts:
            names = [*names, *(item.name for item in folder.glob("*.mjs"))]
        for filename in names:
            shutil.copy2(folder / filename, target / filename)

    copy_group(source, package, files, scripts)
    shutil.copytree(source / "node_modules", package / "node_modules")
    for relative in components:
        folder = modules / relative
        target = runtime / relative
        if not recursive:
            target.mkdir(parents=True, exist_ok=True)
        paths = folder.rglob("*.mjs") if recursive else folder.glob("*.mjs")
        for path in paths:
            child = path.relative_to(folder)
            if recursive and "tests" in child.parts:
                continue
            if recursive:
                (target / child).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(path, target / child)
    for relative, names in extra:
        copy_group(modules / relative, runtime / relative, names)
