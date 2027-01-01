"""Exercise both CI build gates with Bazel and agent setup stubbed."""
import itertools
import json
import os
from pathlib import Path
import shutil
import stat
import subprocess
import tempfile
import unittest


# What `bazel query` tells macos_only_tests.py: one test only a Mac can run.
MACOS_ONLY_TEST = '//fixture:macos_only_test'
MACOS_ONLY_GRAPH = json.dumps({'type': 'RULE', 'rule': {
    'name': MACOS_ONLY_TEST, 'ruleClass': 'sh_test', 'attribute': [{
        'name': 'target_compatible_with', 'type': 'LABEL_LIST',
        'stringListValue': ['@platforms//os:macos']}]}})

REAL_BAZEL_STUB = r'''#!/bin/bash
# Models the real binary: query rejects build-only configs; cquery accepts them.
# Configuring the universe includes an unrelated manual XCTest bundle.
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
  echo 'ERROR: configuring the universe requires a macOS XCTest bundle toolchain' >&2
  exit 1
fi
if [[ "$cmd" == query && "$*" == *--output=streamed_jsonproto* ]]; then
  echo "$GRAPH"
  exit 0
fi
echo //tools/boss/engine/core:tmux_recovery_integration_test
echo //fixture:incompatible_manual_test
echo 'not-a-label progress line'
'''


# The real build-type detection, which the steps get from ci-env.sh. Every stub
# ci-env.sh below sources it so that the steps see the same merge-queue signal.
SOURCE_BUILD_TYPE = ('source "${TEST_SRCDIR}/${TEST_WORKSPACE}'
                     '/.buildkite/steps/remote-execution.sh"\n')


class ClippyGateTest(unittest.TestCase):
    def test_only_merge_queue_build_phases_stop_at_the_first_error(self):
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        builds = {
            'pull_request': ('', 'feature', '5750'),
            'main': ('push', 'main', 'false'),
            'merge_group': ('merge_group', 'gh-readonly-queue/main/pr-5750', 'false'),
            'queue_branch': ('', 'gh-readonly-queue/main/pr-5750', 'false'),
            'trunk_merge': ('', 'trunk-merge/pr-5750/abc', 'false'),
        }
        queue = {'merge_group', 'queue_branch', 'trunk_merge'}
        for name in ('bazel-build-test.sh', 'mac-app-build.sh'):
            tests = {}
            for kind, (event, branch, pr) in builds.items():
                with self.subTest(step=name, build=kind):
                    with tempfile.TemporaryDirectory() as temp:
                        root = Path(temp)
                        for filename in (name, 'clippy-manual-targets.sh',
                                         'macos_only_tests.py'):
                            shutil.copyfile(steps / filename, root / filename)
                        (root / 'ci-env.sh').write_text(SOURCE_BUILD_TYPE + '''
ci_set_exit_trap() { trap "$1" EXIT; }
bazel_verify_only() { printf '%s\\n' "$*" >> "$CALLS"; }
''')
                        query = root / 'query'
                        query.write_text(
                            '#!/bin/bash\n'
                            'if [[ "$*" == *--output=streamed_jsonproto* ]]; then echo "$GRAPH"; exit; fi\n'
                            'echo //fixture:manual_rust_test\n')
                        query.chmod(0o755)
                        stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
                        stub.parent.mkdir(parents=True)
                        stub.write_text('#!/bin/bash\nexit 0\n')
                        stub.chmod(0o755)
                        for report in ('report-flaky-tests.py',
                                       'upload-failed-test-logs.py', 'flaky_test_gate.py'):
                            (root / report).write_text('')
                        calls = root / 'calls'
                        env = {key: value for key, value in os.environ.items()
                               if not key.startswith('BUILDKITE_')}
                        env.update(BUILDKITE_BRANCH=branch, BUILDKITE_PULL_REQUEST=pr,
                                   BUILDKITE_GITHUB_EVENT=event, CALLS=str(calls),
                                   CI_REAL_BAZEL=str(query), GRAPH=MACOS_ONLY_GRAPH)
                        result = subprocess.run(['bash', str(root / name)], cwd=root,
                                                env=env, capture_output=True, text=True)
                        self.assertEqual(result.returncode, 0,
                                         result.stdout + result.stderr)
                        commands = [line.split() for line in calls.read_text().splitlines()]
                        build_phase = [cmd for cmd in commands if cmd[0] == 'build']
                        if name == 'bazel-build-test.sh':
                            keep_going = [kind not in queue] * 2
                        else:
                            # The Apple build passes no --keep_going in any build;
                            # only its manual-target Clippy depends on the kind
                            # of build.
                            keep_going = [False, kind not in queue]
                        self.assertEqual(['--keep_going' in cmd for cmd in build_phase],
                                         keep_going)
                        # The report paths differ on each run; nothing else may.
                        tests[kind] = [
                            [arg for arg in cmd
                             if not arg.startswith('--build_event_json_file=')]
                            for cmd in commands if cmd[0] == 'test']
                        if name == 'bazel-build-test.sh':
                            self.assertIn('--keep_going', tests[kind][0])
            # Test flags never depend on the kind of build. mac-app-build's test
            # targets do (it also tests the assembled installer in some
            # builds), so whole commands are compared for bazel-build-test only.
            flags = {kind: [[arg for arg in cmd if arg.startswith('--') and arg != '--']
                            for cmd in commands]
                     for kind, commands in tests.items()}
            for kind in builds:
                self.assertEqual(flags[kind], flags['pull_request'], (name, kind))
                if name == 'bazel-build-test.sh':
                    self.assertEqual(tests[kind], tests['pull_request'], (name, kind))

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
                    for filename in (name, 'clippy-manual-targets.sh', 'macos_only_tests.py'):
                        shutil.copyfile(steps / filename, root / filename)
                    (root / 'ci-env.sh').write_text(SOURCE_BUILD_TYPE + '''ci_set_exit_trap() { trap "$1" EXIT; }
bazel_verify_only() {
  printf '%s\\n' "$*" >> "$CALLS"
  local phase="$1"
  if [[ "$*" == *--output_groups=clippy_checks* ]]; then phase=manual; fi
  [[ "$phase" != "$FAILURE" ]]
}
''')
                    query = root / 'query'
                    query.write_text(
                        '#!/bin/bash\n'
                        'if [[ " $* " == *" --output=streamed_jsonproto "* ]]; then echo "$GRAPH"; exit; fi\n'
                        'echo //tools/boss/engine/core:coordinator_codex_live_test\n'
                        'echo //fixture:manual_rust_test\n')
                    query.chmod(0o755)
                    stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
                    stub.parent.mkdir(parents=True)
                    stub.write_text('#!/bin/bash\nexit 0\n')
                    stub.chmod(0o755)
                    for report in ('report-flaky-tests.py', 'upload-failed-test-logs.py',
                                   'flaky_test_gate.py'):
                        (root / report).write_text(
                            'import os\nfrom pathlib import Path\n'
                            'Path(os.environ["REPORT"]).touch()\n')
                    calls = root / 'calls'
                    report = root / 'report'
                    env = {key: value for key, value in os.environ.items()
                           if not key.startswith('BUILDKITE_')}
                    env.update(BUILDKITE_BRANCH=branch, BUILDKITE_PULL_REQUEST=pr,
                               BUILDKITE_SOURCE=source, CALLS=str(calls), REPORT=str(report),
                               FAILURE=failure, CI_REAL_BAZEL=str(query),
                               GRAPH=MACOS_ONLY_GRAPH)
                    if event:
                        env['BUILDKITE_GITHUB_EVENT'] = event
                    result = subprocess.run(['bash', str(root / name)], cwd=root,
                                            env=env, capture_output=True, text=True)
                    queue = event == 'merge_group'
                    rust = name == 'bazel-build-test.sh'
                    failed = failure in ('build', 'manual', 'test')
                    self.assertEqual(result.returncode != 0, failed,
                                     result.stdout + result.stderr)
                    commands = [line.split() for line in calls.read_text().splitlines()]
                    expected = ['build']
                    if failure != 'build':
                        expected.append('build')  # Manual-target Clippy on Linux and macOS.
                        if failure != 'manual':
                            expected += ['test'] if rust or failure == 'test' else ['test', 'test']
                    self.assertEqual([cmd[0] for cmd in commands], expected)
                    build = commands[0]
                    self.assertNotIn('--build_tests_only', build)
                    targets = [arg for arg in build if arg.startswith(('//', '-//'))]
                    if rust:
                        self.assertEqual(targets, ['//...', '-//tools/boss/app-macos/...',
                                                   '-//tools/boss/app-ios/...',
                                                   '-//tools/boss/installer/...', '-//lib/swift/...',
                                                   '-//tools/capture-service/macos/...'])
                        self.assertIn('--output_groups=+clippy_checks', build)
                    elif queue:
                        self.assertEqual(targets, [
                            '//tools/boss/app-macos/...', '//tools/boss/app-ios/...',
                            '//tools/boss/installer/...', '//lib/swift/...',
                            '//tools/capture-service/macos/...',
                            '-//tools/boss/app-macos:Boss',
                            '-//tools/boss/installer:boss_pkg_payload',
                            '-//tools/boss/installer:boss_pkg_unsigned',
                            '-//tools/boss/installer:release',
                            '-//tools/boss/installer:boss_pkg_payload_contains_engine_binary_test',
                            '-//tools/boss/installer:sign_boss_app_plan_test'])
                    if failure != 'build':
                        manual = commands[1]
                        self.assertIn('--output_groups=clippy_checks', manual)
                        self.assertNotIn('--output_groups=+clippy_checks', manual)
                        self.assertIn('--skip_incompatible_explicit_targets', manual)
                        self.assertIn('//tools/boss/engine/core:coordinator_codex_live_test',
                                      manual)
                        self.assertEqual(manual[0], 'build')
                    if not rust and 'test' in expected:
                        self.assertIn(MACOS_ONLY_TEST, commands[2])
                    self.assertEqual(report.exists(), rust and 'test' in expected)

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
                        (root / 'ci-env.sh').write_text(SOURCE_BUILD_TYPE + '''ci_set_exit_trap() { trap "$1" EXIT; }
bazel() {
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
                        (root / 'flaky_test_gate.py').write_text('')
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
                                                 '-//tools/boss/app-ios/...',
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
                            self.assertIn('query', query)
                            self.assertNotIn('cquery', query)
                            self.assertIn('--max_idle_secs=1', query)
                            self.assertNotIn('--config=ci-linux', query)
                            self.assertNotIn('--config=ci-remote', query)
                            self.assertNotIn('--config=ci-strip', query)
                            self.assertNotIn('--compilation_mode=fastbuild', query)
                            self.assertIn('--output=label', query)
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
                                self.assertIn('except //tools/boss/app-ios/...', query)
                                self.assertIn('except //tools/boss/installer/...', query)
                                self.assertIn('except //lib/swift/...', query)
                                self.assertIn('except //tools/capture-service/macos/...', query)
                            self.assertEqual(len(invocations), 4 if name == 'integrity-bazel.sh' else 3)
                            test = invocations[2]
                            self.assertEqual(test[0], 'test')
                            self.assertEqual([arg for arg in test if arg.startswith(('//', '-//'))],
                                             list(expected_targets))
                            self.assertFalse(any(arg.startswith('--test_env=FLAG_CLEANUP_EVALUATION_EPOCH=') for arg in test))
                            if name == 'integrity-bazel.sh':
                                dated = invocations[3]
                                self.assertEqual(dated[0], 'test')
                                self.assertEqual([arg for arg in dated if arg.startswith('//')],
                                                 ['//tools/boss/engine/app:overdue_kill_switches_integrity_test'])
                                evaluation = next(arg.split('=', 2)[2] for arg in dated
                                                  if arg.startswith('--test_env=FLAG_CLEANUP_EVALUATION_EPOCH='))
                                self.assertGreater(int(evaluation), 0)
                        for invocation in invocations:
                            # Diagnostic settings belong in the shared rc, not in a step override.
                            self.assertFalse(any(arg.startswith('--@rules_rust//rust/settings:')
                                                 for arg in invocation))

    def test_macos_clippy_failure_is_not_satisfied_by_linux_incompatible_skip(self):
        """A Linux skip of a macOS-only target must not green the required check.

        bazel-build-test uses --skip_incompatible_explicit_targets, so
        coordinator_codex_live_test is a no-op on Linux. mac-app-build still
        has to Clippy it: on macOS the target is compatible, and a missing
        struct field (the protocol-only regression) fails the step for both
        pull_request and merge_group. The live test is not executed.
        """
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        live = '//tools/boss/engine/core:coordinator_codex_live_test'
        for event, branch, pr in (
                ('merge_group', 'gh-readonly-queue/main/pr-5279', 'false'),
                ('pull_request', 'feature', '5279')):
            with self.subTest(event=event):
                with tempfile.TemporaryDirectory() as temp:
                    root = Path(temp)
                    shutil.copyfile(steps / 'mac-app-build.sh', root / 'mac-app-build.sh')
                    shutil.copyfile(steps / 'clippy-manual-targets.sh',
                                    root / 'clippy-manual-targets.sh')
                    real_bazel = root / 'real-bazel'
                    real_bazel.write_text(
                        '#!/bin/bash\n'
                        'printf \'%s\\n\' "$*" >> "$QUERIES"\n'
                        'echo ' + live + '\n')
                    real_bazel.chmod(real_bazel.stat().st_mode | stat.S_IEXEC)
                    (root / 'ci-env.sh').write_text(
                        SOURCE_BUILD_TYPE +
                        'bazel_verify_only() {\n'
                        '  printf \'%s\\n\' "$*" >> "$CALLS"\n'
                        '  if [[ "$*" == *--output_groups=clippy_checks* ]]; then\n'
                        '    if [[ "$*" == *"' + live + '"* ]]; then\n'
                        '      echo \'error[E0063]: missing field `queue_only`'
                        ' in initializer of `CoordinatorChatRequest`\' >&2\n'
                        '      echo \'' + live + ':36:5: missing field `queue_only`\' >&2\n'
                        '      return 1\n'
                        '    fi\n'
                        '  fi\n'
                        '  return 0\n'
                        '}\n')
                    stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
                    stub.parent.mkdir(parents=True)
                    stub.write_text('#!/bin/bash\nexit 0\n')
                    stub.chmod(0o755)
                    (root / 'report-flaky-tests.py').write_text('')
                    (root / 'upload-failed-test-logs.py').write_text('')
                    calls = root / 'calls'
                    queries = root / 'queries'
                    env = {key: value for key, value in os.environ.items()
                           if not key.startswith('BUILDKITE_')}
                    env.update(
                        BUILDKITE_GITHUB_EVENT=event, BUILDKITE_BRANCH=branch,
                        BUILDKITE_PULL_REQUEST=pr, BUILDKITE_SOURCE='webhook',
                        CALLS=str(calls), QUERIES=str(queries),
                        CI_REAL_BAZEL=str(real_bazel))
                    result = subprocess.run(['bash', str(root / 'mac-app-build.sh')],
                                            cwd=root, env=env, capture_output=True, text=True)
                    self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                    self.assertIn('missing field `queue_only`', result.stderr)
                    self.assertIn('[mac-app-build] manual-target Clippy FAILED', result.stdout)
                    invocations = [line.split() for line in calls.read_text().splitlines()]
                    self.assertEqual(len(invocations), 2)
                    self.assertEqual(invocations[0][0], 'build')
                    self.assertEqual(invocations[1][0], 'build')
                    self.assertIn('--output_groups=clippy_checks', invocations[1])
                    self.assertIn(live, invocations[1])
                    self.assertTrue(all(cmd[0] != 'test' for cmd in invocations))
                    self.assertIn('query', queries.read_text())

    def test_mac_app_build_manual_query_matches_integrity_universe(self):
        workspace = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        steps = workspace / '.buildkite/steps'
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for filename in ('mac-app-build.sh', 'clippy-manual-targets.sh',
                             'macos_only_tests.py'):
                shutil.copyfile(steps / filename, root / filename)
            real_bazel = root / 'real-bazel'
            real_bazel.write_text(REAL_BAZEL_STUB)
            real_bazel.chmod(real_bazel.stat().st_mode | stat.S_IEXEC)
            (root / 'ci-env.sh').write_text(SOURCE_BUILD_TYPE + '''ci_set_exit_trap() { trap "$1" EXIT; }
bazel_verify_only() {
  printf '%s\\n' "$*" >> "$CALLS"
  return 0
}
''')
            stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
            stub.parent.mkdir(parents=True)
            stub.write_text('#!/bin/bash\nexit 0\n')
            stub.chmod(0o755)
            (root / 'report-flaky-tests.py').write_text('')
            (root / 'upload-failed-test-logs.py').write_text('')
            calls = root / 'calls'
            queries = root / 'queries'
            env = dict(
                os.environ,
                CALLS=str(calls),
                QUERIES=str(queries),
                CI_REAL_BAZEL=str(real_bazel),
                CI_BAZEL_STARTUP_FLAGS='--max_idle_secs=1',
                REPOBIN_BAZEL_FLAGS='--config=ci-darwin --config=ci-remote',
                CI_BAZEL_FLAGS='--config=ci-darwin --config=ci-remote --config=ci-strip --compilation_mode=fastbuild',
                BUILDKITE_GITHUB_EVENT='merge_group',
                BUILDKITE_BRANCH='gh-readonly-queue/main/pr-4408',
                BUILDKITE_PULL_REQUEST='false',
                GRAPH=MACOS_ONLY_GRAPH,
            )
            result = subprocess.run(['bash', str(root / 'mac-app-build.sh')], cwd=root,
                                    env=env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            query = queries.read_text()
            self.assertIn('query', query)
            self.assertNotIn('except //tools/boss/app-macos/...', query)
            self.assertIn("attr(tags, '\\bmanual\\b'", query)
            invocations = [line.split() for line in calls.read_text().splitlines()]
            manual = [line for line in invocations if '--output_groups=clippy_checks' in line]
            self.assertEqual(len(manual), 1)
            self.assertIn('//tools/boss/engine/core:tmux_recovery_integration_test', manual[0])
            self.assertIn('//fixture:incompatible_manual_test', manual[0])
            self.assertIn('--skip_incompatible_explicit_targets', manual[0])
            self.assertEqual([cmd[0] for cmd in invocations], ['build', 'build', 'test', 'test'])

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
            (root / 'ci-env.sh').write_text(SOURCE_BUILD_TYPE + '''ci_set_exit_trap() { trap "$1" EXIT; }
bazel_verify_only() {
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
