#!/usr/bin/env python3
"""Exercise the real patched wrapper with synthetic libtest cases."""

import collections
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


FAKE_LIBTEST = """#!/usr/bin/env python3
import json, os, sys
from pathlib import Path
if '--list' in sys.argv:
    names = json.loads(Path('names.json').read_text())
    pattern = sys.argv[sys.argv.index('--') + 1] if '--' in sys.argv else ''
    for name in names:
        if pattern in name:
            print(name + ': test')
else:
    Path('executed.json').write_text(json.dumps(sys.argv[1:]))
    sys.exit(int(os.environ.get('FAKE_EXIT', '0')))
"""


class WeightedShardingTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        template = (Path(os.environ["TEST_SRCDIR"]) / os.environ["WRAPPER_TEMPLATE"]).read_text()
        wrapper = template.replace("{{TEST_BINARY}}", "fake_libtest").replace("{{LIBTEST_HARNESS}}", "1").replace("{{SHARDING_ENABLED}}", "1")
        (self.root / "wrapper.sh").write_text(wrapper)
        binary = self.root / "fake_libtest"
        binary.write_text(FAKE_LIBTEST)
        binary.chmod(0o755)
        self.names = [f"matrix::case_{i:02}" for i in range(16)]
        self.weights = {name: 100 if i % 4 == 0 else 1 for i, name in enumerate(self.names)}
        self.write_profile()

    def write_profile(self, default=1):
        (self.root / "weights.json").write_text(json.dumps({"default_ms": default, "tests": self.weights}))

    def run_shard(self, shard, count, pattern="", weighted=True, exit_code=0):
        (self.root / "names.json").write_text(json.dumps(self.names))
        output = self.root / "executed.json"
        output.unlink(missing_ok=True)
        status = self.root / "shard.status"
        status.unlink(missing_ok=True)
        env = dict(os.environ, TEST_SHARD_INDEX=str(shard), TEST_TOTAL_SHARDS=str(count),
                   TEST_SHARD_STATUS_FILE=str(status), TESTBRIDGE_TEST_ONLY=pattern,
                   FAKE_EXIT=str(exit_code))
        env.pop("RUST_TEST_SHARD_WEIGHTS", None)
        if weighted:
            env["RUST_TEST_SHARD_WEIGHTS"] = str(self.root / "weights.json")
        result = subprocess.run(["bash", "wrapper.sh", "--test-threads=1"], cwd=self.root,
                                env=env, capture_output=True, text=True, check=False)
        self.assertTrue(status.exists(), result.stderr)
        args = json.loads(output.read_text()) if output.exists() else None
        if args is not None:
            self.assertEqual(args[-2:], ["--exact", "--test-threads=1"])
        return result, None if args is None else args[:-2]

    def partition(self, count=4, pattern="", weighted=True):
        shards = []
        for shard in range(count):
            result, names = self.run_shard(shard, count, pattern, weighted)
            self.assertEqual(result.returncode, 0, result.stderr)
            shards.append(names or [])
        expected = [name for name in self.names if pattern in name]
        self.assertEqual(collections.Counter(name for shard in shards for name in shard), collections.Counter(expected))
        return shards

    def test_expensive_cases_are_spread_with_every_case_executed_once(self):
        ordinal = self.partition(weighted=False)
        balanced = self.partition()
        costs = lambda shards: [sum(self.weights[name] for name in shard) for shard in shards]
        self.assertLess(max(costs(balanced)), max(costs(ordinal)) / 2)
        self.assertEqual(max(costs(balanced)) - min(costs(balanced)), 0)
        self.assertEqual(self.partition(), balanced)

    def test_ties_do_not_depend_on_enumeration_or_profile_order(self):
        original = [set(shard) for shard in self.partition()]
        self.names.reverse()
        self.weights = dict(reversed(list(self.weights.items())))
        self.write_profile()
        self.assertEqual([set(shard) for shard in self.partition()], original)

    def test_filter_stale_profile_and_new_cases_preserve_inventory(self):
        self.names.extend(["new::first", "new::second"])
        self.weights["removed::case"] = 100000
        self.write_profile(default=3)
        self.partition()
        self.partition(pattern="matrix::case_0")
        shards = self.partition(count=8, pattern="new::")
        self.assertEqual(sum(bool(shard) for shard in shards), 2)

    def test_bad_profiles_fail_without_running_any_cases(self):
        for profile in ["not json", '{"default_ms": 0, "tests": {}}',
                        '{"default_ms": 1, "tests": {"stale": -1}}',
                        '{"default_ms": 1.5, "tests": {}}',
                        '{"default_ms": true, "tests": {}}',
                        '{"default_ms": 1, "tests": []}']:
            with self.subTest(profile=profile):
                (self.root / "weights.json").write_text(profile)
                result, names = self.run_shard(0, 4)
                self.assertNotEqual(result.returncode, 0)
                self.assertIsNone(names)
                self.assertIn("partitioning", result.stderr)
        (self.root / "weights.json").unlink()
        result, names = self.run_shard(0, 4)
        self.assertNotEqual(result.returncode, 0)
        self.assertIsNone(names)

    def test_case_failure_is_propagated(self):
        result, names = self.run_shard(0, 4, exit_code=17)
        self.assertEqual(result.returncode, 17)
        self.assertTrue(names)

    def test_empty_filter_is_an_error(self):
        result, names = self.run_shard(0, 4, pattern="missing::")
        self.assertNotEqual(result.returncode, 0)
        self.assertIsNone(names)


if __name__ == "__main__":
    unittest.main()
