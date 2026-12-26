#!/usr/bin/env python3
"""CI picks one Linux test key per step, and shared keys stop on drift before Bazel."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
STEPS = ROOT / ".buildkite/steps"


class RuntimeGateTest(unittest.TestCase):
    def routes(self):
        """The two ways a step starts Bazel."""
        source = (STEPS / "ci-env.sh").read_text()
        start = source.index("_ci_run_bazel() {")
        end = source.index("\n# Per-job compact execution logs.", start)
        function = f'source "{STEPS / "linux-runtime-identity.sh"}"\n' + source[start:end]
        return {
            "function": function + '\n_ci_run_bazel "$OUTPUT_LOG" test //fixture:test\n',
            "path": 'source "$EXECLOG_LIB"\n_ci_execlog_wrap_main test --execution_log_json_file=/tmp/unused //fixture:test\n',
        }

    def test_function_and_path_wrapper_stop_before_bazel_on_drift(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as temporary:
            root = Path(temporary)
            checker = root / "checker.py"
            checker.write_text(
                "import os,sys\n"
                "from pathlib import Path\n"
                "assert sys.argv[1:] == ['check']\n"
                "assert os.environ['MONO_LINUX_WORKER_RUNTIME'] == 'recorded pool'\n"
                "Path(os.environ['CHECK_MARKER']).write_text('checked')\n"
                "sys.exit(int(os.environ['CHECK_RESULT']))\n")
            bazel = root / "fake-bazel"
            bazel.write_text('#!/bin/bash\nprintf launched > "$BAZEL_MARKER"\n')
            bazel.chmod(0o755)
            for route, program in self.routes().items():
                # None is a per-host step: no checker, and Bazel always runs.
                for result in (0, 1, None):
                    with self.subTest(route=route, result=result):
                        checked, launched = root / "checked", root / "launched"
                        checked.unlink(missing_ok=True)
                        launched.unlink(missing_ok=True)
                        env = {
                            **os.environ,
                            "CI_LINUX_RUNTIME_CHECK": str(checker),
                            "MONO_LINUX_WORKER_RUNTIME": "recorded pool",
                            "CHECK_MARKER": str(checked), "CHECK_RESULT": str(result),
                            "CI_REAL_BAZEL": str(bazel), "BAZEL_MARKER": str(launched),
                            "CI_REMOTE_EXECUTION": "off", "BAZEL_STARTUP_FLAGS": "", "CI_BAZEL_FLAGS": "",
                            "OUTPUT_LOG": str(root / "output"), "EXECLOG_LIB": str(STEPS / "ci-execlog.sh"),
                        }
                        if result is None:
                            del env["CI_LINUX_RUNTIME_CHECK"]
                            env["MONO_LINUX_WORKER_RUNTIME"] = ""
                        process = subprocess.run(["/bin/bash", "-c", "set -euo pipefail\n" + program],
                                                 env=env, capture_output=True, text=True)
                        self.assertEqual(process.returncode, result or 0, process.stderr)
                        self.assertEqual(checked.exists(), result is not None)
                        self.assertEqual(launched.exists(), result != 1)

    def test_bazel_starts_with_the_key_the_check_left_it(self):
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as temporary:
            root = Path(temporary)
            checker = root / "checker.py"
            checker.write_text("import os\nprint(os.environ['UPDATE'], end='')\n")
            bazel = root / "fake-bazel"
            bazel.write_text('#!/bin/bash\nprintf "%s|%s|%s" "$CI_LINUX_RUNTIME_KEY" "$MONO_LINUX_WORKER_RUNTIME" '
                             '"${CI_LINUX_RUNTIME_HOSTS-unset}" > "$BAZEL_MARKER"\n')
            bazel.chmod(0o755)
            updates = {
                "": 'shared|old pool|["one"]',
                '["one", "two"]\nnew pool\n': 'shared|new pool|["one", "two"]',
                "per-host\n": "per-host||unset",
            }
            for route, program in self.routes().items():
                for update, expected in updates.items():
                    with self.subTest(route=route, update=update):
                        launched = root / "launched"
                        env = {
                            **os.environ,
                            "CI_LINUX_RUNTIME_CHECK": str(checker), "UPDATE": update,
                            "CI_LINUX_RUNTIME_KEY": "shared", "CI_LINUX_RUNTIME_HOSTS": '["one"]',
                            "MONO_LINUX_WORKER_RUNTIME": "old pool",
                            "CI_REAL_BAZEL": str(bazel), "BAZEL_MARKER": str(launched),
                            "CI_REMOTE_EXECUTION": "off", "BAZEL_STARTUP_FLAGS": "", "CI_BAZEL_FLAGS": "",
                            "OUTPUT_LOG": str(root / "output"), "EXECLOG_LIB": str(STEPS / "ci-execlog.sh"),
                        }
                        process = subprocess.run(["/bin/bash", "-c", "set -euo pipefail\n" + program],
                                                 env=env, capture_output=True, text=True)
                        self.assertEqual(process.returncode, 0, process.stderr)
                        self.assertEqual(launched.read_text(), expected)

    def select(self, *collectors, os_type="linux", remote="on"):
        """Select a key once per collector in one shell; return its printed state and annotations."""
        with tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"]) as temporary:
            root = Path(temporary)
            collector = root / "tools/remote-execution/nativelink/linux_worker_runtime.py"
            collector.parent.mkdir(parents=True)
            agent = root / "bin/buildkite-agent"
            agent.parent.mkdir()
            agent.write_text('#!/bin/bash\nprintf "%s\\n" "$*" >> "$ANNOTATIONS"\nexit 1\n')
            agent.chmod(0o755)
            program = 'set -euo pipefail\nsource "$LIB"\n'
            for index, source in enumerate(collectors):
                (root / f"collector-{index}").write_text(source)
                program += (f'cp "$PWD/collector-{index}" "{collector}"\n'
                            f'ci_linux_runtime_select {os_type} {remote}\n'
                            'printf "key=%s runtime=%s check=%s\\n" "${CI_LINUX_RUNTIME_KEY-unset}" '
                            '"${MONO_LINUX_WORKER_RUNTIME-unset}" "${CI_LINUX_RUNTIME_CHECK:+set}"\n')
            env = {key: value for key, value in os.environ.items()
                   if key not in ("CI_LINUX_RUNTIME_KEY", "MONO_LINUX_WORKER_RUNTIME", "CI_LINUX_RUNTIME_CHECK")}
            annotations = root / "annotations"
            env.update(PATH=f"{agent.parent}:{env['PATH']}", ANNOTATIONS=str(annotations),
                       LIB=str(STEPS / "linux-runtime-identity.sh"))
            process = subprocess.run(["/bin/bash", "-c", program], cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(process.returncode, 0, process.stderr)
            return process.stdout, annotations.read_text() if annotations.exists() else ""

    def test_failed_collection_uses_the_per_host_key_and_says_why(self):
        for collector, reason in (("import sys\nprint('two: no reporter answered')\nsys.exit(1)", "two: no reporter answered"),
                                  ("raise SystemExit(3)", "the collector failed"),
                                  ("", "the collector failed")):
            with self.subTest(collector=collector):
                output, annotations = self.select(collector)
                self.assertEqual(output.count("shared Linux test keys are OFF"), 1)
                self.assertIn(reason, output)
                self.assertIn("key=per-host runtime= check=\n", output)
                self.assertIn(reason, annotations)

    def test_successful_collection_shares_the_reported_identity(self):
        output, annotations = self.select("print('[]\\npool')")
        self.assertIn("shared Linux test keys are ON", output)
        self.assertIn("key=shared runtime=pool check=set\n", output)
        self.assertEqual(annotations, "")

    def test_a_step_keeps_its_first_choice(self):
        fail, succeed = "raise SystemExit(1)", "print('[]\\npool')"
        output, _ = self.select(fail, succeed)
        self.assertEqual(output.count("key=per-host runtime= check=\n"), 2)
        output, _ = self.select(succeed, fail)
        self.assertEqual(output.count("key=shared runtime=pool check=set\n"), 2)

    def test_other_steps_do_not_collect(self):
        for os_type, remote in (("darwin", "on"), ("linux", "off")):
            output, annotations = self.select("print('[]\\npool')", os_type=os_type, remote=remote)
            self.assertEqual((output, annotations), ("key=unset runtime=unset check=\n", ""))


if __name__ == "__main__":
    unittest.main()
