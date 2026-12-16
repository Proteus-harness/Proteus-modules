"""Provider creation metadata can be installed without npm or model requests."""
import hashlib
import json
from runpy import run_path
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
LOADER = Path(__file__).resolve().with_name("load_source_fixture.py")
load_source = run_path(str(LOADER))["load_source"]
installer = load_source(ROOT / "workflow/opencode-runtime/install.py", "opencode_runtime_installer")

LOAD_BY_PATH = """\
from pathlib import Path
from runpy import run_path
import sys
module = run_path(sys.argv.pop())["load_source"](sys.argv[1], "fixture_module", register=True)
"""


class OpenCodeCreationMetadata(unittest.TestCase):
    def test_manifest_describes_concrete_creation_defaults_and_wildcard_capacity(self):
        folder = ROOT / "target/provider-creation-tests"
        folder.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="metadata-", dir=folder) as temporary:
            prefix = Path(temporary)
            binary = prefix / "bin/proteus-opencode-module"
            binary.parent.mkdir()
            binary.write_bytes(b"synthetic launcher")
            path = installer.write_module_manifest(prefix)
            manifest = json.loads(path.read_text())
            self.assertEqual(path, prefix / "share/modules/opencode-runtime/module.json")
            self.assertEqual(manifest["exports"]["model"], ["*"])
            self.assertEqual(manifest["command"], ["bin/proteus-opencode-module"])
            self.assertEqual(manifest["sha256"], hashlib.sha256(binary.read_bytes()).hexdigest())
            presets = manifest["model_connections"]
            self.assertTrue({"opencode-go", "opencode-zen"} <= {entry["id"] for entry in presets})
            self.assertTrue(all(entry["module_id"] != "*" and "HOME" in entry["env_allowlist"] for entry in presets))
            self.assertFalse(any("api_key" in entry["module_config"] for entry in presets))

    def test_standalone_writer_uses_its_code_with_detached_json_only_metadata(self):
        with tempfile.TemporaryDirectory(prefix="isolated opencode manifest ") as temporary:
            root = Path(temporary)
            code = root / "code"
            relative = Path("workflow/opencode-runtime/install.py")
            script = code / relative
            script.parent.mkdir(parents=True)
            shutil.copy2(ROOT / relative, script)
            shutil.copy2(ROOT / "package_manifest.py", code / "package_manifest.py")
            self.assertFalse((code / "package.py").exists())

            source = root / "data" / "metadata"
            source.mkdir(parents=True)
            exports = {"model": ["fixture"]}
            version = "0.2.0"
            preset = {"id": "creation", "title": "Настройка", "description": "Синтетический пресет",
                      "module_id": "fixture", "module_config": {"provider": "fixture"},
                      "env_allowlist": ["HOME"]}
            (source / "module-exports.json").write_text(json.dumps(exports))
            (source / "package.json").write_text(json.dumps({"version": version}))
            presets = source / "model-connections.json"
            presets.write_text(json.dumps([preset]))
            prefix = root / "installed"
            binary = prefix / "bin/proteus-opencode-module"
            binary.parent.mkdir(parents=True)
            binary.write_bytes(b"synthetic standalone launcher\n")

            command = [sys.executable, "-I", "-B", "-c",
                       LOAD_BY_PATH + "module.write_module_manifest(Path(sys.argv[2]), Path(sys.argv[3]))",
                       str(script), str(prefix), str(source), str(LOADER)]
            subprocess.run(command, cwd=root, check=True, capture_output=True, text=True)
            manifest = prefix / "share/modules/opencode-runtime/module.json"
            expected = {"id": "opencode-runtime", "version": version,
                        "command": ["bin/proteus-opencode-module"], "exports": exports,
                        "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                        "model_connections": [preset]}
            original = (json.dumps(expected, ensure_ascii=False, indent=2) + "\n").encode("utf-8")
            self.assertEqual(manifest.read_bytes(), original)

            presets.write_text(json.dumps([dict(preset, module_id="not-exported")]))
            failed = subprocess.run(command, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(failed.returncode, 0)
            self.assertIn("Model connection preset is not exported", failed.stderr)
            self.assertEqual(manifest.read_bytes(), original)

    def test_packager_can_still_load_by_absolute_path_in_isolated_python(self):
        with tempfile.TemporaryDirectory(prefix="outside packager checkout ") as temporary:
            command = [sys.executable, "-I", "-B", "-c",
                       LOAD_BY_PATH + "name = 'model-pack'; "
                       "assert module.load_package(name, module.package_index(module.ROOT)[name]).identity == name",
                       str(ROOT / "package.py"), str(LOADER)]
            subprocess.run(command, cwd=temporary, check=True, capture_output=True, text=True)
