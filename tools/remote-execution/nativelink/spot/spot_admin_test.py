"""Unit tests for tools/remote-execution/nativelink/spot/spot-admin.py."""

from __future__ import annotations

import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

SPOT_DIR = Path(__file__).resolve().parent
SPOT_ADMIN = SPOT_DIR / "spot-admin.py"


class SpotAdminTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmpdir.cleanup)
        self.home = Path(self._tmpdir.name)
        self.worker: dict[str, object] = {
            "id": "horza-1",
            "is_quarantined": True,
            "is_draining": False,
            "running_actions": 0,
            "platform_properties": {
                "worker-host": "horza",
                "worker_tier": "spot",
                "OSFamily": "linux",
            },
        }
        self.posts: list[str] = []
        test = self

        class Hub(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args: object) -> None:
                pass

            def _reply(self, body: bytes) -> None:
                self.send_response(200)
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self) -> None:
                self._reply(json.dumps([test.worker]).encode())

            def do_POST(self) -> None:
                path = self.path.split("MAIN_SCHEDULER", 1)[1]
                test.posts.append(path)
                if path == "/set_spot_quarantine/horza/0":
                    test.worker.pop("is_quarantined", None)
                elif path == "/set_spot_quarantine/horza/1":
                    test.worker["is_quarantined"] = True
                elif path.startswith("/set_drain_worker/"):
                    test.worker["is_draining"] = path.endswith("/1")
                self._reply(b"ok")

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hub)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        hub_dir = self.home / "nativelink-macos-hub"
        hub_dir.mkdir()
        (hub_dir / "hub.env").write_text(f"NL_HUB_ADMIN_LISTEN=127.0.0.1:{server.server_port}\n")

    def _run(self, *args: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            [sys.executable, str(SPOT_ADMIN), *args],
            env={**os.environ, "HOME": str(self.home)},
            capture_output=True,
            text=True,
            check=False,
        )

    def test_workers_returns_json_list(self) -> None:
        res = self._run("workers")
        self.assertEqual(res.returncode, 0, res.stderr)
        rows = json.loads(res.stdout)
        self.assertEqual(len(rows), 1)
        self.assertEqual(rows[0]["id"], "horza-1")

    def test_enable_quarantined_release_disable_quarantine(self) -> None:
        self.assertEqual(self._run("enable", "horza").returncode, 0)
        self.assertEqual(self._run("quarantined", "horza").stdout.strip(), "horza-1")
        # Wrong worker ID is refused.
        self.assertNotEqual(self._run("release", "horza", "horza-0").returncode, 0)
        self.assertEqual(self.posts, ["/set_spot_spillover/1"])
        # Matching worker ID succeeds.
        released = self._run("release", "horza", "horza-1")
        self.assertEqual(released.returncode, 0, released.stderr)
        self.assertIn("SPOT_QUARANTINE_RELEASED horza-1", released.stdout)
        self.assertEqual(self.posts[-1], "/set_spot_quarantine/horza/0")
        # Cannot enable spillover for unquarantined worker.
        self.assertNotEqual(self._run("enable", "horza").returncode, 0)
        # Re-quarantine and disable work even without host arg for disable.
        self.assertEqual(self._run("quarantine", "horza").returncode, 0)
        self.assertEqual(self._run("disable").returncode, 0)
        self.assertEqual(self.posts[-2:], ["/set_spot_quarantine/horza/1", "/set_spot_spillover/0"])

    def test_drain_and_undrain(self) -> None:
        drained = self._run("drain", "horza")
        self.assertEqual(drained.returncode, 0, drained.stderr)
        self.assertIn("SPOT_DRAINING horza-1", drained.stdout)
        self.assertEqual(self.posts[-1], "/set_drain_worker/horza-1/1")
        self.assertTrue(self.worker["is_draining"])

        # Worker ID mismatch is refused.
        self.assertNotEqual(self._run("undrain", "horza", "other-9").returncode, 0)

        undrained = self._run("undrain", "horza", "horza-1")
        self.assertEqual(undrained.returncode, 0, undrained.stderr)
        self.assertIn("SPOT_UNDRAINED horza-1", undrained.stdout)
        self.assertEqual(self.posts[-1], "/set_drain_worker/horza-1/0")
        self.assertFalse(self.worker["is_draining"])

    def test_drain_url_encodes_worker_id(self) -> None:
        self.worker["id"] = "horza/1"
        res = self._run("drain", "horza")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self.posts[-1], "/set_drain_worker/horza%2F1/1")

    def test_refuses_non_spot_or_local_only_worker(self) -> None:
        for bad_props in (
            {"worker-host": "horza", "worker_tier": "local", "OSFamily": "linux"},
            {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "darwin"},
            {"worker-host": "horza", "worker_tier": "spot", "OSFamily": "linux", "local_only": "1"},
        ):
            self.worker["platform_properties"] = bad_props
            for cmd in (("enable", "horza"), ("release", "horza", "horza-1"), ("drain", "horza"), ("undrain", "horza")):
                self.assertNotEqual(self._run(*cmd).returncode, 0, (bad_props, cmd))
        self.assertEqual(self.posts, [])


if __name__ == "__main__":
    unittest.main()
