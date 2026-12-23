"""Exercise NativeLink Grafana/Prometheus publication selection.

The selector is a pure decision over commit statuses plus the files changed
since the chosen base; git, GitHub and buildkite-agent are replaced by fakes.
The cases cover the bug this replaces: one push with several commits, where
only a non-tip commit touched publication inputs.
"""

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

WORKSPACE = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
spec = importlib.util.spec_from_file_location(
    'nativelink_grafana_publish',
    WORKSPACE / '.buildkite/steps/nativelink_grafana_publish.py')
selector = importlib.util.module_from_spec(spec)
spec.loader.exec_module(selector)

BASE = 'a' * 40
TIP = 'b' * 40
OTHER = 'c' * 40
GRAFANA = 'tools/remote-execution/grafana/dashboards/nativelink-overview.json'
PROMETHEUS = 'tools/remote-execution/prometheus/prometheus.yml'
_DEFAULT_PARENT = object()


def commit(oid=TIP, first_parent=_DEFAULT_PARENT, **contexts):
    if first_parent is _DEFAULT_PARENT:
        first_parent = {TIP: OTHER, OTHER: BASE}.get(oid)
    return selector.CommitStatus(oid, dict(contexts), first_parent)


def git_env(home):
    env = os.environ.copy()
    env.update({
        'GIT_AUTHOR_NAME': 'grafana-test',
        'GIT_AUTHOR_EMAIL': 'grafana-test@example.com',
        'GIT_COMMITTER_NAME': 'grafana-test',
        'GIT_COMMITTER_EMAIL': 'grafana-test@example.com',
        'GIT_CONFIG_NOSYSTEM': '1',
        'GIT_CONFIG_GLOBAL': os.path.join(home, 'gitconfig'),
        'HOME': home,
        'HUSKY': '0',
    })
    return env


def git(repo, env, *args, capture=False):
    command = ['git', '-C', str(repo), *args]
    if capture:
        return subprocess.check_output(command, env=env).decode('utf-8', 'replace').strip()
    subprocess.check_call(command, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    return None


def write_commit(repo, env, message, files):
    for relative, content in files.items():
        path = Path(repo) / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        git(repo, env, 'add', '--', relative)
    git(repo, env, 'commit', '-m', message)
    return git(repo, env, 'rev-parse', 'HEAD', capture=True)


def passed(skip=False, **extra):
    contexts = {context: 'SUCCESS' for context in selector.REQUIRED_CONTEXTS}
    if skip:
        contexts[selector.SKIP_CONTEXT] = 'SUCCESS'
    contexts.update(extra)
    return contexts


class FakeWorkspace:
    def __init__(self, paths=(), head=TIP, missing=False):
        self.paths = list(paths)
        self._head = head
        self.missing = missing
        self.calls = []

    def head(self):
        return self._head

    def ensure_commit(self, commit_id):
        self.calls.append(('ensure_commit', commit_id))
        if self.missing:
            raise selector.CannotDecide('missing commit')

    def changed_paths(self, base):
        self.calls.append(('changed_paths', base))
        return list(self.paths)

    def remote_url(self):
        return 'git@github.com:spinyfin/mono.git'


class FakeRun:
    def __init__(self, gh_result=None, upload_result=None):
        self.gh_result = gh_result or subprocess.CompletedProcess([], 0, b'{}', b'')
        self.upload_result = upload_result or subprocess.CompletedProcess([], 0, b'', b'')
        self.calls = []

    def __call__(self, command, **kwargs):
        self.calls.append((command, kwargs))
        if command[0] == 'gh':
            return self.gh_result
        if command[0] == 'buildkite-agent':
            return self.upload_result
        raise AssertionError('unexpected command: %r' % (command,))


class DecisionTest(unittest.TestCase):
    def decide(self, commits, paths=(), workspace=None, first_parent=None):
        workspace = workspace or FakeWorkspace(paths)
        return selector.decide(
            workspace, commits, TIP, first_parent=first_parent), workspace

    def test_single_commit_push_touching_grafana_publishes(self):
        decision, workspace = self.decide(
            [commit(TIP, first_parent=BASE),
             commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            [GRAFANA],
        )
        self.assertTrue(decision.publish)
        self.assertEqual(BASE, decision.base)
        self.assertEqual([GRAFANA], decision.changed)
        self.assertIn(('changed_paths', BASE), workspace.calls)

    def test_multi_commit_push_only_non_tip_commit_touching_grafana_publishes(self):
        # Buildkite builds only the tip of a push. The diff from the previous
        # build's commit includes every commit in the push, including the
        # non-tip commit that touched Grafana.
        commits = [
            commit(TIP),
            commit(OTHER),
            commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'}),
        ]
        decision, workspace = self.decide(commits, [GRAFANA])
        self.assertTrue(decision.publish)
        self.assertEqual(BASE, decision.base)
        self.assertIn(('changed_paths', BASE), workspace.calls)

    def test_prometheus_change_publishes(self):
        decision, _ = self.decide(
            [commit(TIP, first_parent=BASE),
             commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            [PROMETHEUS],
        )
        self.assertTrue(decision.publish)
        self.assertEqual([PROMETHEUS], decision.changed)

    def test_no_grafana_change_since_last_publish_skips(self):
        decision, _ = self.decide(
            [commit(TIP, first_parent=BASE),
             commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            ['tools/boss/engine/core/src/main.rs', 'README.md'],
        )
        self.assertFalse(decision.publish)
        self.assertEqual(BASE, decision.base)

    def test_unknown_base_publishes(self):
        decision, _ = self.decide([commit(TIP)])
        self.assertTrue(decision.publish)
        self.assertIsNone(decision.base)
        self.assertIn('has not run before', decision.reason)

    def test_first_run_publishes_instead_of_trusting_the_old_selector(self):
        # Before this selector ran, a passed build's publish step could have
        # been skipped by the old HEAD^ logic. Do not treat that build as a
        # published base; publish once to establish the baseline.
        decision, _ = self.decide(
            [commit(TIP, first_parent=BASE), commit(BASE, **passed())], [])
        self.assertTrue(decision.publish)
        self.assertIsNone(decision.base)
        self.assertIn('has not run before', decision.reason)

    def test_last_passed_build_is_the_fallback_once_selection_has_run(self):
        commits = [
            commit(TIP, first_parent=BASE, **passed()),
            commit(BASE, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
        ]
        decision, _ = self.decide(commits, [])
        self.assertFalse(decision.publish)
        self.assertEqual(BASE, decision.base)

    def test_current_build_is_not_its_own_last_passed_base(self):
        # The current build's required statuses are green before this selector
        # runs. Using the current commit as the base would hide every change in
        # this push and skip publication.
        commits = [
            commit(TIP, **passed(**{selector.SELECTION_CONTEXT: 'SUCCESS'})),
        ]
        decision, _ = self.decide(commits, [GRAFANA])
        self.assertTrue(decision.publish)
        self.assertIsNone(decision.base)
        self.assertIn('no passed main build', decision.reason)

    def test_pr_branch_ancestors_are_not_main_bases(self):
        # A merge commit's other parents are PR-branch commits. PR builds post
        # the same required statuses, but a PR head's tree already contains the
        # PR's changes, so using it as a base would hide them from the diff.
        pr_head = 'd' * 40
        commits = [
            commit(TIP, first_parent=BASE),
            commit(pr_head, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
            commit(BASE, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
        ]
        decision, _ = self.decide(commits, [])
        self.assertFalse(decision.publish)
        self.assertEqual(BASE, decision.base)

    def test_failed_publish_build_is_not_last_passed(self):
        commits = [
            commit(TIP),
            commit(OTHER, **passed(**{
                selector.PUBLISH_CONTEXT: 'FAILURE',
                selector.SELECTION_CONTEXT: 'SUCCESS',
            })),
            commit(BASE, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
        ]
        decision, _ = self.decide(commits, [])
        self.assertFalse(decision.publish)
        self.assertEqual(BASE, decision.base)

    def test_publish_status_wins_over_last_passed(self):
        commits = [
            commit(TIP),
            commit(OTHER, **passed(**{
                selector.PUBLISH_CONTEXT: 'SUCCESS',
                selector.SELECTION_CONTEXT: 'SUCCESS',
            })),
            commit(BASE, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
        ]
        decision, _ = self.decide(commits, [])
        self.assertFalse(decision.publish)
        self.assertEqual(OTHER, decision.base)

    def test_diff_failure_publishes(self):
        workspace = FakeWorkspace([GRAFANA], missing=True)
        decision, _ = self.decide(
            [commit(TIP, first_parent=BASE),
             commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            workspace=workspace,
        )
        self.assertTrue(decision.publish)
        self.assertIsNone(decision.base)
        self.assertIn('cannot diff base', decision.reason)


class StatusParsingTest(unittest.TestCase):
    def test_graphql_status_contexts_and_check_runs(self):
        nodes = [
            {'oid': TIP, 'parents': {'nodes': [{'oid': OTHER}]},
             'statusCheckRollup': {'contexts': {'nodes': [
                {'__typename': 'StatusContext', 'context': 'ci/one', 'state': 'SUCCESS'},
                {'__typename': 'CheckRun', 'name': 'ci/two', 'conclusion': 'SUCCESS',
                 'status': 'COMPLETED'},
                {'__typename': 'CheckRun', 'name': 'ci/three', 'conclusion': None,
                 'status': 'IN_PROGRESS'},
            ]}}},
            {'oid': BASE, 'statusCheckRollup': None},
        ]
        payload = {'data': {'repository': {'object': {'history': {'nodes': nodes}}}}}
        commits = selector.parse_graphql(payload)
        self.assertEqual(TIP, commits[0].oid)
        self.assertEqual(OTHER, commits[0].first_parent)
        self.assertEqual({
            'ci/one': 'SUCCESS',
            'ci/two': 'SUCCESS',
            'ci/three': 'PENDING',
        }, commits[0].contexts)
        self.assertEqual({}, commits[1].contexts)
        self.assertIsNone(commits[1].first_parent)

    def test_first_parent_chain_ignores_pr_branch_ancestors(self):
        pr_head = 'd' * 40
        commits = [
            selector.CommitStatus(TIP, {}, OTHER),
            selector.CommitStatus(OTHER, {}, BASE),
            selector.CommitStatus(BASE, {}, None),
            selector.CommitStatus(pr_head, {}, TIP),
        ]
        self.assertEqual([TIP, OTHER, BASE],
                         selector.first_parent_chain(commits, TIP))

    def test_retried_check_run_keeps_the_newest(self):
        nodes = [
            {'oid': TIP, 'parents': {'nodes': [{'oid': BASE}]},
             'statusCheckRollup': {'contexts': {'nodes': [
                {'__typename': 'CheckRun', 'name': 'ci/one', 'conclusion': 'FAILURE',
                 'status': 'COMPLETED',
                 'startedAt': '2026-01-01T00:00:00Z',
                 'completedAt': '2026-01-01T00:01:00Z'},
                {'__typename': 'CheckRun', 'name': 'ci/one', 'conclusion': 'SUCCESS',
                 'status': 'COMPLETED',
                 'startedAt': '2026-01-01T00:02:00Z',
                 'completedAt': '2026-01-01T00:03:00Z'},
             ]}}},
        ]
        payload = {'data': {'repository': {'object': {'history': {'nodes': nodes}}}}}
        commits = selector.parse_graphql(payload)
        self.assertEqual({'ci/one': 'SUCCESS'}, commits[0].contexts)

    def test_older_check_run_after_newer_does_not_replace_it(self):
        nodes = [
            {'oid': TIP, 'parents': {'nodes': [{'oid': BASE}]},
             'statusCheckRollup': {'contexts': {'nodes': [
                {'__typename': 'CheckRun', 'name': 'ci/one', 'conclusion': 'SUCCESS',
                 'status': 'COMPLETED',
                 'startedAt': '2026-01-01T00:02:00Z',
                 'completedAt': '2026-01-01T00:03:00Z'},
                {'__typename': 'CheckRun', 'name': 'ci/one', 'conclusion': 'FAILURE',
                 'status': 'COMPLETED',
                 'startedAt': '2026-01-01T00:00:00Z',
                 'completedAt': '2026-01-01T00:01:00Z'},
             ]}}},
        ]
        payload = {'data': {'repository': {'object': {'history': {'nodes': nodes}}}}}
        commits = selector.parse_graphql(payload)
        self.assertEqual({'ci/one': 'SUCCESS'}, commits[0].contexts)

    def test_retried_check_run_without_timestamps_keeps_the_last(self):
        nodes = [
            {'oid': TIP, 'parents': {'nodes': [{'oid': BASE}]},
             'statusCheckRollup': {'contexts': {'nodes': [
                {'__typename': 'CheckRun', 'name': 'ci/one', 'conclusion': 'FAILURE',
                 'status': 'COMPLETED'},
                {'__typename': 'CheckRun', 'name': 'ci/one', 'conclusion': 'SUCCESS',
                 'status': 'COMPLETED'},
             ]}}},
        ]
        payload = {'data': {'repository': {'object': {'history': {'nodes': nodes}}}}}
        commits = selector.parse_graphql(payload)
        self.assertEqual({'ci/one': 'SUCCESS'}, commits[0].contexts)

    def test_graphql_query_asks_for_check_run_times(self):
        self.assertIn('startedAt', selector.GRAPHQL_QUERY)
        self.assertIn('completedAt', selector.GRAPHQL_QUERY)

    def test_graphql_error_is_cannot_decide(self):
        with self.assertRaises(selector.CannotDecide):
            selector.parse_graphql({'data': {'repository': {'object': None}}})

    def test_repo_slug_forms(self):
        self.assertEqual(('spinyfin', 'mono'),
                         selector.parse_repo_slug('git@github.com:spinyfin/mono.git'))
        self.assertEqual(('spinyfin', 'mono'),
                         selector.parse_repo_slug('https://github.com/spinyfin/mono.git'))
        self.assertIsNone(selector.parse_repo_slug('https://example.com/spinyfin/mono.git'))


class SelectTest(unittest.TestCase):
    def test_publish_uploads_pipeline_without_if_changed(self):
        run = FakeRun()
        workspace = FakeWorkspace([GRAFANA])
        decision = selector.select(
            Path('/repo'), {}, workspace=workspace,
            commits=[commit(TIP, first_parent=BASE),
                     commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            run=run, log=lambda message: None)
        self.assertTrue(decision.publish)
        upload_calls = [call for call in run.calls if call[0][0] == 'buildkite-agent']
        self.assertEqual(1, len(upload_calls))
        command = upload_calls[0][0]
        self.assertNotIn('--apply-if-changed=false', command)
        self.assertTrue(command[-1].endswith('tools/remote-execution/grafana/pipeline-force.yml'))

    def test_skip_does_not_upload(self):
        run = FakeRun()
        workspace = FakeWorkspace([])
        decision = selector.select(
            Path('/repo'), {}, workspace=workspace,
            commits=[commit(TIP, first_parent=BASE),
                     commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            run=run, log=lambda message: None)
        self.assertFalse(decision.publish)
        self.assertEqual([], [call for call in run.calls if call[0][0] == 'buildkite-agent'])
        skip_calls = [call for call in run.calls if call[0][0] == 'gh']
        self.assertEqual(1, len(skip_calls))
        self.assertIn('context=' + selector.SKIP_CONTEXT, skip_calls[0][0])
        self.assertFalse(any(argument.startswith('target_url=') for argument in skip_calls[0][0]))

    def test_skip_status_failure_does_not_publish(self):
        run = FakeRun(gh_result=subprocess.CompletedProcess([], 1, b'', b'denied'))
        workspace = FakeWorkspace([])
        decision = selector.select(
            Path('/repo'), {}, workspace=workspace,
            commits=[commit(TIP, first_parent=BASE),
                     commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            run=run, log=lambda message: None)
        self.assertFalse(decision.publish)
        self.assertEqual([], [call for call in run.calls if call[0][0] == 'buildkite-agent'])

    def test_status_query_failure_publishes(self):
        run = FakeRun(gh_result=subprocess.CompletedProcess([], 1, b'', b'no network'))
        workspace = FakeWorkspace([])
        decision = selector.select(
            Path('/repo'), {'BUILDKITE_REPO': 'git@github.com:spinyfin/mono.git'},
            workspace=workspace, run=run, log=lambda message: None)
        self.assertTrue(decision.publish)
        self.assertIn('cannot read build statuses', decision.reason)
        self.assertTrue(any(call[0][0] == 'buildkite-agent' for call in run.calls))


def history_payload(nodes):
    return {'data': {'repository': {'object': {'history': {'nodes': nodes}}}}}


class FetchStatusesTest(unittest.TestCase):
    def test_valid_graphql_json(self):
        nodes = [
            {'oid': TIP, 'parents': {'nodes': [{'oid': BASE}]},
             'statusCheckRollup': {'contexts': {'nodes': [
                {'__typename': 'StatusContext', 'context': 'ci/one', 'state': 'SUCCESS'},
             ]}}},
        ]
        run = FakeRun(gh_result=subprocess.CompletedProcess(
            [], 0, json.dumps(history_payload(nodes)).encode(), b''))
        commits = selector.fetch_statuses(('spinyfin', 'mono'), TIP, run=run)
        self.assertEqual(TIP, commits[0].oid)
        self.assertEqual(BASE, commits[0].first_parent)
        self.assertEqual({'ci/one': 'SUCCESS'}, commits[0].contexts)
        self.assertEqual('gh', run.calls[0][0][0])
        self.assertTrue(any(isinstance(part, str) and 'startedAt' in part
                            for part in run.calls[0][0]))

    def test_malformed_json_is_cannot_decide(self):
        run = FakeRun(gh_result=subprocess.CompletedProcess([], 0, b'not json', b''))
        with self.assertRaises(selector.CannotDecide) as raised:
            selector.fetch_statuses(('spinyfin', 'mono'), TIP, run=run)
        self.assertIn('not JSON', str(raised.exception))

    def test_graphql_errors_are_cannot_decide(self):
        run = FakeRun(gh_result=subprocess.CompletedProcess(
            [], 0, json.dumps({'errors': [{'message': 'rate limit'}]}).encode(), b''))
        with self.assertRaises(selector.CannotDecide) as raised:
            selector.fetch_statuses(('spinyfin', 'mono'), TIP, run=run)
        self.assertIn('rate limit', str(raised.exception))

    def test_timeout_is_cannot_decide(self):
        def run(command, **kwargs):
            raise subprocess.TimeoutExpired(command, selector.STATUS_TIMEOUT_SECONDS)
        with self.assertRaises(selector.CannotDecide) as raised:
            selector.fetch_statuses(('spinyfin', 'mono'), TIP, run=run)
        self.assertIn('did not finish', str(raised.exception))

    def test_gh_failure_is_cannot_decide(self):
        run = FakeRun(gh_result=subprocess.CompletedProcess([], 1, b'', b'no network'))
        with self.assertRaises(selector.CannotDecide) as raised:
            selector.fetch_statuses(('spinyfin', 'mono'), TIP, run=run)
        self.assertIn('exit status 1', str(raised.exception))


class WorkspaceTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / 'repo'
        self.root.mkdir()
        self.env = git_env(self.temp.name)
        Path(self.env['GIT_CONFIG_GLOBAL']).write_text('')
        subprocess.check_call(
            ['git', 'init', '-q', str(self.root)],
            env=self.env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        git(self.root, self.env, 'config', 'user.email', 'grafana-test@example.com')
        git(self.root, self.env, 'config', 'user.name', 'grafana-test')
        git(self.root, self.env, 'config', 'commit.gpgsign', 'false')
        git(self.root, self.env, 'remote', 'add', 'origin',
            'git@github.com:spinyfin/mono.git')

    def test_diff_includes_grafana_change_from_a_non_tip_commit(self):
        weird = 'tools/remote-execution/grafana/dashboards/über board.json'
        base = write_commit(self.root, self.env, 'base', {'README.md': 'one\n'})
        write_commit(self.root, self.env, 'grafana', {
            GRAFANA: '{}\n',
            weird: '{}\n',
        })
        write_commit(self.root, self.env, 'tip', {'README.md': 'two\n'})
        workspace = selector.Workspace(self.root)
        self.assertEqual(git(self.root, self.env, 'rev-parse', 'HEAD', capture=True),
                         workspace.head())
        self.assertEqual('git@github.com:spinyfin/mono.git', workspace.remote_url())
        changed = workspace.changed_paths(base)
        self.assertIn(GRAFANA, changed)
        self.assertIn(weird, changed)
        self.assertIn('README.md', changed)
        workspace.ensure_commit(base)

    def test_ensure_commit_fetches_when_the_object_is_missing(self):
        calls = []

        def run(command, **kwargs):
            calls.append(command)
            if command[3] == 'cat-file':
                return subprocess.CompletedProcess(command, 1, b'', b'missing')
            if command[3] == 'fetch':
                return subprocess.CompletedProcess(command, 0, b'', b'')
            raise AssertionError('unexpected command: %r' % (command,))

        workspace = selector.Workspace(self.root, run=run)
        workspace.ensure_commit(BASE)
        self.assertEqual(['cat-file', 'fetch'], [call[3] for call in calls])
        self.assertEqual(['--no-tags', '--quiet', 'origin', BASE], calls[1][4:])

    def test_ensure_commit_rejects_a_short_id(self):
        workspace = selector.Workspace(self.root)
        with self.assertRaises(selector.CannotDecide):
            workspace.ensure_commit('abc')


class MainTest(unittest.TestCase):
    def test_usage_when_the_verb_is_missing(self):
        self.assertEqual(2, selector.main(['nativelink_grafana_publish.py']))
        self.assertEqual(2, selector.main(['nativelink_grafana_publish.py', 'upload']))

    def test_cannot_decide_uploads_the_pipeline(self):
        with mock.patch.object(selector, 'select',
                               side_effect=selector.CannotDecide('no HEAD')), \
                mock.patch.object(selector, 'upload_pipeline') as upload:
            self.assertEqual(0, selector.main(['nativelink_grafana_publish.py', 'select']))
            upload.assert_called_once()

    def test_cannot_decide_then_upload_failure_exits_1(self):
        with mock.patch.object(selector, 'select',
                               side_effect=selector.CannotDecide('no HEAD')), \
                mock.patch.object(selector, 'upload_pipeline',
                                  side_effect=selector.UploadFailed('denied')):
            self.assertEqual(1, selector.main(['nativelink_grafana_publish.py', 'select']))

    def test_upload_failed_exits_1(self):
        with mock.patch.object(selector, 'select',
                               side_effect=selector.UploadFailed('denied')):
            self.assertEqual(1, selector.main(['nativelink_grafana_publish.py', 'select']))


if __name__ == '__main__':
    unittest.main()