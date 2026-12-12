"""Build scope, recorded Cargo outputs and independent package publication."""
from dataclasses import replace
import importlib.util
from io import StringIO
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import zipfile

spec = importlib.util.spec_from_file_location("module_package", Path(__file__).parents[1] / "package.py")
package = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = package
spec.loader.exec_module(package)


class PackageTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="independent module tests ")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        (self.root / "LICENSE").write_text("synthetic license")
        for identity in ("one", "two"):
            folder = self.root / "components" / identity
            folder.mkdir(parents=True)
            (folder / "exports.json").write_text(json.dumps({"tool": [identity]}))
            (folder / "Cargo.toml").write_text(
                f'[package]\nname = "proteus-{identity}-module"\nversion = "1.0.0"\n'
                f'[package.metadata.proteus]\nid = "{identity}"\nimplementation = "tool/{identity}"\n')
            (self.root / "tool" / identity).mkdir(parents=True)
        self.packages = package.packages(self.root)
        self.outputs = {}
        for identity, item in self.packages.items():
            binary = self.root / "external cache/a-target/release" / item.binary
            binary.parent.mkdir(parents=True, exist_ok=True)
            binary.write_bytes(f"new {identity}".encode())
            binary.chmod(0o755)
            self.outputs[identity] = binary

    def build(self, identities, status=0, records=None):
        selected = [self.packages[identity] for identity in identities]
        if records is None:
            records = [{"reason": "compiler-artifact", "manifest_path": str(item.manifest),
                        "target": {"name": item.binary, "kind": ["bin"]}, "profile": {"test": False},
                        "executable": str(self.outputs[item.identity])} for item in selected]
            records.append({"reason": "build-finished", "success": True})
        result = subprocess.CompletedProcess(["cargo"], status, "\n".join(map(json.dumps, records)))
        with patch.object(package.subprocess, "run", return_value=result) as run:
            outputs = package.build(selected, "release", root=self.root)
        return outputs, run.call_args

    def test_one_package_build_uses_exact_artifact_and_no_other_build_roots(self):
        outputs, call = self.build(["one"])
        self.assertEqual(outputs, {"one": self.outputs["one"]})
        self.assertEqual(call.args[0], ["cargo", "build", "--locked", "--profile", "release",
            "--message-format=json-render-diagnostics", "-p", "proteus-one-module",
            "--bin", "proteus-one-module"])
        self.assertEqual(call.kwargs["cwd"], self.root)

    def test_complete_build_is_one_invocation_and_preserves_unselected_index_entries(self):
        outputs, call = self.build(["one", "two"])
        self.assertEqual(outputs, self.outputs)
        self.assertIn("--bins", call.args[0])
        before = json.loads(package.index_path("release", self.root).read_text())["packages"]["two"]
        self.build(["one"])
        after = json.loads(package.index_path("release", self.root).read_text())
        self.assertEqual(after["packages"]["two"], before)
        self.assertEqual(after["last_build"]["selected"], ["one"])

    def test_cargo_stdout_observation_has_no_build_or_publication_side_effects(self):
        selected = self.packages["one"]
        emitted = {"reason": "compiler-artifact",
                   "manifest_path": str(selected.manifest.relative_to(self.root)),
                   "target": {"name": selected.binary, "kind": ["bin"]},
                   "profile": {"test": False},
                   "executable": str(self.outputs["one"].relative_to(self.root))}
        diagnostics = StringIO()
        lines = [
            json.dumps({"reason": "compiler-message", "message": {"rendered": "first diagnostic\n"}}),
            "malformed Cargo output",
            json.dumps(dict(emitted, profile={"test": True}, executable="ignored-test")),
            json.dumps(dict(emitted, target={"name": "transitive", "kind": ["lib"]})),
            json.dumps(emitted),
            json.dumps({"reason": "build-finished", "success": True}),
        ]

        self.assertEqual(
            package._collect_cargo_artifacts("\r\n".join(lines), [selected], self.root, diagnostics),
            ({"one": [self.outputs["one"]]}, [True], {selected.binary, "transitive"}, True),
        )
        self.assertEqual(diagnostics.getvalue(), "first diagnostic\nmalformed Cargo output\n")
        self.assertFalse(package.index_path("release", self.root).exists())

    def test_cargo_records_keep_unicode_separators_inside_json(self):
        item = self.packages["one"]
        name = self.root / "generated\u2028on\u2029build"
        name.write_bytes(b"valid fixture")
        # The first event exceeds two batching windows. The artifact after it
        # must still be recognized and the rendered diagnostic left intact.
        rendered = "warning\u2028here\u2029" + "x" * (3 * 64 * 1024) + "\n"
        records = [
            {"reason": "compiler-message", "message": {"rendered": rendered}},
            {"reason": "compiler-artifact", "manifest_path": str(item.manifest),
             "target": {"name": item.binary, "kind": ["bin"]}, "profile": {"test": False},
             "executable": str(name)},
            {"reason": "build-finished", "success": True},
        ]
        diagnostics = StringIO()
        wire = "\r\n".join(json.dumps(event, ensure_ascii=False) for event in records)
        self.assertEqual(
            package._collect_cargo_artifacts(wire, [item], self.root, diagnostics),
            ({"one": [name]}, [True], {item.binary}, False),
        )
        self.assertEqual(diagnostics.getvalue(), rendered)

    def test_failed_build_never_replaces_recorded_outputs(self):
        self.build(["one"])
        path = package.index_path("release", self.root)
        before = path.read_bytes()
        with self.assertRaises(subprocess.CalledProcessError):
            self.build(["one"], status=1)
        self.assertEqual(path.read_bytes(), before)

    def test_missing_duplicate_wrong_or_incomplete_artifacts_are_rejected(self):
        item = self.packages["one"]
        event = {"reason":"compiler-artifact", "manifest_path": str(item.manifest),
                 "target":{"name":item.binary,"kind":["bin"]}, "profile":{"test":False},
                 "executable":str(self.outputs["one"])}
        finished = {"reason":"build-finished","success":True}
        for records in ([finished], [event, event, finished], [event],
                        [dict(event, manifest_path=str(self.packages["two"].manifest)), finished],
                        [event, dict(finished, success=False)], [event, dict(finished, success=1)],
                        [dict(event, executable=str(self.root / "missing")), finished]):
            with self.subTest(records=records), self.assertRaises(SystemExit):
                self.build(["one"], records=records)
        self.assertFalse(package.index_path("release", self.root).exists())

    def test_reuse_uses_recorded_external_path_without_cargo(self):
        self.build(["one"])
        with patch.object(package.subprocess, "run") as run:
            self.assertEqual(package.reuse([self.packages["one"]], "release", self.root),
                             {"one": self.outputs["one"]})
            with self.assertRaises(SystemExit):
                package.reuse([self.packages["two"]], "release", self.root)
        run.assert_not_called()

    def test_install_updates_only_selected_binary_and_its_metadata(self):
        destination = self.root / "runtime"
        (destination / "bin").mkdir(parents=True)
        other = destination / "bin/proteus-two-module"
        other.write_bytes(b"other module")
        package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        self.assertEqual(other.read_bytes(), b"other module")
        self.assertEqual((destination / "bin/proteus-one-module").read_bytes(), b"new one")
        manifest = json.loads((destination / "share/modules/one/module.json").read_text())
        self.assertEqual(manifest["exports"], {"tool": ["one"]})
        self.assertEqual(manifest["command"], ["bin/proteus-one-module"])

    def test_staging_same_module_in_new_root_preserves_previous_generation(self):
        item = self.packages["one"]
        first, second = (self.root / "generations" / version for version in ("A", "B"))
        package.install(item, self.outputs["one"], first, self.root)
        manifest_path = Path("share/modules/one/module.json")
        previous_manifest = (first / manifest_path).read_bytes()
        executable = Path(*json.loads(previous_manifest)["command"])
        previous_binary = (first / executable).read_bytes()
        previous_digest = package.file_sha256(first / executable)
        self.assertEqual(json.loads(previous_manifest)["sha256"], previous_digest)

        upgraded = replace(item, version="2.0.0")
        output = self.outputs["one"]
        output.write_bytes(b"updated module")
        with self.assertRaisesRegex(SystemExit, "artifact changed before publication"):
            package.install(upgraded, output, second, self.root, expected_sha256=previous_digest)
        self.assertFalse((second / manifest_path).exists())
        self.assertFalse((second / executable).exists())
        self.assertEqual((first / manifest_path).read_bytes(), previous_manifest)
        self.assertEqual((first / executable).read_bytes(), previous_binary)

        new_digest = package.file_sha256(output)
        package.install(upgraded, output, second, self.root, expected_sha256=new_digest)
        new_manifest = json.loads((second / manifest_path).read_bytes())
        self.assertEqual(new_manifest["id"], json.loads(previous_manifest)["id"])
        self.assertEqual(new_manifest["version"], "2.0.0")
        self.assertEqual(new_manifest["command"], [executable.as_posix()])
        self.assertEqual(new_manifest["sha256"], new_digest)
        self.assertEqual(package.file_sha256(second / executable), new_digest)
        self.assertEqual((first / manifest_path).read_bytes(), previous_manifest)
        self.assertEqual((first / executable).read_bytes(), previous_binary)

    def test_selected_install_does_not_read_unrelated_package_payloads(self):
        self.build(["one"])
        unrelated = self.root / "components/two"
        for filename, invalid in (
            ("exports.json", "{"),
            ("model-connections.json", "{}"),
        ):
            path = unrelated / filename
            original = path.read_bytes() if path.exists() else None
            path.write_text(invalid)
            with self.subTest(filename=filename):
                destination = self.root / f"runtime-{filename}"
                package.main(["--package", "one", "--no-build", "--install", str(destination)],
                             root=self.root)
                self.assertEqual((destination / "bin/proteus-one-module").read_bytes(), b"new one")
                self.assertFalse((destination / "share/modules/two").exists())
                for args in (["--package", "two"], []):
                    with self.assertRaises(ValueError):
                        package.main([*args, "--no-build", "--print-artifacts"], root=self.root)
                with self.assertRaises(ValueError):
                    package.packages(self.root)
            if original is None:
                path.unlink()
            else:
                path.write_bytes(original)

    def test_selected_package_still_rejects_duplicate_workspace_ids(self):
        manifest = self.root / "components/two/Cargo.toml"
        manifest.write_text(manifest.read_text().replace('id = "two"', 'id = "one"'))
        with self.assertRaisesRegex(SystemExit, "Duplicate module package: one"):
            package.main(["--package", "one", "--no-build", "--print-artifacts"], root=self.root)

    def test_author_owned_model_creation_presets_survive_package_delivery(self):
        component = self.root / "components/one"
        (component / "exports.json").write_text(json.dumps({"model": ["*"]}))
        preset = {"id": "third-party", "title": "Other service", "description": "Synthetic preset",
                  "module_id": "my-service", "module_config": {"implementation": "synthetic"},
                  "env_allowlist": ["PATH", "SYNTHETIC_API_KEY"],
                  "auth": {"command": ["local-auth"], "credential_file_key": "credential_file"}}
        (component / "model-connections.json").write_text(json.dumps([preset]))
        selected = package.packages(self.root)["one"]
        destination = self.root / "runtime"
        package.install(selected, self.outputs["one"], destination, self.root)
        manifest = json.loads((destination / "share/modules/one/module.json").read_text())
        self.assertEqual(manifest["model_connections"], [preset])
        self.assertEqual(manifest["exports"], {"model": ["*"]})
        self.assertEqual(manifest["model_connections"][0]["module_id"], "my-service")

    def test_invalid_or_unexported_creation_presets_are_rejected_before_install(self):
        component = self.root / "components/one"
        preset = {"id": "other", "title": "Other", "description": "Synthetic",
                  "module_id": "one", "module_config": {}, "env_allowlist": ["PATH"]}
        (component / "exports.json").write_text(json.dumps({"model": ["one"]}))
        path = component / "model-connections.json"
        for presets in ([{**preset, "module_id": "not-exported"}], [{**preset, "env_allowlist": ["NOT AN ENV NAME"]}],
                        [{**preset, "module_id": "*"}], [preset, preset],
                        [{**preset, "auth": {"command": [], "credential_file_key": "auth_file"}}],
                        [{**preset, "auth": {"command": ["auth\nlogin"], "credential_file_key": "auth_file"}}]):
            path.write_text(json.dumps(presets))
            with self.subTest(presets=presets), self.assertRaises(ValueError):
                package.packages(self.root)

    def test_zip_contains_one_executable_with_licenses_and_metadata(self):
        archive = package.archive(self.packages["one"], self.outputs["one"], self.root / "dist", self.root)
        with zipfile.ZipFile(archive) as zipped:
            self.assertIsNone(zipped.testzip())
            self.assertEqual(zipped.read("bin/proteus-one-module"), b"new one")
            self.assertEqual(zipped.getinfo("bin/proteus-one-module").external_attr >> 16 & 0o111, 0o111)
            self.assertIn("share/modules/one/licenses/LICENSE", zipped.namelist())
            self.assertFalse(any("two" in name for name in zipped.namelist()))

    @unittest.skipUnless(hasattr(time, "tzset"), "requires POSIX timezone switching")
    def test_zip_bytes_ignore_input_mtime_and_local_timezone(self):
        item, binary = self.packages["one"], self.outputs["one"]
        digest = package.file_sha256(binary)
        sums = []
        self.addCleanup(time.tzset)  # restore after patch.dict restores TZ
        for zone, timestamp in (("UTC0", 1_000_000_000), ("EST5", 1_200_000_000)):
            with patch.dict(os.environ, TZ=zone):
                time.tzset()
                os.utime(binary, (timestamp, timestamp))
                archive = package.archive(item, binary, self.root / "dist", self.root,
                                          expected_sha256=digest)
                self.assertEqual(binary.stat().st_mtime, timestamp)
                sums.append(package.file_sha256(archive))
        self.assertEqual(sums[0], sums[1])

    def test_zip_uses_same_staged_payload_without_installing_it(self):
        item = self.packages["one"]
        notice = item.implementation / "upstream" / "NOTICE"
        notice.parent.mkdir()
        notice.write_text("synthetic provenance")
        destination = self.root / "installed"
        package.install(item, self.outputs["one"], destination, self.root)
        with patch.object(package.os, "replace", wraps=package.os.replace) as replace:
            archive = package.archive(item, self.outputs["one"], self.root / "dist", self.root)
        self.assertEqual(replace.call_count, 1)
        self.assertEqual(replace.call_args.args[1], archive)
        with zipfile.ZipFile(archive) as zipped:
            self.assertEqual(zipped.namelist(), sorted(self.snapshot(destination)))
            for entry in zipped.infolist():
                target = destination / entry.filename
                self.assertEqual(zipped.read(entry), target.read_bytes())
                self.assertEqual(entry.external_attr >> 16, target.stat().st_mode)

    def test_reuse_rejects_changed_bytes_metadata_and_missing_digest(self):
        self.build(["one"])
        index_path = package.index_path("release", self.root)
        index = json.loads(index_path.read_text())
        for field, value in (("sha256", None), ("version", "2.0.0"), ("exports", {})):
            with self.subTest(field=field):
                changed = json.loads(json.dumps(index))
                changed["packages"]["one"][field] = value
                index_path.write_text(json.dumps(changed))
                with self.assertRaises(SystemExit):
                    package.reuse([self.packages["one"]], "release", self.root)
        index_path.write_text(json.dumps(index))
        self.outputs["one"].write_bytes(b"changed artifact")
        with self.assertRaises(SystemExit):
            package.reuse([self.packages["one"]], "release", self.root)

    def snapshot(self, destination):
        return {str(path.relative_to(destination)): (path.read_bytes(), path.stat().st_mode)
                for path in destination.rglob("*") if path.is_file()}

    def test_staging_and_each_publish_failure_preserve_entire_selected_package(self):
        destination = self.root / "runtime"
        package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        package.install(self.packages["two"], self.outputs["two"], destination, self.root)
        previous = self.snapshot(destination)
        self.outputs["one"].write_bytes(b"updated one")
        (self.root / "LICENSE").write_text("updated license")
        real_copy = package.shutil.copy2
        real_replace = package.os.replace
        for phase, count in (("stage", 1), ("stage", 2), ("backup", 2),
                             ("publish", 1), ("publish", 2), ("publish", 3)):
            calls = 0
            def copy(source, target):
                nonlocal calls
                selected = ((phase == "stage" and ".stage-" in str(target)) or
                            (phase == "backup" and ".rollback-" in str(target)))
                if selected:
                    calls += 1
                    if calls == count:
                        Path(target).write_bytes(b"partial")
                        raise OSError("injected copy failure")
                return real_copy(source, target)
            def publish(source, target):
                nonlocal calls
                if phase == "publish" and ".stage-" in str(source):
                    calls += 1
                    if calls == count:
                        raise OSError("injected publication failure")
                return real_replace(source, target)
            with self.subTest(phase=phase, count=count), \
                 patch.object(package.shutil, "copy2", side_effect=copy), \
                 patch.object(package.os, "replace", side_effect=publish), self.assertRaises(OSError):
                package.install(self.packages["one"], self.outputs["one"], destination, self.root)
            self.assertEqual(self.snapshot(destination), previous)

    def test_failed_first_install_removes_new_outputs(self):
        destination = self.root / "runtime"
        real_replace = package.os.replace
        def fail_metadata(source, target):
            if Path(target).name == "module.json":
                raise OSError("injected metadata failure")
            return real_replace(source, target)
        with patch.object(package.os, "replace", side_effect=fail_metadata), self.assertRaises(OSError):
            package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        self.assertEqual(self.snapshot(destination), {})

    def test_failed_restore_retains_previous_binary_with_diagnostic(self):
        destination = self.root / "runtime"
        package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        self.outputs["one"].write_bytes(b"updated one")
        real_replace = package.os.replace
        def fail(source, target):
            source, target = Path(source), Path(target)
            if target.name == "module.json" and ".stage-" in source.name:
                raise OSError("injected publication failure")
            if target.name == "proteus-one-module" and ".rollback-" in source.name:
                raise OSError("injected restore failure")
            return real_replace(source, target)
        with patch.object(package.os, "replace", side_effect=fail), self.assertRaises(OSError) as caught:
            package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        backups = list(destination.rglob("*.rollback-*"))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_bytes(), b"new one")
        self.assertIn(str(backups[0]), "\n".join(caught.exception.__notes__))
        self.assertFalse(list(destination.rglob("*.stage-*")))

    def test_digest_checks_staged_bytes_before_install_or_zip_publication(self):
        destination = self.root / "runtime"
        package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        previous = self.snapshot(destination)
        digest = package.file_sha256(self.outputs["one"])
        real_copy = package.shutil.copy2
        def mutate_copy(source, target):
            result = real_copy(source, target)
            if Path(source) == self.outputs["one"]:
                Path(target).write_bytes(b"artifact changed during copy")
            return result
        with patch.object(package.shutil, "copy2", side_effect=mutate_copy):
            with self.assertRaises(SystemExit):
                package.install(self.packages["one"], self.outputs["one"], destination, self.root,
                                expected_sha256=digest)
            with self.assertRaises(SystemExit):
                package.archive(self.packages["one"], self.outputs["one"], self.root / "zip", self.root,
                                expected_sha256=digest)
        self.assertEqual(self.snapshot(destination), previous)
        self.assertFalse((self.root / "zip/one.zip").exists())

    def test_invalid_selection_fails_before_cargo(self):
        with patch.object(package, "build") as build:
            for args in (["--package", "missing"], ["--package", "one", "--package", "one"],
                         ["--install", str(self.root)]):
                with self.subTest(args=args), self.assertRaises(SystemExit):
                    package.main(args, root=self.root)
            build.assert_not_called()


if __name__ == "__main__":
    unittest.main()
