"""Child-process contract tests; run through bazel test."""

import fcntl
import json
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

import compact_build


FIXTURE = '''
import json, os, signal, sys
mode = sys.argv[2]
if mode == "contract":
    print(json.dumps({"args": sys.argv, "env": os.environ.get("COMPACT_FIXTURE"), "input": sys.stdin.read()}))
    print("INFO: Build completed successfully", file=sys.stderr)
    sys.exit(0)
if mode == "hold_lock":
    import fcntl
    lock = open(sys.argv[3], "w")
    fcntl.flock(lock, fcntl.LOCK_EX)
    print("ready", flush=True)
    while True:
        signal.pause()
if mode == "interrupt":
    print("ready", flush=True)
    while True:
        signal.pause()
if mode == "signal":
    os.kill(os.getpid(), signal.SIGTERM)
if mode == "kill":
    os.kill(os.getpid(), signal.SIGKILL)
if mode == "binary":
    os.write(1, b"binary\\xff\\x00\\r\\n")
    os.write(2, b"stderr\\xfe")
elif mode == "unknown":
    print("a future build format")
elif mode == "fail":
    print("Loading: packages", file=sys.stderr)
    print("ERROR: /src/BUILD:3: //demo:broken failed: missing input", file=sys.stderr)
    print("    actionable continuation", file=sys.stderr)
    print("//demo:broken FAILED in 0.1s", file=sys.stderr)
    print("INFO: Build did NOT complete successfully", file=sys.stderr)
    sys.exit(7)
else:
    for i in range(4000):
        print("Analyzing: target", i, file=sys.stderr)
    print("user output with spaces  ")
    print("WARNING: preserve this diagnostic", file=sys.stderr)
    print("INFO: Build completed successfully, 2 total actions", file=sys.stderr)
    print("Executed 2 out of 2 tests: 2 tests pass.", file=sys.stderr)
'''


LOAD_HELPER = (
    "import importlib.util, pathlib, sys\n"
    "spec = importlib.util.spec_from_file_location('compact_build', pathlib.Path(__file__).with_name('compact_build.py'))\n"
    "compact_build = importlib.util.module_from_spec(spec)\n"
    "spec.loader.exec_module(compact_build)\n"
)


class CompactBuildTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.script = self.root / "compact_build.py"
        shutil.copyfile(compact_build.__file__, self.script)
        self.bazel = self._write_fake_bazel(sys.executable, self.root / "bazel")

    def _write_fake_bazel(self, interpreter, path):
        # Linux keeps only the first 255 bytes of a "#!" line, so the interpreter
        # is never named there. exec keeps signals, status, stdin and process identity.
        fixture = path.with_name(path.name + ".fake.py")
        fixture.write_text(FIXTURE)
        path.write_text(
            f'#!/bin/sh\nexec {shlex.quote(interpreter)} {shlex.quote(str(fixture))} "$@"\n')
        path.chmod(0o700)
        return path

    def _interpreter_path_of_length(self, length):
        """Return a working interpreter whose path is exactly ``length`` characters."""
        deep = self.root / "it's-deep"
        while (missing := length - len(str(deep / "python3"))) > 0:
            deep /= "d" * (missing - 1 if missing <= 100 else 50)
        deep.mkdir(parents=True)
        interpreter = deep / "python3"
        interpreter.symlink_to(sys.executable)
        self.assertEqual(len(str(interpreter)), length)
        return str(interpreter)

    def invoke(self, mode):
        args = [str(self.bazel), "test", mode]
        original = subprocess.run(args, capture_output=True, check=False)
        wrapped = subprocess.run([sys.executable, str(self.script), *args], capture_output=True, check=False)
        receipts = self.receipts()
        directory = self.root / receipts[0]["id"]
        self.assertEqual(original.returncode, wrapped.returncode)
        self.assertEqual(original.stdout, (directory / "stdout").read_bytes())
        self.assertEqual(original.stderr, (directory / "stderr").read_bytes())
        self.assertEqual(directory.stat().st_mode & 0o777, 0o700)
        self.assertEqual(list(directory.glob("*.summary")), [])
        return original, wrapped, directory, receipts

    def receipts(self):
        return [json.loads(line.removeprefix(compact_build.PREFIX))
                for line in (self.root / "receipts.jsonl").read_text().splitlines()]

    def test_success_noisy_and_complete_retrieval(self):
        original, wrapped, directory, receipts = self.invoke("success")
        self.assertEqual(receipts[-1]["event"], "summary")
        self.assertIn(b"2 tests pass", wrapped.stderr)
        self.assertIn(b"WARNING: preserve", wrapped.stderr)
        self.assertNotIn(b"Analyzing:", wrapped.stderr)
        self.assertLess(len(wrapped.stderr), len(original.stderr))
        before = len(original.stdout) + len(original.stderr)
        after = len(wrapped.stdout) + len(wrapped.stderr)
        print(f"Synthetic same-host output bytes: original={before}, compact={after}, "
              f"saved={before - after} ({100 * (before - after) / before:.2f}%)")
        read = subprocess.run([sys.executable, str(self.script), "logs", directory.name],
                              capture_output=True, check=False)
        self.assertEqual(read.returncode, 0)
        self.assertEqual(read.stdout, original.stdout)
        # Only the read receipt is added to stderr; log content remains exact.
        self.assertTrue(read.stderr.endswith(original.stderr))
        self.assertEqual(self.receipts()[-1]["event"], "read")
        cleanup = subprocess.run([sys.executable, str(self.script), "cleanup"], check=False)
        self.assertEqual(cleanup.returncode, 0)
        self.assertFalse(directory.exists())
        self.assertTrue(self.script.exists())
        self.assertTrue((self.root / "receipts.jsonl").exists())

    def test_invalid_missing_cleaned_and_symlinked_logs_have_no_read_receipt(self):
        _, _, directory, _ = self.invoke("success")
        before = self.receipts()
        missing = "0" * 32
        linked = self.root / ("1" * 32)
        linked.symlink_to(directory, target_is_directory=True)
        for invocation in (missing, linked.name):
            result = subprocess.run([sys.executable, str(self.script), "logs", invocation],
                                    capture_output=True, check=False)
            self.assertEqual(result.returncode, 1)
            self.assertIn(b"Cannot read compact build logs", result.stderr)
            self.assertNotIn(b"Traceback", result.stderr)
            self.assertEqual(self.receipts(), before)
        subprocess.run([sys.executable, str(self.script), "cleanup"], check=True)
        result = subprocess.run([sys.executable, str(self.script), "logs", directory.name],
                                capture_output=True, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.receipts(), before)

    def test_capture_read_and_cleanup_with_protected_codex_directory(self):
        codex = self.root / ".codex"
        codex.mkdir()
        codex.chmod(0o500)
        self.addCleanup(lambda: codex.chmod(0o700))
        scratch = self.root / ".boss-compact-build" / "execution"
        scratch.mkdir(parents=True)
        script = scratch / "compact_build.py"
        shutil.copyfile(self.script, script)
        # Privileged Linux test executors can bypass Unix mode bits.
        if os.geteuid() != 0:
            with self.assertRaises(PermissionError):
                (codex / ".active.lock").touch()
        def invoke(*args):
            return subprocess.run([sys.executable, str(script), *args],
                                  capture_output=True, check=False)
        build = invoke(str(self.bazel), "test", "success")
        self.assertEqual(build.returncode, 0, build.stderr)
        self.assertNotIn(b"Analyzing:", build.stderr)
        records = [json.loads(line.removeprefix(compact_build.PREFIX))
                   for line in (scratch / "receipts.jsonl").read_text().splitlines()]
        directory = scratch / records[0]["id"]
        read = invoke("logs", directory.name)
        self.assertEqual(read.returncode, 0, read.stderr)
        self.assertIn(b"Analyzing:", read.stderr)
        cleanup = invoke("cleanup")
        self.assertEqual(cleanup.returncode, 0, cleanup.stderr)
        self.assertFalse(directory.exists())
        self.assertEqual(list(codex.iterdir()), [])

    def test_read_requires_both_streams(self):
        _, _, directory, _ = self.invoke("success")
        before = self.receipts()
        (directory / "stderr").unlink()
        result = subprocess.run([sys.executable, str(self.script), "logs", directory.name],
                                capture_output=True, check=False)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, b"")
        self.assertEqual(self.receipts(), before)

    def test_cancellation_during_summary_and_fallback_replay(self):
        for phase in ("summarize", "replay"):
            with self.subTest(phase=phase):
                launcher = self.root / "paused.py"
                launcher.write_text(
                    LOAD_HELPER + "import signal\n"
                    "def pause(_):\n"
                    "    print('postprocessing ready', file=sys.stderr, flush=True)\n"
                    "    while True: signal.pause()\n"
                    f"compact_build.{phase} = pause\n"
                    "sys.exit(compact_build.main(sys.argv[1:]))\n")
                child = subprocess.Popen([sys.executable, str(launcher), str(self.bazel), "test", "unknown"],
                                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, bufsize=0)
                self.addCleanup(lambda child=child: child.poll() is None and child.kill())
                diagnostic = b""
                while True:
                    readable, _, _ = select.select([child.stderr], [], [], 10)
                    self.assertTrue(readable, diagnostic)
                    line = child.stderr.readline()
                    self.assertTrue(line, diagnostic)
                    diagnostic += line
                    if b"postprocessing ready" in line:
                        break
                child.send_signal(signal.SIGTERM)
                child.communicate(timeout=10)
                self.assertEqual(child.returncode, -signal.SIGTERM)

    def test_group_signal_is_delivered_once_like_unwrapped_command(self):
        recorder = self.root / "recorder.py"
        recorder.write_text(
            "import pathlib, signal, sys\n"
            "path = pathlib.Path(sys.argv[1])\n"
            "def record(sig, _):\n"
            "    with path.open('a') as out: out.write(str(sig) + '\\n')\n"
            "    signal.setitimer(signal.ITIMER_REAL, 0.2)\n"
            "signal.signal(signal.SIGTERM, record)\n"
            "signal.signal(signal.SIGALRM, lambda *_: sys.exit(0))\n"
            "path.with_suffix('.ready').touch()\n"
            "while True: signal.pause()\n")
        for wrapped in (False, True):
            with self.subTest(wrapped=wrapped):
                recorded = self.root / ("wrapped" if wrapped else "original")
                command = [sys.executable, str(recorder), str(recorded)]
                launcher = self.root / "group_launcher.py"
                launcher.write_text(LOAD_HELPER + "sys.exit(compact_build.run("
                                    "compact_build.Path(__file__).parent, sys.argv[1:]))\n")
                if wrapped:
                    command = [sys.executable, str(launcher), *command]
                child = subprocess.Popen(command, start_new_session=True,
                                         stdout=subprocess.PIPE, stderr=subprocess.PIPE)
                self.addCleanup(lambda child=child: child.poll() is None and child.kill())
                deadline = time.monotonic() + 10
                while not recorded.with_suffix('.ready').exists():
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)
                os.killpg(child.pid, signal.SIGTERM)
                child.communicate(timeout=10)
                self.assertEqual(child.returncode, 0)
                self.assertEqual(recorded.read_text().splitlines(), [str(signal.SIGTERM)])

    def test_failing_target_diagnostic_and_exact_status(self):
        _, wrapped, _, receipts = self.invoke("fail")
        self.assertEqual(wrapped.returncode, 7)
        self.assertEqual(receipts[-1]["status"], 7)
        self.assertIn(b"//demo:broken FAILED", wrapped.stderr)
        self.assertIn(b"actionable continuation", wrapped.stderr)
        self.assertNotIn(b"Loading:", wrapped.stderr)

    def test_unknown_output_falls_back(self):
        original, wrapped, _, receipts = self.invoke("unknown")
        self.assertEqual(original.stdout, wrapped.stdout)
        self.assertEqual(receipts[-1]["event"], "fallback")

    def test_binary_output_falls_back_losslessly(self):
        original, wrapped, _, receipts = self.invoke("binary")
        self.assertEqual(original.stdout, wrapped.stdout)
        self.assertIn(original.stderr, wrapped.stderr)
        self.assertEqual(receipts[-1]["event"], "fallback")

    def test_child_signal_is_preserved(self):
        _, wrapped, _, _ = self.invoke("signal")
        self.assertEqual(wrapped.returncode, -signal.SIGTERM)

    def test_child_sigkill_is_preserved(self):
        _, wrapped, _, _ = self.invoke("kill")
        self.assertEqual(wrapped.returncode, -signal.SIGKILL)

    def test_wrapper_cancellation_reaches_child(self):
        child = subprocess.Popen([sys.executable, str(self.script), str(self.bazel), "test", "interrupt"],
                                 stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: child.poll() is None and child.kill())
        # The startup receipt is emitted before waiting; no timing assumption.
        readable, _, _ = select.select([child.stderr], [], [], 10)
        self.assertTrue(readable)
        startup = json.loads(child.stderr.readline().decode().removeprefix(compact_build.PREFIX))
        cleanup = subprocess.run([sys.executable, str(self.script), "cleanup"], capture_output=True, check=False)
        self.assertEqual(cleanup.returncode, 1)
        self.assertIn(b"still active", cleanup.stderr)
        child.send_signal(signal.SIGTERM)
        child.communicate(timeout=10)
        self.assertEqual(child.returncode, -signal.SIGTERM)
        self.assertTrue((self.root / startup["id"] / "stdout").exists())

    def test_forced_group_cancellation_does_not_leave_child_running(self):
        path = self.root / "held.lock"
        child = subprocess.Popen([sys.executable, str(self.script), str(self.bazel),
                                  "test", "hold_lock", str(path)],
                                 start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        self.addCleanup(lambda: child.poll() is None and child.kill())
        readable, _, _ = select.select([child.stderr], [], [], 10)
        self.assertTrue(readable)
        start = json.loads(child.stderr.readline().decode().removeprefix(compact_build.PREFIX))
        output = self.root / start["id"] / "stdout"
        deadline = time.monotonic() + 10
        while not output.read_bytes():
            self.assertLess(time.monotonic(), deadline)
            time.sleep(0.01)
        os.killpg(child.pid, signal.SIGKILL)
        child.communicate(timeout=10)
        self.assertEqual(child.returncode, -signal.SIGKILL)
        with path.open() as lock:
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(0.01)

    def test_summarizer_exception_preserves_status_and_original(self):
        launcher = self.root / "broken_summary.py"
        launcher.write_text(
            "import importlib.util, pathlib, sys\n"
            "spec = importlib.util.spec_from_file_location('compact_build', pathlib.Path(__file__).with_name('compact_build.py'))\n"
            "compact_build = importlib.util.module_from_spec(spec)\n"
            "spec.loader.exec_module(compact_build)\n"
            "def fail(_): raise RuntimeError('parser defect')\n"
            "compact_build.summarize = fail\n"
            "sys.exit(compact_build.main(sys.argv[1:]))\n"
        )
        original = subprocess.run([str(self.bazel), "test", "fail"], capture_output=True, check=False)
        wrapped = subprocess.run([sys.executable, str(launcher), str(self.bazel), "test", "fail"],
                                 capture_output=True, check=False)
        self.assertEqual(wrapped.returncode, original.returncode, wrapped.stderr)
        self.assertIn(original.stderr, wrapped.stderr)
        self.assertIn(b"parser defect", wrapped.stderr)

    def test_retries_get_separate_logs(self):
        self.invoke("success")
        subprocess.run([sys.executable, str(self.script), str(self.bazel), "test", "fail"],
                       capture_output=True, check=False)
        starts = [r for r in self.receipts() if r["event"] == "started"]
        self.assertNotEqual(starts[0]["id"], starts[1]["id"])
        self.assertTrue(all((self.root / r["id"] / "stderr").is_file() for r in starts))

    def test_capture_setup_failure_executes_original_command(self):
        (self.root / ".active.lock").mkdir()
        original = subprocess.run([str(self.bazel), "test", "fail"], capture_output=True, check=False)
        wrapped = subprocess.run([sys.executable, str(self.script), str(self.bazel), "test", "fail"],
                                 capture_output=True, check=False)
        self.assertEqual(wrapped.returncode, original.returncode, wrapped.stderr)
        self.assertEqual(wrapped.stdout, original.stdout)
        self.assertTrue(wrapped.stderr.endswith(original.stderr))
        self.assertFalse((self.root / "receipts.jsonl").exists())

    def test_argv_environment_and_stdin_match_original(self):
        args = [str(self.bazel), "build", "contract", "literal $HOME", "; echo unexpected", "with spaces"]
        env = dict(os.environ, COMPACT_FIXTURE="preserved")
        original = subprocess.run(args, input=b"input\x00bytes\n", env=env, capture_output=True, check=False)
        wrapped = subprocess.run([sys.executable, str(self.script), *args], input=b"input\x00bytes\n",
                                 env=env, capture_output=True, check=False)
        self.assertEqual(original.returncode, wrapped.returncode)
        self.assertEqual(original.stdout, wrapped.stdout)

    def test_fake_bazel_runs_through_an_interpreter_path_too_long_for_a_shebang(self):
        # Longer than the "#!" line limits of both Linux (255 bytes) and macOS (512 bytes).
        interpreter = self._interpreter_path_of_length(520)
        bazel = self._write_fake_bazel(interpreter, self.root / "long-bazel")
        result = subprocess.run(
            [str(bazel), "test", "unknown"], capture_output=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout, b"a future build format\n")


if __name__ == "__main__":
    unittest.main()
