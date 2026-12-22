"""Child-process contract tests; run through bazel test."""

import json
import os
from pathlib import Path
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest

import compact_build


FIXTURE = '''
import json, os, signal, sys
mode = sys.argv[2]
if mode == "contract":
    print(json.dumps({"args": sys.argv, "env": os.environ.get("COMPACT_FIXTURE"), "input": sys.stdin.read()}))
    print("INFO: Build completed successfully", file=sys.stderr)
    sys.exit(0)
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


class CompactBuildTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.script = self.root / "compact_build.py"
        shutil.copyfile(compact_build.__file__, self.script)
        self.bazel = self.root / "bazel"
        self.bazel.write_text("#!" + sys.executable + "\n" + FIXTURE)
        self.bazel.chmod(0o700)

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


if __name__ == "__main__":
    unittest.main()
