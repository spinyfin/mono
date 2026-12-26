"""Exercise path selection, merge-group diffs and the required-check dependency."""

import fcntl
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / '.buildkite/steps'))
import nativelink_pipeline as pipeline
import nativelink_verify_source as verify_source
from mac_app_build_decision import CannotDecide, Change


class PipelineTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        (self.root / '.buildkite').mkdir()
        self.path = self.root / '.buildkite/pipeline.yml'
        self.original = (ROOT / '.buildkite/pipeline.yml').read_bytes()
        self.path.write_bytes(self.original)
        shutil.copy(ROOT / '.buildkite/pipeline-nativelink-verify.yml', self.path.parent)
        self.env = {'BUILDKITE_BRANCH': 'feature', 'BUILDKITE_PIPELINE_DEFAULT_BRANCH': 'main'}

    def prepare(self, paths):
        with unittest.mock.patch.object(pipeline, 'changes_for_build', return_value=[
                Change('M', path) for path in paths]):
            pipeline.prepare(self.root, self.env, Mock())

    def test_unrelated_changes_leave_entire_pipeline_byte_identical(self):
        self.prepare(['tools/boss/engine/core/src/main.rs', '.buildkite/steps/ci-env.sh',
                      '.buildkite/pipeline.yml', 'tools/remote-execution/README.md',
                      'tools/remote-execution/grafana/pipeline.yml', 'README.md'])
        self.assertEqual(self.path.read_bytes(), self.original)

    def test_changed_install_config_adds_both_platforms_and_gates_checks(self):
        self.prepare(['tools/remote-execution/nativelink/release/hosts.json'])
        result = self.path.read_text()
        self.assertIn('    key: "checks"\n    depends_on:\n'
                      '      - "nativelink-verify-linux"\n'
                      '      - "nativelink-verify-darwin"\n', result)
        self.assertIn('nativelink-release.sh verify linux-x86_64', result)
        self.assertIn('nativelink-release.sh verify darwin-arm64', result)
        # Remove only the added jobs/dependency and compare every original byte.
        fragment = (self.path.parent / 'pipeline-nativelink-verify.yml').read_text()[len('steps:\n'):]
        restored = result.removesuffix('\n' + fragment).replace(
            '    depends_on:\n      - "nativelink-verify-linux"\n'
            '      - "nativelink-verify-darwin"\n    allow_dependency_failure: true\n', '')
        restored = restored.replace('bash .buildkite/steps/nativelink-release.sh verify-result && ', '')
        self.assertEqual(restored.encode(), self.original)

    def test_required_reporter_fails_for_every_nonpassing_dependency(self):
        commands = self.root / 'commands'
        commands.mkdir()
        agent = commands / 'buildkite-agent'
        agent.write_text('#!/bin/bash\n'
                         '[[ "$*" == "step get outcome --step nativelink-verify-linux" ]] && '
                         '{ echo "$LINUX_OUTCOME"; exit "$API_EXIT"; }\n'
                         'echo "$MAC_OUTCOME"\nexit "$API_EXIT"\n')
        agent.chmod(0o755)
        env = {**os.environ, 'PATH': str(commands) + ':' + os.environ['PATH'],
               'BUILDKITE': 'true', 'BUILDKITE_BRANCH': 'feature'}
        for linux, mac, api_exit, expected in [
                ('passed', 'passed', '0', 0), ('hard_failed', 'passed', '0', 1),
                ('passed', 'hard_failed', '0', 1), ('soft_failed', 'passed', '0', 1),
                ('passed', 'neutral', '0', 1), ('errored', 'passed', '0', 1),
                ('', 'passed', '0', 1), ('passed', 'passed', '42', 42)]:
            with self.subTest(linux=linux, mac=mac, api_exit=api_exit):
                result = subprocess.run(['bash', str(ROOT / '.buildkite/steps/nativelink-release.sh'),
                                         'verify-result'], capture_output=True,
                                        env={**env, 'LINUX_OUTCOME': linux, 'MAC_OUTCOME': mac,
                                             'API_EXIT': api_exit})
                self.assertEqual(result.returncode, expected, result.stderr)

    def test_native_merge_group_uses_full_event_base(self):
        workspace = Mock()
        workspace.git.side_effect = [b'', b'D\0tools/remote-execution/nativelink/hub.json5\0']
        changes = pipeline.changes_for_build(workspace, {
            **self.env, 'BUILDKITE_GITHUB_EVENT': 'merge_group',
            'BUILDKITE_MERGE_QUEUE_BASE_COMMIT': 'a' * 40})
        self.assertTrue(pipeline.touches_nativelink(changes[0].path))
        workspace.git.assert_called_with('diff', '--name-status', '-z', '--no-renames', 'a' * 40, 'HEAD')

    def test_missing_merge_group_base_fails_before_upload(self):
        with self.assertRaises(CannotDecide):
            pipeline.changes_for_build(Mock(), {'BUILDKITE_GITHUB_EVENT': 'merge_group'})

    def test_unrelated_merge_group_leaves_pipeline_unchanged(self):
        workspace = Mock()
        workspace.git.side_effect = [b'', b'M\0.buildkite/REQUIRED_CHECKS.md\0']
        pipeline.prepare(self.root, {**self.env, 'BUILDKITE_GITHUB_EVENT': 'merge_group',
                                     'BUILDKITE_MERGE_QUEUE_BASE_COMMIT': 'a' * 40}, workspace)
        self.assertEqual(self.path.read_bytes(), self.original)

    def test_unreadable_diff_selects_verification_and_required_reporter(self):
        workspace = Mock()
        for error in (CannotDecide('fetch failed'), OSError('git unavailable')):
            workspace.fetch.side_effect = error
            workspace.git.side_effect = error
            self.path.write_bytes(self.original)
            pipeline.prepare(self.root, self.env, workspace)
            self.assertIn('nativelink-release.sh verify-result &&', self.path.read_text())
            self.assertIn('nativelink-verify-darwin', self.path.read_text())

    def test_trunk_fetches_base_and_handles_renames_as_addition_and_deletion(self):
        workspace = Mock()
        workspace.git.side_effect = [b'base\n',
                                    b'D\0tools/remote-execution/nativelink/hub.json5\0A\0elsewhere\0']
        changes = pipeline.changes_for_build(workspace, {
            **self.env, 'BUILDKITE_BRANCH': 'trunk-merge/pr-1/group'})
        self.assertTrue(any(pipeline.touches_nativelink(change.path) for change in changes))
        workspace.fetch.assert_called_once_with('main')

    def test_main_is_unmodified_and_does_not_fetch(self):
        workspace = Mock()
        pipeline.prepare(self.root, {**self.env, 'BUILDKITE_BRANCH': 'main'}, workspace)
        workspace.fetch.assert_not_called()
        workspace.git.assert_not_called()
        self.assertEqual(self.path.read_bytes(), self.original)

    def test_recipe_replacement_bounds_sources_and_preserves_bazel_cache(self):
        source = self.root / 'verify/source'
        cache = source.parent / 'bazel-cache'
        cache.parent.mkdir()
        cache.write_text('cached action')
        command = [sys.executable, '-c', 'import sys; sys.exit(0)']
        for recipe in ('first', 'first', 'second', 'third'):
            previous = source.with_suffix('.recipe')
            retained = previous.exists() and previous.read_text() == recipe
            self.assertEqual(verify_source.run(source, recipe, command), 0)
            self.assertEqual((source / 'old-patch').exists(), retained)
            self.assertEqual(source.with_name('source-hub').exists(), retained)
            source.mkdir(exist_ok=True)
            (source / 'old-patch').touch()
            source.with_name('source-hub').mkdir(exist_ok=True)
            self.assertEqual(cache.read_text(), 'cached action')

    def test_source_lock_serializes_competing_jobs(self):
        source = self.root / 'locked/source'
        helper = str(ROOT / '.buildkite/steps/nativelink_verify_source.py')
        command = [sys.executable, '-c',
                   'import pathlib,sys,time; p=pathlib.Path(sys.argv[1]); '
                   'p.mkdir(); time.sleep(0.1); p.rmdir()', str(self.root / 'exclusive')]
        jobs = [subprocess.Popen([sys.executable, helper, str(source), recipe, *command])
                for recipe in ('one', 'two', 'three')]
        for job in jobs:
            self.assertEqual(job.wait(timeout=10), 0)

    def test_source_bazel_daemons_do_not_retain_job_lock(self):
        # Exercise the actual Bazel launch function without fetching upstream
        # sources or running NativeLink's build. The fake server outlives its
        # client, just as a real Bazel server does.
        worker = (ROOT / 'tools/remote-execution/nativelink/build-worker.sh').read_text()
        launch = worker[worker.index('nativelink_bazel() {'):]
        launch = launch[:launch.index('\n}\n') + 3]
        bazel = self.root / 'bazel'
        bazel.write_text('#!/bin/bash\n'
                         'sleep 60 </dev/null >/dev/null 2>&1 &\n'
                         'echo "$!" >> "$DAEMON_PIDS"\n'
                         'printf "%s\\n" "$@" >> "$BAZEL_ARGS"\n'
                         'exit "$BAZEL_EXIT"\n')
        bazel.chmod(0o755)
        job = self.root / 'job.sh'
        job.write_text('set -eu\nverify_only=1\n'
                       'nativelink_startup=(--output_user_root=/shared/cache --max_idle_secs=300)\n'
                       + launch + '\nnativelink_bazel test //:nativelink\n')
        pids = self.root / 'pids'
        args = self.root / 'args'
        helper = ROOT / '.buildkite/steps/nativelink_verify_source.py'
        for tree in ('first', 'second'):
            for status in (0, 42):
                with self.subTest(tree=tree, status=status):
                    source = self.root / tree
                    pids.write_text('')
                    args.write_text('')
                    try:
                        result = subprocess.run(
                            [sys.executable, str(helper), str(source), 'recipe',
                             'bash', str(job)], capture_output=True,
                            env={**os.environ, 'CI_REAL_BAZEL': str(bazel),
                                 'DAEMON_PIDS': str(pids), 'BAZEL_ARGS': str(args),
                                 'BAZEL_EXIT': str(status)})
                        self.assertEqual(result.returncode, status, result.stderr)
                        self.assertEqual(args.read_text().splitlines(), [
                            '--output_user_root=/shared/cache', '--max_idle_secs=300',
                            'test', '//:nativelink'])
                        daemon_pids = [int(pid) for pid in pids.read_text().splitlines()]
                        self.assertTrue(daemon_pids)
                        for pid in daemon_pids:
                            os.kill(pid, 0)  # The idle server is still alive.
                        with source.with_suffix('.lock').open('w') as lock:
                            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    finally:
                        for pid in pids.read_text().splitlines():
                            os.kill(int(pid), signal.SIGTERM)

    def _setup_verify_fixture(self):
        steps = self.root / '.buildkite/steps'
        steps.mkdir()
        shutil.copy(ROOT / '.buildkite/steps/nativelink-release.sh', steps)
        shutil.copy(ROOT / '.buildkite/steps/nativelink_verify_source.py', steps)
        release = self.root / 'tools/remote-execution/nativelink/release'
        release.mkdir(parents=True)
        (release.parent / 'macos-worker-info.plist').touch()
        (release.parent / 'hub.json5').touch()
        (release / 'macos_metadata.py').touch()
        commands = self.root / 'commands'
        commands.mkdir()
        log = self.root / 'calls'
        scripts = {
            'git': '#!/bin/bash\nprintf "%040d\\n" 1\n',
            'uname': '#!/bin/bash\nif [[ "$1" == -s ]]; then echo "$TEST_OS"; else echo "$TEST_ARCH"; fi\n',
            'buildkite-agent': '#!/bin/bash\necho UNEXPECTED-PUBLISH >> "$CALLS"; exit 99\n',
        }
        for name, text in scripts.items():
            (commands / name).write_text(text)
            (commands / name).chmod(0o755)
        (steps / 'ci-env.sh').write_text('bazel() { echo "bazel $*" >> "$CALLS"; }\n')
        (steps / 'boss-signing-env.sh').write_text('echo UNEXPECTED-SIGN >> "$CALLS"; exit 99\n')
        (release.parent / 'build-worker.sh').write_text(
            '#!/bin/bash\necho "worker $*" >> "$CALLS"\nexit "$WORKER_EXIT"\n')
        env = {**os.environ, 'PATH': str(commands) + ':' + os.environ['PATH'],
               'HOME': str(self.root), 'CALLS': str(log), 'BUILDKITE': 'true',
               'BUILDKITE_BRANCH': 'feature', 'BUILDKITE_BUILD_NUMBER': '1',
               'BUILDKITE_BUILD_CHECKOUT_PATH': str(self.root)}
        return steps, log, env

    def test_verify_runs_roles_and_propagates_build_failure_without_publishing(self):
        steps, log, env = self._setup_verify_fixture()
        for system, arch, target in [('Linux', 'x86_64', 'linux-x86_64'),
                                     ('Darwin', 'arm64', 'darwin-arm64')]:
            for status in (0, 42):
                with self.subTest(system=system, status=status):
                    log.write_text('')
                    result = subprocess.run(['bash', str(steps / 'nativelink-release.sh'), 'verify', target],
                                            env={**env, 'TEST_OS': system, 'TEST_ARCH': arch,
                                                 'WORKER_EXIT': str(status)}, capture_output=True)
                    self.assertEqual(result.returncode, status, result.stderr)
                    calls = log.read_text()
                    role = 'both' if system == 'Linux' else 'worker'
                    workers = [line for line in calls.splitlines() if line.startswith('worker ')]
                    self.assertEqual(len(workers), 1, calls)
                    self.assertIn(f'worker --verify-only --role {role} --src ', workers[0])
                    self.assertNotIn('UNEXPECTED', calls)
                    if status == 0:
                        self.assertIn('bazel test //tools/remote-execution/nativelink/release-probe:release-probe_test', calls)
                    else:
                        self.assertNotIn('bazel test', calls)

    def test_verify_release_probe_bazel_server_does_not_hold_source_lock(self):
        steps, log, env = self._setup_verify_fixture()
        pid_file = self.root / 'bazel-server.pid'
        (steps / 'ci-env.sh').write_text(
            'bazel() {\n'
            '  echo "bazel $*" >> "$CALLS"\n'
            '  if [[ ! -s "$BAZEL_SERVER_PID_FILE" ]]; then\n'
            '    python3 -c \'import os, pathlib, sys, time; '
            'os.setsid(); '
            'pathlib.Path(sys.argv[1]).write_text(str(os.getpid())); '
            'time.sleep(60)\' "$BAZEL_SERVER_PID_FILE" </dev/null >/dev/null 2>&1 &\n'
            '    while [[ ! -s "$BAZEL_SERVER_PID_FILE" ]]; do sleep 0.01; done\n'
            '  fi\n'
            '}\n'
        )
        result = subprocess.run(
            ['bash', str(steps / 'nativelink-release.sh'), 'verify', 'linux-x86_64'],
            env={**env, 'TEST_OS': 'Linux', 'TEST_ARCH': 'x86_64',
                 'WORKER_EXIT': '0', 'BAZEL_SERVER_PID_FILE': str(pid_file)},
            capture_output=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        server_pid = int(pid_file.read_text().strip())
        self.addCleanup(lambda: os.kill(server_pid, signal.SIGTERM) if os.path.exists(pid_file) else None)
        os.kill(server_pid, 0)
        lock_path = self.root / '.cache/nativelink-verify/linux-x86_64/source.lock'
        self.assertTrue(lock_path.exists())
        with lock_path.open('r+') as lock_file:
            fcntl.flock(lock_file, fcntl.LOCK_EX | fcntl.LOCK_NB)
            fcntl.flock(lock_file, fcntl.LOCK_UN)


if __name__ == '__main__':
    unittest.main()
