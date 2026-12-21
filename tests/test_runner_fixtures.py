"""Fixture setup is driven by cargo package selection, not test filters."""
from runpy import run_path
import json
import os
import subprocess
from pathlib import Path
import unittest
from unittest.mock import patch

load_source = run_path(str(Path(__file__).with_name("load_source_fixture.py")))["load_source"]
runner = load_source(Path(__file__).resolve().parents[1] / "scripts/test.py", "modules_test_runner")


def reference_test_args(target, exact):
    return (
        ["-p", "proteus-reference-module", "--test", target],
        [f"--test={target}", "--package=proteus-reference-module", "--offline"],
        ["-pproteus-reference-module", f"--test={target}", "--", exact, "--exact"],
        ["-p=proteus-reference-module", f"--test={target}"],
        ["-qpproteus-reference-module", "--test", target],
        ["-qp=proteus-reference-module", f"--test={target}"],
        ["--test", target, "-vvp", "proteus-reference-module", "--", exact, "--exact"],
    )


class RunnerFixturesTests(unittest.TestCase):
    def invoke(self, args, env=None, *, roots=b"member\n", members=("ref", "models")):
        def output(command, **kwargs):
            if command[:2] == ["cargo", "metadata"]:
                return json.dumps({"workspace_members": members, "packages": [
                    {"id": "core", "name": "proteus-core", "manifest_path": "/pinned/crates/proteus-core/Cargo.toml"},
                    {"id": "ref", "name": "proteus-reference-module"},
                    {"id": "models", "name": "model-pack"},
                    {"id": "dep", "name": "proteus-reference-module"},
                ]})
            if command[:2] == ["cargo", "tree"]:
                if isinstance(roots, Exception):
                    raise roots
                return roots
            return json.dumps({"session-storage": "/fixtures/storage"})
        with (
            patch.dict(os.environ, env or {}, clear=True),
            patch.object(runner.subprocess, "check_output", side_effect=output) as capture,
            patch.object(runner.subprocess, "run") as setup,
            patch.object(runner.subprocess, "call", return_value=0) as cargo,
        ):
            self.assertEqual(runner.main(args.copy()), 0)
        return capture, setup, cargo

    def assert_cargo_only(self, args, expected=None):
        capture, setup, cargo = self.invoke(args)
        capture.assert_not_called()
        setup.assert_not_called()
        if expected is None:
            expected = ["cargo", "test", "--locked", *args]
        self.assertEqual(cargo.call_args.args[0], expected)
        env = cargo.call_args.kwargs["env"]
        for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                    "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
            self.assertNotIn(var, env)

    def test_independent_packages_do_not_resolve_core_metadata(self):
        args = ["-p", "file-tools", "--package=git-tools", "--lib", "--", "-prg-search"]
        self.assert_cargo_only(args)

    def test_explicit_cargo_lock_keeps_fixed_dependencies_without_duplication(self):
        for args, expected in (
            (["-p", "file-tools", "--locked", "--", "--locked"],
             ["cargo", "test", "-p", "file-tools", "--locked", "--", "--locked"]),
            (["-p", "file-tools", "--", "--locked"],
             ["cargo", "test", "--locked", "-p", "file-tools", "--", "--locked"]),
        ):
            with self.subTest(args=args):
                self.assert_cargo_only(args, expected)

    def test_explicit_cargo_offline_applies_to_metadata_and_nested_fixture_build(self):
        base = ["-p", "model-pack"]
        for extra, initial, expected in (
            (["--offline"], {}, "true"),
            (["--frozen"], {"CARGO_NET_OFFLINE": "false"}, "true"),
            (["--locked"], {}, None),
            (["--", "--offline", "--frozen"], {}, None),
            ([], {"CARGO_NET_OFFLINE": "false"}, "false"),
        ):
            with self.subTest(extra=extra, initial=initial):
                args = [*base, *extra]
                capture, setup, cargo = self.invoke(args, initial)
                self.assertEqual(capture.call_count, 2)
                self.assertEqual(capture.call_args_list[0].args[0][:2], ["cargo", "metadata"])
                self.assertEqual(capture.call_args_list[1].args[0][1], str(runner.ROOT / "package.py"))
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0],
                                 ["cargo", "test", *([] if "--locked" in extra else ["--locked"]), *args])
                self.assertEqual([call.kwargs["env"].get("CARGO_NET_OFFLINE")
                                  for call in [*capture.call_args_list, cargo.call_args]], [expected] * 3)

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
                ["-p", "file-tools", f"-Fp{token}"],
                ["-p", "file-tools", f"-qvp={token}"],
                ["-p", "file-tools", f"-rrp{token}"],
                ["-p", "file-tools", "--", f"-qp={token}"],
                ["-p", "file-tools", "--", token, f"-p{token}", f"--package={token}"],
            ):
                with self.subTest(args=args):
                    self.assert_cargo_only(args)

    def test_compile_only_skips_runtime_setup_but_runs_cargo(self):
        for package in ("model-pack", "proteus-reference-module", "rg-search"):
            args = ["-p", package, "--no-run"]
            with self.subTest(package=package):
                self.assert_cargo_only(args)

    def test_versioned_packages_use_only_confirmed_workspace_members(self):
        ref = "proteus-reference-module@1.23"
        args = ["-qp=" + ref, "--test=claude_command_hooks", "--", "-pmodel-pack@2"]
        for roots, runs in (
            (b"member\n", 1), (b"member\nmember\n", 0), (b"", 0),
            (OSError(), 0), (subprocess.CalledProcessError(101, "cargo"), 0),
        ):
            with self.subTest(roots=roots):
                capture, setup, cargo = self.invoke(args, roots=roots)
                self.assertEqual((capture.call_count, setup.call_count), (2, runs))
                self.assertEqual(capture.call_args.args[0], [
                    "cargo", "tree", "--locked", "--offline", "--depth=0", "--prefix=none",
                    "--format=member", "-p", "ref", "-p", ref,
                ])
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
        capture, setup, _ = self.invoke(args, members=())
        self.assertEqual((capture.call_count, setup.call_count), (1, 0))
        capture, _, _ = self.invoke(["--package", "model-pack:2.0.0-rc.1"])
        self.assertEqual(capture.call_args.args[0][2:], [
            "--profile", "dev", "--package", "session-storage", "--print-artifacts",
        ])
        capture, setup, _ = self.invoke(["--manifest-path=elsewhere/Cargo.toml", *args])
        self.assertEqual((capture.call_count, setup.call_count), (1, 0))

    def test_cargo_groups_prepare_only_selected_worker_consumers(self):
        for args, storage, inventory in (
            (["--workspace"], True, True),
            (["--workspace", "--exclude", "proteus-*"], True, False),
            (["--all", "--exclude=model-pack"], False, True),
            (["--workspace", "--exclude=proteus-reference-module", "--exclude", "model-*"], False, False),
            (["-p", "proteus-*", "--test", "independent_*"], False, True),
            (["-p", "*", "--test=context_profile_swap"], False, True),
            (["--workspace", "--test=patch_transaction"], False, False),
            (["--workspace", "--lib"], True, False),
            (["--workspace", "-p", "proteus-reference-module", "--exclude=proteus-*"], True, False),
            (["--workspace", "-p", "model-pack", "--exclude=model-pack"], False, True),
            (["--workspace", "--tests"], True, True),
            (["--manifest-path=other/Cargo.toml", "--workspace"], False, False),
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                setup.assert_not_called()
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(runner.STORAGE in env, storage)
                self.assertEqual(runner.ARTIFACTS in env, inventory)
                self.assertEqual(capture.call_count, 1 + int(storage or inventory))
                if storage or inventory:
                    self.assertEqual("--package" in capture.call_args.args[0], not inventory)
        self.assert_full_setup(["full", "--no-run"])
        self.assert_full_setup(["--workspace", "-p", "proteus-reference-module", "--no-run"])
        self.assert_cargo_only(["--workspace", "--no-run"])
        self.assert_cargo_only(["-p", "*", "--no-run"])
        supplied = {runner.STORAGE: "/local/storage", runner.ARTIFACTS: "/local/index"}
        capture, setup, cargo = self.invoke(["--workspace"], supplied)
        capture.assert_called_once()
        setup.assert_not_called()
        for name, value in supplied.items():
            self.assertEqual(cargo.call_args.kwargs["env"][name], value)

    def test_model_selector_spellings_keep_storage_preparation(self):
        for args in (
            ["-p", "model-pack"], ["-pmodel-pack"], ["--package=model-pack"],
            ["-rqp=model-pack"], ["-vrvpmodel-pack"],
        ):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                self.assertEqual(capture.call_count, 2)
                setup.assert_not_called()
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                self.assertEqual(env["PROTEUS_TEST_SESSION_STORAGE_MODULE"], "/fixtures/storage")

    def test_reference_patch_transaction_runs_without_other_gates(self):
        for args in reference_test_args(
            "patch_transaction",
            "process_patcher_rejects_invalid_full_plan_without_partial_changes",
        ):
            with self.subTest(args=args):
                self.assert_cargo_only(args)

    def test_reference_bin_only_skips_unrelated_integration_setup(self):
        ref = "proteus-reference-module"
        for args in (
            ["-p", ref, "--bin", ref], ["--bin=" + ref, "-p" + ref, "--offline"],
            ["--package=" + ref, "--bin", ref, "--", "schema", "--exact"],
        ):
            with self.subTest(args=args):
                self.assert_cargo_only(args)

    def assert_full_setup(self, args, overrides=None, *, host_only=False):
        capture, setup, cargo = self.invoke(args, overrides)
        self.assertEqual(capture.call_count, 2)
        metadata = ["cargo", "metadata", "--locked", "--format-version=1"]
        if host_only:
            metadata.extend(["--filter-platform", "host-tuple"])
        self.assertEqual(capture.call_args_list[0].args[0], metadata)
        self.assertEqual(capture.call_args_list[1].args[0], [
            runner.sys.executable, str(runner.ROOT / "package.py"), "--profile", "dev", "--print-artifacts",
        ])
        self.assertEqual([(call.args[0][0], call.kwargs.get("cwd")) for call in setup.call_args_list], [
            ("npm", runner.ROOT / "tool/pi-tools"), ("npm", runner.ROOT / "workflow/opencode-runtime"),
            (runner.sys.executable, runner.ROOT), ("node", runner.ROOT),
        ])
        cargo.assert_called_once()
        targets = ["--workspace", "--no-fail-fast", *args[1:]] if args[0] == "full" else args
        self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *targets])
        env = cargo.call_args.kwargs["env"]
        self.assertEqual(env.get("PROTEUS_TEST_HARNESS_ROOT"), "/pinned")
        self.assertEqual(env.get("PROTEUS_TEST_SESSION_STORAGE_MODULE"), "/fixtures/storage")
        self.assertEqual(env.get("PROTEUS_TEST_MODULE_ARTIFACTS"), str(runner.ROOT / "dist/.artifacts/dev.json"))
        self.assertEqual(env.get("PROTEUS_HOOK_SDK_ROOT"), "/pinned/examples/modules/hook-process")

    def test_mixed_or_overridden_reference_bin_keeps_full_setup(self):
        ref = "proteus-reference-module"
        args = ["-p", ref, "--bin", ref]
        for argv, env in (
            ([*args, "--test", "model_exports"], {}), ([*args, "--bins"], {}),
            ([*args, "--bin", ref], {}), (["-p", ref, "--bin", "other"], {}),
            (["-p", ref, "--bin", "patch_transaction"], {}), (["-p", ref, "--test", ref], {}),
            ([*args, "--target-dir", "custom"], {}), (args, {"PROTEUS_HOOK_SDK_ROOT": ""}),
        ):
            with self.subTest(argv=argv, env=env):
                self.assert_full_setup(argv, env)

    def assert_overrides_require_full_setup(self, args):
        for var in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_SESSION_STORAGE_MODULE",
                    "PROTEUS_TEST_MODULE_ARTIFACTS", "PROTEUS_HOOK_SDK_ROOT"):
            with self.subTest(var=var):
                self.assert_full_setup(args, {var: "/explicit/fixture"})

    def test_reference_cargo_fixtures_skip_setup_unless_overridden(self):
        for target, test in (
            ("model_exports", "reference_model_requires_explicit_implementation_in_opaque_module_config"),
            ("codex_compaction", "codex_compaction_uses_a_real_process_model_and_preserves_cold_history"),
        ):
            for args in reference_test_args(target, test):
                with self.subTest(args=args):
                    self.assert_cargo_only(args)
            with self.subTest(target=target):
                self.assert_overrides_require_full_setup(["-p", "proteus-reference-module", f"--test={target}"])

    def assert_core_fixture(self, target, test):
        for args in reference_test_args(target, test):
            with self.subTest(args=args):
                capture, setup, cargo = self.invoke(args)
                capture.assert_called_once()
                self.assertEqual(capture.call_args.args[0],
                                 ["cargo", "metadata", "--locked", "--format-version=1"])
                self.assertEqual(cargo.call_args.args[0], ["cargo", "test", "--locked", *args])
                env = cargo.call_args.kwargs["env"]
                self.assertEqual(env["PROTEUS_TEST_HARNESS_ROOT"], "/pinned")
                self.assertNotIn("PROTEUS_TEST_SESSION_STORAGE_MODULE", env)
                self.assertNotIn("PROTEUS_TEST_MODULE_ARTIFACTS", env)
                if target == "claude_command_hooks":
                    self.assertEqual(env.get("PROTEUS_HOOK_SDK_ROOT"), "/pinned/examples/modules/hook-process")
                    tests = sorted((runner.ROOT / "hook/claude-command-hooks/tests").glob("*.test.mjs"))
                    self.assertTrue(tests)
                    setup.assert_called_once_with(["node", "--test", *map(str, tests)],
                                                  cwd=runner.ROOT, env=env, check=True)
                else:
                    setup.assert_not_called()
                    self.assertNotIn("PROTEUS_HOOK_SDK_ROOT", env)

    def test_reference_core_fixtures_skip_packaging_unless_overridden(self):
        for target, test in (
            ("claude_command_hooks", "stop_continues_the_same_turn_then_persists_its_success"),
            ("context_preparation_interop",
             "python_preparation_is_model_free_and_uses_scope_not_workflow_message_names"),
            ("project_check_workflow", "deterministic_controller_records_git_failure_without_a_model"),
            ("topology_journal", "one_component_profile_preserves_pid_authority_cancellation_and_cold_journal"),
        ):
            with self.subTest(target=target):
                self.assert_core_fixture(target, test)
                self.assert_overrides_require_full_setup(["-p", "proteus-reference-module", f"--test={target}"])

    def test_reference_other_or_mixed_targets_keep_integration_preparation(self):
        selected = ["-p", "proteus-reference-module", "--test=patch_transaction"]
        capture, setup, _ = self.invoke(selected, {"PROTEUS_HOOK_SDK_ROOT": ""})
        self.assertEqual((capture.call_count, setup.call_count), (0, 0))
        model = ["-p", "proteus-reference-module", "--test=model_exports"]
        context = ["-p", "proteus-reference-module", "--test=context_preparation_interop"]
        project = ["-p", "proteus-reference-module", "--test=project_check_workflow"]
        for args in (
            ["full", "--test=claude_command_hooks"],
            ["-p", "proteus-reference-module", "--test=claude_*"],
            [*context, "--test=claude_command_hooks"],
            ["full", "--test=codex_compaction"],
            ["-p", "proteus-reference-module", "--test=codex_*"],
            ["-p", "proteus-reference-module", "--test=codex_model_resume"],
            ["-p", "proteus-reference-module", "--test=codex_compaction", "--test=codex_model_resume"],
            ["full", "--test=topology_journal"],
            ["-p", "proteus-reference-module", "--test=topology_*"],
            [*project, "--test=topology_journal"],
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
                self.assert_full_setup(args)

    def test_reference_wire_conformance_uses_cargo_fixture_only(self):
        ref = "proteus-reference-module"
        for args in (
            ["-p", ref, "--test", "conformance"],
            ["--test=conformance", "--package=" + ref, "--offline"],
            ["-p" + ref, "--test=conformance", "--locked", "--", "--nocapture"],
        ):
            with self.subTest(args=args):
                lock = [] if "--locked" in args else ["--locked"]
                self.assert_cargo_only(args, ["cargo", "test", *lock, *args])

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
            (["-pfile-tools", "-qp=" + ref, "--test=conformance"], {}),
            (["-qp=" + ref, "--test=unknown"], {}),
            (["-vp" + ref, "--test=conformance"], {"PROTEUS_HOOK_SDK_ROOT": ""}),
            *((selected, {key: ""})
              for key in ("PROTEUS_TEST_HARNESS_ROOT", "PROTEUS_TEST_MODULE_ARTIFACTS",
                          "PROTEUS_TEST_SESSION_STORAGE_MODULE", "PROTEUS_HOOK_SDK_ROOT")),
        ):
            with self.subTest(args=args, env=env):
                self.assert_full_setup(args, env)

    def test_plain_full_limits_only_the_metadata_lookup_to_host(self):
        for args, env, host_only in (
            (["full"], {}, True),
            (["full"], {"CARGO_BUILD_TARGET": "custom-host"}, False),
            (["full"], {"CARGO_BUILD_TARGET": ""}, False),
            (["full", "--target=custom-host"], {}, False),
            (["full", "--no-run"], {}, False),
        ):
            with self.subTest(args=args, env=env):
                self.assert_full_setup(args, env, host_only=host_only)

    def test_full_and_reference_keep_integration_preparation(self):
        for args in (
            ["full"], ["full", "--no-run"],
            ["--package", "proteus-reference-module", "--", "--no-run"],
            ["--package", "proteus-reference-module"],
            ["--package=proteus-reference-module"], ["-pproteus-reference-module"],
        ):
            with self.subTest(args=args):
                self.assert_full_setup(args, host_only=args == ["full"])
