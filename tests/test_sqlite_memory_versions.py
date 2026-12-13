"""Two independently built workers, a fresh stock Core CLI per turn, one private DB."""
from contextlib import closing
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest


FIXTURES = ("CORE", "REFERENCE_MODULE", "SESSION_STORAGE_MODULE", "SQLITE_MEMORY_V1",
            "SQLITE_MEMORY_MODULE", "HARNESS_ROOT")
PMEM = int.from_bytes(b"PMEM", "big")


@unittest.skipUnless(all(os.environ.get("PROTEUS_TEST_" + key) for key in FIXTURES),
                     "provide stock Core, its fixtures and both sqlite-memory workers")
class MemoryVersions(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="memory-switch-")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.db = self.root / "private-memory.sqlite"
        self.paths = {key: str(Path(os.environ["PROTEUS_TEST_" + key]).resolve(strict=True))
                      for key in FIXTURES}
        self.old = self.paths["SQLITE_MEMORY_V1"]
        self.current = self.paths["SQLITE_MEMORY_MODULE"]
        self.assertFalse(os.path.samefile(self.old, self.current))

    def turn(self, worker, task, target=None, *, reject=False):
        memory = {"path": str(self.db)}
        if target is not None:
            memory["schema_version"] = target
        driver = Path(__file__).with_name("fixtures") / "memory_versions_workflow.py"
        helpers = Path(self.paths["HARNESS_ROOT"]) / "examples" / "modules"
        params = {
            "active_provider": "fake",
            "providers": {"fake": {"provider": "fake", "model": "fake-tool-model"}},
            "tools": {"enabled": ["remember_fact"]},
            "modules": {"workflow": "memory_versions", "policy": "ask_write",
                        "context": "simple", "session_storage": "conversation"},
            "components": {
                "case": {"command": sys.executable, "args": ["-B", str(driver.resolve()), str(helpers)],
                         "exports": {"workflow": {"memory_versions": {}}}},
                "reference": {"command": self.paths["REFERENCE_MODULE"],
                              "exports": {"model": {"fake": {}}, "policy": {"ask_write": {}},
                                          "context": {"simple": {}}}},
                "storage": {"command": self.paths["SESSION_STORAGE_MODULE"],
                            "exports": {"session_storage": {"conversation": {}}}},
                "memory": {"command": worker,
                           "exports": {"tool": {"sqlite_memory": {}},
                                       "context_provider": {"sqlite_memory": {}}}},
            },
            "module_config": {
                "model": {"fake": {"implementation": "fake"}},
                "policy": {"ask_write": {"allow": ["remember_fact"], "ask_before": []}},
                "context": {"simple": {"memory_provider": "sqlite_memory", "max_search_results": 0}},
                "tool": {"sqlite_memory": memory}, "context_provider": {"sqlite_memory": memory},
            },
        }
        # Core reports failed process initialization without forwarding private
        # stderr. Capture the synthetic worker's reason without changing its wire.
        errors = self.root / "rejected-worker.log"
        if reject:
            errors.unlink(missing_ok=True)
            launcher = driver.with_name("memory_worker_stderr.py")
            params["components"]["memory"].update(
                command=sys.executable, args=["-B", str(launcher.resolve()), worker, str(errors)]
            )
        profile = self.root / "test.json"
        profile.write_text(json.dumps(params))
        environment = dict(PATH="/usr/bin:/bin", LANG="C.UTF-8", PYTHONDONTWRITEBYTECODE="1")
        for key in ("HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
                    "XDG_STATE_HOME", "PROTEUS_HOME", "TMPDIR"):
            environment[key] = str(self.root)
        result = subprocess.run(
            [self.paths["CORE"], "--config", str(profile), "--cwd", str(self.root),
             "--new-session", task], cwd=self.root, env=environment,
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            timeout=25, text=True,
        )
        if reject:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("unsupported sqlite-memory database", errors.read_text())
            self.assertNotIn("MEMORY_RESULT ", result.stdout)
            return None
        self.assertEqual(result.returncode, 0, result.stdout)
        values = [json.loads(line.removeprefix("MEMORY_RESULT "))
                  for line in result.stdout.splitlines() if line.startswith("MEMORY_RESULT ")]
        self.assertTrue(values and all(value == values[0] for value in values), result.stdout)
        return values[0]

    def inspect(self, expected):
        self.assertTrue(self.db.is_file())
        self.assertEqual(list(self.root.glob(self.db.name + "-*")), [])
        with closing(sqlite3.connect(self.db.as_uri() + "?mode=ro&immutable=1", uri=True)) as db:
            self.assertEqual(db.execute("PRAGMA application_id").fetchone(), (PMEM,))
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (expected,))
            return db.execute(
                "SELECT id,kind,content,metadata,created_at FROM memory_items ORDER BY id"
            ).fetchall()

    def assert_contents(self, worker, entries, target=None):
        rows = self.turn(worker, "pro", target)
        self.assertCountEqual(rows, [{"source": "memory:fact", "content": text,
                                     "metadata": {"fixture": ["π", 7]}} for text in entries])

    def test_bidirectional_transfer_through_normal_tools_and_context(self):
        one, two, three = "project alpha", "project beta", "project gamma"
        self.assertIn(one, self.turn(self.old, "remember " + one))
        original = self.inspect(1)
        self.assertEqual(len(original), 1)
        legacy_bytes = self.db.read_bytes()
        self.assert_contents(self.current, [one])
        self.assertEqual(self.db.read_bytes(), legacy_bytes)
        self.assert_contents(self.current, [one], 2)
        self.assertEqual(self.inspect(2), original)
        self.assertIn(two, self.turn(self.current, "remember " + two))
        upgraded = self.inspect(2)
        self.assertEqual(upgraded[:1], original)
        self.assertEqual([item[2] for item in upgraded], [one, two])
        before_reject = self.db.read_bytes()
        self.turn(self.old, "remember incompatible", reject=True)
        self.assertEqual(self.db.read_bytes(), before_reject)
        self.assert_contents(self.current, [one, two])
        self.assertEqual(self.db.read_bytes(), before_reject)
        self.assert_contents(self.current, [one, two], 1)
        self.assertEqual(self.inspect(1), upgraded)
        self.assert_contents(self.old, [one, two])
        self.assertIn(three, self.turn(self.old, "remember " + three))
        final = self.inspect(1)
        self.assertEqual(final[:2], upgraded)
        self.assertGreater(final[2][0], upgraded[-1][0])
        self.assert_contents(self.current, [one, two, three], 2)
        self.assertEqual(self.inspect(2), final)

        with closing(sqlite3.connect(self.db)) as db:
            db.execute("PRAGMA user_version=777")
        unknown = self.db.read_bytes()
        for binary, target in [(self.current, None), (self.current, 1), (self.old, None)]:
            self.turn(binary, "remember unsupported", target, reject=True)
            self.assertEqual(self.db.read_bytes(), unknown)
            self.assertEqual(self.inspect(777), final)
