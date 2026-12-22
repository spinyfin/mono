#!/usr/bin/env python3
"""Unit and integration tests for checkleft_scope.py and checkleft-run.sh."""

import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

RUNFILES = os.path.join(os.environ['TEST_SRCDIR'], os.environ['TEST_WORKSPACE'])
STEPS_DIR = os.path.join(RUNFILES, '.buildkite', 'steps')
sys.path.insert(0, STEPS_DIR)

import checkleft_scope as scope  # noqa: E402


def git(cwd, *args):
    result = subprocess.run(
        ['git'] + list(args),
        cwd=cwd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode != 0:
        raise AssertionError(
            'git %s failed (%s):\n%s'
            % (' '.join(args), result.returncode, result.stderr.decode('utf-8', 'replace'))
        )
    return result.stdout.decode('utf-8', 'replace').strip()


def init_repo(path):
    os.makedirs(os.path.join(path, 'bin'), exist_ok=True)
    os.symlink(os.path.join(RUNFILES, 'tools/checkleft/checkleft'), os.path.join(path, 'bin/checkleft'))
    git(path, 'init', '-q')
    git(path, 'symbolic-ref', 'HEAD', 'refs/heads/main')
    git(path, 'config', 'user.email', 'test@example.com')
    git(path, 'config', 'user.name', 'Test User')


def write_and_commit(path, files, message):
    for rel, content in files.items():
        full = os.path.join(path, rel)
        parent = os.path.dirname(full)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(full, 'w', encoding='utf-8') as handle:
            handle.write(content)
        git(path, 'add', rel)
    git(path, 'commit', '-q', '-m', message)
    return git(path, 'rev-parse', 'HEAD')


def run_scope_cli(cwd, env):
    stub = os.path.join(cwd, "bin/checkleft")
    if not os.path.islink(stub):
        os.unlink(stub)
        os.symlink(os.path.join(RUNFILES, "tools/checkleft/checkleft"), stub)
    clean_env = {
        'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
        'HOME': cwd,
        'GIT_CONFIG_NOSYSTEM': '1',
    }
    clean_env.update(env)
    return subprocess.run(
        [sys.executable, os.path.join(STEPS_DIR, 'checkleft_scope.py')],
        cwd=cwd,
        env=clean_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )


def run_guard_with_stub(cwd, env, normal_rc=0, all_rc=0):
    bin_dir = os.path.join(cwd, 'bin')
    os.makedirs(bin_dir, exist_ok=True)
    log_path = os.path.join(cwd, 'checkleft-invocations.log')
    if os.path.exists(log_path):
        os.unlink(log_path)
    stub_path = os.path.join(bin_dir, 'checkleft')
    os.unlink(stub_path)
    with open(stub_path, 'w', encoding='utf-8') as handle:
        handle.write(
            '#!/usr/bin/env bash\n'
            'echo "$*" >> "%s"\n'
            'if [[ "$1" == "show-plan" ]]; then exec "%s" show-plan; fi\n'
            'for arg in "$@"; do\n'
            '  if [[ "$arg" == "--all" ]]; then\n'
            '    exit %d\n'
            '  fi\n'
            'done\n'
            'exit %d\n' % (log_path, os.path.join(RUNFILES, 'tools/checkleft/checkleft'), all_rc, normal_rc)
        )
    os.chmod(stub_path, os.stat(stub_path).st_mode | stat.S_IXUSR)

    clean_env = {
        'PATH': os.environ.get('PATH', '/usr/bin:/bin'),
        'HOME': cwd,
        'GIT_CONFIG_NOSYSTEM': '1',
    }
    clean_env.update(env)
    script = 'source "%s/checkleft-run.sh"\nci_run_checks_with_scope_guard "%s"\n' % (
        STEPS_DIR,
        STEPS_DIR,
    )
    result = subprocess.run(
        ['bash', '-euo', 'pipefail', '-c', script],
        cwd=cwd,
        env=clean_env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )
    invocations = []
    if os.path.exists(log_path):
        with open(log_path, encoding='utf-8') as handle:
            invocations = [line.strip() for line in handle if line.strip()]
    return result, invocations


class HelperTests(unittest.TestCase):
    def test_is_checks_config_path(self):
        self.assertTrue(scope.is_checks_config_path('CHECKS.yaml'))
        self.assertTrue(scope.is_checks_config_path('tools/boss/CHECKS.yaml'))
        self.assertTrue(scope.is_checks_config_path('a/b/c/d/CHECKS.yaml'))
        self.assertTrue(scope.is_checks_config_path('CHECKS.toml'))
        self.assertTrue(scope.is_checks_config_path('tools/cube/CHECKS.toml'))
        self.assertFalse(scope.is_checks_config_path('CHECKS.yaml.bak'))
        self.assertFalse(scope.is_checks_config_path('tools/boss/MY_CHECKS.yaml'))
        self.assertFalse(scope.is_checks_config_path('tools/boss/checks.yaml'))
        self.assertFalse(scope.is_checks_config_path('.CHECKS.yaml'))
        self.assertFalse(scope.is_checks_config_path('src/main.rs'))

    def test_plan_failures_are_visible(self):
        for output in ('', 'plan=empty reason=NoMergeBase', 'base_sha=oops',
                       'base_sha=' + 'a' * 40 + '\nscenario=local\nchanged_files=0\nbase_sha=duplicate'):
            with self.subTest(output=output), mock.patch.object(scope.subprocess, 'run') as run:
                run.return_value = subprocess.CompletedProcess([], 0, output, '')
                with self.assertRaisesRegex(scope.ScopeError, 'malformed'):
                    scope.read_plan('.')
        with mock.patch.object(scope.subprocess, 'run') as run:
            run.return_value = subprocess.CompletedProcess([], 3, '', 'unreachable base')
            with self.assertRaisesRegex(scope.ScopeError, 'exit 3.*unreachable base'):
                scope.read_plan('.')

    def test_parse_name_status(self):
        raw = b'A\0CHECKS.yaml\0M\0sub dir/CHECKS.yaml\0D\0old/CHECKS.toml\0R100\0a/CHECKS.yaml\0b/CHECKS.yaml\0'
        self.assertEqual(
            scope.parse_name_status(raw),
            [
                ('A', 'CHECKS.yaml'),
                ('M', 'sub dir/CHECKS.yaml'),
                ('D', 'old/CHECKS.toml'),
                ('D', 'a/CHECKS.yaml'),
                ('A', 'b/CHECKS.yaml'),
            ],
        )

    def test_parse_name_status_rejects_malformed(self):
        with self.assertRaises(scope.ScopeError):
            scope.parse_name_status(b'M\0\0')
        with self.assertRaises(scope.ScopeError):
            scope.parse_name_status(b'M\0')
        with self.assertRaises(scope.ScopeError):
            scope.parse_name_status(b'R100\0a/CHECKS.yaml\0')
        with self.assertRaises(scope.ScopeError):
            scope.parse_name_status(b'U\0CHECKS.yaml\0')
        with self.assertRaises(scope.ScopeError):
            scope.parse_name_status(b'\0CHECKS.yaml\0')


class RepoIntegrationTests(unittest.TestCase):
    def setUp(self):
        self.tmpdir = tempfile.mkdtemp(prefix='checkleft-scope-test-')
        init_repo(self.tmpdir)
        self.base_sha = write_and_commit(
            self.tmpdir,
            {
                'CHECKS.yaml': 'checks: []\n',
                'tools/boss/CHECKS.yaml': 'checks: []\n',
                'tools/cube/CHECKS.toml': 'checks = []\n',
                'src/app.txt': 'hello\n',
            },
            'initial',
        )

    def tearDown(self):
        shutil.rmtree(self.tmpdir, ignore_errors=True)

    def _pr_env(self):
        return {
            'BUILDKITE': 'true',
            'BUILDKITE_PULL_REQUEST': '42',
            'BUILDKITE_PULL_REQUEST_BASE_BRANCH': 'main',
            'BUILDKITE_BRANCH': 'feature/test',
        }

    def test_ordinary_change_takes_fast_path(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'feature/test')
        write_and_commit(self.tmpdir, {'src/app.txt': 'world\n', 'tools/boss/CHECKS.yaml.bak': 'x\n'}, 'edit src')
        result = run_scope_cli(self.tmpdir, self._pr_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), '')

        guard_result, invocations = run_guard_with_stub(self.tmpdir, self._pr_env())
        self.assertEqual(guard_result.returncode, 0, guard_result.stderr)
        self.assertEqual(invocations, ['run', 'show-plan'])

    def test_ordinary_failure_skips_all_and_returns_normal_exit(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'feature/test')
        write_and_commit(self.tmpdir, {'src/app.txt': 'world\n'}, 'edit src')
        guard_result, invocations = run_guard_with_stub(self.tmpdir, self._pr_env(), normal_rc=1, all_rc=0)
        self.assertEqual(guard_result.returncode, 1)
        self.assertEqual(invocations, ['run', 'show-plan'])

    def test_exit_3_from_checkleft_stops_immediately(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'feature/test')
        write_and_commit(self.tmpdir, {'CHECKS.yaml': 'checks: []\n# change\n'}, 'edit config')
        guard_result, invocations = run_guard_with_stub(self.tmpdir, self._pr_env(), normal_rc=3, all_rc=0)
        self.assertEqual(guard_result.returncode, 3)
        self.assertEqual(invocations, ['run'])

    def test_root_and_nested_add_edit_rename_delete(self):
        cases = [
            ('root_edit', lambda: write_and_commit(self.tmpdir, {'CHECKS.yaml': '# edited\n'}, 'edit root')),
            ('nested_add', lambda: write_and_commit(self.tmpdir, {'a/b/c/CHECKS.yaml': 'checks: []\n'}, 'add nested')),
            ('nested_space_add', lambda: write_and_commit(self.tmpdir, {'dir with space/CHECKS.yaml': 'checks: []\n'}, 'add space')),
            ('nested_edit', lambda: write_and_commit(self.tmpdir, {'tools/boss/CHECKS.yaml': '# edited\n'}, 'edit nested')),
            ('toml_edit', lambda: write_and_commit(self.tmpdir, {'tools/cube/CHECKS.toml': '# edited\n'}, 'edit toml')),
            ('nested_delete', lambda: (git(self.tmpdir, 'rm', '-q', 'tools/boss/CHECKS.yaml'), git(self.tmpdir, 'commit', '-q', '-m', 'delete'))),
            ('rename_out', lambda: (git(self.tmpdir, 'mv', 'tools/boss/CHECKS.yaml', 'tools/boss/CHECKS.moved'), git(self.tmpdir, 'commit', '-q', '-m', 'rename out'))),
            ('rename_in', lambda: (write_and_commit(self.tmpdir, {'x/tmp.yaml': 'checks: []\n'}, 'prep'), git(self.tmpdir, 'mv', 'x/tmp.yaml', 'x/CHECKS.yaml'), git(self.tmpdir, 'commit', '-q', '-m', 'rename in'))),
            ('rename_across_dirs', lambda: (os.makedirs(os.path.join(self.tmpdir, 'other'), exist_ok=True), git(self.tmpdir, 'mv', 'tools/boss/CHECKS.yaml', 'other/CHECKS.yaml'), git(self.tmpdir, 'commit', '-q', '-m', 'rename across'))),
        ]
        for name, mutate in cases:
            with self.subTest(case=name):
                git(self.tmpdir, 'checkout', '-q', '-B', 'feature/test', self.base_sha)
                mutate()
                result = run_scope_cli(self.tmpdir, self._pr_env())
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertTrue(result.stdout.strip(), 'expected config change for %s' % name)

        # Verify rename across dirs reports both old (D) and new (A) entries.
        git(self.tmpdir, 'checkout', '-q', '-B', 'feature/test', self.base_sha)
        os.makedirs(os.path.join(self.tmpdir, 'other'), exist_ok=True)
        git(self.tmpdir, 'mv', 'tools/boss/CHECKS.yaml', 'other/CHECKS.yaml')
        git(self.tmpdir, 'commit', '-q', '-m', 'rename across')
        result = run_scope_cli(self.tmpdir, self._pr_env())
        lines = sorted(result.stdout.strip().splitlines())
        self.assertEqual(lines, ['A other/CHECKS.yaml', 'D tools/boss/CHECKS.yaml'])

    def test_rename_in_earlier_commit_of_pr_is_detected(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'feature/test')
        os.makedirs(os.path.join(self.tmpdir, 'sub'), exist_ok=True)
        write_and_commit(self.tmpdir, {'sub/draft.yaml': 'checks: []\n'}, 'draft')
        git(self.tmpdir, 'mv', 'sub/draft.yaml', 'sub/CHECKS.yaml')
        git(self.tmpdir, 'commit', '-q', '-m', 'rename to CHECKS.yaml')
        write_and_commit(self.tmpdir, {'src/app.txt': 'later edit\n'}, 'follow-up')
        result = run_scope_cli(self.tmpdir, self._pr_env())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), 'A sub/CHECKS.yaml')

    def test_pr_vs_merge_queue_base_asymmetry(self):
        # PR branch modifies only src/app.txt.
        git(self.tmpdir, 'checkout', '-q', '-b', 'feature/pr')
        pr_sha = write_and_commit(self.tmpdir, {'src/app.txt': 'pr change\n'}, 'pr edit')

        # main advances with a CHECKS.yaml change after the PR forked.
        git(self.tmpdir, 'checkout', '-q', 'main')
        main_tip = write_and_commit(self.tmpdir, {'tools/boss/CHECKS.yaml': '# main drift\n'}, 'main drift')

        # PR path uses merge-base (base_sha): must NOT see main's drift.
        git(self.tmpdir, 'checkout', '-q', pr_sha)
        pr_res = run_scope_cli(self.tmpdir, self._pr_env())
        self.assertEqual(pr_res.returncode, 0, pr_res.stderr)
        self.assertEqual(pr_res.stdout.strip(), '')

        # Buildkite merge queue commit merges pr_sha onto main_tip: HEAD^1 is
        # main_tip, so main's drift must NOT trigger.
        git(self.tmpdir, 'checkout', '-q', '-b', 'gh-readonly-queue/main/pr-42-abc', main_tip)
        git(self.tmpdir, 'merge', '-q', '--no-ff', pr_sha, '-m', 'merge pr 42')
        bk_mq_env = {
            'BUILDKITE': 'true',
            'BUILDKITE_PULL_REQUEST': 'false',
            'BUILDKITE_BRANCH': 'gh-readonly-queue/main/pr-42-abc',
        }
        mq_res = run_scope_cli(self.tmpdir, bk_mq_env)
        self.assertEqual(mq_res.returncode, 0, mq_res.stderr)
        self.assertEqual(mq_res.stdout.strip(), '')

        # GHA merge_group event with explicit base_sha pointing at base_sha
        # (including the config change) MUST detect the config change.
        event_path = os.path.join(self.tmpdir, 'event.json')
        with open(event_path, 'w', encoding='utf-8') as handle:
            json.dump({'merge_group': {'base_sha': self.base_sha}}, handle)
        gha_mq_env = {
            'GITHUB_ACTIONS': 'true',
            'GITHUB_EVENT_NAME': 'merge_group',
            'GITHUB_EVENT_PATH': event_path,
        }
        gha_res = run_scope_cli(self.tmpdir, gha_mq_env)
        self.assertEqual(gha_res.returncode, 0, gha_res.stderr)
        self.assertEqual(gha_res.stdout.strip(), 'M tools/boss/CHECKS.yaml')

    def test_native_buildkite_group_uses_entire_batch(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'batch')
        write_and_commit(self.tmpdir, {'CHECKS.yaml': '# first PR\n'}, 'first PR')
        write_and_commit(self.tmpdir, {'src/app.txt': 'second PR\n'}, 'second PR')
        env = {'BUILDKITE': 'true', 'BUILDKITE_GITHUB_EVENT': 'merge_group',
               'BUILDKITE_BRANCH': 'batch', 'BUILDKITE_PULL_REQUEST': 'false',
               'BUILDKITE_MERGE_QUEUE_BASE_COMMIT': self.base_sha}
        result = run_scope_cli(self.tmpdir, env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), 'M CHECKS.yaml')
        self.assertIn('scenario=merge-queue', result.stderr)
        del env['BUILDKITE_MERGE_QUEUE_BASE_COMMIT']
        result = run_scope_cli(self.tmpdir, env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('requires BUILDKITE_MERGE_QUEUE_BASE_COMMIT', result.stderr)
        env['BUILDKITE_MERGE_QUEUE_BASE_COMMIT'] = 'f' * 40
        result = run_scope_cli(self.tmpdir, env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn('cannot fetch BUILDKITE_MERGE_QUEUE_BASE_COMMIT', result.stderr)

    def test_native_buildkite_fetches_missing_base_in_shallow_checkout(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'batch')
        write_and_commit(self.tmpdir, {'CHECKS.yaml': '# first PR\n'}, 'first PR')
        write_and_commit(self.tmpdir, {'src/app.txt': 'second PR\n'}, 'second PR')
        clone = os.path.join(self.tmpdir, 'shallow')
        git(self.tmpdir, 'clone', '-q', '--depth=1', 'file://' + self.tmpdir, clone)
        os.makedirs(os.path.join(clone, 'bin'))
        os.symlink(os.path.join(RUNFILES, 'tools/checkleft/checkleft'), os.path.join(clone, 'bin/checkleft'))
        result = run_scope_cli(clone, {
            'BUILDKITE': 'true', 'BUILDKITE_GITHUB_EVENT': 'merge_group',
            'BUILDKITE_BRANCH': 'batch', 'BUILDKITE_PULL_REQUEST': 'false',
            'BUILDKITE_MERGE_QUEUE_BASE_COMMIT': self.base_sha,
        })
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), 'M CHECKS.yaml')

    def test_unresolvable_scope_fails_visibly(self):
        # Unresolvable merge-base for PR (branch name does not exist).
        pr_res = run_scope_cli(
            self.tmpdir,
            {
                'BUILDKITE': 'true',
                'BUILDKITE_PULL_REQUEST': '99',
                'BUILDKITE_PULL_REQUEST_BASE_BRANCH': 'does-not-exist',
            },
        )
        self.assertNotEqual(pr_res.returncode, 0)
        self.assertIn('NoMergeBase', pr_res.stderr)

        # Root commit has no HEAD^1 for push_to_default / merge_queue_bk.
        root_repo = tempfile.mkdtemp(prefix='checkleft-scope-root-')
        try:
            init_repo(root_repo)
            write_and_commit(root_repo, {'CHECKS.yaml': 'checks: []\n'}, 'root only')
            res = run_scope_cli(
                root_repo,
                {'BUILDKITE': 'true', 'BUILDKITE_PULL_REQUEST': 'false', 'BUILDKITE_BRANCH': 'main'},
            )
            self.assertNotEqual(res.returncode, 0)
            self.assertIn('empty', res.stderr)
        finally:
            shutil.rmtree(root_repo, ignore_errors=True)

    def test_config_change_runs_both_passes_and_fails_if_either_fails(self):
        git(self.tmpdir, 'checkout', '-q', '-b', 'feature/test')
        write_and_commit(self.tmpdir, {'tools/boss/CHECKS.yaml': '# changed\n'}, 'edit config')

        res_ok, inv_ok = run_guard_with_stub(self.tmpdir, self._pr_env(), normal_rc=0, all_rc=0)
        self.assertEqual(res_ok.returncode, 0)
        self.assertEqual(inv_ok, ['run', 'show-plan', 'run --all'])

        res_full_fail, inv_full_fail = run_guard_with_stub(self.tmpdir, self._pr_env(), normal_rc=0, all_rc=1)
        self.assertEqual(res_full_fail.returncode, 1)
        self.assertEqual(inv_full_fail, ['run', 'show-plan', 'run --all'])

        res_both_fail, inv_both_fail = run_guard_with_stub(self.tmpdir, self._pr_env(), normal_rc=1, all_rc=1)
        self.assertEqual(res_both_fail.returncode, 1)
        self.assertEqual(inv_both_fail, ['run', 'show-plan', 'run --all'])

    def test_local_uncommitted_and_untracked_config_changes_detected(self):
        # Uncommitted edit to existing CHECKS.yaml.
        with open(os.path.join(self.tmpdir, 'CHECKS.yaml'), 'a', encoding='utf-8') as handle:
            handle.write('# local edit\n')
        res = run_scope_cli(self.tmpdir, {})
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.strip(), 'M CHECKS.yaml')

        # Untracked nested CHECKS.yaml.
        git(self.tmpdir, 'checkout', '-q', '--', 'CHECKS.yaml')
        new_dir = os.path.join(self.tmpdir, 'newpkg')
        os.makedirs(new_dir, exist_ok=True)
        with open(os.path.join(new_dir, 'CHECKS.yaml'), 'w', encoding='utf-8') as handle:
            handle.write('checks: []\n')
        res = run_scope_cli(self.tmpdir, {})
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(res.stdout.strip(), 'A newpkg/CHECKS.yaml')

    def test_step_scripts_share_checkleft_run_helper(self):
        for name in ('checks.sh', 'integrity-checkleft.sh'):
            with open(os.path.join(STEPS_DIR, name), encoding='utf-8') as handle:
                contents = handle.read()
            self.assertIn('checkleft-run.sh', contents, name)
            self.assertNotIn('bin/checkleft run', contents, name)


if __name__ == '__main__':
    unittest.main()
