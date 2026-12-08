"""LaunchAgent lifecycle tests; no live launchd or network access."""

import contextlib
import io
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
        stack.enter_context(patch.object(local_network, "verify_unique_identity"))
        stack.enter_context(patch.object(local_network, "verify_grant"))
        stack.enter_context(patch.object(local_network, "grant_developer_tools"))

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
                         [str(self.binary.resolve()), "--tcp-probe", self.endpoint])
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

    def test_precheck_runs_retrying_process_and_grant_verifies_identity(self):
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

    def test_named_launchd_exit_is_failure_without_waiting_for_timeout(self):
        for exit_code, expected in [("78: EX_CONFIG", "exit=78: EX_CONFIG"), (2, "exit=2")]:
            with self.subTest(exit_code=exit_code):
                self.exit_code = exit_code
                local_network.time.sleep.reset_mock()
                with self.assertRaisesRegex(RuntimeError, f"failed to launch.*{expected}") as ctx:
                    local_network.probe(self.binary, self.home, self.endpoint)
                self.assertNotIsInstance(ctx.exception, local_network.ConnectionFailed)
                local_network.time.sleep.assert_not_called()
                self.assert_cleaned()

        host = {"name": "mac", "hub_host": "rbe.local", "home": str(self.home)}
        self.exit_code = "78: EX_CONFIG"
        with patch.object(local_network.socket, "getaddrinfo", return_value=[
                (None, None, None, None, ("192.0.2.1", 50051))]), \
                patch("builtins.input") as prompt:
            with self.assertRaisesRegex(RuntimeError, "failed to launch.*exit=78: EX_CONFIG") as ctx:
                local_network.check(self.binary, host, grant=True)
            self.assertNotIsInstance(ctx.exception, local_network.ConnectionFailed)
            prompt.assert_not_called()

    def test_relative_paths_are_absolute_in_job(self):
        local_network.probe(Path("nativelink"), self.home, self.endpoint)
        self.assertTrue(Path(self.job["ProgramArguments"][0]).is_absolute())
        self.assertTrue(Path(self.job["WorkingDirectory"]).is_absolute())

    def test_collision_fails_before_prompt_and_miskeyed_grant_prevents_success(self):
        host = {"name": "mac", "hub_host": "rbe.local", "home": str(self.home)}
        with patch.object(local_network.socket, "getaddrinfo", return_value=[
                (None, None, None, None, ("192.0.2.1", 50051))]), \
                patch.object(local_network, "probe") as probe, patch("builtins.input") as prompt:
            local_network.verify_unique_identity.side_effect = RuntimeError("LC_UUID collision")
            with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                local_network.check(self.binary, host, grant=True)
            probe.assert_not_called()
            prompt.assert_not_called()
            local_network.verify_unique_identity.side_effect = None
            local_network.verify_grant.side_effect = RuntimeError("stale identifier")
            with self.assertRaisesRegex(RuntimeError, "stale identifier"):
                local_network.check(self.binary, host, grant=True)
            probe.assert_called_once()

    def test_grant_session_adds_developer_tools_after_local_network(self):
        host = {"name": "mac", "hub_host": "rbe.local", "home": str(self.home)}
        with patch.object(local_network.socket, "getaddrinfo", return_value=[
                (None, None, None, None, ("192.0.2.1", 50051))]), \
                patch.object(local_network, "probe"):
            local_network.check(self.binary, host, grant=True)
            local_network.grant_developer_tools.assert_not_called()
            local_network.check(self.binary, host, grant=True, developer_tools=True)
            local_network.grant_developer_tools.assert_called_once_with(self.binary, host)

    def test_exec_probe_uses_candidate_identity_and_cleans_up(self):
        child = self.home / "fresh-child"
        child.write_text("")
        self.stdout = f"NATIVELINK_EXEC_OK {child.resolve()} 1234\n"
        local_network.exec_probe(self.binary, self.home, child)
        self.assertEqual(self.job["ProgramArguments"],
                         [str(self.binary.resolve()), "--exec-probe", str(child.resolve())])
        self.assert_cleaned()

    def test_exec_probe_names_missing_flag_on_old_binaries(self):
        child = self.home / "fresh-child"
        child.write_text("")
        self.exit_code = 1
        self.stdout = ""
        original = self.launchctl

        def launchctl_with_stderr(*args):
            result = original(*args)
            if args[0] == "bootstrap":
                Path(self.job["StandardErrorPath"]).write_text(
                    "error: unexpected argument '--exec-probe'\n")
            return result

        with patch.object(local_network, "launchctl", side_effect=launchctl_with_stderr):
            with self.assertRaisesRegex(RuntimeError, "accepts --exec-probe"):
                local_network.exec_probe(self.binary, self.home, child)


class DeveloperToolsTests(unittest.TestCase):
    def test_parse_requires_this_identifier_and_auth_value(self):
        allowed = (
            "AUTHREQ_SUBJECT: msgID=525.1, subject=com.brianduff.nativelink,\n"
            "AUTHREQ_RESULT: msgID=525.1, authValue=2, authReason=4\n")
        other = (
            "AUTHREQ_SUBJECT: msgID=525.2, subject=dev.spinyfin.bossmacapp,\n"
            "AUTHREQ_RESULT: msgID=525.2, authValue=2, authReason=4\n")
        denied = (
            "AUTHREQ_SUBJECT: msgID=525.3, subject=com.brianduff.nativelink,\n"
            "AUTHREQ_RESULT: msgID=525.3, authValue=0, authReason=5\n"
            "Service kTCCServiceDeveloperTool does not allow prompting; returning denied.\n")
        handling = (
            "Handling access request to kTCCServiceDeveloperTool, from "
            "Sub:{com.brianduff.nativelink}Resp:{TCCDProcess: identifier=com.brianduff.nativelink}, "
            "ReqResult(Auth Right: Allowed (System Set), promptType: 1,DB Action:None)\n")
        self.assertEqual(local_network.parse_developer_tools_decision(allowed), "allowed")
        self.assertEqual(local_network.parse_developer_tools_decision(other), "missing")
        self.assertEqual(local_network.parse_developer_tools_decision(denied), "denied")
        self.assertEqual(local_network.parse_developer_tools_decision(handling), "allowed")
        self.assertEqual(local_network.parse_developer_tools_decision(""), "missing")

    def test_verify_uses_log_text_without_launching(self):
        allowed = (
            "AUTHREQ_SUBJECT: msgID=1.1, subject=com.brianduff.nativelink,\n"
            "AUTHREQ_RESULT: msgID=1.1, authValue=2, authReason=4\n")
        denied = (
            "AUTHREQ_SUBJECT: msgID=1.1, subject=com.brianduff.nativelink,\n"
            "AUTHREQ_RESULT: msgID=1.1, authValue=0, authReason=5\n")
        local_network.verify_developer_tools("/bin/nativelink", "/tmp", log_text=allowed)
        with self.assertRaises(local_network.DeveloperToolsDenied):
            local_network.verify_developer_tools("/bin/nativelink", "/tmp", log_text=denied)
        with self.assertRaisesRegex(RuntimeError, "No tccd Developer Tools decision"):
            local_network.verify_developer_tools("/bin/nativelink", "/tmp", log_text="unrelated")

    def test_grant_prints_settings_steps_then_verifies(self):
        host = {"name": "anaplian", "home": "/Users/brianduff"}
        binary = Path("/Users/brianduff/nativelink/releases/candidate/nativelink")
        with patch("builtins.input") as prompt, \
                patch.object(local_network.subprocess, "run") as run, \
                patch.object(local_network, "make_exec_child", return_value=Path("/tmp/fresh")), \
                patch.object(local_network, "verify_developer_tools") as verify, \
                patch.object(local_network.shutil, "rmtree"), \
                patch.object(local_network.tempfile, "mkdtemp", return_value="/tmp/dt-child"), \
                contextlib.redirect_stdout(io.StringIO()) as output:
            local_network.grant_developer_tools(binary, host)
        prompt.assert_called_once()
        opened = any(
            list(call.args[0][:2]) == ["/usr/bin/open", local_network.DEVELOPER_TOOLS_SETTINGS]
            for call in run.call_args_list if call.args)
        self.assertTrue(opened)
        text = output.getvalue()
        self.assertIn("System Settings → Privacy & Security → Developer Tools", text)
        self.assertIn("Command-Shift-G", text)
        self.assertIn(str(binary), text)
        self.assertIn("does not prompt", text)
        verify.assert_called_once()


class IdentityTests(unittest.TestCase):
    @staticmethod
    def _keyed_archive(rules):
        objects = ["$null", {"Rules": []}]
        for identifier, denied in rules:
            id_index = len(objects)
            objects.append(identifier)
            rule_index = len(objects)
            objects.append({
                "SigningIdentifier": plistlib.UID(id_index),
                "DenyAll": denied,
            })
            objects[1]["Rules"].append(plistlib.UID(rule_index))
        return plistlib.dumps({
            "$archiver": "NSKeyedArchiver",
            "$version": 100000,
            "$top": {"root": plistlib.UID(1)},
            "$objects": objects,
        }, fmt=plistlib.FMT_BINARY)

    def test_saved_rule_requires_exact_identifier_and_explicit_allow(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            path = Path(directory) / "rules.plist"
            for identifier, denied, allowed in [
                    ("nativelink", False, False),
                    (local_network.IDENTIFIER, True, False),
                    (local_network.IDENTIFIER, False, True)]:
                with self.subTest(identifier=identifier, denied=denied):
                    path.write_bytes(self._keyed_archive([(identifier, denied)]))
                    if allowed:
                        local_network.verify_grant(path)
                    else:
                        with self.assertRaisesRegex(RuntimeError, "Remove stale.*rerun") as ctx:
                            local_network.verify_grant(path)
                        self.assertIn(identifier, str(ctx.exception))
                        self.assertNotIn("UID(", str(ctx.exception))
            path.write_bytes(self._keyed_archive([]))
            with self.assertRaisesRegex(RuntimeError, "No enabled NEPathRule"):
                local_network.verify_grant(path)
            path.write_bytes(plistlib.dumps({"Settings": []}))
            with self.assertRaisesRegex(RuntimeError, "Unrecognised networkextension rules file"):
                local_network.verify_grant(path)

    def test_uuid_collision_rejects_different_identifier_but_accepts_same_identity(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            home = Path(directory)
            worker_dir = home / "nativelink"
            worker_dir.mkdir()
            other = worker_dir / "old" / "nativelink"
            other.parent.mkdir()
            other.write_bytes(b"\xcf\xfa\xed\xfe")
            candidate = worker_dir / "candidate" / "nativelink"
            candidate.parent.mkdir()
            candidate.write_bytes(b"\xcf\xfa\xed\xfe")
            with patch.object(local_network, "binary_identity") as identity:
                identity.side_effect = [(local_network.IDENTIFIER, {"A"}), ("nativelink", {"A"})]
                with self.assertRaisesRegex(RuntimeError, "LC_UUID collision.*unique"):
                    local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
                identity.side_effect = [(local_network.IDENTIFIER, {"A"}),
                                        (local_network.IDENTIFIER, {"A"})]
                local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
                identity.side_effect = [(local_network.IDENTIFIER, {"A"}), ("nativelink", {"B"})]
                local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])

    def test_inventory_skips_pruned_permission_denied_dir_but_fails_on_worker_dir_error(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            home = Path(directory)
            worker_dir = home / "nativelink"
            worker_dir.mkdir()
            candidate = worker_dir / "candidate" / "nativelink"
            candidate.parent.mkdir()
            candidate.write_bytes(b"\xcf\xfa\xed\xfe")
            pruned_dir = home / "Library"
            pruned_dir.mkdir()
            pruned_dir.chmod(0o000)
            unreadable_worker_dir = worker_dir / "unreadable"
            unreadable_worker_dir.mkdir()
            try:
                with patch.object(local_network, "binary_identity",
                                  return_value=(local_network.IDENTIFIER, {"A"})):
                    local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
                unreadable_worker_dir.chmod(0o000)
                with patch.object(local_network, "binary_identity",
                                  return_value=(local_network.IDENTIFIER, {"A"})):
                    with self.assertRaisesRegex(RuntimeError, "Cannot inspect.*grant not attempted"):
                        local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
            finally:
                pruned_dir.chmod(0o700)
                unreadable_worker_dir.chmod(0o700)

    def test_inventory_handles_unsigned_macho_without_false_failure(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            home = Path(directory)
            worker_dir = home / "nativelink"
            worker_dir.mkdir()
            candidate = worker_dir / "candidate" / "nativelink"
            candidate.parent.mkdir()
            candidate.write_bytes(b"\xcf\xfa\xed\xfe")
            unsigned = worker_dir / "unsigned" / "nativelink"
            unsigned.parent.mkdir()
            unsigned.write_bytes(b"\xcf\xfa\xed\xfe")

            def fake_run(other_uuid):
                def _run(cmd, **_kwargs):
                    target = Path(cmd[-1])
                    if cmd[0].endswith("codesign"):
                        if target == candidate.resolve():
                            return subprocess.CompletedProcess(
                                cmd, 0, "", f"Identifier={local_network.IDENTIFIER}\n")
                        return subprocess.CompletedProcess(
                            cmd, 1, "", f"{target}: code object is not signed at all\n")
                    if target == candidate.resolve():
                        return subprocess.CompletedProcess(
                            cmd, 0, "UUID: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa (arm64)\n", "")
                    return subprocess.CompletedProcess(
                        cmd, 0, f"UUID: {other_uuid} (arm64)\n", "")
                return _run

            with patch.object(local_network.subprocess, "run",
                              side_effect=fake_run("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb")):
                local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
            with patch.object(local_network.subprocess, "run",
                              side_effect=fake_run("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")):
                with self.assertRaisesRegex(RuntimeError, r"LC_UUID collision.*\(unsigned\)"):
                    local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])

    def test_codesign_identifier_comes_from_stderr_and_all_architecture_uuids_are_read(self):
        results = [subprocess.CompletedProcess([], 0, "", "Identifier=com.brianduff.nativelink\n"),
                   subprocess.CompletedProcess([], 0, "UUID: aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa (arm64)\n"
                                               "UUID: bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb (x86_64)\n", "")]
        with patch.object(local_network.subprocess, "run", side_effect=results):
            identifier, uuids = local_network.binary_identity(Path("/candidate/nativelink"))
        self.assertEqual(identifier, local_network.IDENTIFIER)
        self.assertEqual(len(uuids), 2)
