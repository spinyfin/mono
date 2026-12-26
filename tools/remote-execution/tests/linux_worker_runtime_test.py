#!/usr/bin/env python3
"""Exercise live reports, pool key derivation and fail-closed drift checks."""

import copy
from http.server import ThreadingHTTPServer
import importlib.util
import json
import os
from pathlib import Path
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


class WorkerRuntimeTest(unittest.TestCase):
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
        with self.assertRaisesRegex(ValueError, "drift.*one"):
            runtime.check(before, after)
        tmux = self.root / "usr/bin/tmux"
        tmux.write_bytes(b"new optional executable")
        tmux.chmod(0o755)
        installed = runtime.pool_identity({"one": self.snapshot()}, self.spec)
        self.assertNotEqual(after, installed)
        self.assertTrue(after["workers"]["one"]["tools"]["tmux"]["absent"])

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

    def test_order_does_not_change_key_and_worker_variants_are_retained(self):
        one = self.snapshot()
        two = copy.deepcopy(one)
        two["kernel"] = "another-worker-kernel"
        two["tools"]["awk"]["sha256"] = "b" * 64
        first = runtime.pool_identity({"one": one, "two": two}, self.spec)
        second = runtime.pool_identity({"two": two, "one": one}, self.spec)
        self.assertEqual(runtime.canonical(first), runtime.canonical(second))
        self.assertNotEqual(first["workers"]["one"], first["workers"]["two"])
        runtime.check(first, second)
        with self.assertRaisesRegex(ValueError, "drift.*two"):
            runtime.check(first, runtime.pool_identity({"one": one}, self.spec))

    def test_partial_common_tool_availability_fails_but_all_absent_is_stable(self):
        present = self.snapshot()
        missing = copy.deepcopy(present)
        missing["tools"]["awk"] = {"path": "/usr/bin/awk", "absent": True}
        with self.assertRaisesRegex(ValueError, "awk is absent only on two"):
            runtime.pool_identity({"one": present, "two": missing}, self.spec)
        pool = runtime.pool_identity({"one": missing, "two": missing}, self.spec)
        self.assertNotIn("awk", pool["tools"])

    def test_schema_inventory_paths_and_digests_are_checked(self):
        good = self.snapshot()
        bad_reports = [{}, {**good, "schema": 2}, {**good, "packages": "bad"}]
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

    def test_every_worker_is_observed_and_unavailable_worker_fails(self):
        urls = {"one": "http://one/sandbox", "two": "http://two/sandbox"}
        calls = []
        def read(host, url, spec):
            calls.append((host, url, spec))
            return self.snapshot()
        identity = runtime.collect(urls, self.spec, read=read)
        self.assertEqual(set(identity["workers"]), set(urls))
        self.assertEqual({host for host, _, _ in calls}, set(urls))
        def unavailable(host, *_):
            if host == "two":
                raise TimeoutError("reporter unavailable")
            return self.snapshot()
        with self.assertRaisesRegex(RuntimeError, "two.*reporter unavailable"):
            runtime.collect(urls, self.spec, read=unavailable)
        for invalid in ({}, [], {"one": False}):
            with self.assertRaises(ValueError):
                runtime.collect(invalid, self.spec)

    def test_live_endpoint_observes_replacement_and_detects_recorded_drift(self):
        spec_path = self.root / "tools.json"
        spec_path.write_text(json.dumps(self.spec))
        server = ThreadingHTTPServer(("127.0.0.1", 0), status.Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/sandbox"
            host = status.socket.gethostname().split(".")[0]
            with patch.object(status, "SPEC", spec_path), patch.object(status, "runtime_snapshot", side_effect=lambda _: self.snapshot()):
                before = runtime.collect({host: url}, self.spec)
                (self.root / "usr/bin/gawk").write_bytes(b"upgraded")
                after = runtime.collect({host: url}, self.spec)
                with self.assertRaisesRegex(ValueError, "drift"):
                    runtime.check(before, after)
                with self.assertRaisesRegex(ValueError, "hostname differs"):
                    runtime.fetch("wrong-host", url, self.spec)
        finally:
            server.shutdown()
            server.server_close()
            thread.join()


if __name__ == "__main__":
    unittest.main()
