"""Module package metadata uses UTF-8 even in a plain C build shell."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import unittest
import zipfile

ROOT = Path(__file__).resolve().parents[1]


class PackageLocale(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="proteus-package-locale-")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        source = ROOT / "components/model-pack-module"
        component = self.root / source.relative_to(ROOT)
        component.mkdir(parents=True)
        for name in ("Cargo.toml", "exports.json", "model-connections.json"):
            shutil.copy2(source / name, component / name)
        for name in ("package.py", "package_manifest.py", "LICENSE"):
            shutil.copy2(ROOT / name, self.root / name)
        self.manifest = component / "Cargo.toml"
        spec = tomllib.loads(self.manifest.read_text(encoding="utf-8"))["package"]
        self.version, self.description = spec["version"], spec["description"]
        self.exports = json.loads((component / "exports.json").read_text(encoding="utf-8"))
        self.presets = json.loads((component / "model-connections.json").read_text(encoding="utf-8"))
        self.binary = self.root / "proteus-model-pack-module"
        self.binary.write_bytes(b"synthetic already built module")
        self.binary.chmod(0o755)
        self.receipt = self.root / "dist/.artifacts/release.json"
        self.metadata = Path("share/modules/model-pack/module.json")
        self.environment = dict(os.environ, LC_ALL="C", PYTHONCOERCECLOCALE="0")

    def run_cli(self, *args, utf8=0, env=None):
        result = subprocess.run([sys.executable, "-I", "-B", "-X", f"utf8={utf8}", *map(str, args)],
                                cwd=self.root, env=env or self.environment, capture_output=True, timeout=15)
        self.assertEqual(result.returncode, 0, result.stderr.decode("utf-8", errors="replace"))
        return result

    def test_no_build_install_and_archive_keep_real_russian_presets(self):
        digest = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        self.receipt.parent.mkdir(parents=True)
        self.receipt.write_text(json.dumps({"packages": {"model-pack": {
            "manifest": str(self.manifest), "binary": self.binary.name, "executable": str(self.binary),
            "version": self.version, "exports": self.exports, "sha256": digest,
        }}}), encoding="utf-8")
        install = self.root / "installed"
        for args in (["--install", str(install)], []):
            self.run_cli("package.py", "--package", "model-pack", "--no-build", *args)
        encoded = (install / self.metadata).read_bytes()
        manifest = json.loads(encoded.decode("utf-8"))
        self.assertEqual(manifest["model_connections"], self.presets)
        self.assertEqual(manifest["sha256"], digest)
        title = next(preset["title"] for preset in self.presets if not preset["title"].isascii())
        self.assertIn(title.encode("utf-8"), encoded)
        with zipfile.ZipFile(self.root / "dist/model-pack.zip") as archived:
            self.assertEqual(archived.read(self.metadata.as_posix()), encoded)

    def test_catalog_writes_identical_utf8_bytes_and_status_under_c_locale(self):
        script = self.root / "scripts/catalog.py"
        script.parent.mkdir()
        shutil.copy2(ROOT / "scripts/catalog.py", script)
        destination = self.root / "proteus-catalog.json"
        self.run_cli(script, "--write", utf8=1)
        reference = destination.read_bytes()
        self.assertIn(self.description.encode("utf-8"), reference)
        self.run_cli(script, "--write")
        self.assertEqual(destination.read_bytes(), reference)
        checked = self.run_cli(script, "--check")
        self.assertIn("Каталог актуален".encode(), checked.stdout)

    @unittest.skipUnless(os.name == "posix", "the fixture uses a shebang executable")
    def test_real_cargo_pipe_accepts_utf8_diagnostics_in_c_locale(self):
        fake = self.root / "fake-cargo/cargo"
        fake.parent.mkdir()
        fake.write_text(f"#!{sys.executable}\nimport sys\nfrom pathlib import Path\n"
                        "sys.stdout.buffer.write(Path(__file__).with_name('events').read_bytes())\n", encoding="utf-8")
        fake.chmod(0o755)
        diagnostic = "Синтетическое сообщение Cargo\n"
        events = [
            {"reason": "compiler-message", "message": {"rendered": diagnostic}},
            {"reason": "compiler-artifact", "manifest_path": str(self.manifest),
             "target": {"name": self.binary.name, "kind": ["bin"]}, "profile": {"test": False},
             "executable": str(self.binary)},
            {"reason": "build-finished", "success": True},
        ]
        fake.with_name("events").write_bytes("".join(json.dumps(event, ensure_ascii=False) + "\n"
                                                   for event in events).encode("utf-8"))
        env = dict(self.environment, PATH=f"{fake.parent}{os.pathsep}{os.environ.get('PATH', '')}")
        result = self.run_cli("package.py", "--package", "model-pack", "--print-artifacts", env=env)
        self.assertIn(diagnostic.encode(), result.stderr)
        self.assertEqual(json.loads(result.stdout), {"model-pack": str(self.binary)})
        self.assertTrue(self.receipt.is_file())

    def test_opencode_manifest_writer_keeps_utf8_presets_without_npm(self):
        source = ROOT / "workflow/opencode-runtime"
        installed = self.root / "opencode"
        binary = installed / "bin/proteus-opencode-module"
        binary.parent.mkdir(parents=True)
        binary.write_bytes(b"synthetic OpenCode launcher")
        script = self.root / "write-manifest.py"
        installer = self.root / source.relative_to(ROOT) / "install.py"
        installer.parent.mkdir(parents=True)
        for name in ("install.py", "module-exports.json", "package.json", "model-connections.json"):
            shutil.copy2(source / name, installer.parent / name)
        script.write_text("from pathlib import Path\nfrom runpy import run_path\nimport sys\n"
                          "run_path(sys.argv[1])['write_module_manifest'](Path(sys.argv[2]))\n", encoding="utf-8")
        self.run_cli(script, installer, installed)
        manifest = installed / "share/modules/opencode-runtime/module.json"
        encoded = manifest.read_bytes()
        presets = json.loads((installer.parent / "model-connections.json").read_text(encoding="utf-8"))
        self.assertEqual(json.loads(encoded)["model_connections"], presets)
        title = next(preset["title"] for preset in presets if not preset["title"].isascii())
        self.assertIn(title.encode("utf-8"), encoded)
