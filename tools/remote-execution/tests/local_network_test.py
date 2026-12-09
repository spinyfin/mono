"""LaunchAgent lifecycle tests; no live launchd or network access."""

import contextlib
import json
import os
from pathlib import Path
import plistlib
import shlex
import shutil
import struct
import subprocess
import sys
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
        for exit_code, expected in [("78: EX_CONFIG", "exit=78: EX_CONFIG"),
                                    ("78: Configuration file error", "exit=78: Configuration file error"),
                                    (2, "exit=2")]:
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

    def test_descriptive_suffix_does_not_change_numeric_success_or_connection_failure(self):
        self.exit_code = "0: Normal exit"
        local_network.probe(self.binary, self.home, self.endpoint)
        self.assert_cleaned()
        self.exit_code = "1: Connection failed"
        with self.assertRaises(local_network.ConnectionFailed):
            local_network.probe(self.binary, self.home, self.endpoint)
        local_network.time.sleep.assert_not_called()
        self.assert_cleaned()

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


def write_macho(path, raw=b"\xaa" * 16):
    path.write_bytes(struct.pack("<IIIIIIII", 0xFEEDFACF, 0x0100000C, 0, 2, 1, 24, 0, 0)
                     + struct.pack("<II", 0x1B, 24) + raw)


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
            write_macho(other)
            candidate = worker_dir / "candidate" / "nativelink"
            candidate.parent.mkdir()
            write_macho(candidate)
            with patch.object(local_network, "binary_identity") as identity:
                identity.side_effect = [(local_network.IDENTIFIER, {"A"}), ("nativelink", {"A"})]
                with self.assertRaisesRegex(RuntimeError, "LC_UUID collision.*unique"):
                    local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
                identity.side_effect = [(local_network.IDENTIFIER, {"A"}),
                                        (local_network.IDENTIFIER, {"A"})]
                local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
                identity.side_effect = [(local_network.IDENTIFIER, {"A"}), ("nativelink", {"B"})]
                local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])

    def test_inventory_fails_on_unreadable_worker_dir(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            home = Path(directory)
            candidate = home / "nativelink/releases/candidate/nativelink"
            candidate.parent.mkdir(parents=True)
            write_macho(candidate)
            unreadable_worker_dir = home / "nativelink/releases/unreadable"
            unreadable_worker_dir.mkdir()
            unreadable_worker_dir.chmod(0o000)
            try:
                with patch.object(local_network, "binary_identity",
                                  return_value=(local_network.IDENTIFIER, {"A"})):
                    with self.assertRaisesRegex(RuntimeError, "Cannot inspect.*grant not attempted"):
                        local_network.verify_unique_identity(candidate, home=home)
            finally:
                unreadable_worker_dir.chmod(0o700)

    def test_inventory_skips_pruned_permission_denied_dir_but_fails_on_worker_dir_error(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            home = Path(directory)
            worker_dir = home / "nativelink"
            worker_dir.mkdir()
            candidate = worker_dir / "candidate" / "nativelink"
            candidate.parent.mkdir()
            write_macho(candidate)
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
            write_macho(candidate)
            unsigned = worker_dir / "unsigned" / "nativelink"
            unsigned.parent.mkdir()
            write_macho(unsigned, b"\xbb" * 16)

            def fake_run(cmd, **_kwargs):
                self.assertEqual(cmd[0], "/usr/bin/codesign")
                if Path(cmd[-1]) == candidate.resolve():
                    return subprocess.CompletedProcess(cmd, 0, "", f"Identifier={local_network.IDENTIFIER}\n")
                return subprocess.CompletedProcess(cmd, 1, "", "code object is not signed at all")

            with patch.object(local_network.subprocess, "run", side_effect=fake_run):
                local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])
                write_macho(unsigned)
                with self.assertRaisesRegex(RuntimeError, r"LC_UUID collision.*\(unsigned\)"):
                    local_network.verify_unique_identity(candidate, home=home, scan_roots=[home])

    def test_codesign_identifier_comes_from_stderr_and_all_architecture_uuids_are_read(self):
        result = subprocess.CompletedProcess([], 0, "", "Identifier=com.brianduff.nativelink\n")
        with patch.object(local_network.subprocess, "run", return_value=result) as run, \
                patch.object(local_network.macho_uuid, "require_uuid", return_value=["A", "B"]):
            identifier, uuids = local_network.binary_identity(Path("/candidate/nativelink"))
        self.assertEqual(identifier, local_network.IDENTIFIER)
        self.assertEqual(uuids, {"A", "B"})
        run.assert_called_once()

    def test_default_inventory_checks_worker_data_and_unrelated_cache(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            home = Path(directory).resolve()
            candidate = home / "nativelink/releases/new/nativelink"
            candidate.parent.mkdir(parents=True)
            write_macho(candidate)
            data = home / "nativelink/v1.8"
            data.mkdir()
            unrelated = home / ".cache/unrelated"
            unrelated.mkdir(parents=True)
            roots = [root for root in local_network.default_scan_roots(candidate, home)
                     if root == home or home in root.parents]
            scandir = os.scandir
            with patch.object(local_network.os, "scandir", wraps=scandir) as scans, \
                    patch.object(local_network, "binary_identity",
                                 return_value=(local_network.IDENTIFIER, {"A"})):
                local_network.verify_unique_identity(candidate, home=home, scan_roots=roots)
            visited = [Path(call.args[0]) for call in scans.call_args_list]
            for location in (home, home / "nativelink", data, unrelated):
                self.assertEqual(visited.count(location), 1)
            for location in (data, unrelated):
                with self.subTest(location=location):
                    other = location / "nativelink"
                    write_macho(other)
                    with patch.object(local_network, "binary_identity", side_effect=[
                            (local_network.IDENTIFIER, {"A"}), (None, {"A"})]):
                        with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                            local_network.verify_unique_identity(candidate, home=home, scan_roots=roots)
                    other.unlink()

    def test_default_inventory_checks_recorded_snapshots_comparison_and_build_output(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            fixture = Path(directory).resolve()
            home = fixture / "home"
            candidate = home / "nativelink/releases/new/nativelink"
            candidate.parent.mkdir(parents=True)
            write_macho(candidate)
            # Directory links leave the home tree, so these copies require the
            # explicit file roots even though physical build trees stay scanned.
            release_bazel_out = fixture / "ssd/bazel-out-release/bin"
            manual_bazel_out = fixture / "ssd/bazel-out-manual/bin"
            for out_dir in (release_bazel_out, manual_bazel_out):
                out_dir.mkdir(parents=True)
            release_checkout = home / ".cache/nativelink-release/darwin-arm64/recipe123"
            release_checkout.mkdir(parents=True)
            (release_checkout / "bazel-bin").symlink_to(release_bazel_out)
            manual_checkout = home / "nativelink-src"
            manual_checkout.mkdir(parents=True)
            (manual_checkout / "bazel-bin").symlink_to(manual_bazel_out)
            locations = [
                fixture / "previous",
                fixture / "owned",
                fixture / "bootstrap",
                home / "nativelink/network-comparison/bare",
                release_checkout / "bazel-bin",
                manual_checkout / "bazel-bin",
            ]
            for location in locations[:4]:
                location.mkdir(parents=True)
            state = {"previous": {"directory": str(locations[0])},
                     "owned_snapshots": [{"directory": str(locations[1])}],
                     "bootstrap_rollback": {"snapshot": str(locations[2])}}
            (home / "nativelink/release-state.json").write_text(json.dumps(state))
            scandir = os.scandir
            def assert_no_bazel_bin_walk(root):
                self.assertNotIn(Path(root), (release_bazel_out.resolve(), manual_bazel_out.resolve()))
                return scandir(root)
            for location in locations:
                with self.subTest(location=location):
                    other = location / "nativelink"
                    write_macho(other)
                    roots = [root for root in local_network.default_scan_roots(candidate, home)
                             if fixture in root.parents]
                    expected_root = location.parent if location == locations[3] else location
                    if location in locations[4:]:
                        expected_root = other.resolve()
                    self.assertIn(expected_root, roots)
                    with patch.object(local_network.os, "scandir", side_effect=assert_no_bazel_bin_walk), \
                            patch.object(local_network, "binary_identity", side_effect=[
                                (local_network.IDENTIFIER, {"A"}), (None, {"A"})]):
                        with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                            local_network.verify_unique_identity(candidate, home=home, scan_roots=roots)
                    other.unlink()

    def test_documented_comparison_staging_imports_identity_comparison(self):
        repo = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
        doc = (repo / "tools/remote-execution/nativelink/macos-worker-signing.md").read_text()
        copied_sources = []
        for line in doc.splitlines():
            stripped = line.strip()
            if stripped.startswith("cp ") and stripped.endswith('"$comparison/"'):
                tokens = shlex.split(stripped)
                copied_sources.extend(tokens[1:-1])
        self.assertTrue(copied_sources, "expected cp commands staging into $comparison/")
        self.assertTrue(
            any(Path(src).name == "identity_comparison.py" for src in copied_sources),
            f"identity_comparison.py not staged by documented cp lines: {copied_sources}",
        )
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as directory:
            staged = Path(directory)
            for rel in copied_sources:
                src = repo / rel
                self.assertTrue(src.is_file(), f"documented staged file missing: {rel}")
                shutil.copy2(src, staged / src.name)
            result = subprocess.run(
                [sys.executable, "-B", "-I", "-c",
                 "import sys; sys.path.insert(0, sys.argv[1]); import identity_comparison",
                 str(staged)],
                capture_output=True, text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
