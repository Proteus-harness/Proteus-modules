"""Private file delivery for the two optional Node runtimes, after npm ci."""
import shutil


def install_runtime(source, prefix, name, entry, *, files, components, launcher,
                    scripts=False, recursive=False, extra=()):
    modules = source.parents[1]
    runtime = prefix / "share" / f"{name}-runtime"
    package = runtime / entry

    def copy_group(folder, target, names, include_scripts=False):
        target.mkdir(parents=True, exist_ok=True)
        if include_scripts:
            names = [*names, *(item.name for item in folder.glob("*.mjs"))]
        for filename in names:
            shutil.copy2(folder / filename, target / filename)

    copy_group(source, package, files, scripts)
    shutil.copytree(source / "node_modules", package / "node_modules", dirs_exist_ok=True)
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

    binary = prefix / "bin" / f"proteus-{name}-module"
    binary.parent.mkdir(parents=True, exist_ok=True)
    binary.write_text(launcher)
    binary.chmod(0o755)
    return binary
