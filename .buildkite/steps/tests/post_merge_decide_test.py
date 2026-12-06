"""Exact-SHA receipts, fail-safe routing, and the uploaded pipeline contract."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import Mock, patch

from mac_app_build_decision_test import condition, evaluate, step

ROOT = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
spec = importlib.util.spec_from_file_location(
    'post_merge', ROOT / '.buildkite/steps/post_merge_decide.py')
decision = importlib.util.module_from_spec(spec)
spec.loader.exec_module(decision)
SHA = 'a' * 40
ENV = {
    'BUILDKITE_BRANCH': 'main', 'BUILDKITE_SOURCE': 'webhook',
    'BUILDKITE_COMMIT': SHA, 'BUILDKITE_BUILD_ID': 'current',
    'BUILDKITE_PIPELINE_SLUG': 'mono', 'BUILDKITE_ORGANIZATION_SLUG': 'flunge',
}
BUILD = {
    'id': 'queue', 'number': 42, 'commit': SHA, 'source': 'webhook',
    'branch': 'gh-readonly-queue/main/pr-1-base', 'state': 'passed',
    'url': decision.API_PIPELINE + '/builds/42',
    'jobs': [{'step_key': key, 'state': 'passed', 'exit_status': 0}
             for key in decision.CHECKS],
}


class DecisionTest(unittest.TestCase):
    def decide(self, builds, env=None):
        runner = Mock(return_value=subprocess.CompletedProcess([], 0, json.dumps(builds)))
        return decision.decide(env or ENV, run=runner)

    def test_github_and_trunk_exact_sha_passes(self):
        for branch in ['gh-readonly-queue/main/pr-1-base', 'trunk-merge/pr-1/uuid']:
            with self.subTest(branch=branch):
                build = dict(BUILD, branch=branch)
                number, reason = self.decide([build])
                self.assertEqual(number, 42)
                self.assertIn('https://buildkite.com/flunge/mono/builds/42', reason)
                self.assertIn(SHA, reason)

    def test_trunk_conditional_mac_verification(self):
        build = copy.deepcopy(BUILD)
        build['branch'] = 'trunk-merge/pr-1/uuid'
        build['jobs'][1]['step_key'] = 'mac-app-build-branch'
        self.assertEqual(self.decide([build])[0], 42)

    def test_direct_push_and_different_landing_sha_run_full_ci(self):
        for builds in [[], [dict(BUILD, commit='b' * 40)], [dict(BUILD, branch='main')]]:
            with self.subTest(builds=builds):
                number, reason = self.decide(builds)
                self.assertIsNone(number)
                content = decision.pipeline(number, reason, ENV)
                for command in ['bazel-build-test.sh', 'mac-app-build.sh', 'checks.sh']:
                    self.assertIn(command, content)
                self.assertIn('macos-arm64', content)

    def test_non_gating_builds_are_not_receipts(self):
        for field, values in {
            'branch': ['trunk-temp/pr-1/uuid', 'gh-readonly-queue/other/pr-1', 'feature'],
            'state': ['failed', 'running', 'canceled', 'blocked', 'skipped', None],
            'source': ['api', 'schedule', 'ui', None],
            'id': ['current', None],
            'number': [None, '42', 0, True],
            'url': [None, 'https://api.buildkite.com/v2/organizations/other/pipelines/mono/builds/42'],
            'jobs': [None, [], [{'step_key': {}, 'state': 'passed', 'exit_status': 0}],
                     [{'step_key': 'checks', 'state': 'passed', 'exit_status': 0}]],
        }.items():
            for value in values:
                with self.subTest(field=field, value=value):
                    self.assertIsNone(self.decide([dict(BUILD, **{field: value})])[0])

    def test_required_jobs_must_really_have_passed(self):
        for key in decision.CHECKS:
            for state in ['skipped', 'broken', 'failed', 'running']:
                build = copy.deepcopy(BUILD)
                next(job for job in build['jobs'] if job['step_key'] == key)['state'] = state
                self.assertIsNone(self.decide([build])[0])

    def test_api_failures_and_invalid_json_run_full_ci(self):
        for error in [FileNotFoundError(), subprocess.TimeoutExpired('bk', 45),
                      subprocess.CalledProcessError(1, 'bk')]:
            runner = Mock(side_effect=error)
            self.assertIsNone(decision.decide(ENV, runner)[0])
        for payload in ['not json', '{}', 'null']:
            runner = Mock(return_value=subprocess.CompletedProcess([], 0, payload))
            self.assertIsNone(decision.decide(ENV, runner)[0])

    def test_lookup_scopes_and_bounds(self):
        runner = Mock(return_value=subprocess.CompletedProcess([], 0, '[]'))
        decision.decide(ENV, runner)
        args, kwargs = runner.call_args
        self.assertEqual(args[0], ['bk', '--no-input', '--no-pager', 'api',
                                  f'/pipelines/mono/builds?commit={SHA}&state=passed&per_page=100'])
        self.assertEqual(kwargs['timeout'], 45)
        self.assertTrue(kwargs['check'])

    def test_other_builds_do_not_query_the_api(self):
        for field, value in [('BUILDKITE_BRANCH', 'feature'), ('BUILDKITE_SOURCE', 'schedule'),
                             ('BUILDKITE_SOURCE', 'api'), ('BUILDKITE_SOURCE', 'ui'),
                             ('BUILDKITE_TAG', 'boss-v1.0.1'), ('BUILDKITE_PULL_REQUEST', '12'),
                             ('BOSS_SIGNING_PREFLIGHT', '1'), ('BOSS_VERIFY_TAG_CACHE', '1'),
                             ('BUILDKITE_COMMIT', 'HEAD'), ('BUILDKITE_COMMIT', 'a' * 8),
                             ('BUILDKITE_ORGANIZATION_SLUG', 'other'),
                             ('BUILDKITE_PIPELINE_SLUG', 'other')]:
            runner = Mock(side_effect=AssertionError('must not query'))
            self.assertIsNone(decision.decide(dict(ENV, **{field: value}), runner)[0])

    def test_receipt_keeps_statuses_and_never_uses_a_mac_or_bazel(self):
        number, reason = self.decide([BUILD])
        steps = json.loads(decision.pipeline(number, reason, ENV))['steps']
        self.assertEqual(len(steps), 1)
        receipt = steps[0]
        self.assertEqual(receipt['key'], 'post-merge-verified')
        self.assertEqual(receipt['agents'], {'queue': 'bazel-any'})
        self.assertEqual(receipt['notify'], [
            {'github_commit_status': {'context': 'buildkite/mono/' + key}}
            for key in decision.CHECKS])
        self.assertTrue(receipt['command'].startswith('echo '))


class PipelineTest(unittest.TestCase):
    def test_only_main_webhooks_route_through_decision(self):
        gate = condition(step('pipeline.yml', 'post-merge-decide'))
        for branch in ['main', 'feature', 'gh-readonly-queue/main/pr-1', 'trunk-merge/pr-1/a',
                       'trunk-temp/pr-1/a', 'release/1']:
            for source in ['webhook', 'schedule', 'ui', 'api', 'trigger']:
                with self.subTest(branch=branch, source=source):
                    expected = branch == 'main' and source == 'webhook'
                    self.assertEqual(evaluate(gate, branch, None, source), expected)
                    if expected:
                        for key in decision.CHECKS:
                            self.assertFalse(evaluate(condition(step('pipeline.yml', key)),
                                                      branch, None, source))
        for env in [{'BOSS_SIGNING_PREFLIGHT': '1'}, {'BOSS_VERIFY_TAG_CACHE': '1'}]:
            self.assertFalse(evaluate(gate, 'main', None, env=env))
            for key in decision.CHECKS:
                self.assertTrue(evaluate(condition(step('pipeline.yml', key)), 'main', None, env=env))
        self.assertFalse(evaluate(gate, 'main', 'boss-v1.0.1'))

    def test_full_fragment_preserves_verification_and_gates_consumers(self):
        for key in decision.CHECKS:
            original = [line.replace(f'key: "{key}"', f'key: "{key}-post-merge"')
                        for line in step('pipeline.yml', key) if not line.startswith('    if: ')]
            self.assertEqual(original, step('pipeline-post-merge.yml', key + '-post-merge'))
        receipt = '\n'.join(step('pipeline-post-merge.yml', 'post-merge-verified'))
        for key in decision.CHECKS:
            self.assertIn(f'      - "{key}-post-merge"', receipt)
        self.assertNotIn('allow_dependency_failure', receipt)

    def test_upload_failure_fails_and_retry_is_idempotent(self):
        with patch.object(decision, 'step_exists', side_effect=[False, False]), \
                patch.object(decision, 'decide', return_value=(None, 'API unavailable')), \
                patch.object(decision.subprocess, 'run', return_value=Mock(returncode=1)), \
                patch('sys.argv', ['post_merge_decide.py']):
            with self.assertRaises(SystemExit):
                decision.main()
        with patch.object(decision, 'step_exists', return_value=True), \
                patch.object(decision, 'decide') as decide, \
                patch('sys.argv', ['post_merge_decide.py']):
            decision.main()
            decide.assert_not_called()

    def test_real_main_uploads_the_selected_pipeline(self):
        for builds in [[], [BUILD]]:
            with self.subTest(builds=builds):
                verdict = DecisionTest().decide(builds)
                with patch.object(decision, 'step_exists', return_value=False), \
                        patch.object(decision, 'decide', return_value=verdict), \
                        patch.object(decision.subprocess, 'run', return_value=Mock(returncode=0)) as run, \
                        patch('sys.argv', ['post_merge_decide.py']):
                    decision.main()
                self.assertEqual(run.call_args.args[0], ['buildkite-agent', 'pipeline', 'upload'])
                content = run.call_args.kwargs['input']
                if builds:
                    self.assertEqual(len(json.loads(content)['steps']), 1)
                    self.assertIn('/builds/42', content)
                    self.assertNotIn('mac-app-build.sh', content)
                else:
                    self.assertEqual(content, decision.FULL_PIPELINE.read_text())

    def test_failed_idempotency_query_does_not_claim_a_receipt(self):
        with patch.object(decision.subprocess, 'run', side_effect=subprocess.TimeoutExpired('agent', 30)):
            self.assertFalse(decision.step_exists())


if __name__ == '__main__':
    unittest.main()
