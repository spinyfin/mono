"""Regression coverage for enforcing content caps while preserving concurrency."""

import copy
from pathlib import Path
import plistlib
import os
from unittest.mock import patch
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "nativelink"))
from worker_disk_budget import configure, GB, STORE_GB
from worker_disk_usage import measure


class BudgetTests(unittest.TestCase):
    def setUp(self):
        self.plist = plistlib.loads(
            (ROOT / "nativelink/com.brianduff.nativelink.plist").read_bytes())
        self.env = self.plist["EnvironmentVariables"]
        self.env["NL_WORKER_NAME"] = "rascal"
        # Existing host plist: 40 GB store and ten actions.
        self.env["NL_WORKER_SLOTS"] = "10"

    def test_rascal_caps_content_and_preserves_ten_slots(self):
        before = copy.deepcopy(self.plist)
        configured = configure(self.plist)
        env = configured["EnvironmentVariables"]
        self.assertEqual(env["NL_WORKER_SLOTS"], "10")
        self.assertEqual(env["NL_WORKER_STORE_MAX_BYTES"], "40000000000")
        self.assertEqual(self.plist, before)
        for key in self.plist:
            if key != "EnvironmentVariables":
                self.assertEqual(configured[key], self.plist[key])
        for key in ("NL_WORKER_DATA", "NL_WORKER_HOME", "NL_HUB_CLIENT_ADDRESS",
                    "NL_HUB_WORKER_ADDRESS", "PATH"):
            self.assertEqual(env[key], self.env[key])

    def test_all_hosts_preserve_caps_and_render_idempotently(self):
        for host, store_gb in STORE_GB.items():
            with self.subTest(host=host):
                self.env["NL_WORKER_NAME"] = host
                self.env["NL_WORKER_SLOTS"] = "12" if host in ("anaplian", "skaffen", "zakalwe", "determinist") else "10"
                result = configure(self.plist)
                env = result["EnvironmentVariables"]
                self.assertEqual(int(env["NL_WORKER_STORE_MAX_BYTES"]), store_gb * GB)
                self.assertEqual(env["NL_WORKER_SLOTS"], self.env["NL_WORKER_SLOTS"])
                for key, value in self.env.items():
                    if key != "NL_WORKER_STORE_MAX_BYTES":
                        self.assertEqual(env[key], value)
                self.assertEqual(configure(result), result)

    def test_smaller_existing_limits_are_preserved(self):
        self.env.update(NL_WORKER_STORE_MAX_BYTES=str(10 * GB),
                        NL_WORKER_SLOTS="2")
        result = configure(self.plist)["EnvironmentVariables"]
        self.assertEqual(result["NL_WORKER_SLOTS"], "2")
        self.assertEqual(result["NL_WORKER_STORE_MAX_BYTES"], str(10 * GB))

    def test_unknown_host_and_invalid_limits_are_rejected(self):
        for field, value in (("NL_WORKER_NAME", "unbudgeted"),
                             ("NL_WORKER_STORE_MAX_BYTES", "0"),
                             ("NL_WORKER_SLOTS", "0")):
            with self.subTest(field=field):
                plist = copy.deepcopy(self.plist)
                plist["EnvironmentVariables"][field] = value
                with self.assertRaises(ValueError):
                    configure(plist)

    def test_cli_leaves_original_untouched_and_emits_loadable_plist(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "host.plist"
            original = plistlib.dumps(self.plist)
            path.write_bytes(original)
            result = subprocess.run(
                [sys.executable, str(ROOT / "nativelink/worker_disk_budget.py"),
                 "--plist", str(path)], check=True, capture_output=True)
            self.assertEqual(plistlib.loads(result.stdout), configure(self.plist))
            self.assertEqual(path.read_bytes(), original)

    def test_config_passes_content_cap_to_eviction(self):
        worker = (ROOT / "nativelink/worker-macos.json5").read_text()
        self.assertIn('max_bytes: "${NL_WORKER_STORE_MAX_BYTES}"', worker)


class UsageTests(unittest.TestCase):
    def test_shared_blocks_are_not_reported_as_private_and_links_count_once(self):
        with tempfile.TemporaryDirectory() as temp:
            source = Path(temp) / "blob"
            source.write_bytes(b"data")
            os.link(source, Path(temp) / "hardlink")
            (Path(temp) / "symlink").symlink_to(source)
            with patch("worker_disk_usage.private_size", return_value=0) as size:
                result = measure(temp)
            self.assertEqual(result["files"], 1)
            self.assertEqual(result["private_bytes"], 0)
            self.assertEqual(result["allocated_bytes"], source.stat().st_blocks * 512)
            size.assert_called_once()

    def test_unreadable_paths_fail_instead_of_reporting_incomplete_totals(self):
        with patch("worker_disk_usage.os.walk") as walk:
            walk.side_effect = lambda root, onerror: onerror(PermissionError(root))
            with self.assertRaises(PermissionError):
                measure("/unreadable")


if __name__ == "__main__":
    unittest.main()
