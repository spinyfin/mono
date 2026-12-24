"""Exercise diagnostics through a pipe, including a child killed while stalled."""

import io
import os
import queue
import subprocess
import sys
import threading
import unittest
from unittest.mock import patch

import release_test_runner as runner


class RunnerTests(unittest.TestCase):
    def test_killed_case_is_named_and_dumped_before_process_exit(self):
        child = subprocess.Popen(
            [sys.executable, "-B", __file__, "--stalled-fixture"],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True,
        )
        lines = queue.Queue()

        def read():
            for line in child.stdout:
                lines.put(line)

        reader = threading.Thread(target=read, daemon=True)
        reader.start()
        output = ""
        try:
            while "RELEASE_TEST_TIMING stacks_end" not in output:
                output += lines.get(timeout=10)
            self.assertIsNone(child.poll(), "diagnostics must not end the stalled test")
            self.assertIn("start test=__main__.StalledFixture.test_waiting_for_input", output)
            stacks_begin_lines = [
                line for line in output.splitlines()
                if "RELEASE_TEST_TIMING stacks_begin " in line
            ]
            self.assertEqual(len(stacks_begin_lines), 1, output)
            stacks_begin = stacks_begin_lines[0]
            self.assertIn(
                "test=__main__.StalledFixture.test_waiting_for_input", stacks_begin)
            self.assertIn("load_average=", stacks_begin)
            self.assertIn("case_elapsed_seconds=", stacks_begin)
            self.assertIn("in test_waiting_for_input", output)
            self.assertIn("in background_wait", output)
            self.assertNotIn("finish test=", output)
            # Model the executor killing the child. There must already be a
            # complete diagnostic on the pipe, not in an exit-time buffer.
            child.kill()
            child.wait(timeout=5)
            self.assertNotEqual(child.returncode, 0)
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=5)
            reader.join(timeout=5)
            child.stdin.close()
            child.stdout.close()

    def test_timings_survive_redirects_and_fake_clock_and_include_cleanup(self):
        output = io.StringIO()
        diagnostic = runner.Diagnostics(output)

        class Case(unittest.TestCase):
            def test_case(self):
                self.addCleanup(lambda: output.write("cleanup\n"))

        result = runner.TimingResult(io.StringIO(), False, 0, diagnostics=diagnostic)
        with patch("time.monotonic", return_value=-100), patch("sys.stderr", io.StringIO()):
            Case("test_case").run(result)
        self.assertTrue(result.wasSuccessful())
        text = output.getvalue()
        self.assertLess(text.index("start test="), text.index("cleanup"))
        self.assertLess(text.index("cleanup"), text.index("finish test="))
        self.assertRegex(text, r"finish test=.* elapsed_seconds=\d+\.\d+")
        self.assertIsNone(diagnostic.active)

    def test_failure_remains_a_failure(self):
        child = subprocess.run(
            [sys.executable, "-B", __file__, "--failed-fixture"],
            capture_output=True, text=True, timeout=10,
        )
        self.assertNotEqual(child.returncode, 0)
        self.assertIn("FAILED (failures=1)", child.stderr)
        self.assertIn("start test=__main__.FailedFixture.test_failure", child.stderr)
        self.assertIn("finish test=__main__.FailedFixture.test_failure", child.stderr)
        self.assertNotIn("stacks_begin", child.stderr)


if __name__ == "__main__":
    mode = sys.argv.pop() if len(sys.argv) > 1 else None
    if mode == "--stalled-fixture":
        ready = threading.Event()

        class ReadyTimer(threading.Timer):
            def run(self):
                # Gate the short regression timer on the actual blocked region,
                # so slow imports or scheduling cannot trigger it during setup.
                ready.wait()
                super().run()

        class StalledFixture(unittest.TestCase):
            def test_waiting_for_input(self):
                background_started = threading.Event()

                def background_wait():
                    background_started.set()
                    threading.Event().wait()
                threading.Thread(target=background_wait, daemon=True).start()
                background_started.wait()
                # Redirected stderr and a frozen test clock must not hide the
                # watchdog output or prevent it from firing.
                with patch("sys.stderr", io.StringIO()), patch("time.monotonic", return_value=0):
                    ready.set()
                    os.read(sys.stdin.fileno(), 1)

        sys.argv.append("StalledFixture")
        with patch.object(runner.threading, "Timer", ReadyTimer):
            runner.main(module=__name__, dump_after=0.1)
    elif mode == "--failed-fixture":
        class FailedFixture(unittest.TestCase):
            def test_failure(self):
                self.fail("intentional fixture failure")

        sys.argv.append("FailedFixture")
        runner.main(module=__name__)
    else:
        unittest.main()
