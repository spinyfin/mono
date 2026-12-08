"""LaunchAgent lifecycle tests; no live launchd or network access."""

import contextlib
import os
from pathlib import Path
import plistlib
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import local_network


class LocalNetworkTests(unittest.TestCase):
    def setUp(self):
        stack = contextlib.ExitStack()
        self.addCleanup(stack.close)
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.home = Path(self.temp.name)
        (self.home / "nativelink").mkdir()
        self.binary = self.home / "releases/version/nativelink"
        self.endpoint = "192.0.2.1:50051"
        self.calls = []
        self.job = None
        self.loaded = False
        self.exit_code = 0
        self.stdout = f"NATIVELINK_TCP_OK {self.endpoint}\n"
        self.interrupt = None
        stack.enter_context(patch.object(local_network.os, "getuid", return_value=501))
        stack.enter_context(patch.object(local_network.os, "geteuid", return_value=501))
        stack.enter_context(patch.object(local_network.time, "sleep"))
        stack.enter_context(patch.object(local_network, "launchctl", side_effect=self.launchctl))

    def launchctl(self, *args):
        self.calls.append(args)
        result = subprocess.CompletedProcess(["launchctl", *args], 0, stdout="", stderr="")
        if args[0] == "bootstrap":
            self.job = plistlib.loads(Path(args[2]).read_bytes())
            self.loaded = True
            Path(self.job["StandardOutPath"]).write_text(self.stdout)
            Path(self.job["StandardErrorPath"]).write_text("No route to host" if self.exit_code else "")
            if self.interrupt:
                raise self.interrupt
        elif args[0] == "bootout":
            self.loaded = False
        elif args[0] == "print" and args[1] != "gui/501":
            if not self.loaded:
                result.returncode = 113
            elif self.exit_code is not None:
                result.stdout = f"last exit code = {self.exit_code}\n"
        return result

    def assert_cleaned(self):
        self.assertFalse(self.loaded)
        self.assertEqual(list((self.home / "nativelink").iterdir()), [])
        self.assertIn(("bootout", "gui/501/" + self.job["Label"]), self.calls)
        self.assertNotEqual(self.job["Label"], "com.brianduff.nativelink")

    def test_success_uses_candidate_identity_and_user_domain_then_cleans_up(self):
        local_network.probe(self.binary, self.home, self.endpoint)
        self.assertEqual(self.job["ProgramArguments"],
                         [str(self.binary), "--tcp-probe", self.endpoint])
        self.assertIn(("print", "gui/501"), self.calls)
        self.assertNotIn("UserName", self.job)
        self.assertNotIn("KeepAlive", self.job)
        self.assert_cleaned()

    def test_denied_invalid_output_timeout_and_interrupt_all_clean_up(self):
        for code, output, interrupt, expected in [
                (1, "", None, RuntimeError),
                (0, "unrelated success", None, RuntimeError),
                (None, "", None, RuntimeError),
                (0, "", KeyboardInterrupt(), KeyboardInterrupt),
                (0, "", RuntimeError("Interrupted by SIGTERM"), RuntimeError)]:
            with self.subTest(code=code, interrupt=interrupt):
                self.exit_code, self.stdout, self.interrupt = code, output, interrupt
                with self.assertRaises(expected):
                    local_network.probe(self.binary, self.home, self.endpoint)
                self.assert_cleaned()

    def test_cleanup_waits_for_unload_and_reports_permission_errors(self):
        directory = self.home / "probe"
        directory.mkdir()
        def result(code):
            return subprocess.CompletedProcess(["launchctl"], code, "", "Operation not permitted")
        with patch.object(local_network, "launchctl", side_effect=[result(36), result(0), result(113)]):
            local_network.cleanup("gui/501/test", directory)
        self.assertFalse(directory.exists())
        directory.mkdir()
        with patch.object(local_network, "launchctl", side_effect=[result(1), result(0)]):
            with self.assertRaisesRegex(RuntimeError, "Operation not permitted"):
                local_network.cleanup("gui/501/test", directory)
        self.assertTrue(directory.exists())

    def test_root_and_missing_gui_fail_before_creating_job(self):
        with patch.object(local_network.os, "geteuid", return_value=0):
            with self.assertRaisesRegex(RuntimeError, "never root"):
                local_network.probe(self.binary, self.home, self.endpoint)
        self.assertEqual(self.calls, [])
        with patch.object(local_network, "launchctl", return_value=
                          subprocess.CompletedProcess(["launchctl"], 113, "", "missing GUI")):
            with self.assertRaisesRegex(RuntimeError, "missing GUI"):
                local_network.probe(self.binary, self.home, self.endpoint)
        self.assertEqual(list((self.home / "nativelink").iterdir()), [])

    def test_precheck_is_one_attempt_and_grant_waits_for_owner_before_verification(self):
        host = {"name": "mac", "hub_host": "rbe.local", "home": str(self.home)}
        with patch.object(local_network.socket, "getaddrinfo", return_value=[
                (None, None, None, None, ("192.0.2.1", 50051))]), \
                patch.object(local_network, "probe", side_effect=local_network.ConnectionFailed("denied")) as probe, \
                patch("builtins.input") as prompt:
            with self.assertRaisesRegex(RuntimeError, "denied"):
                local_network.check(self.binary, host)
            probe.assert_called_once()
            prompt.assert_not_called()
            probe.reset_mock()
            probe.side_effect = [local_network.ConnectionFailed("denied"), None]
            local_network.check(self.binary, host, grant=True)
            self.assertEqual(probe.call_count, 2)
            prompt.assert_called_once()
            probe.reset_mock()
            probe.side_effect = [local_network.ConnectionFailed("denied"), local_network.ConnectionFailed("still denied")]
            with self.assertRaisesRegex(RuntimeError, "still denied"):
                local_network.check(self.binary, host, grant=True)
            self.assertEqual(probe.call_count, 2)
            probe.reset_mock()
            prompt.reset_mock()
            probe.side_effect = [None, None]
            local_network.check(self.binary, host, grant=True)
            self.assertEqual(probe.call_count, 2)
            prompt.assert_not_called()
            probe.reset_mock()
            probe.side_effect = RuntimeError("cleanup failed")
            with self.assertRaisesRegex(RuntimeError, "cleanup failed"):
                local_network.check(self.binary, host, grant=True)
            probe.assert_called_once()
            prompt.assert_not_called()
