"""Sync transaction and live drift reporting tests; no production hosts."""

import contextlib
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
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
sys.path.insert(0, str(ROOT / "tools/remote-execution/nativelink"))


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


SYNC = load("sync", "tools/remote-execution/nativelink/sandbox-sync.py")
STATUS = load("status", "tools/remote-execution/nativelink/sandbox-status.py")
HOSTS = ("empiricist", "zoologist", "headcrash", "diziet")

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

    def test_probe_sentinel_rule_handles_home_tmpfs_and_ro_host_paths(self):
        # Extract the case "$3" sentinel check from PROBE_SCRIPT and exercise it
        # in real bash so /home/* relies on the hidden check (parent dir is on
        # bwrap's writable /home tmpfs) while non-/home/* denies writes.
        start = SYNC.PROBE_SCRIPT.index('case "$3" in')
        end = SYNC.PROBE_SCRIPT.index("esac", start) + len("esac")
        snippet = "set -eu\n" + SYNC.PROBE_SCRIPT[start:end]

        # /home/* path that is hidden (does not exist inside the sandbox): passes
        # even though its parent directory is writable on bwrap's /home tmpfs.
        hidden_home = "/home/sandbox-sync-test-nonexistent-sentinel"
        res = subprocess.run(["/bin/bash", "-c", snippet, "probe", "n", "p", hidden_home], capture_output=True)
        self.assertEqual(res.returncode, 0, res.stderr)

        # Non-/home path that is read-only: write is denied -> passes.
        ro_file = self.directory / "ro-sentinel"
        ro_file.write_text("keep\n")
        ro_file.chmod(0o444)
        self.addCleanup(lambda: ro_file.chmod(0o644) if ro_file.exists() else None)
        res = subprocess.run(["/bin/bash", "-c", snippet, "probe", "n", "p", str(ro_file)], capture_output=True)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(ro_file.read_text(), "keep\n")

        # Non-/home path that is writable: probe detects the breach and fails.
        rw_file = self.directory / "rw-sentinel"
        rw_file.write_text("keep\n")
        res = subprocess.run(["/bin/bash", "-c", snippet, "probe", "n", "p", str(rw_file)], capture_output=True)
        self.assertNotEqual(res.returncode, 0)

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
        urls = {host: f"http://{host}:9787/sandbox" for host in HOSTS}
        with patch.object(DRIFT, "check_host", side_effect=lambda host, *_: (host != "diziet", host)) as check, contextlib.redirect_stdout(io.StringIO()):
            self.assertFalse(DRIFT.check_all(urls, self.installed))
            self.assertEqual({call.args[0] for call in check.call_args_list}, set(HOSTS))
        # Fleet membership is configuration, including new and removed workers.
        del urls["diziet"]
        urls["new-worker"] = "http://new-worker:9787/sandbox"
        with patch.object(DRIFT, "check_host", return_value=(True, "ok")) as check:
            self.assertTrue(DRIFT.check_all(urls, self.installed))
            self.assertEqual({call.args[0] for call in check.call_args_list}, set(urls))

    def run_main(self, value):
        env = {k: v for k, v in os.environ.items() if k != "CI_LINUX_SANDBOX_STATUS_URLS"}
        if value is not None:
            env["CI_LINUX_SANDBOX_STATUS_URLS"] = value
        return subprocess.run([sys.executable, "-I", str(self.checkout / ".buildkite/steps/linux-sandbox-drift.py")],
                              env=env, capture_output=True, text=True)

    def test_complete_map_against_controlled_reporters(self):
        self.make_origin((ROOT / DRIFT.SANDBOX_RELPATH).read_bytes())
        sandbox_bytes = (ROOT / "tools/test-sandbox/linux_remote_action_sandbox.sh").read_bytes()
        expected = hashlib.sha256(sandbox_bytes).hexdigest()
        payloads = {host: {"host": host, "sha256": expected, "executable": True} for host in HOSTS}
        servers = []
        urls = {}
        try:
            for host in HOSTS:
                def make_handler(host_name):
                    class Reporter(BaseHTTPRequestHandler):
                        def do_GET(self):
                            body = json.dumps(payloads[host_name]).encode()
                            self.send_response(200)
                            self.send_header("Content-Type", "application/json")
                            self.end_headers()
                            self.wfile.write(body)
                        def log_message(self, *args):
                            pass
                    return Reporter
                server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(host))
                thread = threading.Thread(target=server.serve_forever, daemon=True)
                thread.start()
                servers.append((server, thread))
                urls[host] = f"http://127.0.0.1:{server.server_port}/sandbox"

            ok_result = self.run_main(json.dumps(urls))
            self.assertEqual(ok_result.returncode, 0, ok_result.stdout + ok_result.stderr)
            for host in HOSTS:
                self.assertIn(f"host={host} repo={expected} installed={expected} OK", ok_result.stdout)

            payloads["diziet"]["sha256"] = "0" * 64
            bad_result = self.run_main(json.dumps(urls))
            self.assertEqual(bad_result.returncode, 1)
            self.assertIn(f"host=diziet repo={expected} installed={'0' * 64} FAILED", bad_result.stdout)
        finally:
            for server, thread in servers:
                server.shutdown()
                server.server_close()
                thread.join()

    def git(self, directory, *args):
        return subprocess.run(
            ["git", "-C", str(directory), *args], check=True,
            capture_output=True, env={**os.environ, "GIT_CONFIG_NOSYSTEM": "1",
                                     "GIT_CONFIG_GLOBAL": os.devnull},
        ).stdout

    def make_origin(self, content):
        origin = self.directory / "origin.git"
        self.git(self.directory, "init", "--bare", str(origin))
        self.git(origin, "symbolic-ref", "HEAD", "refs/heads/main")
        self.author = self.directory / "author"
        self.git(self.directory, "clone", str(origin), str(self.author))
        self.git(self.author, "config", "user.email", "sandbox@example.test")
        self.git(self.author, "config", "user.name", "Sandbox test")
        self.publish_sandbox(content)
        self.checkout = self.directory / "checkout"
        self.git(self.directory, "clone", str(origin), str(self.checkout))
        cli = self.checkout / ".buildkite/steps/linux-sandbox-drift.py"
        cli.parent.mkdir(parents=True)
        cli.write_bytes((ROOT / ".buildkite/steps/linux-sandbox-drift.py").read_bytes())

    def publish_sandbox(self, content):
        script = self.author / DRIFT.SANDBOX_RELPATH
        script.parent.mkdir(parents=True, exist_ok=True)
        script.write_bytes(content)
        self.git(self.author, "add", DRIFT.SANDBOX_RELPATH)
        self.git(self.author, "commit", "-m", "Update sandbox")
        self.git(self.author, "push", "origin", "main")

    def test_resolve_expected_fetches_stale_main_and_notices_branch_edit(self):
        self.make_origin(self.old)
        stale = self.git(self.checkout, "rev-parse", "origin/main")
        self.publish_sandbox(self.new)
        self.assertEqual(self.git(self.checkout, "rev-parse", "origin/main"), stale)
        script = self.checkout / DRIFT.SANDBOX_RELPATH
        script.write_bytes(b"#!/bin/bash\necho branch\n")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            self.assertEqual(DRIFT.resolve_expected(self.checkout, script), hashlib.sha256(self.new).hexdigest())
        fresh = self.git(self.author, "rev-parse", "HEAD").decode().strip()
        self.assertIn(f"commit={fresh}", output.getvalue())
        self.assertIn("notice:", output.getvalue())
        self.assertEqual(script.read_bytes(), b"#!/bin/bash\necho branch\n")

    def test_fetch_failure_retries_and_never_uses_cached_main(self):
        self.make_origin(self.old)
        self.git(self.checkout, "remote", "set-url", "origin", str(self.directory / "missing.git"))
        output = io.StringIO()
        with contextlib.redirect_stderr(output), self.assertRaisesRegex(RuntimeError, "fetch origin main failed"):
            DRIFT.resolve_expected(self.checkout, self.checkout / DRIFT.SANDBOX_RELPATH)
        self.assertIn("attempt 1/2", output.getvalue())
        self.assertIn("attempt 2/2", output.getvalue())

    def test_fetch_timeout_retries_then_reads_main(self):
        responses = [subprocess.TimeoutExpired("git fetch", 30),
                     subprocess.CompletedProcess([], 0),
                     subprocess.CompletedProcess([], 0, stdout=b"abc123\n"),
                     subprocess.CompletedProcess([], 0, stdout=self.new)]
        with patch.object(DRIFT.subprocess, "run", side_effect=responses) as run:
            self.assertEqual(DRIFT.resolve_expected(self.directory, self.installed), hashlib.sha256(self.new).hexdigest())
        self.assertEqual(run.call_args_list[0].kwargs["timeout"], 30)
        self.assertEqual(run.call_args_list[0].args, run.call_args_list[1].args)

    def test_invalid_json_and_timeout_fail_closed(self):
        for failure in (ValueError("invalid JSON"), TimeoutError("timed out")):
            with patch.object(DRIFT.urllib.request, "build_opener", side_effect=failure):
                ok, message = DRIFT.check_host("diziet", "http://worker/sandbox", "expected")
                self.assertFalse(ok)
                self.assertIn("host=diziet repo=expected installed=unavailable FAILED", message)



if __name__ == "__main__":
    unittest.main()
