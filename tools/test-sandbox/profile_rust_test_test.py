#!/usr/bin/env python3
"""The measurement reader must reject incomplete or duplicated coverage."""

import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest

source = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"] / "tools/test-sandbox/profile_rust_test.py"
spec = importlib.util.spec_from_file_location("profile_rust_test", source)
profile = importlib.util.module_from_spec(spec)
spec.loader.exec_module(profile)


class ProfileTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.write_shard(1, ["fixture::one"])
        self.write_shard(2, ["fixture::two"])

    def write_shard(self, shard, names, event="ok"):
        path = self.root / f"shard_{shard}_of_2_run_1_of_1" / "test.log"
        path.parent.mkdir(exist_ok=True)
        records = [{"type": "test", "event": event, "name": name, "exec_time": 0.1} for name in names]
        records.append({"type": "suite", "event": "ok", "passed": len(names), "failed": 0,
                        "ignored": 0, "filtered_out": 2 - len(names), "exec_time": 0.2})
        path.write_text("\n".join(json.dumps(record).replace('{"', '{ "', 1) for record in records))

    def test_reads_complete_partition(self):
        runs, samples = profile.read_cases(self.root)
        self.assertEqual(set(samples), {"fixture::one", "fixture::two"})
        self.assertEqual(sum(len(shard["cases"]) for shard in runs[1].values()), 2)

    def test_duplicate_execution_is_rejected(self):
        self.write_shard(2, ["fixture::one"])
        with self.assertRaisesRegex(ValueError, "duplicate case across shards"):
            profile.read_cases(self.root)

    def test_missing_case_is_rejected_against_libtest_inventory(self):
        self.write_shard(2, [])
        with self.assertRaisesRegex(ValueError, "enumerated suite"):
            profile.read_cases(self.root)

    def test_missing_shard_is_rejected(self):
        (self.root / "shard_2_of_2_run_1_of_1/test.log").unlink()
        with self.assertRaisesRegex(ValueError, "missing shard"):
            profile.read_cases(self.root)

    def test_ignored_case_is_not_counted_as_executed(self):
        self.write_shard(2, ["fixture::two"], event="ignored")
        with self.assertRaisesRegex(ValueError, "failed, ignored, or repeated"):
            profile.read_cases(self.root)


if __name__ == "__main__":
    unittest.main()
