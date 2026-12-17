"""Exercise both CI build gates with Bazel and agent setup stubbed."""
import itertools
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest


REAL_BAZEL_STUB = r'''#!/bin/bash
# Models the real binary: query rejects build-only configs; cquery accepts them.
# cquery must restrict analysis before filtering platform-specific targets.
# Labels on stdout, progress/warning noise on stderr (and a decoy stdout line).
printf '%s\n' "$*" >> "$QUERIES"
echo 'Loading: 0 packages loaded' >&2
echo '//stderr-noise-target' >&2
echo 'INFO: Empty results, so nothing will be built.' >&2
cmd=""
for arg in "$@"; do
  case "$arg" in
    query|cquery|build|test|info) cmd="$arg" ;;
  esac
done
if [[ "$cmd" == query ]]; then
  for arg in "$@"; do
    case "$arg" in
      --compilation_mode=*|--config=ci-strip|--config=ci-remote)
        echo "ERROR: Config value '${arg#--config=}' is not defined in any .rc file" >&2
        echo "ERROR: unrecognized option: $arg" >&2
        exit 2
        ;;
    esac
  done
fi
if [[ "$cmd" == cquery ]]; then
  universe=""
  expression="${!#}"
  for arg in "$@"; do
    case "$arg" in
      --universe_scope=*) universe="${arg#--universe_scope=}" ;;
    esac
  done
  expected="//..."
  for pattern in //tools/boss/app-macos/... //tools/boss/installer/... //lib/swift/... //tools/capture-service/macos/...; do
    if [[ "$expression" == *"except $pattern"* ]]; then
      expected+=",-$pattern"
    fi
  done
  if [[ "$universe" != "$expected" ]]; then
    echo 'ERROR: cquery analyzes excluded macOS targets without a restricted universe' >&2
    exit 1
  fi
fi
echo //tools/boss/engine/core:tmux_recovery_integration_test
echo //fixture:incompatible_manual_test
echo 'not-a-label progress line'
'''


class ClippyGateTest(unittest.TestCase):
    def test_merge_group_build_and_test_selection(self):
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        modes = (
            ('merge_group', 'gh-readonly-queue/main/pr-4408', 'false', 'webhook'),
            ('pull_request', 'feature', '4408', 'webhook'),
            ('push', 'main', 'false', 'webhook'),
            ('', 'feature', 'false', 'ui'),
            ('', 'main', 'false', 'api'),
            ('', 'main', 'false', 'schedule'),
            # A branch name alone must not skip tests on manual/legacy builds.
            ('', 'gh-readonly-queue/main/pr-4408', 'false', 'api'),
        )
        for name, mode, failure in itertools.product(
                ('bazel-build-test.sh', 'mac-app-build.sh'), modes,
                ('none', 'build', 'manual', 'test')):
            event, branch, pr, source = mode
            with self.subTest(step=name, event=event, branch=branch, failure=failure):
                with tempfile.TemporaryDirectory() as temp:
                    root = Path(temp)
                    for filename in (name, 'clippy-manual-targets.sh'):
                        shutil.copyfile(steps / filename, root / filename)
                    (root / 'ci-env.sh').write_text('''bazel_verify_only() {
  printf '%s\\n' "$*" >> "$CALLS"
  local phase="$1"
  if [[ "$*" == *--output_groups=clippy_checks* ]]; then phase=manual; fi
  [[ "$phase" != "$FAILURE" ]]
}
''')
                    query = root / 'query'
                    query.write_text('#!/bin/bash\necho //fixture:manual_rust_test\n')
                    query.chmod(0o755)
                    stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
                    stub.parent.mkdir(parents=True)
                    stub.write_text('#!/bin/bash\nexit 0\n')
                    stub.chmod(0o755)
                    for report in ('report-flaky-tests.py', 'upload-failed-test-logs.py'):
                        (root / report).write_text(
                            'import os\nfrom pathlib import Path\n'
                            'Path(os.environ["REPORT"]).touch()\n')
                    calls = root / 'calls'
                    report = root / 'report'
                    env = {key: value for key, value in os.environ.items()
                           if not key.startswith('BUILDKITE_')}
                    env.update(BUILDKITE_BRANCH=branch, BUILDKITE_PULL_REQUEST=pr,
                               BUILDKITE_SOURCE=source, CALLS=str(calls), REPORT=str(report),
                               FAILURE=failure, CI_REAL_BAZEL=str(query))
                    if event:
                        env['BUILDKITE_GITHUB_EVENT'] = event
                    result = subprocess.run(['bash', str(root / name)], cwd=root,
                                            env=env, capture_output=True, text=True)
                    queue = event == 'merge_group'
                    rust = name == 'bazel-build-test.sh'
                    skip_tests = queue
                    failed = (failure == 'build' or (failure == 'manual' and rust)
                              or (failure == 'test' and not skip_tests))
                    self.assertEqual(result.returncode != 0, failed,
                                     result.stdout + result.stderr)
                    commands = [line.split() for line in calls.read_text().splitlines()]
                    expected = ['build']
                    if failure != 'build':
                        if rust:
                            expected.append('build')  # Manual-target Clippy.
                        if not skip_tests and not (rust and failure == 'manual'):
                            expected += ['test'] if rust or failure == 'test' else ['test', 'test']
                    self.assertEqual([cmd[0] for cmd in commands], expected)
                    build = commands[0]
                    self.assertNotIn('--build_tests_only', build)
                    targets = [arg for arg in build if arg.startswith(('//', '-//'))]
                    if rust:
                        self.assertEqual(targets, ['//...', '-//tools/boss/app-macos/...',
                                                   '-//tools/boss/installer/...', '-//lib/swift/...',
                                                   '-//tools/capture-service/macos/...'])
                        self.assertIn('--output_groups=+clippy_checks', build)
                        if len(commands) > 1:
                            self.assertIn('--output_groups=clippy_checks', commands[1])
                    elif queue:
                        self.assertEqual(targets, [
                            '//tools/boss/app-macos/...', '//tools/boss/installer/...', '//lib/swift/...',
                            '//tools/capture-service/macos/...',
                            '-//tools/boss/app-macos:Boss',
                            '-//tools/boss/installer:boss_pkg_payload',
                            '-//tools/boss/installer:boss_pkg_unsigned',
                            '-//tools/boss/installer:release',
                            '-//tools/boss/installer:boss_pkg_payload_contains_engine_binary_test',
                            '-//tools/boss/installer:sign_boss_app_plan_test'])
                    self.assertEqual(report.exists(), rust and 'test' in expected)
                    if skip_tests and not failed:
                        self.assertIn('skipping test execution', result.stdout)

    def test_build_and_test_targets_and_failure_propagation(self):
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        for name in ('bazel-build-test.sh', 'integrity-bazel.sh'):
            for build_status, test_status, upload_status in (
                    (0, 0, 0), (1, 0, 0), (0, 1, 0), (0, 0, 1)):
                with self.subTest(step=name, build=build_status, test=test_status,
                                  upload=upload_status):
                    with tempfile.TemporaryDirectory() as temp:
                        root = Path(temp)
                        shutil.copyfile(steps / name, root / name)
                        shutil.copyfile(steps / 'clippy-manual-targets.sh',
                                        root / 'clippy-manual-targets.sh')
                        real_bazel = root / 'real-bazel'
                        real_bazel.write_text(REAL_BAZEL_STUB)
                        real_bazel.chmod(real_bazel.stat().st_mode | stat.S_IEXEC)
                        (root / 'ci-env.sh').write_text('''bazel() {
  echo 'bazel() wrapper must not run query' >&2
  printf 'WRAPPER %s\\n' "$*" >> "$QUERIES"
  return 99
}
bazel_verify_only() {
  printf '%s\\n' "$*" >> "$CALLS"
  if [[ "$1" == build ]]; then
    if [[ "$*" == *"//fixture:incompatible_manual_test"* && "$*" != *"--skip_incompatible_explicit_targets"* ]]; then
      echo 'ERROR: explicitly requested target is incompatible' >&2
      return 1
    fi
    if ((BUILD_STATUS != 0)); then
      echo 'src/lib.rs:12:5: error: clippy::large_enum_variant' >&2
    fi
    return "$BUILD_STATUS"
  fi
  return "$TEST_STATUS"
}
''')
                        (root / 'report-flaky-tests.py').write_text('')
                        (root / 'upload-failed-test-logs.py').write_text(
                            'import os, sys; sys.exit(int(os.environ.get("UPLOAD_STATUS", "0")))\n')
                        stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
                        stub.parent.mkdir(parents=True)
                        stub.write_text('#!/bin/bash\nexit 0\n')
                        stub.chmod(0o755)
                        calls = root / 'calls'
                        queries = root / 'queries'
                        env = dict(
                            os.environ,
                            CALLS=str(calls),
                            QUERIES=str(queries),
                            BUILD_STATUS=str(build_status),
                            TEST_STATUS=str(test_status),
                            UPLOAD_STATUS=str(upload_status),
                            CI_REAL_BAZEL=str(real_bazel),
                            CI_BAZEL_STARTUP_FLAGS='--max_idle_secs=1',
                            # REPOBIN_BAZEL_FLAGS is query-oriented but still
                            # carries --config=ci-remote when the step executes
                            # remotely; query rejects that build config.
                            REPOBIN_BAZEL_FLAGS='--config=ci-linux --config=ci-remote',
                            CI_BAZEL_FLAGS='--config=ci-linux --config=ci-remote --config=ci-strip --compilation_mode=fastbuild',
                        )
                        result = subprocess.run(['bash', str(root / name)], cwd=root,
                                                env=env, capture_output=True, text=True)
                        self.assertEqual(
                            result.returncode,
                            int(bool(build_status or test_status or upload_status)),
                            result.stdout + result.stderr)
                        invocations = [line.split() for line in calls.read_text().splitlines()]
                        build = invocations[0]
                        manual = [line for line in invocations[1:]
                                  if '--output_groups=clippy_checks' in line]
                        self.assertEqual(build[0], 'build')
                        self.assertIn('--aspects=@rules_rust//rust:defs.bzl%rust_clippy_aspect', build)
                        self.assertIn('--output_groups=+clippy_checks', build)
                        # The ordinary outputs and every rust_test remain in the build.
                        self.assertNotIn('--build_tests_only', build)
                        expected_targets = ['//...']
                        if name == 'bazel-build-test.sh':
                            expected_targets += ['-//tools/boss/app-macos/...',
                                                 '-//tools/boss/installer/...', '-//lib/swift/...',
                                                 '-//tools/capture-service/macos/...']
                        self.assertEqual([arg for arg in build if arg.startswith(('//', '-//'))],
                                         expected_targets)
                        if build_status:
                            self.assertEqual(len(invocations), 1)
                            self.assertFalse(queries.exists())
                            self.assertIn('src/lib.rs:12:5: error: clippy::large_enum_variant',
                                          result.stderr)
                            self.assertIn('^^^ +++', result.stdout)
                        else:
                            # Manual-tagged Rust targets are linted, not built by default.
                            query = queries.read_text()
                            self.assertNotIn('WRAPPER', query)
                            self.assertIn('cquery', query)
                            self.assertNotIn(' query ', f' {query} ')
                            self.assertIn('--max_idle_secs=1', query)
                            self.assertIn('--config=ci-linux', query)
                            self.assertIn('--config=ci-remote', query)
                            self.assertIn('--config=ci-strip', query)
                            self.assertIn('--compilation_mode=fastbuild', query)
                            self.assertIn('--output=starlark', query)
                            self.assertIn('--universe_scope=' + ','.join(expected_targets) + ' ', query)
                            self.assertIn("attr(tags, '\\bmanual\\b'", query)
                            self.assertIn('rust_', query)
                            self.assertIn('Loading: 0 packages loaded', result.stderr)
                            self.assertIn('//stderr-noise-target', result.stderr)
                            self.assertEqual(len(manual), 1)
                            self.assertEqual(manual[0][0], 'build')
                            self.assertIn('--output_groups=clippy_checks', manual[0])
                            self.assertNotIn('--output_groups=+clippy_checks', manual[0])
                            self.assertIn('//tools/boss/engine/core:tmux_recovery_integration_test',
                                          manual[0])
                            self.assertNotIn('//stderr-noise-target', manual[0])
                            self.assertNotIn('not-a-label', ' '.join(manual[0]))
                            self.assertEqual(
                                [arg for arg in manual[0] if arg.startswith(('//', '-//'))],
                                ['//tools/boss/engine/core:tmux_recovery_integration_test',
                                 '//fixture:incompatible_manual_test'])
                            if name == 'bazel-build-test.sh':
                                self.assertIn('except //tools/boss/app-macos/...', query)
                                self.assertIn('except //tools/boss/installer/...', query)
                                self.assertIn('except //lib/swift/...', query)
                                self.assertIn('except //tools/capture-service/macos/...', query)
                            self.assertEqual(len(invocations), 3)
                            test = invocations[2]
                            self.assertEqual(test[0], 'test')
                            self.assertEqual([arg for arg in test if arg.startswith(('//', '-//'))],
                                             expected_targets)
                        for invocation in invocations:
                            # Diagnostic settings belong in the shared rc, not in a step override.
                            self.assertFalse(any(arg.startswith('--@rules_rust//rust/settings:')
                                                 for arg in invocation))

    def test_query_failure_prints_diagnostics(self):
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            shutil.copyfile(steps / 'bazel-build-test.sh', root / 'bazel-build-test.sh')
            shutil.copyfile(steps / 'clippy-manual-targets.sh',
                            root / 'clippy-manual-targets.sh')
            real_bazel = root / 'real-bazel'
            real_bazel.write_text('''#!/bin/bash
echo 'ERROR: --compilation_mode not allowed on query' >&2
echo 'partial //tools/boss/engine/core:tmux_recovery_integration_test'
exit 7
''')
            real_bazel.chmod(real_bazel.stat().st_mode | stat.S_IEXEC)
            (root / 'ci-env.sh').write_text('''bazel_verify_only() {
  printf '%s\\n' "$*" >> "$CALLS"
  return 0
}
''')
            (root / 'report-flaky-tests.py').write_text('')
            calls = root / 'calls'
            env = dict(os.environ, CALLS=str(calls), CI_REAL_BAZEL=str(real_bazel))
            result = subprocess.run(['bash', str(root / 'bazel-build-test.sh')], cwd=root,
                                    env=env, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn('ERROR: --compilation_mode not allowed on query', result.stderr)
            self.assertIn('manual-target query FAILED', result.stderr)
            self.assertIn('query stdout (discarded)', result.stderr)
            self.assertIn('[bazel-build] manual-target Clippy FAILED', result.stdout)
            invocations = calls.read_text().splitlines()
            self.assertEqual(len(invocations), 1)
            self.assertTrue(invocations[0].startswith('build '))


if __name__ == '__main__':
    unittest.main()
