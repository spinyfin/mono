"""Sync transaction and live drift reporting tests; no production hosts."""

import contextlib
import hashlib
from http.server import ThreadingHTTPServer
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

ROOT = Path(sys.argv.pop(1))


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SYNC = load("sync", "tools/remote-execution/nativelink/sandbox-sync.py")
STATUS = load("status", "tools/remote-execution/nativelink/sandbox-status.py")
DRIFT = load("drift", ".buildkite/steps/linux-sandbox-drift.py")


class SandboxTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temporary.cleanup)
        self.directory = Path(self.temporary.name)
        self.installed = self.directory / "action-sandbox.sh"
        self.old = b"#!/bin/bash\necho old\n"
        self.new = b"#!/bin/bash\necho new\n"
        self.installed.write_bytes(self.old)
        self.installed.chmod(0o755)

    def test_atomic_install_backup_and_noop(self):
        def validate(candidate):
            self.assertEqual(candidate.read_bytes(), self.new)
            self.assertIn(self.installed.read_bytes(), (self.old, self.new))
        with patch.object(SYNC, "download", return_value=self.new), patch.object(SYNC, "validate", side_effect=validate) as validator:
            SYNC.sync(self.directory)
            self.assertEqual(self.installed.read_bytes(), self.new)
            self.assertTrue(os.access(self.installed, os.X_OK))
            self.assertEqual((self.directory / "action-sandbox.sh.previous").read_bytes(), self.old)
            SYNC.sync(self.directory)
            self.assertEqual(validator.call_count, 2)
            self.assertEqual((self.directory / "action-sandbox.sh.previous").read_bytes(), self.old)

    def test_failed_download_or_validation_keeps_current_and_backup(self):
        backup = self.directory / "action-sandbox.sh.previous"
        backup.write_bytes(b"older")
        for failing_stage in ("download", "validate"):
            with patch.object(SYNC, "download", return_value=self.new), patch.object(SYNC, "validate"), patch.object(SYNC, failing_stage, side_effect=RuntimeError("bad candidate")):
                with self.assertRaises(RuntimeError):
                    SYNC.sync(self.directory)
            self.assertEqual(self.installed.read_bytes(), self.old)
            self.assertEqual(backup.read_bytes(), b"older")
            self.assertEqual(list(self.directory.glob(".sandbox-sync-*")), [])

    def test_failed_final_rename_keeps_installed(self):
        replace = os.replace
        def fail_candidate(source, destination):
            if Path(destination) == self.installed:
                raise OSError("rename refused")
            replace(source, destination)
        with patch.object(SYNC, "download", return_value=self.new), patch.object(SYNC, "validate"), patch.object(SYNC.os, "replace", side_effect=fail_candidate):
            with self.assertRaises(OSError):
                SYNC.sync(self.directory)
        self.assertEqual(self.installed.read_bytes(), self.old)

    def test_first_install_and_missing_executable(self):
        self.installed.unlink()
        with patch.object(SYNC, "download", return_value=self.new), patch.object(SYNC, "validate") as validator:
            SYNC.sync(self.directory)
            self.assertFalse((self.directory / "action-sandbox.sh.previous").exists())
            self.installed.chmod(0o644)
            SYNC.sync(self.directory)
            self.assertEqual(validator.call_count, 2)
            self.assertTrue(os.access(self.installed, os.X_OK))

    def test_download_fixed_main_only_and_rejects_bad_responses(self):
        for data, url, valid in ((self.new, SYNC.MAIN_URL, True), (b"<html>", SYNC.MAIN_URL, False),
                                 (b"#!/bin/bash\n" + b"x" * SYNC.MAX_BYTES, SYNC.MAIN_URL, False),
                                 (self.new, SYNC.MAIN_URL.replace("/main/", "/feature/"), False)):
            response = io.BytesIO(data)
            response.url = url
            with patch.object(SYNC.urllib.request, "urlopen", return_value=response) as fetch:
                if valid:
                    self.assertEqual(SYNC.download(), self.new)
                else:
                    with self.assertRaises(ValueError):
                        SYNC.download()
                fetch.assert_called_once_with(SYNC.MAIN_URL, timeout=30)

    def test_validation_syntax_bwrap_and_both_modes(self):
        self.installed.write_text("#!/bin/bash\nif broken\n")
        with self.assertRaises(subprocess.CalledProcessError):
            SYNC.validate(self.installed)
        self.installed.write_bytes(self.new)
        with patch.object(SYNC.os, "access", return_value=False):
            with self.assertRaisesRegex(RuntimeError, "bwrap"):
                SYNC.validate(self.installed)
        def completed_action(*args, **kwargs):
            if "cwd" in kwargs:
                (kwargs["cwd"] / "probe-output").write_text("ok\n")
        with patch.object(SYNC.os, "access", return_value=True), patch.object(SYNC.os, "readlink", return_value="host-namespace"), patch.object(SYNC.subprocess, "run", side_effect=completed_action) as run:
            SYNC.validate(self.installed)
            self.assertEqual(run.call_count, 3)
            build, test = run.call_args_list[1:]
            self.assertNotIn("TEST_TMPDIR", build.kwargs["env"])
            self.assertIn("TEST_TMPDIR", test.kwargs["env"])
            self.assertNotIn("MONO_TEST_ALLOW_NETWORK", test.kwargs["env"])
            self.assertTrue(test.kwargs["check"])

    def test_noop_candidate_is_not_a_successful_self_test(self):
        self.installed.write_text("#!/bin/bash\nexit 0\n")
        with patch.object(SYNC.os, "access", return_value=True), patch.object(SYNC.os, "readlink", return_value="host-namespace"):
            with self.assertRaises(FileNotFoundError):
                SYNC.validate(self.installed)

    def test_live_status_changes_missing_nonexecutable_and_wrong_host(self):
        server = ThreadingHTTPServer(("127.0.0.1", 0), STATUS.Handler)
        server.script = self.installed
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/sandbox"
            expected = hashlib.sha256(self.old).hexdigest()
            host = STATUS.socket.gethostname().split(".")[0]
            self.assertTrue(DRIFT.check_host(host, url, expected)[0])
            self.installed.write_bytes(self.new)
            ok, message = DRIFT.check_host(host, url, expected)
            self.assertFalse(ok)
            self.assertIn(f"host={host}", message)
            self.assertIn(expected, message)
            self.assertIn(hashlib.sha256(self.new).hexdigest(), message)
            self.installed.write_bytes(self.old)
            self.installed.chmod(0o644)
            self.assertFalse(DRIFT.check_host(host, url, expected)[0])
            self.installed.chmod(0o755)
            self.assertFalse(DRIFT.check_host("wrong-worker", url, expected)[0])
            self.installed.unlink()
            self.assertIn("installed=unavailable", DRIFT.check_host(host, url, expected)[1])
        finally:
            server.shutdown()
            server.server_close()
            thread.join()
        self.assertFalse(DRIFT.check_host(host, url, expected)[0])

    def test_all_four_hosts_checked_even_on_failure(self):
        urls = {host: f"http://{host}:9787/sandbox" for host in DRIFT.HOSTS}
        with patch.object(DRIFT, "check_host", side_effect=lambda host, *_: (host != "diziet", host)) as check, contextlib.redirect_stdout(io.StringIO()):
            self.assertFalse(DRIFT.check_all(urls, self.installed))
            self.assertEqual({call.args[0] for call in check.call_args_list}, set(DRIFT.HOSTS))
        del urls["diziet"]
        with self.assertRaises(ValueError):
            DRIFT.check_all(urls, self.installed)

    def run_main(self, value):
        env = {k: v for k, v in os.environ.items() if k != "CI_LINUX_SANDBOX_STATUS_URLS"}
        if value is not None:
            env["CI_LINUX_SANDBOX_STATUS_URLS"] = value
        return subprocess.run([sys.executable, "-I", str(ROOT / ".buildkite/steps/linux-sandbox-drift.py")],
                              env=env, capture_output=True, text=True)

    def test_unset_or_empty_urls_warn_and_skip(self):
        for value in (None, "", "  "):
            result = self.run_main(value)
            self.assertEqual(result.returncode, 0)
            self.assertIn("WARNING", result.stderr)
            self.assertIn("CI_LINUX_SANDBOX_STATUS_URLS", result.stderr)
            self.assertIn("linux-agents-runbook.md", result.stderr)

    def test_set_but_incomplete_or_invalid_urls_still_fail(self):
        partial = json.dumps({"empiricist": "http://127.0.0.1:1/sandbox"})
        for value in ("{}", partial, "not json"):
            result = self.run_main(value)
            self.assertEqual(result.returncode, 1, value)
            self.assertIn("FAILED", result.stderr)

    def test_invalid_json_and_timeout_fail_closed(self):
        for failure in (ValueError("invalid JSON"), TimeoutError("timed out")):
            with patch.object(DRIFT.urllib.request, "build_opener", side_effect=failure):
                ok, message = DRIFT.check_host("diziet", "http://worker/sandbox", "expected")
                self.assertFalse(ok)
                self.assertIn("host=diziet repo=expected installed=unavailable FAILED", message)

    def test_ci_gate_precedes_bootstrap_and_only_runs_for_linux_remote(self):
        source = (ROOT / ".buildkite/steps/ci-env.sh").read_text()
        gate = source.index('if [[ "$CI_REMOTE_EXECUTION" == "on" && "$OS_TYPE" == "linux" ]]')
        end = source.index('if [[ "$CI_REMOTE_EXECUTION" == "on" ]]; then', gate + 1)
        block = source[gate:end]
        self.assertLess(gate, source.index("bazel build //tools/repobin:repobin", gate))
        for remote, os_type, calls in (("on", "linux", True), ("off", "linux", False), ("on", "darwin", False)):
            command = 'python3() { echo drift-invoked; return 1; };\n' + block + '\necho continued'
            result = subprocess.run(["/bin/bash", "-c", command], env={**os.environ, "CI_REMOTE_EXECUTION": remote, "OS_TYPE": os_type}, capture_output=True, text=True)
            self.assertEqual(result.returncode, 1 if calls else 0)
            self.assertEqual("drift-invoked" in result.stdout, calls)


if __name__ == "__main__":
    unittest.main()
