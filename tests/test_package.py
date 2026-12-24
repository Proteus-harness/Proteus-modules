"""Build scope, recorded Cargo outputs and independent package publication."""
from dataclasses import replace
import importlib.util
from io import StringIO
import json
import os
from pathlib import Path
from runpy import run_path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
import zipfile

write_package = run_path(str(Path(__file__).with_name("module_package_fixture.py")))["write_package"]

spec = importlib.util.spec_from_file_location("module_package", Path(__file__).parents[1] / "package.py")
package = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = package
spec.loader.exec_module(package)


def cargo_artifact(item, executable, *, manifest=None):
    return {"reason": "compiler-artifact", "manifest_path": str(item.manifest if manifest is None else manifest),
            "target": {"name": item.binary, "kind": ["bin"]}, "profile": {"test": False},
            "executable": str(executable)}


class PackageTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="independent module tests ")
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        (self.root / "LICENSE").write_text("synthetic license")
        for identity in ("one", "two"):
            write_package(self.root, identity, component_name=identity, version="1.0.0")
        self.packages = {
            identity: package.load_package(identity, metadata)
            for identity, metadata in package.package_index(self.root).items()
        }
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
            records = [cargo_artifact(item, self.outputs[item.identity]) for item in selected]
            records.append({"reason": "build-finished", "success": True})
        with patch.object(package.subprocess, "Popen") as run:
            child = run.return_value.__enter__.return_value
            child.stdout = StringIO("\n".join(map(json.dumps, records)))
            child.wait.return_value = status
            outputs = package._build_artifacts(selected, "release", root=self.root)
        return outputs, run.call_args

    def test_one_package_build_uses_exact_artifact_and_no_other_build_roots(self):
        outputs, call = self.build(["one"])
        payload = self.outputs["one"]
        self.assertEqual(outputs, {"one": package.VerifiedArtifact(payload, package.file_sha256(payload))})
        self.assertEqual(call.args[0], ["cargo", "build", "--locked", "--profile", "release",
            "--message-format=json-render-diagnostics", "-p", "proteus-one-module",
            "--bin", "proteus-one-module"])
        self.assertEqual(call.kwargs["cwd"], self.root)

    def test_complete_build_is_one_invocation_and_preserves_unselected_index_entries(self):
        outputs, call = self.build(["one", "two"])
        self.assertEqual(outputs, {
            identity: package.VerifiedArtifact(path, package.file_sha256(path))
            for identity, path in self.outputs.items()
        })
        self.assertIn("--bins", call.args[0])
        before = json.loads(package.index_path("release", self.root).read_text())["packages"]["two"]
        self.build(["one"])
        after = json.loads(package.index_path("release", self.root).read_text())
        self.assertEqual(after["packages"]["two"], before)
        self.assertEqual(after["last_build"]["selected"], ["one"])

    @unittest.skipUnless(os.name == "posix", "fixture uses a Cargo executable script")
    def test_fresh_build_recovers_bad_generated_receipt(self):
        item = self.packages["one"]
        destination = package.index_path("release", self.root)
        destination.parent.mkdir(parents=True)
        records = [cargo_artifact(item, self.outputs["one"]),
                   {"reason": "build-finished", "success": True}]
        wire = "\n".join(map(json.dumps, records))
        cargo = self.root / "cargo"
        cargo.write_text(f"#!{sys.executable}\nimport sys\nsys.stdout.write({wire!r})\n")
        cargo.chmod(0o755)
        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ.get("PATH", ""))
        for damaged in (b'{"packages":', b'\xff', b'[]', b'{"packages":[]}'):
            destination.write_bytes(damaged)
            with self.subTest(damaged=damaged, reuse=True):
                with self.assertRaisesRegex(SystemExit, "rebuild .* without --no-build"):
                    package._reuse_artifacts([item], root=self.root)
                self.assertEqual(destination.read_bytes(), damaged)
            with self.subTest(damaged=damaged, failed_build=True):
                with self.assertRaises(subprocess.CalledProcessError):
                    self.build(["one"], status=101)
                self.assertEqual(destination.read_bytes(), damaged)
            with self.subTest(damaged=damaged, successful_build=True):
                outputs = package._build_artifacts([item], env=env, root=self.root)
                self.assertEqual(package._reuse_artifacts([item], root=self.root), outputs)
                self.assertEqual(set(json.loads(destination.read_bytes())["packages"]), {"one"})

    def test_cargo_stdout_observation_has_no_build_or_publication_side_effects(self):
        selected = self.packages["one"]
        emitted = cargo_artifact(selected, self.outputs["one"].relative_to(self.root),
                                 manifest=selected.manifest.relative_to(self.root))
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
            package._collect_cargo_artifacts(StringIO("\r\n".join(lines)), [selected], self.root, diagnostics),
            ({"one": [self.outputs["one"]]}, [True], {selected.binary, "transitive"}, True),
        )
        self.assertEqual(diagnostics.getvalue(), "first diagnostic\nmalformed Cargo output\n")
        self.assertFalse(package.index_path("release", self.root).exists())

    def test_cargo_records_keep_unicode_separators_inside_json(self):
        item = self.packages["one"]
        name = self.root / "generated\u2028on\u2029build"
        name.write_bytes(b"valid fixture")
        # The first event exceeds a typical pipe buffer. The artifact after it
        # must still be recognized and the rendered diagnostic left intact.
        rendered = "warning\u2028here\u2029" + "x" * (3 * 64 * 1024) + "\n"
        records = [
            {"reason": "compiler-message", "message": {"rendered": rendered}},
            cargo_artifact(item, name),
            {"reason": "build-finished", "success": True},
        ]
        diagnostics = StringIO()
        wire = "\r\n".join(json.dumps(event, ensure_ascii=False) for event in records)
        self.assertEqual(
            package._collect_cargo_artifacts(StringIO(wire), [item], self.root, diagnostics),
            ({"one": [name]}, [True], {item.binary}, False),
        )
        self.assertEqual(diagnostics.getvalue(), rendered)

    @unittest.skipUnless(os.name == "posix", "fixture uses a Cargo executable script")
    def test_build_observes_diagnostic_before_cargo_exits(self):
        item = self.packages["one"]
        notice = "first diagnostic"
        acknowledged = self.root / "diagnostic-seen"
        cargo = self.root / "cargo"
        records = (
            {"reason": "compiler-message", "message": {"rendered": notice}},
            cargo_artifact(item, self.outputs["one"]),
            {"reason": "build-finished", "success": True},
        )
        cargo.write_text(
            f"#!{sys.executable}\n"
            "import json, pathlib, sys, time\n"
            f"records = {records!r}\n"
            f"path = pathlib.Path({str(acknowledged)!r})\n"
            "print(json.dumps(records[0]), flush=True)\n"
            "deadline = time.monotonic() + 3\n"
            "while not path.exists():\n"
            "    if time.monotonic() > deadline:\n"
            "        sys.exit(42)\n"
            "    time.sleep(0.01)\n"
            "print(json.dumps(records[1]))\n"
            "print(json.dumps(records[2]))\n"
        )
        cargo.chmod(0o755)

        class Sink(StringIO):
            def write(self, text):
                if text == notice:
                    acknowledged.touch()
                return super().write(text)

        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ.get("PATH", ""))
        with patch.object(package.sys, "stderr", Sink()):
            outputs = package._build_artifacts([item], "release", env=env, root=self.root)
        self.assertEqual(outputs["one"].path, self.outputs["one"])
        self.assertTrue(acknowledged.exists())

    @unittest.skipUnless(os.name == "posix", "fixture uses a Cargo executable script")
    def test_build_reads_utf8_cargo_diagnostics_without_a_utf8_locale(self):
        item = self.packages["one"]
        notice = "warning: сообщение λ\n"
        records = (
            {"reason": "compiler-message", "message": {"rendered": notice}},
            cargo_artifact(item, self.outputs["one"].relative_to(self.root),
                           manifest=item.manifest.relative_to(self.root)),
            {"reason": "build-finished", "success": True},
        )
        wire = "\n".join(json.dumps(row, ensure_ascii=False) for row in records).encode()
        cargo = self.root / "cargo"
        cargo.write_text(
            f"#!{sys.executable}\nimport sys\nsys.stdout.buffer.write({wire!r})\n",
            encoding="utf-8",
        )
        cargo.chmod(0o755)
        script = (
            "import codecs, locale, runpy, sys\n"
            "from pathlib import Path\n"
            "assert not sys.flags.utf8_mode\n"
            "assert codecs.lookup(locale.getpreferredencoding(False)).name == 'ascii'\n"
            "runpy.run_path(sys.argv[1])['main'](['--package', 'one', '--print-artifacts'], "
            "root=Path(sys.argv[2]))\n"
        )
        env = dict(os.environ, LC_ALL="C", PYTHONCOERCECLOCALE="0", PYTHONUTF8="0",
                   PYTHONIOENCODING="utf-8",
                   PATH=str(self.root) + os.pathsep + os.environ.get("PATH", ""))
        result = subprocess.run([sys.executable, "-c", script, package.__file__, str(self.root)],
                                env=env, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        self.assertEqual(json.loads(result.stdout), {"one": str(self.outputs["one"])})
        self.assertIn(notice.encode(), result.stderr)

    @unittest.skipUnless(os.name == "posix", "fixture uses POSIX flock and a Cargo script")
    def test_parallel_builds_preserve_disjoint_receipts(self):
        import fcntl
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event, local

        # Both real subprocesses compile into different target directories.
        # Substitute only Cargo's emitted records; use the actual package IO.
        targets = {identity: self.root / f"{identity}-target" for identity in self.packages}
        outputs = {}
        records = {}
        for identity, item in self.packages.items():
            target = targets[identity]
            binary = target / "release" / item.binary
            binary.parent.mkdir(parents=True)
            binary.write_bytes(identity.encode())
            outputs[identity] = binary
            records[item.binary] = (str(target), [
                cargo_artifact(item, binary), {"reason": "build-finished", "success": True},
            ])
        cargo = self.root / "cargo"
        cargo.write_text(
            f"#!{sys.executable}\n"
            "import json, sys\n"
            f"records = {records!r}\n"
            "target, events = records[sys.argv[sys.argv.index('-p') + 1]]\n"
            "assert target == sys.argv[sys.argv.index('--target-dir') + 1]\n"
            "for event in events: print(json.dumps(event))\n"
        )
        cargo.chmod(0o755)
        env = dict(os.environ, PATH=str(self.root) + os.pathsep + os.environ.get("PATH", ""))

        at_first_publish = Event()
        second_attempted = Event()
        release_first = Event()
        caller = local()
        original_publish = package.atomic_json
        original_flock = fcntl.flock

        def observe_lock(fd, operation):
            if caller.identity == "two":
                second_attempted.set()
            return original_flock(fd, operation)

        def pause_first_publish(value, destination):
            if caller.identity == "one":
                at_first_publish.set()
                if not release_first.wait(10):
                    raise TimeoutError("first receipt was not released")
            original_publish(value, destination)
            if caller.identity == "two":
                # Without the lock the second receipt actually publishes here,
                # before the first replaces it with its stale snapshot.
                second_attempted.set()

        def build(identity):
            caller.identity = identity
            return package._build_artifacts(
                [self.packages[identity]], "release", targets[identity], env=env, root=self.root,
            )

        with (patch.object(package, "atomic_json", side_effect=pause_first_publish),
              patch.object(fcntl, "flock", side_effect=observe_lock),
              ThreadPoolExecutor(max_workers=2) as pool):
            first = pool.submit(build, "one")
            try:
                self.assertTrue(at_first_publish.wait(10), "first build never reached publication")
                second = pool.submit(build, "two")
                self.assertTrue(second_attempted.wait(10), "second build never reached publication")
            finally:
                release_first.set()
            self.assertEqual(first.result(timeout=10)["one"].path, outputs["one"])
            self.assertEqual(second.result(timeout=10)["two"].path, outputs["two"])

        def reuse():
            return package._reuse_artifacts(list(self.packages.values()), "release", self.root)
        self.assertEqual({identity: artifact.path for identity, artifact in reuse().items()}, outputs)
        outputs["two"].write_bytes(b"changed artifact")
        with self.assertRaisesRegex(SystemExit, "recorded artifact bytes have changed"):
            reuse()

    @unittest.skipIf(os.name == "nt", "fixture distinguishes POSIX process signals")
    def test_build_stops_child_after_diagnostic_consumer_closes(self):
        item = self.packages["one"]
        payload = {"reason": "compiler-message", "message": {"rendered": "fixture diagnostic"}}
        popen = subprocess.Popen

        class ClosedDiagnostics(StringIO):
            def write(self, value):
                if value == "fixture diagnostic":
                    raise BrokenPipeError("diagnostic receiver closed")
                return super().write(value)

        for ignore_term, expected in ((False, -15), (True, -9)):
            with self.subTest(ignore_term=ignore_term):
                setup = "signal.signal(signal.SIGTERM, signal.SIG_IGN); " if ignore_term else ""
                code = ("import signal,sys,time; " + setup
                        + "print(sys.argv[1], flush=True); time.sleep(2)")
                command = [sys.executable, "-c", code, json.dumps(payload)]
                children = []

                def launch(_command, **kwargs):
                    child = popen(command, **kwargs)
                    children.append(child)
                    return child

                with (patch.object(package.subprocess, "Popen", side_effect=launch),
                      patch.object(package.sys, "stderr", ClosedDiagnostics()),
                      self.assertRaisesRegex(BrokenPipeError, "diagnostic receiver closed")):
                    package._build_artifacts([item], root=self.root)
                self.assertEqual(len(children), 1)
                self.assertEqual(children[0].returncode, expected)
                self.assertFalse(package.index_path("release", self.root).exists())

    def test_failed_build_never_replaces_recorded_outputs(self):
        self.build(["one"])
        path = package.index_path("release", self.root)
        before = path.read_bytes()
        with self.assertRaises(subprocess.CalledProcessError):
            self.build(["one"], status=1)
        self.assertEqual(path.read_bytes(), before)

    def test_missing_duplicate_wrong_or_incomplete_artifacts_are_rejected(self):
        item = self.packages["one"]
        event = cargo_artifact(item, self.outputs["one"])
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
        with patch.object(package.subprocess, "Popen") as run:
            self.assertEqual(package._reuse_artifacts([self.packages["one"]], "release", self.root),
                             {"one": package.VerifiedArtifact(self.outputs["one"],
                                                               package.file_sha256(self.outputs["one"]))})
            with self.assertRaises(SystemExit):
                package._reuse_artifacts([self.packages["two"]], "release", self.root)
        run.assert_not_called()

    def test_no_build_checks_each_binary_at_the_consumer_boundary(self):
        self.build(["one", "two"])
        digests = {path: package.file_sha256(path) for path in self.outputs.values()}
        for options in (["--print-artifacts"], ["--bundle", str(self.root / "installed")],
                        ["--output", str(self.root / "archives")]):
            with (self.subTest(options=options),
                  patch.object(sys, "stdout", new_callable=StringIO) as out,
                  patch.object(package, "file_sha256", wraps=package.file_sha256) as digest):
                package.main(["--no-build", *options], root=self.root)
            reads = [call.args[0] for call in digest.call_args_list]
            if options[0] == "--print-artifacts":
                self.assertEqual(reads, list(self.outputs.values()))
                self.assertEqual(json.loads(out.getvalue()),
                                 {identity: str(path) for identity, path in self.outputs.items()})
            else:
                self.assertEqual(len(reads), 2)
                self.assertTrue(all(path not in digests for path in reads))
        for identity, binary in self.outputs.items():
            manifest = Path(f"share/modules/{identity}/module.json")
            saved = json.loads((self.root / "installed" / manifest).read_text())
            with zipfile.ZipFile(self.root / "archives" / f"{identity}.zip") as archive:
                self.assertEqual(json.loads(archive.read(manifest.as_posix())), saved)
            self.assertEqual(saved["sha256"], digests[binary])

    def test_no_build_refuses_changed_last_binary_without_publishing_earlier_packages(self):
        self.build(["one", "two"])
        for flag, name in (("--bundle", "installed"), ("--output", "archives")):
            destination = self.root / name
            args = ["--no-build", flag, str(destination)]
            with patch.object(sys, "stdout", new_callable=StringIO):
                package.main(args, root=self.root)
            previous = self.snapshot(destination)
            binary = self.outputs["two"]
            before = binary.read_bytes()
            try:
                binary.write_bytes(b"the recorded bytes are different")
                with (self.assertRaisesRegex(SystemExit, "artifact changed before publication"),
                      patch.object(sys, "stdout", new_callable=StringIO) as out):
                    package.main(args, root=self.root)
                self.assertEqual(out.getvalue(), "")
                self.assertEqual(self.snapshot(destination), previous)
                with (self.assertRaisesRegex(SystemExit, "recorded artifact bytes have changed"),
                      patch.object(sys, "stdout", new_callable=StringIO) as out):
                    package.main(["--no-build", "--print-artifacts"], root=self.root)
                self.assertEqual(out.getvalue(), "")
            finally:
                binary.write_bytes(before)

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
        selected = package.load_package("one", package.package_index(self.root)["one"])
        destination = self.root / "runtime"
        package.install(selected, self.outputs["one"], destination, self.root)
        manifest = json.loads((destination / "share/modules/one/module.json").read_text())
        self.assertEqual(manifest["model_connections"], [preset])
        self.assertEqual(manifest["exports"], {"model": ["*"]})
        self.assertEqual(manifest["model_connections"][0]["module_id"], "my-service")

    def test_stock_model_presets_and_metadata_are_utf8_under_ascii_locale(self):
        root = Path(package.__file__).resolve().parent
        component = self.root / "components/one"
        (component / "exports.json").write_text(json.dumps({"model": ["*"]}), encoding="utf-8")
        presets = root / "components/model-pack-module/model-connections.json"
        (component / "model-connections.json").write_bytes(presets.read_bytes())
        script = """
from pathlib import Path
from runpy import run_path
import json, sys

packager = run_path(sys.argv[1])
root, binary = map(Path, sys.argv[2:])
assert sys.flags.utf8_mode == 0
item = packager['load_package']('one', packager['package_index'](root)['one'])
destination = root / 'runtime'
packager['install'](item, binary, destination, root)
manifest = destination / 'share/modules/one/module.json'
expected = json.loads((root / 'components/one/model-connections.json').read_bytes())
assert json.loads(manifest.read_bytes().decode('utf-8'))['model_connections'] == expected
atomic = root / 'generated.json'
packager['atomic_json']({'title': expected[0]['description']}, atomic)
assert expected[0]['description'].encode('utf-8') in atomic.read_bytes()
"""
        result = subprocess.run(
            [sys.executable, "-B", "-c", script, str(root / "package.py"), str(self.root),
             str(self.outputs["one"])],
            env={**os.environ, "LC_ALL": "C", "PYTHONCOERCECLOCALE": "0", "PYTHONUTF8": "0"},
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr.decode("utf-8", errors="replace"))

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
                package.load_package("one", package.package_index(self.root)["one"])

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

    def test_zip_filters_provenance_names_before_building_paths_on_python_311(self):
        item = self.packages["one"]
        generated = item.implementation / "generated"
        generated.mkdir()
        for i in range(1_024):
            (generated / f"item-{i}.rs").touch()
        (generated / "NOTICE").write_bytes(b"generated notice")
        (item.implementation / "UPSTREAM.md").write_bytes(b"source notice")
        # Exercise the Python 3.11 capability set with the real public archive
        # entry and ordinary files, without relying on wall-clock thresholds.
        legacy_path = lambda value: Path(value)
        rglob = Path.rglob
        materialized = 0

        def counting_rglob(root, pattern):
            nonlocal materialized
            for path in rglob(root, pattern):
                materialized += 1
                yield path

        with patch.object(package, "Path", legacy_path), patch.object(Path, "rglob", counting_rglob):
            archive = package.archive(item, self.outputs["one"], self.root / "dist", self.root)
        with zipfile.ZipFile(archive) as zipped:
            prefix = "share/modules/one/licenses/"
            self.assertEqual(zipped.read(prefix + "generated/NOTICE"), b"generated notice")
            self.assertEqual(zipped.read(prefix + "UPSTREAM.md"), b"source notice")
            self.assertEqual(zipped.read(prefix + "LICENSE"), b"synthetic license")
            self.assertFalse(any(name.endswith(".rs") for name in zipped.namelist()))
        self.assertEqual(materialized, 0)

    def test_failed_index_or_zip_replace_preserves_previous_files_without_temporary(self):
        output = self.root / "dist"
        self.build(["one"])
        package.archive(self.packages["one"], self.outputs["one"], output, self.root)
        previous = self.snapshot(output)
        self.outputs["one"].write_bytes(b"updated")
        with patch.object(package.os, "replace", side_effect=OSError("publication failed")):
            with self.assertRaisesRegex(OSError, "publication failed"):
                self.build(["one"])
            self.assertEqual(self.snapshot(output), previous)
            with self.assertRaisesRegex(OSError, "publication failed"):
                package.archive(self.packages["one"], self.outputs["one"], output, self.root)
            self.assertEqual(self.snapshot(output), previous)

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
                    package._reuse_artifacts([self.packages["one"]], "release", self.root)
        index_path.write_text(json.dumps(index))
        self.outputs["one"].write_bytes(b"changed artifact")
        with self.assertRaises(SystemExit):
            package._reuse_artifacts([self.packages["one"]], "release", self.root)

    def snapshot(self, destination):
        return {str(path.relative_to(destination)): (path.read_bytes(), path.stat().st_mode)
                for path in destination.rglob("*") if path.is_file()}

    def assert_install_failure(self, destination, phase, at, *, fail_restore=False, mode=None):
        """Fail one matching file by ordinal or name and require the original error after rollback."""
        owner, operation, marker = {
            "stage": (package.shutil, "copy2", ".stage-"),
            "backup": (package.shutil, "copy2", ".rollback-"),
            "publish": (package.os, "replace", ".stage-"),
        }[phase]
        original = getattr(owner, operation)
        copying = operation == "copy2"
        failure = OSError("injected copy failure" if copying else "injected publication failure")
        calls = 0

        def fail(source, target):
            nonlocal calls
            # Copies write to the temporary; publication renames it into place.
            if marker in Path(target if copying else source).name:
                calls += 1
                if at in (calls, Path(target).name):
                    if copying:
                        Path(target).write_bytes(b"partial")
                    raise failure
            if fail_restore and Path(target).name == "proteus-one-module" and ".rollback-" in Path(source).name:
                raise OSError("injected restore failure")
            return original(source, target)

        with patch.object(owner, operation, side_effect=fail), self.assertRaises(OSError) as caught:
            if mode:
                package.main(["--no-build", mode, str(destination)], root=self.root)
            else:
                package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        self.assertIs(caught.exception, failure)
        return failure

    def test_staging_and_each_publish_failure_preserve_entire_selected_package(self):
        destination = self.root / "runtime"
        package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        package.install(self.packages["two"], self.outputs["two"], destination, self.root)
        previous = self.snapshot(destination)
        self.outputs["one"].write_bytes(b"updated one")
        (self.root / "LICENSE").write_text("updated license")
        for phase, count in (("stage", 1), ("stage", 2), ("backup", 2),
                             ("publish", 1), ("publish", 2), ("publish", 3)):
            with self.subTest(phase=phase, count=count):
                self.assert_install_failure(destination, phase, count)
            self.assertEqual(self.snapshot(destination), previous)

    def test_second_package_failure_preserves_entire_bundle(self):
        destination = self.root / "runtime"
        self.build(["one", "two"])
        package.main(["--no-build", "--bundle", str(destination)], root=self.root)
        (destination / "bin/foreign").write_bytes(b"unrelated")
        previous = self.snapshot(destination)
        self.outputs["one"].write_bytes(b"updated one")
        self.build(["one"])
        for phase, count in (("stage", 4), ("backup", 6), ("publish", 6)):
            with self.subTest(phase=phase):
                self.assert_install_failure(destination, phase, count, mode="--bundle")
                self.assertEqual(self.snapshot(destination), previous)
        fresh = self.root / "first bundle"
        self.assert_install_failure(fresh, "publish", 6, mode="--bundle")
        self.assertEqual(self.snapshot(fresh), {})

    def test_failed_second_zip_keeps_the_previous_set_and_announces_nothing(self):
        self.build(["one", "two"])
        output = self.root / "archives"
        args = ["--no-build", "--output", str(output)]
        with patch.object(sys, "stdout", new_callable=StringIO) as messages:
            package.main(args, root=self.root)
        self.assertEqual(messages.getvalue().splitlines(), [str(output / f"{i}.zip") for i in ("one", "two")])
        (output / "other.zip").write_bytes(b"unrelated")
        previous = self.snapshot(output)
        self.outputs["one"].write_bytes(b"updated one")
        self.build(["one"])
        for phase in ("backup", "publish"):
            with self.subTest(phase=phase), patch.object(sys, "stdout", new_callable=StringIO) as messages:
                self.assert_install_failure(output, phase, 2, mode="--output")
                self.assertEqual(self.snapshot(output), previous)
                self.assertEqual(messages.getvalue(), "")

    def test_failed_first_install_removes_new_outputs(self):
        destination = self.root / "runtime"
        self.assert_install_failure(destination, "publish", "module.json")
        self.assertEqual(self.snapshot(destination), {})

    def test_failed_restore_retains_previous_binary_with_diagnostic(self):
        destination = self.root / "runtime"
        package.install(self.packages["one"], self.outputs["one"], destination, self.root)
        self.outputs["one"].write_bytes(b"updated one")
        error = self.assert_install_failure(destination, "publish", "module.json", fail_restore=True)
        backups = list(destination.rglob("*.rollback-*"))
        self.assertEqual(len(backups), 1)
        self.assertEqual(backups[0].read_bytes(), b"new one")
        diagnostic = "\n".join(error.__notes__)
        self.assertIn(str(backups[0]), diagnostic)
        self.assertIn("injected restore failure", diagnostic)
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
        with patch.object(package, "_build_artifacts") as build:
            for args in (["--package", "missing"], ["--package", "one", "--package", "one"],
                         ["--install", str(self.root)]):
                with self.subTest(args=args), self.assertRaises(SystemExit):
                    package.main(args, root=self.root)
            build.assert_not_called()


if __name__ == "__main__":
    unittest.main()
