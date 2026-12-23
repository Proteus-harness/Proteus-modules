"""Exercise the shared Pi/OpenCode runtime installer without npm."""
from pathlib import Path
from runpy import run_path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

install = run_path(str(Path(__file__).resolve().parents[1] / "components/module-runtime-js/_install.py"))["install_runtime"]


class RuntimeReinstall(unittest.TestCase):
    def setUp(self):
        temporary = TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        root = Path(temporary.name)
        self.source = root / "checkout" / "workflow" / "fixture"
        self.dependencies = self.source / "node_modules" / "dependency"
        self.dependencies.mkdir(parents=True)
        (self.dependencies / "retired.js").write_text("old dependency")
        (self.source / "worker.mjs").write_text("old worker")
        (self.source / "retired.mjs").write_text("old adapter")
        self.prefix = root / "prefix"
        self.share = self.prefix / "share"
        self.installed = self.share / "fixture-runtime" / "workflow/fixture"
        self.launcher = self.deploy("old launcher")
        (self.share / "unrelated.txt").write_text("preserve")
        (self.dependencies / "retired.js").unlink()
        (self.dependencies / "current.js").write_text("new dependency")
        (self.source / "retired.mjs").unlink()
        (self.source / "worker.mjs").write_text("new worker")

    def deploy(self, launcher):
        return install(self.source, self.prefix, "fixture", "workflow/fixture",
                       files=(), scripts=True, components=(), launcher=launcher)

    def assert_old_runtime(self):
        self.assertEqual((self.installed / "worker.mjs").read_text(), "old worker")
        self.assertEqual((self.installed / "node_modules/dependency/retired.js").read_text(), "old dependency")
        self.assertEqual(self.launcher.read_text(), "old launcher")

    def test_upgrade_has_only_new_runtime_files(self):
        self.deploy("new launcher")
        self.assertEqual((self.installed / "worker.mjs").read_text(), "new worker")
        self.assertEqual((self.installed / "node_modules/dependency/current.js").read_text(), "new dependency")
        self.assertFalse((self.installed / "retired.mjs").exists())
        self.assertFalse((self.installed / "node_modules/dependency/retired.js").exists())
        self.assertEqual((self.share / "unrelated.txt").read_text(), "preserve")
        self.assertEqual(self.launcher.read_text(), "new launcher")

    def test_failed_dependency_copy_preserves_previous_runtime(self):
        with patch("shutil.copytree", side_effect=OSError("fixture failed dependency copy")):
            with self.assertRaisesRegex(OSError, "failed dependency copy"):
                self.deploy("new launcher")
        self.assert_old_runtime()

    def test_failed_publish_restores_previous_runtime(self):
        rename = Path.rename

        def fail_publish(source, target):
            if Path(target) == self.share / "fixture-runtime" and source.name == "new":
                raise OSError("fixture failed publish")
            return rename(source, target)

        with patch.object(Path, "rename", fail_publish):
            with self.assertRaisesRegex(OSError, "failed publish"):
                self.deploy("new launcher")
        self.assert_old_runtime()
