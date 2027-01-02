"""Real FIFO/file tests plus release transaction coverage for macOS logging."""

import contextlib
import errno
import fcntl
import io
import json
import os
from pathlib import Path
import plistlib
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import Mock, patch

import config
import install
import log_service
import log_writer
import service_install


def fifo_writer(path):
    # A consumer can exit after the liveness assertion. Fail with ENXIO then,
    # rather than waiting forever for a new reader that this fixture never starts.
    return os.fdopen(os.open(path, os.O_WRONLY | os.O_NONBLOCK), "wb", buffering=0)


class LogWriterTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.path = self.root / "nativelink.log"

    def history(self, backups):
        paths = [self.path.with_name(f"{self.path.name}.{n}")
                 for n in range(backups, 0, -1)] + [self.path]
        return b"".join(p.read_bytes() for p in paths if p.exists())

    def test_rotation_preserves_bytes_across_partial_writes_and_large_records(self):
        data = bytes(range(256)) * 7
        writer = log_writer.RotatingLog(self.path, 128, 3)
        try:
            for start in range(0, len(data), 29):
                writer.write(data[start:start + 29])
            self.assertEqual(self.history(3), data[-512:])
            writer.write(b"x" * 1025)
            self.assertEqual(self.history(3), b"x" * 385)
            self.assertTrue(all(p.stat().st_size <= 128 for p in self.root.iterdir()))
        finally:
            writer.close()

    def test_restart_appends_and_rotates_existing_active_log(self):
        self.path.write_bytes(b"old!")
        writer = log_writer.RotatingLog(self.path, 4, 2)
        writer.write(b"next")
        writer.close()
        writer = log_writer.RotatingLog(self.path, 4, 2)
        writer.write(b"last")
        writer.close()
        self.assertEqual(self.history(2), b"old!nextlast")

    def test_first_rollout_migrates_large_legacy_log_with_explicit_retention(self):
        # Use a sparse 2.5 GiB legacy file without allocating fleet-sized disk space.
        size = 5 * 1024**3 // 2
        tail = bytes(range(256)) * 3
        with self.path.open("wb") as stream:
            stream.seek(size - len(tail))
            stream.write(tail)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            log_writer.migrate_legacy(self.path, 256, 2)
        self.assertEqual(self.history(2), tail)
        self.assertEqual(sum(p.stat().st_size for p in self.root.iterdir()), 768)
        self.assertIn(f"{size - 768} oldest bytes discarded", output.getvalue())
        log_writer.migrate_legacy(self.path, 256, 2)
        self.assertEqual(self.history(2), tail)

    def test_failed_migration_leaves_original_available_for_retry(self):
        original = bytes(range(128))
        self.path.write_bytes(original)
        with patch.object(log_writer.os, "fsync", side_effect=OSError("disk full")):
            with self.assertRaisesRegex(OSError, "disk full"):
                log_writer.migrate_legacy(self.path, 32, 2)
        self.assertEqual(self.path.read_bytes(), original)
        log_writer.migrate_legacy(self.path, 32, 2)
        self.assertEqual(self.history(2), original[-96:])

    def test_migration_folds_preexisting_generations_and_counts_evicted_bytes(self):
        # Simulate rollback to legacy logging leaving .1 in place while active grows > cap.
        gen1 = b"1" * 32
        active = b"a" * 8 + b"b" * 32
        self.path.with_name(f"{self.path.name}.1").write_bytes(gen1)
        self.path.write_bytes(active)
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            log_writer.migrate_legacy(self.path, 32, 3)
        self.assertEqual(self.history(3), gen1 + active)
        self.assertIn("72 bytes -> 72 bytes retained; 0 oldest bytes discarded", output.getvalue())

        # Now populate full .1..3 plus a 40-byte active file (136 bytes total, 128-byte cap).
        gen3 = b"3" * 32
        gen2 = b"2" * 32
        gen1 = b"1" * 32
        active = b"A" * 8 + b"B" * 32
        self.path.with_name(f"{self.path.name}.3").write_bytes(gen3)
        self.path.with_name(f"{self.path.name}.2").write_bytes(gen2)
        self.path.with_name(f"{self.path.name}.1").write_bytes(gen1)
        self.path.write_bytes(active)
        full_history = gen3 + gen2 + gen1 + active

        # Staging failure leaves all pre-existing generations and active file intact.
        with patch.object(log_writer.os, "fsync", side_effect=OSError("disk full")):
            with self.assertRaisesRegex(OSError, "disk full"):
                log_writer.migrate_legacy(self.path, 32, 3)
        self.assertEqual(self.history(3), full_history)

        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            log_writer.migrate_legacy(self.path, 32, 3)
        self.assertEqual(self.history(3), full_history[-128:])
        self.assertTrue(all(p.stat().st_size <= 32 for p in self.root.glob("nativelink.log*")))
        self.assertIn("136 bytes -> 128 bytes retained; 8 oldest bytes discarded", output.getvalue())

    def test_fifo_refuses_regular_files_and_symlinks(self):
        fifo = self.root / "pipe"
        fifo.write_bytes(b"preserve")
        with self.assertRaisesRegex(RuntimeError, "non-FIFO"):
            log_writer.ensure_fifo(fifo)
        self.assertEqual(fifo.read_bytes(), b"preserve")
        fifo.unlink()
        fifo.symlink_to(self.path)
        with self.assertRaisesRegex(RuntimeError, "non-FIFO"):
            log_writer.ensure_fifo(fifo)

    def test_open_stdout_and_stderr_continue_across_rotations_and_logger_restart(self):
        fifo = self.root / "pipe"
        settings = self.root / "config.json"
        settings.write_text(json.dumps({"path": str(self.path), "fifo": str(fifo),
                                        "max_bytes": 128, "backups": 8}))
        log_writer.ensure_fifo(fifo)

        def start():
            process = subprocess.Popen([sys.executable, "-B", log_writer.__file__, str(settings)],
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            self.addCleanup(cleanup, process)
            ready = Path(str(fifo) + ".ready")
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                self.assertIsNone(process.poll())
                with ready.open("a") as lock:
                    try:
                        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    except BlockingIOError:
                        return process
                time.sleep(0.01)
            self.fail("logger did not become ready")

        def cleanup(process):
            if process.poll() is None:
                process.terminate()
            process.communicate(timeout=5)

        process = start()
        # Model xpcproxy opening the worker's StandardOutPath/StandardErrorPath
        # with O_RDWR | O_NONBLOCK and then clearing O_NONBLOCK.
        stdout_fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
        stderr_fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
        for fd in (stdout_fd, stderr_fd):
            os.set_blocking(fd, True)
        with os.fdopen(stdout_fd, "wb", buffering=0) as stdout, \
                os.fdopen(stderr_fd, "wb", buffering=0) as stderr:
            # Descriptors remain open throughout rotation and consumer restart.
            data = b"stdout\n" * 41 + b"stderr\n" * 41
            stdout.write(data[:287])
            stderr.write(data[287:])
            process.send_signal(signal.SIGTERM)
            out, err = process.communicate(timeout=5)
            self.assertEqual((process.returncode, out, err), (0, b"", b""))
            self.assertEqual(self.history(8), data)
            stderr.write(b"queued during restart\n")
            process = start()
            stdout.write(b"resumed\n")
            process.terminate()
            process.communicate(timeout=5)
            self.assertEqual(process.returncode, 0)
            self.assertEqual(self.history(8), data + b"queued during restart\nresumed\n")
        self.assertTrue(all(p.stat().st_size <= 128 for p in self.root.glob("nativelink.log*")))

    def test_fifo_writer_reports_reader_exit_instead_of_waiting_forever(self):
        fifo = self.root / "pipe"
        log_writer.ensure_fifo(fifo)
        reader = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
        os.close(reader)  # The consumer exits between the liveness check and open.
        code = """
import errno, sys
sys.path[:0] = sys.argv[1:3]
from log_rotation_test import fifo_writer
try:
    with fifo_writer(sys.argv[3]):
        raise AssertionError('opening a FIFO without a reader must fail')
except OSError as error:
    assert error.errno == errno.ENXIO, error
"""
        child = subprocess.run(
            [sys.executable, "-B", "-c", code, str(Path(__file__).parent),
             str(Path(log_writer.__file__).parent), str(fifo)],
            capture_output=True, text=True, timeout=5,
        )
        self.assertEqual(child.returncode, 0, child.stderr)

    def test_consume_drains_pipe_and_rate_limits_syslog_on_write_errors(self):
        fifo = self.root / "pipe"
        settings = {"path": str(self.path), "fifo": str(fifo), "max_bytes": 128, "backups": 4}
        log_writer.ensure_fifo(fifo)
        orig_term = signal.getsignal(signal.SIGTERM)
        orig_int = signal.getsignal(signal.SIGINT)
        self.addCleanup(signal.signal, signal.SIGTERM, orig_term)
        self.addCleanup(signal.signal, signal.SIGINT, orig_int)

        failing = {"enabled": True}
        writes_seen = threading.Event()
        real_write = log_writer.RotatingLog.write
        fail_count = {"n": 0}
        clock = {"now": 100.0}

        def flaky_write(writer_self, data):
            if failing["enabled"]:
                fail_count["n"] += 1
                if fail_count["n"] >= 3:
                    writes_seen.set()
                raise OSError(errno.ENOSPC, "No space left on device")
            return real_write(writer_self, data)

        syslog_calls = []

        def driver():
            ready = Path(str(fifo) + ".ready")
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline:
                if log_service._ready_lock_held(ready):
                    break
                time.sleep(0.01)
            writer_fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
            os.set_blocking(writer_fd, True)
            try:
                # Write several chunks while disk writes fail; consumer must keep draining.
                for _ in range(3):
                    os.write(writer_fd, b"x" * 1024)
                    time.sleep(0.02)
                writes_seen.wait(timeout=5)
                # Advance past the rate-limit window and trigger another failing write.
                clock["now"] += log_writer.ERROR_LOG_INTERVAL_SECONDS + 1.0
                os.write(writer_fd, b"y" * 1024)
                time.sleep(0.05)
                # Allow writes to recover and verify subsequent output is persisted.
                failing["enabled"] = False
                os.write(writer_fd, b"recovered\n")
                time.sleep(0.05)
            finally:
                os.close(writer_fd)
                os.kill(os.getpid(), signal.SIGTERM)

        thread = threading.Thread(target=driver)
        with patch.object(log_writer.RotatingLog, "write", flaky_write), \
                patch.object(log_writer.time, "monotonic", side_effect=lambda: clock["now"]), \
                patch.object(log_writer.syslog, "syslog",
                             side_effect=lambda level, msg: syslog_calls.append((level, msg))):
            thread.start()
            log_writer.consume(settings)
            thread.join(timeout=5)
        self.assertFalse(thread.is_alive())
        self.assertEqual(self.path.read_bytes(), b"recovered\n")
        err_logs = [msg for level, msg in syslog_calls if level == log_writer.syslog.LOG_ERR]
        notice_logs = [msg for level, msg in syslog_calls if level == log_writer.syslog.LOG_NOTICE]
        # First burst rate-limited to 1 syslog error, second after interval adds 1 more.
        self.assertEqual(len(err_logs), 2)
        self.assertIn("No space left on device", err_logs[0])
        self.assertEqual(len(notice_logs), 1)
        self.assertIn("recovered", notice_logs[0])


class LogReleaseMixin:
    def test_inventory_rejects_invalid_log_limits(self):
        inventory = self.root / "inventory.json"
        for key in ("log_max_bytes", "log_backups"):
            for value in (0, -1, True, "32", None):
                fleet = json.loads(json.dumps(self.fleet))
                fleet["hosts"][0][key] = value
                inventory.write_text(json.dumps(fleet))
                with self.subTest(key=key, value=value):
                    with self.assertRaisesRegex(ValueError, key):
                        config.inventory(inventory)

    def test_log_policy_applies_to_all_macs_and_leaves_linux_service_unchanged(self):
        source = Path(config.__file__).parent.parent
        for host in self.fleet["hosts"]:
            files = config.render(host, source)
            if host["platform"].startswith("darwin"):
                settings = json.loads(files["log-config.json"])
                self.assertEqual((settings["max_bytes"], settings["backups"]), (32 * 1024**2, 8))
                worker = plistlib.loads(files["service"])
                self.assertEqual(worker["ProgramArguments"][0], host["home"] + "/nativelink/nativelink")
                self.assertEqual(worker["StandardOutPath"], settings["fifo"])
                self.assertEqual(worker["StandardErrorPath"], settings["fifo"])
                logger = plistlib.loads(files["log-service"])
                self.assertNotIn("StandardInPath", logger)
                self.assertTrue(logger["KeepAlive"])
            else:
                self.assertEqual(set(files), {"service", "worker.json5"})
                self.assertEqual(files["service"].decode(), "[Service]\nExecStart=\n"
                                 f"ExecStart={host['home']}/nativelink/nativelink "
                                 f"{host['home']}/nativelink/worker.json5\n")

    def test_logger_files_are_diffed_hashed_and_restored_or_removed_on_rollback(self):
        instance = self.transaction()
        legacy, _ = instance.snapshot()
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            instance.print_config_diff()
        for name in log_service.FILES:
            self.assertIn(f"({name})", output.getvalue())
        instance.deploy()
        current, _ = instance.snapshot()
        self.assertTrue(log_service.FILES <= set(current["files"]))
        instance.check_snapshot(current)
        for name in log_service.FILES:
            self.assertEqual(instance.installed_path(name).read_bytes(),
                             (instance.release / "hosts" / instance.host["name"] / name).read_bytes())
        instance.recover(legacy)
        self.assertFalse(log_service.uses_logger(instance.service.read_bytes()))
        for name in log_service.FILES:
            self.assertFalse(instance.installed_path(name).exists())
        self.assertFalse((Path(instance.host["home"]) / "Library/Logs/nativelink/nativelink.pipe").exists())
        instance.recover(current)
        self.assertTrue(log_service.uses_logger(instance.service.read_bytes()))
        (Path(current["directory"]) / "log_writer.py").write_text("tampered")
        with self.assertRaisesRegex(RuntimeError, "checksum"):
            instance.check_snapshot(current)

    def test_failed_candidate_restores_legacy_logging(self):
        instance = self.transaction()
        instance.scheduler.healthy.side_effect = [RuntimeError("unhealthy"), None]
        with self.assertRaisesRegex(install.RestoredAfterFailure, "unhealthy"):
            instance.deploy()
        self.assertFalse(log_service.uses_logger(instance.service.read_bytes()))
        for name in log_service.FILES:
            self.assertFalse(instance.installed_path(name).exists())

    def test_service_lifecycle_starts_logger_first_and_stops_it_last(self):
        instance = self.transaction()
        instance.deploy()
        instance.stop = install.Installation.stop.__get__(instance)
        instance.start = install.Installation.start.__get__(instance)
        calls = []
        with patch.object(log_service, "start", side_effect=lambda *_: calls.append("logger start")), \
                patch.object(install.subprocess, "run", return_value=subprocess.CompletedProcess([], 0)), \
                patch.object(install, "run", side_effect=lambda *args: calls.append(args)):
            instance.start()
        self.assertEqual(calls[0], "logger start")
        self.assertIn(("launchctl", "kickstart", instance._macos_target()), calls)
        with patch.object(instance, "_stop_macos_service") as stop:
            instance.stop()
        self.assertEqual([c.args[0] for c in stop.call_args_list],
                         [instance._macos_target(), f"{instance._macos_domain()}/{log_service.LABEL}"])
        with patch.object(log_service, "start", side_effect=RuntimeError("logger failed")), \
                patch.object(install.subprocess, "run") as run:
            with self.assertRaisesRegex(RuntimeError, "logger failed"):
                instance.start()
        run.assert_not_called()

    def test_logger_start_retries_exit_5_waits_for_real_consumer_and_fails_without_one(self):
        instance = self.transaction()
        instance.deploy()
        processes = []

        def cleanup():
            for process in processes:
                if process.poll() is None:
                    process.terminate()
                process.communicate(timeout=5)

        self.addCleanup(cleanup)
        commands = []
        bootstrap_attempts = {"n": 0}

        def fake_subprocess_run(argv, **_kwargs):
            commands.append(list(argv))
            cmd = argv[1]
            if cmd == "enable":
                return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")
            if cmd == "bootstrap":
                bootstrap_attempts["n"] += 1
                if bootstrap_attempts["n"] == 1:
                    return subprocess.CompletedProcess(
                        argv, 5, stdout="", stderr="Bootstrap failed: 5: Input/output error"
                    )
                processes.append(subprocess.Popen(
                    [sys.executable, "-B", str(instance.root / "log_writer.py"),
                     str(instance.root / "log-config.json")],
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE))
                return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")
            if cmd == "print":
                return subprocess.CompletedProcess(
                    argv, 0 if processes else 113, stdout="", stderr=""
                )
            if cmd == "kickstart":
                return subprocess.CompletedProcess(argv, 0, stdout="", stderr="")
            raise AssertionError(f"Unexpected launchctl command: {argv}")

        with patch.object(install.subprocess, "run", side_effect=fake_subprocess_run), \
                patch.object(install, "LAUNCHD_POLL_SECONDS", 0), \
                patch.object(service_install, "LAUNCHD_POLL_SECONDS", 0):
            log_service.start(instance)
        self.assertEqual(bootstrap_attempts["n"], 2)
        self.assertEqual(len(processes), 1)
        self.assertIsNone(processes[0].poll())
        settings = json.loads((instance.root / "log-config.json").read_text())
        with fifo_writer(settings["fifo"]) as stream:
            stream.write(b"worker started after logger readiness\n")
        cleanup()
        self.assertEqual(processes[0].returncode, 0)
        self.assertEqual(Path(settings["path"]).read_bytes(), b"worker started after logger readiness\n")
        self.assertEqual([args[1] for args in commands],
                         ["enable", "bootstrap", "print", "bootstrap", "kickstart", "print"])
        # An existing but empty ready file is not a live consumer.
        with patch.object(instance, "_start_macos_service"), \
                patch.object(log_service.time, "sleep"):
            with self.assertRaisesRegex(RuntimeError, "did not become ready"):
                log_service.start(instance)

    def test_running_worker_with_unloaded_logger_is_detected_and_repaired(self):
        instance = self.transaction()
        instance.deploy()
        del instance._ensure_logger_started
        instance.stop.reset_mock()
        instance.start.reset_mock()
        self.assertFalse(log_service.is_ready(instance.root))

        # Unchanged-release deploy detects unloaded logger and fails loudly if it does not become ready.
        with patch.object(instance, "_start_macos_service") as bootstrap, \
                patch.object(log_service.time, "sleep"):
            with self.assertRaisesRegex(RuntimeError, "did not become ready"):
                instance.deploy()
        bootstrap.assert_called_once_with(
            f"{instance._macos_domain()}/{log_service.LABEL}",
            log_service.service_path(instance.host["home"]),
        )
        instance.stop.assert_not_called()

        # recover_pending on a non-committed baseline with a running worker and
        # unloaded logger starts the logger without restarting the worker.
        processes = []

        def cleanup():
            for process in processes:
                if process.poll() is None:
                    process.terminate()
                process.communicate(timeout=5)

        self.addCleanup(cleanup)

        def spawn_logger(_target, _plist_path):
            processes.append(subprocess.Popen(
                [sys.executable, "-B", str(instance.root / "log_writer.py"),
                 str(instance.root / "log-config.json")],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE))

        instance.pending_release = instance.root / "releases" / ("999-" + "b" * 40)
        with patch.object(instance, "_start_macos_service", side_effect=spawn_logger) as bootstrap:
            instance.recover_pending()
        bootstrap.assert_called_once()
        instance.start.assert_not_called()
        self.assertTrue(log_service.is_ready(instance.root))

        # Once the logger is ready, unchanged-release deploy succeeds without restarting it.
        with patch.object(instance, "_start_macos_service") as bootstrap:
            instance.deploy()
        bootstrap.assert_not_called()
        instance.stop.assert_not_called()
