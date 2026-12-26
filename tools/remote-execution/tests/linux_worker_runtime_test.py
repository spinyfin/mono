#!/usr/bin/env python3
"""Exercise live reports, pool key derivation, fallback reasons and drift checks."""

import contextlib
import copy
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

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
MODULES = ROOT / "tools/remote-execution/nativelink"
sys.path.insert(0, str(MODULES))
import linux_worker_runtime as runtime

spec = importlib.util.spec_from_file_location("status", MODULES / "sandbox-status.py")
status = importlib.util.module_from_spec(spec)
spec.loader.exec_module(status)


class FakeEndpoint(BaseHTTPRequestHandler):
    def do_GET(self):
        code, body = self.server.answers.get(self.path, (404, {}))
        raw = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Length", str(len(raw) + self.server.missing_bytes))
        self.end_headers()
        self.wfile.write(raw)

    def log_message(self, *_):
        pass


class WorkerRuntimeTest(unittest.TestCase):
    def serve(self, handler, port=0):
        server = ThreadingHTTPServer(("127.0.0.1", port), handler)
        server.answers, server.missing_bytes, server.stopped = {}, 0, False
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def stop():
            if not server.stopped:
                server.stopped = True
                server.shutdown()
                server.server_close()
                thread.join()
        server.stop = stop
        self.addCleanup(stop)
        return server

    def pool(self, *hosts):
        """A hub and workers that all answer; return (hub, workers, CI environment)."""
        hub = self.serve(FakeEndpoint)
        hub.answers["/workers"] = (200, {"schema": 1, "workers": list(hosts)})
        workers = {host: self.serve(FakeEndpoint) for host in hosts}
        for host, server in workers.items():
            server.answers["/runtime"] = (200, {**self.snapshot(), "host": host})
        return hub, workers, {
            "CI_LINUX_WORKERS_URL": f"http://127.0.0.1:{hub.server_port}/workers",
            "CI_LINUX_RUNTIME_URLS": json.dumps({
                host: f"http://127.0.0.1:{server.server_port}/runtime" for host, server in workers.items()}),
        }

    def derive(self, environ):
        """Derive a key, returning it with a check against that key."""
        hosts, identity = runtime.collect(environ, self.spec)
        return identity, lambda: runtime.check(identity, hosts, environ, self.spec)

    def assert_not_shared(self, environ, reason):
        with self.assertRaisesRegex(ValueError, reason) as caught:
            runtime.collect(environ, self.spec)
        # The reason is printed in public CI logs.
        self.assertNotIn("127.0.0.1", str(caught.exception))
        self.assertNotIn("http:", str(caught.exception))

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.spec = {"common": {"awk": "/usr/bin/awk"}, "extra": {"tmux": "/usr/bin/tmux"}}
        binary = self.root / "usr/bin/gawk"
        binary.parent.mkdir(parents=True)
        binary.write_bytes(b"first executable")
        binary.chmod(0o755)
        (self.root / "usr/bin/awk").symlink_to("gawk")

    def snapshot(self):
        return runtime.snapshot(self.spec, self.root, kernel="worker-kernel", packages="awk=1\nlibc=2\n")

    def test_worker_updates_and_absence_enter_identity(self):
        before = runtime.pool_identity({"one": self.snapshot()}, self.spec)
        (self.root / "usr/bin/gawk").write_bytes(b"changed executable, same package version")
        after = runtime.pool_identity({"one": self.snapshot()}, self.spec)
        self.assertNotEqual(runtime.canonical(before), runtime.canonical(after))
        tmux = self.root / "usr/bin/tmux"
        tmux.write_bytes(b"new optional executable")
        tmux.chmod(0o755)
        installed = runtime.pool_identity({"one": self.snapshot()}, self.spec)
        self.assertNotEqual(after, installed)
        self.assertTrue(after["runtimes"][0]["tools"]["tmux"]["absent"])

    def test_alternatives_and_package_updates_change_identity(self):
        before = self.snapshot()
        mawk = self.root / "usr/bin/mawk"
        mawk.write_bytes(b"another implementation")
        mawk.chmod(0o755)
        (self.root / "usr/bin/awk").unlink()
        (self.root / "usr/bin/awk").symlink_to("mawk")
        self.assertNotEqual(before, self.snapshot())
        updated = runtime.snapshot(self.spec, self.root, kernel="worker-kernel", packages="libc=3\nawk=1\n")
        self.assertNotEqual(self.snapshot()["packages"], updated["packages"])
        reordered = runtime.snapshot(self.spec, self.root, kernel="worker-kernel", packages="libc=2\nawk=1\n")
        self.assertEqual(self.snapshot(), reordered)

    def test_key_depends_on_the_distinct_runtimes_not_on_host_names_or_order(self):
        one = self.snapshot()
        two = copy.deepcopy(one)
        two["kernel"] = "another-worker-kernel"
        two["tools"]["awk"]["sha256"] = "b" * 64
        first = runtime.pool_identity({"one": one, "two": two}, self.spec)
        second = runtime.pool_identity({"four": two, "three": one, "two": two}, self.spec)
        self.assertEqual(runtime.canonical(first), runtime.canonical(second))
        self.assertCountEqual(first["runtimes"], [one, two])
        self.assertNotEqual(first, runtime.pool_identity({"one": one}, self.spec))

    def test_partial_tool_availability_fails_but_all_absent_is_stable(self):
        present = self.snapshot()
        missing = copy.deepcopy(present)
        missing["tools"]["awk"] = {"path": "/usr/bin/awk", "absent": True}
        with self.assertRaisesRegex(ValueError, "awk is absent only on two"):
            runtime.pool_identity({"one": present, "two": missing}, self.spec)
        with_tmux = copy.deepcopy(present)
        with_tmux["tools"]["tmux"] = {"path": "/usr/bin/tmux", "sha256": "c" * 64}
        with self.assertRaisesRegex(ValueError, "tmux is absent only on one"):
            runtime.pool_identity({"one": present, "two": with_tmux}, self.spec)
        # Common or extra, a tool no worker has is not offered to consumers.
        pool = runtime.pool_identity({"one": missing, "two": missing}, self.spec)
        self.assertEqual({}, pool["tools"])
        self.assertEqual({"awk": "/usr/bin/awk", "tmux": "/usr/bin/tmux"}, pool["absent"])

    def test_schema_inventory_paths_and_digests_are_checked(self):
        good = self.snapshot()
        bad_reports = [{}, {**good, "schema": 2}, {**good, "packages": "bad"},
                       {**good, "packages": None}, {**good, "tools": []}, {**good, "extra": 1}]
        for field, value in (("path", "/submitter/awk"), ("sha256", "not-a-digest")):
            bad = copy.deepcopy(good)
            bad["tools"]["awk"][field] = value
            bad_reports.append(bad)
        missing = copy.deepcopy(good)
        del missing["tools"]["tmux"]
        bad_reports.append(missing)
        for report in bad_reports:
            with self.subTest(report=report), self.assertRaises(ValueError):
                runtime.validate(report, self.spec)

    def test_missing_or_invalid_configuration_is_not_shared(self):
        hub, _, environ = self.pool("one")
        for missing in environ:
            self.assert_not_shared({**environ, missing: " "}, "not both set")
        self.assert_not_shared({}, "not both set")
        self.assert_not_shared({**environ, "CI_LINUX_RUNTIME_URLS": "{"}, "is not JSON")
        for invalid in ("{}", "[]", '{"one": false}'):
            self.assert_not_shared({**environ, "CI_LINUX_RUNTIME_URLS": invalid}, "is not a map")
        self.assert_not_shared(
            {**environ, "CI_LINUX_RUNTIME_URLS": '{"one": "file:///runtime"}'}, "one: its configured address")

    def test_unreadable_worker_that_can_take_work_is_not_shared_until_it_recovers(self):
        _, workers, environ = self.pool("one", "two")
        shared, _ = self.derive(environ)
        port = workers["two"].server_port
        workers["two"].stop()
        self.assert_not_shared(environ, "two: no reporter answered")
        recovered = self.serve(FakeEndpoint, port)
        recovered.answers["/runtime"] = (503, {"error": "dpkg is locked"})
        self.assert_not_shared(environ, "two: it answered HTTP 503")
        recovered.answers["/runtime"] = (200, {**self.snapshot(), "host": "two"})
        self.assertEqual(shared, self.derive(environ)[0])

    def test_incomplete_and_malformed_worker_answers_are_not_shared(self):
        _, workers, environ = self.pool("one", "two")
        good = {**self.snapshot(), "host": "two"}
        incomplete = copy.deepcopy(good)
        del incomplete["tools"]["tmux"]
        for answer, reason in (
                ((200, incomplete), "two: its tool inventory differs"),
                ((200, {**good, "host": "three"}), "two: the reporter's hostname differs"),
                ((200, b"<html>"), "two: its answer is not JSON"),
                ((200, []), "two: its answer is not a JSON object"),
                ((200, b" " * (runtime.MAX_REPORT_BYTES + 1)), "two: its answer is oversized"),
                ((404, {}), "two: it answered HTTP 404")):
            with self.subTest(reason=reason):
                workers["two"].answers["/runtime"] = answer
                self.assert_not_shared(environ, reason)
        workers["two"].answers["/runtime"] = (200, good)
        workers["two"].missing_bytes = 10
        self.assert_not_shared(environ, "two: ")

    def test_unreadable_worker_list_is_not_shared(self):
        hub, _, environ = self.pool("one")
        for answer in ((200, {"schema": 1, "workers": []}), (200, {"schema": 1, "workers": ["../x"]}),
                       (200, {"schema": 2, "workers": ["one"]}), (200, b"nope"), (404, {}), (503, {})):
            with self.subTest(answer=answer):
                hub.answers["/workers"] = answer
                self.assert_not_shared(environ, "worker list could not be read")
        hub.stop()
        self.assert_not_shared(environ, "worker list could not be read: no reporter answered")

    def test_scheduler_decides_membership(self):
        hub, workers, environ = self.pool("one", "two")
        shared, _ = self.derive(environ)
        # Configured but offline: the scheduler no longer lists it.
        workers["two"].stop()
        hub.answers["/workers"] = (200, {"schema": 1, "workers": ["one"]})
        again, check = self.derive(environ)
        self.assertEqual(shared, again)
        self.assertEqual(([], None), check())
        # Able to take work but not configured.
        hub.answers["/workers"] = (200, {"schema": 1, "workers": ["one", "three"]})
        self.assert_not_shared(environ, "three: .*missing from CI_LINUX_RUNTIME_URLS")
        with self.assertRaisesRegex(ValueError, "drift.*three"):
            check()

    def test_check_stops_on_a_changed_worker_but_not_on_an_offline_one(self):
        hub, workers, environ = self.pool("one", "two")
        _, check = self.derive(environ)
        self.assertEqual(([], None), check())
        changed = {**self.snapshot(), "host": "one", "kernel": "upgraded"}
        workers["one"].answers["/runtime"] = (200, changed)
        with self.assertRaisesRegex(ValueError, r"drift.*one \(its tools"):
            check()
        # A change is still caught while another worker is down, or while the
        # scheduler's list cannot be read.
        workers["two"].stop()
        with self.assertRaisesRegex(ValueError, "drift.*one"):
            check()
        hub.stop()
        with self.assertRaisesRegex(ValueError, "drift.*one"):
            check()
        # Offline alone, before the scheduler evicts it, is only a warning.
        workers["one"].answers["/runtime"] = (200, {**self.snapshot(), "host": "one"})
        warnings, change = check()
        self.assertIsNone(change)
        self.assertRegex("\n".join(warnings), "two: could not be verified: no reporter answered")

    def test_check_warns_on_an_unreadable_answer_from_a_recorded_worker(self):
        _, workers, environ = self.pool("one", "two")
        _, check = self.derive(environ)
        mismatch = {**self.snapshot(), "host": "two"}
        del mismatch["tools"]["tmux"]
        for answer, reason in (((503, {"error": "dpkg is locked"}), "it answered HTTP 503"),
                               ((200, mismatch), "its tool inventory differs")):
            with self.subTest(reason=reason):
                workers["two"].answers["/runtime"] = answer
                warnings, change = check()
                self.assertIsNone(change)
                self.assertRegex("\n".join(warnings), f"two: could not be verified: {reason}")

    def absent_then_back(self):
        """Derive a key while a worker with its own snapshot is away, then list it again."""
        hub, workers, environ = self.pool("one", "two")
        distinct = {**self.snapshot(), "host": "two", "kernel": "its-own-kernel"}
        workers["two"].answers["/runtime"] = (200, distinct)
        hub.answers["/workers"] = (200, {"schema": 1, "workers": ["one"]})
        shared, check = self.derive(environ)
        hub.answers["/workers"] = (200, {"schema": 1, "workers": ["one", "two"]})
        return shared, check, workers, environ

    def test_a_worker_that_was_away_gets_a_new_key_instead_of_failing_the_step(self):
        shared, check, _, environ = self.absent_then_back()
        warnings, (hosts, identity) = check()
        self.assertEqual(["one", "two"], hosts)
        self.assertNotEqual(shared, identity)
        self.assertEqual(identity, self.derive(environ)[0])
        self.assertRegex("\n".join(warnings), "two: joined with a runtime not in this step's shared key")
        # Recorded now, so a later change to it is drift.
        self.assertEqual(([], None), runtime.check(identity, hosts, environ, self.spec))

    def test_an_unrecorded_worker_that_cannot_be_described_turns_sharing_off(self):
        _, check, workers, _ = self.absent_then_back()
        partial = {**self.snapshot(), "host": "two"}
        partial["tools"]["awk"] = {"path": "/usr/bin/awk", "absent": True}
        for answer, reason in (((503, {}), "not every worker that can take work could be read"),
                               ((200, partial), "awk is absent only on two")):
            with self.subTest(reason=reason):
                workers["two"].answers["/runtime"] = answer
                warnings, change = check()
                self.assertEqual(runtime.PER_HOST, change)
                self.assertIn(reason, "\n".join(warnings))

    def test_check_command_prints_only_what_the_shell_must_record(self):
        _, _, _, environ = self.absent_then_back()
        script = str(MODULES / "linux_worker_runtime.py")
        spec_path = self.root / "tools.json"
        spec_path.write_text(json.dumps(self.spec))
        with patch.object(runtime, "SPEC", spec_path), patch.dict(os.environ, environ), \
                patch.object(sys, "argv", [script, "collect", "--with-hosts"]):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(0, runtime.main())
            hosts, identity = out.getvalue().splitlines()
            out = io.StringIO()
            with contextlib.redirect_stdout(out), \
                    patch.dict(os.environ, CI_LINUX_RUNTIME_HOSTS=hosts, MONO_LINUX_WORKER_RUNTIME=identity), \
                    patch.object(sys, "argv", [script, "check"]):
                self.assertEqual(0, runtime.main())
            self.assertEqual("", out.getvalue())

    def test_command_prints_the_identity_or_a_one_line_reason(self):
        command = [sys.executable, str(MODULES / "linux_worker_runtime.py"), "collect"]
        environ = {key: value for key, value in os.environ.items() if not key.startswith("CI_LINUX_")}
        result = subprocess.run(command, env=environ, capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stdout, r"\A[^\n]*not both set[^\n]*\n\Z")

    def test_live_endpoint_observes_replacement_and_detects_recorded_drift(self):
        spec_path = self.root / "tools.json"
        spec_path.write_text(json.dumps(self.spec))
        host = status.socket.gethostname().split(".")[0]
        admin = self.serve(FakeEndpoint)
        row = {"id": f"{host}-1", "platform_properties": {"OSFamily": "linux", "worker-host": host}}
        workers_path = "/admin/scheduler/MAIN_SCHEDULER/workers"
        admin.answers[workers_path] = (200, [row])
        server = self.serve(status.Handler)
        url = f"http://127.0.0.1:{server.server_port}"
        environ = {"CI_LINUX_WORKERS_URL": f"{url}/workers",
                   "CI_LINUX_RUNTIME_URLS": json.dumps({host: f"{url}/runtime"})}
        # Without the hub setting this host does not claim to know the pool.
        with patch.dict(os.environ):
            os.environ.pop("NL_HUB_ADMIN_LISTEN", None)
            self.assert_not_shared(environ, "HTTP 404")
        with patch.dict(os.environ, NL_HUB_ADMIN_LISTEN=f"127.0.0.1:{admin.server_port}"), \
                patch.object(status, "SPEC", spec_path), \
                patch.object(status, "runtime_snapshot", side_effect=lambda _: self.snapshot()):
            before, check = self.derive(environ)
            (self.root / "usr/bin/gawk").write_bytes(b"upgraded")
            with self.assertRaisesRegex(ValueError, "drift"):
                check()
            self.assertNotEqual(before, self.derive(environ)[0])
            for unexpected in ({"error": "x"}, [{}], [{**row, "platform_properties": None}]):
                admin.answers[workers_path] = (200, unexpected)
                self.assert_not_shared(environ, "worker list could not be read: it answered HTTP 503")

    def test_only_linux_workers_that_can_take_work_are_listed(self):
        def row(host, os_family="linux", **state):
            return {"id": f"{host}-0a1b", "platform_properties": {"OSFamily": os_family}, **state}
        rows = [row("beta", is_paused=False, is_draining=False), row("alpha"), row("mac", "macos"),
                row("paused", is_paused=True), row("draining", is_draining=True),
                row("quarantined", is_quarantined=True)]
        self.assertEqual(["alpha", "beta"], status.schedulable_linux_workers(rows))
        with self.assertRaisesRegex(ValueError, "no usable host name"):
            status.schedulable_linux_workers([{"id": "?", "platform_properties": {"OSFamily": "linux"}}])


if __name__ == "__main__":
    unittest.main()
