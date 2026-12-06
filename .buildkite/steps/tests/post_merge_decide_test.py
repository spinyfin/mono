"""Exact-SHA receipts, fail-safe routing, and the uploaded pipeline contract."""
import copy
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import Mock, patch

from mac_app_build_decision_test import condition, evaluate, step, steps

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
        now = [0.0]
        return decision.decide(
            env or ENV, run=runner,
            monotonic=lambda: now[0],
            sleep=lambda seconds: now.__setitem__(0, now[0] + seconds))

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

    def test_retried_required_job_failed_then_passed_matches(self):
        build = copy.deepcopy(BUILD)
        build['jobs'].insert(0, {'step_key': 'bazel-build-test', 'state': 'failed', 'exit_status': 1})
        self.assertEqual(self.decide([build])[0], 42)

    def test_failed_unrelated_job_outcome(self):
        soft_failed = copy.deepcopy(BUILD)
        soft_failed['jobs'].append({'step_key': 'unrelated-step', 'state': 'failed', 'exit_status': 1})
        self.assertEqual(self.decide([soft_failed])[0], 42)

        build_failed = copy.deepcopy(soft_failed)
        build_failed['state'] = 'failed'
        number, reason = self.decide([build_failed])
        self.assertIsNone(number)
        self.assertIn('#42: failed', reason)

    def test_polls_in_progress_queue_build_until_passed(self):
        running = dict(BUILD, state='running')
        runner = Mock(side_effect=[
            subprocess.CompletedProcess([], 0, json.dumps([running])),
            subprocess.CompletedProcess([], 0, json.dumps([BUILD])),
        ])
        now = [0.0]
        sleeps = []
        number, reason = decision.decide(
            ENV, run=runner,
            monotonic=lambda: now[0],
            sleep=lambda seconds: (sleeps.append(seconds), now.__setitem__(0, now[0] + seconds)))
        self.assertEqual(number, 42)
        self.assertIn('/builds/42', reason)
        self.assertEqual(runner.call_count, 2)
        self.assertEqual(sleeps, [decision.POLL_INTERVAL_SECONDS])

    def test_in_progress_queue_build_times_out_within_budget_and_logs_state(self):
        running = dict(BUILD, state='running')
        runner = Mock(return_value=subprocess.CompletedProcess([], 0, json.dumps([running])))
        now = [0.0]
        sleeps = []
        number, reason = decision.decide(
            ENV, run=runner,
            monotonic=lambda: now[0],
            sleep=lambda seconds: (sleeps.append(seconds), now.__setitem__(0, now[0] + seconds)))
        self.assertIsNone(number)
        self.assertIn('#42: running', reason)
        self.assertLessEqual(sum(sleeps), decision.LOOKUP_BUDGET_SECONDS)
        self.assertGreater(runner.call_count, 1)

    def test_terminal_non_passed_queue_build_does_not_poll_and_logs_state(self):
        failed = dict(BUILD, state='failed')
        runner = Mock(return_value=subprocess.CompletedProcess([], 0, json.dumps([failed])))
        sleeps = []
        number, reason = decision.decide(
            ENV, run=runner, monotonic=lambda: 0.0, sleep=sleeps.append)
        self.assertIsNone(number)
        self.assertIn('#42: failed', reason)
        self.assertEqual(runner.call_count, 1)
        self.assertEqual(sleeps, [])

    def test_passed_queue_build_missing_required_jobs_logs_reason(self):
        incomplete = copy.deepcopy(BUILD)
        incomplete['jobs'] = [job for job in incomplete['jobs'] if job['step_key'] != 'checks']
        number, reason = self.decide([incomplete])
        self.assertIsNone(number)
        self.assertIn('#42: passed (missing required jobs)', reason)

    def test_api_failures_and_invalid_json_run_full_ci(self):
        for error, expected in [
            (FileNotFoundError(), 'bk not found'),
            (subprocess.TimeoutExpired('bk', 45), 'bk api timed out'),
            (subprocess.CalledProcessError(1, 'bk'), 'bk api failed with exit 1'),
        ]:
            with self.subTest(error=error):
                runner = Mock(side_effect=error)
                number, reason = decision.decide(ENV, runner)
                self.assertIsNone(number)
                self.assertIn(expected, reason)
        for payload in ['not json', '{}', 'null']:
            runner = Mock(return_value=subprocess.CompletedProcess([], 0, payload))
            number, reason = decision.decide(ENV, runner)
            self.assertIsNone(number)
            self.assertIn('invalid Buildkite API response', reason)

    def test_lookup_scopes_and_bounds(self):
        runner = Mock(return_value=subprocess.CompletedProcess([], 0, '[]'))
        decision.decide(ENV, runner)
        args, kwargs = runner.call_args
        self.assertEqual(args[0], ['bk', '--no-input', '--no-pager', 'api',
                                  f'/pipelines/mono/builds?commit={SHA}&per_page=100'])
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
        self.assertEqual(len(steps), 2)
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

    def test_grafana_selector_waits_for_verification_in_both_paths(self):
        static = steps('pipeline.yml')[0]
        self.assertFalse(evaluate(condition(static), 'main', None, 'webhook'))
        for tag, source, env in [
                ('boss-v1.0.1', 'webhook', {}),
                (None, 'webhook', {'BOSS_SIGNING_PREFLIGHT': '1'}),
                (None, 'webhook', {'BOSS_VERIFY_TAG_CACHE': '1'}),
                (None, 'trigger', {})]:
            self.assertTrue(evaluate(condition(static), 'main', tag, source, env))
            for key in decision.CHECKS:
                self.assertTrue(evaluate(condition(step('pipeline.yml', key)),
                                         'main', tag, source, env))

        fallback = steps('pipeline-post-merge.yml')
        selector = fallback[-1]
        self.assertIn('      - "post-merge-verified"', selector)
        self.assertNotIn('allow_dependency_failure', '\n'.join(selector))
        receipt = json.loads(decision.pipeline(42, 'queue passed', ENV))['steps']
        self.assertEqual(receipt[1]['depends_on'], ['post-merge-verified'])
        # The normal and forced upload commands stay identical in all paths.
        def command(lines):
            start = lines.index('    command: |') + 1
            end = lines.index('    depends_on:')
            return '\n'.join(line[6:] for line in lines[start:end]) + '\n'
        self.assertEqual(command(static), command(selector))
        self.assertEqual(command(selector), receipt[1]['command'])

        # Every static dependency on an ordinary main webhook has an active
        # producer; the excluded static selector cannot bypass verification.
        active = [lines for lines in steps('pipeline.yml')
                  if evaluate(condition(lines), 'main', None, 'webhook')]
        self.assertTrue(active)
        self.assertFalse(any('    depends_on:' in lines for lines in active))
        # Read the fallback dependency graph from the fragment itself.
        graph = {}
        for lines in fallback:
            key = next((line.split('"')[1] for line in lines
                        if line.startswith('    key:')), 'selector')
            graph[key] = []
            if '    depends_on:' in lines:
                for line in lines[lines.index('    depends_on:') + 1:]:
                    if not line.startswith('      - "'):
                        break
                    graph[key].append(line.split('"')[1])
        self.assertEqual(graph['selector'], ['post-merge-verified'])
        required = {key + '-post-merge' for key in decision.CHECKS}
        self.assertEqual(set(graph['post-merge-verified']), required)

        def can_pass(key, outcomes):
            if key in outcomes:
                return outcomes[key] == 'passed'
            return all(can_pass(dependency, outcomes) for dependency in graph[key])

        self.assertTrue(can_pass('selector', dict.fromkeys(required, 'passed')))
        for failed in required:
            for state in ['failed', 'running', 'canceled']:
                outcomes = dict.fromkeys(required, 'passed')
                outcomes[failed] = state
                self.assertFalse(can_pass('selector', outcomes))
        # On reuse, the uploaded receipt is the selector's only precondition.
        for state in ['failed', 'running', 'passed']:
            self.assertEqual(
                all({'post-merge-verified': state}[key] == 'passed'
                    for key in receipt[1]['depends_on']),
                state == 'passed')
        gate = '\n'.join(step('pipeline-post-merge.yml', 'post-merge-verified'))
        self.assertNotIn('allow_dependency_failure', gate)
        self.assertNotIn('if:', gate)
        for key in decision.CHECKS:
            self.assertIn('      - "' + key + '-post-merge"', gate)
            self.assertNotIn('if:', '\n'.join(step('pipeline-post-merge.yml', key + '-post-merge')))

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
                    self.assertEqual(len(json.loads(content)['steps']), 2)
                    self.assertIn('/builds/42', content)
                    self.assertNotIn('mac-app-build.sh', content)
                else:
                    self.assertEqual(content, decision.FULL_PIPELINE.read_text())

    def test_failed_idempotency_query_does_not_claim_a_receipt(self):
        with patch.object(decision.subprocess, 'run', side_effect=subprocess.TimeoutExpired('agent', 30)):
            self.assertFalse(decision.step_exists())


if __name__ == '__main__':
    unittest.main()
