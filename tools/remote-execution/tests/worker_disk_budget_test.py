"""Regression coverage for the unaccounted executable-store copy."""

import copy
from pathlib import Path
import plistlib
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "nativelink"))
from worker_disk_budget import configure, GB, STORE_GB


class BudgetTests(unittest.TestCase):
    def setUp(self):
        self.plist = plistlib.loads(
            (ROOT / "nativelink/com.brianduff.nativelink.plist").read_bytes())
        self.env = self.plist["EnvironmentVariables"]
        self.env["NL_WORKER_NAME"] = "rascal"
        # The live pre-fix plist: 40 GB content and ten actions.
        self.env.pop("NL_WORKER_CONTENT_MAX_BYTES")
        self.env["NL_WORKER_SLOTS"] = "10"

    def test_rascal_accounts_for_every_blob_having_an_executable_copy(self):
        before = copy.deepcopy(self.plist)
        configured = configure(self.plist)
        env = configured["EnvironmentVariables"]
        self.assertEqual(int(env["NL_WORKER_CONTENT_MAX_BYTES"]), 18 * GB)
        self.assertEqual(env["NL_WORKER_SLOTS"], "4")
        self.assertEqual(env["NL_WORKER_STORE_MAX_BYTES"], "40000000000")
        self.assertEqual(self.plist, before)
        for key in self.plist:
            if key != "EnvironmentVariables":
                self.assertEqual(configured[key], self.plist[key])
        for key in ("NL_WORKER_DATA", "NL_WORKER_HOME", "NL_HUB_CLIENT_ADDRESS",
                    "NL_HUB_WORKER_ADDRESS", "PATH"):
            self.assertEqual(env[key], self.env[key])

    def test_all_hosts_fit_envelope_and_render_idempotently(self):
        for host, store_gb in STORE_GB.items():
            with self.subTest(host=host):
                self.env["NL_WORKER_NAME"] = host
                result = configure(self.plist)
                env = result["EnvironmentVariables"]
                content = int(env["NL_WORKER_CONTENT_MAX_BYTES"])
                self.assertLessEqual(2 * content + 4 * GB, store_gb * GB)
                self.assertEqual(configure(result), result)

    def test_smaller_existing_limits_are_preserved(self):
        self.env.update(NL_WORKER_STORE_MAX_BYTES=str(10 * GB),
                        NL_WORKER_CONTENT_MAX_BYTES=str(2 * GB), NL_WORKER_SLOTS="2")
        result = configure(self.plist)["EnvironmentVariables"]
        self.assertEqual(result["NL_WORKER_CONTENT_MAX_BYTES"], str(2 * GB))
        self.assertEqual(result["NL_WORKER_SLOTS"], "2")
        self.assertEqual(result["NL_WORKER_STORE_MAX_BYTES"], str(10 * GB))

    def test_unknown_host_and_invalid_limits_are_rejected(self):
        for field, value in (("NL_WORKER_NAME", "unbudgeted"),
                             ("NL_WORKER_STORE_MAX_BYTES", str(4 * GB)),
                             ("NL_WORKER_SLOTS", "0"),
                             ("NL_WORKER_CONTENT_MAX_BYTES", "-1")):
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

    def test_config_passes_only_content_allowance_to_eviction(self):
        worker = (ROOT / "nativelink/worker-macos.json5").read_text()
        self.assertIn('max_bytes: "${NL_WORKER_CONTENT_MAX_BYTES}"', worker)
        self.assertNotIn('max_bytes: "${NL_WORKER_STORE_MAX_BYTES}"', worker)


if __name__ == "__main__":
    unittest.main()
