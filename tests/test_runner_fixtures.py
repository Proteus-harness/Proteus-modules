"""Fixture setup is driven by cargo package selection, not test filters."""
import importlib.util
import json
import os
from pathlib import Path
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "modules_test_runner", Path(__file__).resolve().parents[1] / "scripts/test.py",
)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)


class RunnerFixturesTests(unittest.TestCase):
    def invoke(self, args):
        def output(command, **kwargs):
            if command[:2] == ["cargo", "metadata"]:
                return json.dumps({"packages": [
                    {"name": "proteus-core", "manifest_path": "/pinned/crates/proteus-core/Cargo.toml"}
                ]})
            return json.dumps({"session-storage": "/fixtures/storage"})
        with (
            patch.dict(os.environ, {}, clear=True),
            patch.object(runner.subprocess, "check_output", side_effect=output) as capture,
            patch.object(runner.subprocess, "run") as setup,
            patch.object(runner.subprocess, "call", return_value=0) as cargo,
        ):
            self.assertEqual(runner.main(args), 0)
        return capture, setup, cargo

    def test_independent_packages_do_not_resolve_core_metadata(self):
        args = ["-p", "file-tools", "--package=git-tools", "--lib", "--", "-prg-search"]
        capture, setup, cargo = self.invoke(args)
        capture.assert_not_called()
        setup.assert_not_called()
        self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
        self.assertNotIn("PROTEUS_TEST_HARNESS_ROOT", cargo.call_args.kwargs["env"])

    def test_harness_fixture_owners_keep_the_pinned_root(self):
        for args in (
            ["-prg-search"], ["--package=rg-search", "-pfile-tools"], ["-p", "model-pack"],
            ["--workspace", "-p", "git-tools"], ["-p", "rg-search@0.1.0-alpha.3"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                self.assertEqual(capture.call_args_list[0].args[0], [
                    "cargo", "metadata", "--locked", "--format-version=1",
                ])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                setup.assert_not_called()
                if "model-pack" in args:
                    self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")
                    self.assertEqual(capture.call_args_list[1].args[0][2:], [
                        "--profile", "dev", "--package", "session-storage", "--print-artifacts",
                    ])

    def test_only_cargo_package_selectors_trigger_specialized_fixtures(self):
        for token in ("model-pack", "proteus-reference-module"):
            for args in (
                ["-p", "file-tools", token],
                ["-p", "file-tools", "--", token, f"-p{token}", f"--package={token}"],
            ):
                with self.subTest(args=args):
                    capture, setup, cargo = self.invoke(args)
                    capture.assert_not_called()
                    setup.assert_not_called()
                    self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])

    def test_model_selector_spellings_keep_storage_preparation(self):
        for args in (["-p", "model-pack"], ["-pmodel-pack"], ["--package=model-pack"]):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                self.assertEqual(capture.call_count, 2)
                setup.assert_not_called()
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")

    def test_full_and_reference_keep_integration_preparation(self):
        for args in (
            ["full"], ["--package", "proteus-reference-module"],
            ["--package=proteus-reference-module"], ["-pproteus-reference-module"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                self.assertEqual(capture.call_count, 2)
                self.assertEqual([call.args[0][0] for call in setup.call_args_list], [
                    "npm", "npm", runner.sys.executable, "node",
                ])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_HOOK_SDK_ROOT"], "/pinned/examples/modules/hook-process")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")
