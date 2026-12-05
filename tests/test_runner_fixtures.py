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
    def invoke(self, args, env=None):
        def output(command, **kwargs):
            if command[:2] == ["cargo", "metadata"]:
                return json.dumps({"packages": [
                    {"name": "proteus-core", "manifest_path": "/pinned/crates/proteus-core/Cargo.toml"}
                ]})
            return json.dumps({"session-storage": "/fixtures/storage"})
        with (
            patch.dict(os.environ, env or {}, clear=True),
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

    def test_explicit_cargo_lock_keeps_fixed_dependencies_without_duplication(self):
        for args, expected in (
            (["-p", "file-tools", "--locked", "--", "--locked"],
             ["cargo", "test", "-p", "file-tools", "--locked", "--", "--locked"]),
            (["-p", "file-tools", "--", "--locked"],
             ["cargo", "test", "--locked", "-p", "file-tools", "--", "--locked"]),
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_not_called()
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0], expected)

    def test_harness_fixture_owners_keep_the_pinned_root(self):
        for args in (
            ["-prg-search"], ["--package=rg-search", "-pfile-tools"], ["-p", "model-pack"],
            ["--workspace", "-p", "git-tools"], ["-p", "rg-search@0.1.0-alpha.3"],
            ["-p", "rg-search", "-p", "--no-run"],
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

    def test_compile_only_skips_runtime_setup_but_runs_cargo(self):
        for package in ("model-pack", "proteus-reference-module", "rg-search"):
            args = ["-p", package, "--no-run"]
            with self.subTest(package=package):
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

    def test_reference_patch_transaction_runs_without_other_gates(self):
        for args in (
            ["-p", "proteus-reference-module", "--test", "patch_transaction"],
            ["--test=patch_transaction", "--package=proteus-reference-module", "--offline"],
            ["-pproteus-reference-module", "--test=patch_transaction", "--",
             "process_patcher_rejects_invalid_full_plan_without_partial_changes", "--exact"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_not_called()
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                            "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
                    self.assertNotIn(var, env)

    def test_reference_bin_only_skips_unrelated_integration_setup(self):
        ref = "proteus-reference-module"
        for args in (
            ["-p", ref, "--bin", ref], ["--bin=" + ref, "-p" + ref, "--offline"],
            ["--package=" + ref, "--bin", ref, "--", "schema", "--exact"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_not_called()
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])

    def test_mixed_or_overridden_reference_bin_keeps_full_setup(self):
        ref = "proteus-reference-module"
        args = ["-p", ref, "--bin", ref]
        for argv, env in (
            ([*args, "--test", "model_exports"], {}), ([*args, "--bins"], {}),
            ([*args, "--bin", ref], {}), (["-p", ref, "--bin", "other"], {}),
            ([*args, "--target-dir", "custom"], {}), (args, {"PROTEUS_HOOK_SDK_ROOT": ""}),
        ):
            with self.subTest(argv=argv, env=env):
                capture, setup, cargo = self.invoke(argv, env)
                self.assertEqual((capture.call_count, setup.call_count), (2, 4))
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *argv])

    def test_model_exports_uses_only_the_reference_executable_from_cargo(self):
        for args in (
            ["-p", "proteus-reference-module", "--test", "model_exports"],
            ["--test=model_exports", "--package=proteus-reference-module", "--offline"],
            ["-pproteus-reference-module", "--test=model_exports", "--",
             "reference_model_requires_explicit_implementation_in_opaque_module_config", "--exact"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_not_called()
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                            "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
                    self.assertNotIn(var, env)

    def test_model_exports_keeps_explicit_auxiliary_fixture_preparation(self):
        args = ["-p", "proteus-reference-module", "--test=model_exports"]
        for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                    "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
            with self.subTest(var=var):
                capture, setup, cargo = self.invoke(args, {var: "/explicit/fixture"})
                self.assertEqual(capture.call_count, 2)
                self.assertEqual(setup.call_count, 4)
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                self.assertEqual(cargo.call_args.kwargs["env"]["PROTEUS_TEST_SESSION_STORAGE_MODULE"],
                                 "/fixtures/storage")

    def test_context_interop_prepares_only_pinned_core_sources(self):
        for args in (
            ["-p", "proteus-reference-module", "--test", "context_preparation_interop"],
            ["--test=context_preparation_interop", "--package=proteus-reference-module", "--offline"],
            ["-pproteus-reference-module", "--test=context_preparation_interop", "--",
             "python_preparation_is_model_free_and_uses_scope_not_workflow_message_names", "--exact"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_called_once()
                self.assertEqual(capture.call_args.args[0],
                                 ["cargo", "metadata", "--locked", "--format-version=1"])
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                for var in ("PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_TEST_MODULE_ARTIFACTS",
                            "PROTEUS_HOOK_SDK_ROOT"):
                    self.assertNotIn(var, env)

    def test_context_interop_with_overrides_keeps_full_preparation(self):
        args = ["-p", "proteus-reference-module", "--test=context_preparation_interop"]
        for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                    "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
            with self.subTest(var=var):
                capture, setup, cargo = self.invoke(args, {var: "/explicit/fixture"})
                self.assertEqual(capture.call_count, 2)
                self.assertEqual(setup.call_count, 4)
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")

    def test_project_check_shares_the_storage_only_preparation(self):
        for args in (
            ["-p", "proteus-reference-module", "--test", "project_check_workflow"],
            ["--test=project_check_workflow", "--package=proteus-reference-module", "--offline"],
            ["-pproteus-reference-module", "--test=project_check_workflow", "--",
             "deterministic_controller_records_git_failure_without_a_model", "--exact"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture_model, model_setup, _ = self.invoke(["-p", "model-pack"])
                setup.assert_not_called()
                model_setup.assert_not_called()
                self.assertEqual(capture.call_count, 2)
                self.assertEqual([call.args[0] for call in capture.call_args_list],
                                 [call.args[0] for call in capture_model.call_args_list])
                self.assertEqual(capture.call_args_list[0].args[0],
                                 ["cargo", "metadata", "--locked", "--format-version=1"])
                self.assertEqual(capture.call_args_list[1].args[0][2:],
                                 ["--profile", "dev", "--package", "session-storage", "--print-artifacts"])
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")
                self.assertNotIn("PROTEUS_TEST_MODULE_ARTIFACTS", env)
                self.assertNotIn("PROTEUS_HOOK_SDK_ROOT", env)

    def test_project_check_with_overrides_keeps_full_preparation(self):
        args = ["-p", "proteus-reference-module", "--test=project_check_workflow"]
        for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                    "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
            with self.subTest(var=var):
                capture, setup, cargo = self.invoke(args, {var: "/explicit/fixture"})
                self.assertEqual(capture.call_count, 2)
                self.assertEqual(capture.call_args_list[1].args[0][2:],
                                 ["--profile", "dev", "--print-artifacts"])
                self.assertEqual(setup.call_count, 4)
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")

    def test_reference_other_or_mixed_targets_keep_integration_preparation(self):
        selected = ["-p", "proteus-reference-module", "--test=patch_transaction"]
        model = ["-p", "proteus-reference-module", "--test=model_exports"]
        context = ["-p", "proteus-reference-module", "--test=context_preparation_interop"]
        project = ["-p", "proteus-reference-module", "--test=project_check_workflow"]
        for args in (
            ["full", "--test=project_check_workflow"],
            ["-p", "proteus-reference-module", "--test=project_check_*"],
            [*project, "--test=project_check_workflow"],
            [*project, "--test=context_preparation_interop"],
            [*project, "--lib"],
            ["full", "--test=context_preparation_interop"],
            ["-p", "proteus-reference-module", "--test=context_preparation_*"],
            [*context, "--test=model_exports"],
            [*context, "--test=context_preparation_interop"],
            [*context, "--lib"],
            [*model, "--test=context_preparation_interop"],
            ["full", "--test=model_exports"],
            ["-p", "proteus-reference-module", "--test=model_*"],
            [*model, "--test=model_exports"],
            [*model, "--lib"],
            [*selected, "--test=model_exports"],
            ["full", "--test=patch_transaction"],
            ["-p", "proteus-reference-module", "--test=patch*"],
            ["-p", "proteus-reference-module", "--test=independent_modules"],
            ["-p", "proteus-reference-module", "--", "--test=patch_transaction"],
            [*selected, "--test=independent_modules"],
            [*selected, "--test=patch_transaction"],
            [*selected, "-p", "file-tools"],
            [*selected, "--bins"],
            [*selected, "--all-targets"],
            [*selected, "--workspace"],
            [*selected, "--manifest-path", "Cargo.toml"],
            [*selected, "--config", "build.jobs=1"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                self.assertEqual(capture.call_count, 2)
                self.assertEqual([call.args[0][0] for call in setup.call_args_list],
                                 ["npm", "npm", runner.sys.executable, "node"])
                self.assertIn("PROTEUS_TEST_MODULE_ARTIFACTS", cargo.call_args.kwargs["env"])

    def test_reference_wire_conformance_uses_cargo_fixture_only(self):
        ref = "proteus-reference-module"
        for args in (
            ["-p", ref, "--test", "conformance"],
            ["--test=conformance", "--package=" + ref, "--offline"],
            ["-p" + ref, "--test=conformance", "--locked", "--", "--nocapture"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_not_called()
                setup.assert_not_called()
                lock = [] if "--locked" in args else ["--locked"]
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", *lock, *args])
                for key in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_MODULE_ARTIFACTS",
                            "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_HOOK_SDK_ROOT"):
                    self.assertNotIn(key, cargo.call_args.kwargs["env"])

    def test_reference_wire_conformance_keeps_mixed_or_explicit_preparation(self):
        ref = "proteus-reference-module"
        selected = ["-p", ref, "--test=conformance"]
        for args, env in (
            (["full", "--test=conformance"], {}),
            (["-p", ref, "--test=conf*"], {}),
            ([*selected, "--test=conformance"], {}),
            ([*selected, "--test=independent_modules"], {}),
            ([*selected, "--bin=" + ref], {}),
            ([*selected, "--all-targets"], {}),
            ([*selected, "--target-dir=custom"], {}),
            ([*selected, "-p", "model-pack"], {}),
            *((selected, {key: ""})
              for key in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_MODULE_ARTIFACTS",
                          "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_HOOK_SDK_ROOT")),
        ):
            with self.subTest(args=args, env=env):
                capture, setup, cargo = self.invoke(args, env)
                self.assertEqual((capture.call_count, setup.call_count), (2, 4))
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")
                self.assertEqual(env["PROTEUS_HOOK_SDK_ROOT"],
                                 "/pinned/examples/modules/hook-process")

    def test_plain_full_limits_only_the_metadata_lookup_to_host(self):
        base = ["cargo", "metadata", "--locked", "--format-version=1"]
        for args, env, extra in (
            (["full"], {}, ["--filter-platform", "host-tuple"]),
            (["full"], {"CARGO_BUILD_TARGET": "custom-host"}, []),
            (["full"], {"CARGO_BUILD_TARGET": ""}, []),
            (["full", "--target=custom-host"], {}, []),
            (["full", "--no-run"], {}, []),
        ):
            with self.subTest(args=args, env=env):
                capture, setup, cargo = self.invoke(args, env)
                self.assertEqual(capture.call_args_list[0].args[0], [*base, *extra])
                self.assertEqual(capture.call_count, 2)
                self.assertEqual(setup.call_count, 4)
                self.assertEqual(cargo.call_args.args[0], [
                    "cargo", "test", "--locked", "--workspace", "--no-fail-fast", *args[1:],
                ])
                self.assertEqual(cargo.call_args.kwargs["env"]["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")

    def test_full_and_reference_keep_integration_preparation(self):
        for args in (
            ["full"], ["full", "--no-run"],
            ["--package", "proteus-reference-module", "--", "--no-run"],
            ["--package", "proteus-reference-module"],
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
