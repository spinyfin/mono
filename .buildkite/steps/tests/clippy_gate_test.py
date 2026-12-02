"""Exercise both CI build gates with Bazel and agent setup stubbed."""
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


class ClippyGateTest(unittest.TestCase):
    def test_build_and_test_targets_and_failure_propagation(self):
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        for name in ('bazel-build-test.sh', 'integrity-bazel.sh'):
            for build_status, test_status in ((0, 0), (1, 0), (0, 1)):
                with self.subTest(step=name, build=build_status, test=test_status):
                    with tempfile.TemporaryDirectory() as temp:
                        root = Path(temp)
                        shutil.copyfile(steps / name, root / name)
                        (root / 'ci-env.sh').write_text('''bazel_verify_only() {
  printf '%s\\n' "$*" >> "$CALLS"
  if [[ "$1" == build ]]; then
    if ((BUILD_STATUS != 0)); then
      echo 'src/lib.rs:12:5: error: clippy::large_enum_variant' >&2
    fi
    return "$BUILD_STATUS"
  fi
  return "$TEST_STATUS"
}
''')
                        (root / 'report-flaky-tests.py').write_text('')
                        stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
                        stub.parent.mkdir(parents=True)
                        stub.write_text('#!/bin/bash\nexit 0\n')
                        stub.chmod(0o755)
                        calls = root / 'calls'
                        env = dict(os.environ, CALLS=str(calls),
                                   BUILD_STATUS=str(build_status), TEST_STATUS=str(test_status))
                        result = subprocess.run(['bash', str(root / name)], cwd=root,
                                                env=env, capture_output=True, text=True)
                        self.assertEqual(result.returncode, int(bool(build_status or test_status)),
                                         result.stdout + result.stderr)
                        invocations = [line.split() for line in calls.read_text().splitlines()]
                        build = invocations[0]
                        self.assertEqual(build[0], 'build')
                        self.assertIn('--aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect', build)
                        self.assertIn('--output_groups=+clippy_checks', build)
                        # The ordinary outputs and every rust_test remain in the build.
                        self.assertNotIn('--build_tests_only', build)
                        expected_targets = ['//...']
                        if name == 'bazel-build-test.sh':
                            expected_targets += ['-//tools/boss/app-macos/...',
                                                 '-//tools/boss/installer/...']
                        self.assertEqual([arg for arg in build if arg.startswith(('//', '-//'))],
                                         expected_targets)
                        if build_status:
                            self.assertEqual(len(invocations), 1)
                            self.assertIn('src/lib.rs:12:5: error: clippy::large_enum_variant',
                                          result.stderr)
                            self.assertIn('^^^ +++', result.stdout)
                        else:
                            self.assertEqual(len(invocations), 2)
                            test = invocations[1]
                            self.assertEqual(test[0], 'test')
                            self.assertEqual([arg for arg in test if arg.startswith(('//', '-//'))],
                                             expected_targets)
                        for invocation in invocations:
                            # Diagnostic settings belong in the shared rc, not in a step override.
                            self.assertFalse(any(arg.startswith('--@rules_rust//rust/settings:')
                                                 for arg in invocation))


if __name__ == '__main__':
    unittest.main()
