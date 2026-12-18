"""Exercise NativeLink Grafana/Prometheus publication selection.

The selector is a pure decision over commit statuses plus the files changed
since the chosen base; git, GitHub and buildkite-agent are replaced by fakes.
The cases cover the bug this replaces: one push with several commits, where
only a non-tip commit touched publication inputs.
"""

import importlib.util
import os
from pathlib import Path
import subprocess
import unittest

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


def commit(oid=TIP, **contexts):
    return selector.CommitStatus(oid, dict(contexts), {TIP: BASE, OTHER: BASE}.get(oid))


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
            workspace, commits, TIP,
            first_parent=first_parent or [TIP, OTHER, BASE]), workspace

    def test_single_commit_push_touching_grafana_publishes(self):
        decision, workspace = self.decide(
            [commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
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
            [commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            [PROMETHEUS],
        )
        self.assertTrue(decision.publish)
        self.assertEqual([PROMETHEUS], decision.changed)

    def test_no_grafana_change_since_last_publish_skips(self):
        decision, _ = self.decide(
            [commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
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
        decision, _ = self.decide([commit(TIP), commit(BASE, **passed())], [])
        self.assertTrue(decision.publish)
        self.assertIsNone(decision.base)
        self.assertIn('has not run before', decision.reason)

    def test_last_passed_build_is_the_fallback_once_selection_has_run(self):
        commits = [
            commit(TIP, **passed()),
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
            commit(TIP),
            commit(pr_head, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
            commit(BASE, **passed(skip=True, **{selector.SELECTION_CONTEXT: 'SUCCESS'})),
        ]
        decision, _ = self.decide(
            commits, [], first_parent=[TIP, BASE])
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
            [commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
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
    def test_publish_uploads_pipeline_with_if_changed_disabled(self):
        run = FakeRun()
        workspace = FakeWorkspace([GRAFANA])
        decision = selector.select(
            Path('/repo'), {}, workspace=workspace,
            commits=[commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            run=run, log=lambda message: None)
        self.assertTrue(decision.publish)
        upload_calls = [call for call in run.calls if call[0][0] == 'buildkite-agent']
        self.assertEqual(1, len(upload_calls))
        command = upload_calls[0][0]
        self.assertIn('--apply-if-changed=false', command)
        self.assertTrue(command[-1].endswith('tools/remote-execution/grafana/pipeline.yml'))

    def test_skip_does_not_upload(self):
        run = FakeRun()
        workspace = FakeWorkspace([])
        decision = selector.select(
            Path('/repo'), {}, workspace=workspace,
            commits=[commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
            run=run, log=lambda message: None)
        self.assertFalse(decision.publish)
        self.assertEqual([], [call for call in run.calls if call[0][0] == 'buildkite-agent'])
        skip_calls = [call for call in run.calls if call[0][0] == 'gh']
        self.assertEqual(1, len(skip_calls))
        self.assertIn('context=' + selector.SKIP_CONTEXT, skip_calls[0][0])

    def test_skip_status_failure_does_not_publish(self):
        run = FakeRun(gh_result=subprocess.CompletedProcess([], 1, b'', b'denied'))
        workspace = FakeWorkspace([])
        decision = selector.select(
            Path('/repo'), {}, workspace=workspace,
            commits=[commit(TIP), commit(BASE, **{selector.PUBLISH_CONTEXT: 'SUCCESS'})],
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


if __name__ == '__main__':
    unittest.main()