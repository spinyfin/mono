#!/usr/bin/env python3
"""Both CI Bazel launch routes reject drift before launching Bazel."""

import os
from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
STEPS = ROOT / ".buildkite/steps"


class RuntimeGateTest(unittest.TestCase):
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
            source = (STEPS / "ci-env.sh").read_text()
            start = source.index("_ci_run_bazel() {")
            end = source.index("\n# Per-job compact execution logs.", start)
            function = source[start:end]
            routes = {
                "function": function + '\n_ci_run_bazel "$OUTPUT_LOG" test //fixture:test\n',
                "path": 'source "$EXECLOG_LIB"\n_ci_execlog_wrap_main test --execution_log_json_file=/tmp/unused //fixture:test\n',
            }
            for route, program in routes.items():
                for result in (0, 1):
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
                        process = subprocess.run(["/bin/bash", "-c", "set -euo pipefail\n" + program],
                                                 env=env, capture_output=True, text=True)
                        self.assertEqual(process.returncode, result, process.stderr)
                        self.assertTrue(checked.exists())
                        self.assertEqual(launched.exists(), result == 0)


if __name__ == "__main__":
    unittest.main()
