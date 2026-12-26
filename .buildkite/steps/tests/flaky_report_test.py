"""Exercise BEP parsing and artifact/annotation publication without an agent."""
from contextlib import redirect_stdout
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    'report', Path(__file__).resolve().parents[1] / 'report-flaky-tests.py')
reporter = importlib.util.module_from_spec(spec)
spec.loader.exec_module(reporter)

spec = importlib.util.spec_from_file_location(
    'gate', Path(__file__).resolve().parents[1] / 'flaky_test_gate.py')
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)

PR_BUILD = dict(BUILDKITE_PULL_REQUEST='7', BUILDKITE_BRANCH='feature', BUILDKITE_JOB_ID='job',
                BUILDKITE_BUILD_URL='https://buildkite.com/owner/pipeline/builds/1',
                BUILDKITE_REPO='https://github.com/owner/repo.git')


def rule(label, kind='sh_test', **attributes):
    encoded = [dict(name=name, explicitlySpecified=True,
                    **{'stringListValue' if isinstance(value, list) else 'stringValue': value})
               for name, value in attributes.items()]
    return label, dict(type='RULE', rule=dict(name=label, ruleClass=kind, attribute=encoded))


def source(label):
    return label, dict(type='SOURCE_FILE', sourceFile=dict(name=label))


class World:
    """The repository, Bazel, GitHub and Buildkite agent behind the gate's `run`."""

    def __init__(self, temp, head, base=None, changed=()):
        self.root = Path(temp) / 'repo'
        self.root.mkdir()
        self.head = dict(head)
        self.base = self.head if base is None else dict(base)
        self.changed = list(changed)
        self.statuses, self.annotations, self.broken = [], [], set()
        # How many further record writes store nothing.
        self.failing_writes = 0
        self.job_results = {}
        self.sha = "c0ffee"
        self.ancestors = []
        self.history = {}
        self.annotation_styles = []
        self.status_reads = []
        self.report_dir = Path(temp) / 'report'
        self.report_dir.mkdir()

    def run(self, argv, cwd=None, **kwargs):
        def done(output='', code=0):
            return subprocess.CompletedProcess(argv, code, output.encode(), b'it broke')

        program = argv[0]
        if program == 'git':
            command = argv[1]
            if command in self.broken:
                return done(code=128)
            if command == 'worktree' and argv[2] == 'add':
                for label in self.base:
                    package = Path(argv[-2]) / label[2:].split(':')[0]
                    package.mkdir(parents=True, exist_ok=True)
                    (package / 'BUILD.bazel').touch()
            return done({'rev-parse': self.sha + '\n', 'merge-base': 'ba5e\n',
                         'rev-list': '\n'.join(self.ancestors),
                         'diff': ''.join(f'M\0{path}\0' for path in self.changed)}.get(command, ''))
        if program == 'bazel':
            if argv[-1] == 'shutdown':
                return done()
            graph = self.head if Path(cwd) == self.root else self.base
            query = Path(argv[-1].partition('=')[2]).read_text()
            entries = []
            for word in re.findall(r'"([^"]+)"', query):
                if word.endswith(':*'):
                    entries += [v for k, v in graph.items() if k.startswith(word[:-1])]
                elif word in graph:
                    entries.append(graph[word])
            return done(''.join(json.dumps(entry) + '\n' for entry in entries))
        if program == 'curl':
            if 'curl' in self.broken:
                return done(code=22)
            return done(json.dumps(dict(records=[dict(id=job, **result)
                                                for job, result in self.job_results.items()])))
        if program == 'gh':
            if 'gh' in self.broken:
                return done(code=1)
            if 'graphql' in argv:
                query = next(value[len('query='):] for value in argv
                             if value.startswith('query='))
                variables = dict(value.split('=', 1) for flag, value in zip(argv, argv[1:])
                                 if flag == '-F')
                repository = {}
                for alias, variable in re.findall(r'c(\d+): object\(oid: \$oid(\d+)\)', query):
                    sha = variables['oid' + variable]
                    statuses = self.statuses if sha == self.sha else self.history.get(sha, [])
                    contexts = [dict(context=status['context']) for status in statuses]
                    repository['c' + alias] = dict(
                        status=dict(contexts=contexts) if contexts else None)
                return done(json.dumps(dict(data=dict(repository=repository))))
            if '--paginate' in argv:
                sha = argv[3].split('/commits/')[1].split('/')[0]
                self.status_reads.append(sha)
                statuses = self.statuses if sha == self.sha else self.history.get(sha, [])
                return done(''.join(json.dumps(s) + '\n' for s in reversed(statuses)))
            status = dict(value.split('=', 1) for flag, value in zip(argv, argv[1:]) if flag == '-f')
            if self.failing_writes and status['context'] != gate.MARKER_CONTEXT:
                self.failing_writes -= 1
                return done(code=1)
            self.statuses.append(status)
            return done()
        assert program == 'buildkite-agent', argv
        self.annotations.append(argv[-1])
        self.annotation_styles.append(argv[argv.index("--style") + 1])
        return done()

    @property
    def records(self):
        return [s for s in self.statuses if s['context'] != gate.MARKER_CONTEXT]

    def arm(self, env=PR_BUILD):
        return gate.arm(str(self.root), env, run=self.run, sleep=lambda seconds: None,
                        log=lambda message: None)

    def build(self, env=PR_BUILD, cached=None, **summaries):
        """Arm, then run the gate after tests with these `target=status` summaries."""
        # Each build is its own job, as on Buildkite.
        self.jobs = getattr(self, 'jobs', 0) + 1
        if self.jobs > 1:
            env = dict(env, BUILDKITE_JOB_ID='job%d' % self.jobs)
        armed = self.arm(env)
        if armed:
            return armed
        self.job_results[env.get('BUILDKITE_JOB_ID', '')] = dict(state='finished', exit_status=1)
        events = [dict(id=dict(testSummary=dict(label='//pkg:' + name)),
                       testSummary=dict(overallStatus=status))
                  for name, status in summaries.items()]
        for name in summaries:
            cache = (cached or {}).get(name, {})
            events.append(dict(id=dict(testResult=dict(label='//pkg:' + name)),
                               testResult=dict(status=summaries[name], **cache)))
        events.append(dict(finished={}))
        bep = self.report_dir / 'events.json'
        bep.write_text('\n'.join(map(json.dumps, events)))
        tests = [dict(target='//pkg:' + name, test_cases=['case_one'], summary_logs=[],
                      attempts=[dict(status='FAILED', log_paths=[f'flaky-logs/{name}/0-test.log'])])
                 for name, status in summaries.items() if status == 'FLAKY']
        (self.report_dir / 'flaky-tests.json').write_text(json.dumps(dict(tests=tests)))
        self.output = []
        return gate.gate(bep, self.report_dir, str(self.root), env, run=self.run,
                         sleep=lambda seconds: None, log=self.output.append)


def shell_test(**attributes):
    return [rule('//pkg:t', srcs=['//pkg:t.sh'], **attributes), source('//pkg:t.sh')]


class GateTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = temp.name

    def world(self, *args, **kwargs):
        temp = tempfile.mkdtemp(dir=self.temp)
        return World(temp, *args, **kwargs)

    def test_new_flaky_test_fails_with_its_cases_and_first_log(self):
        world = self.world(shell_test(), base=[])
        self.assertEqual(world.build(t='FLAKY'), 1)
        for text in ('//pkg:t', 'case_one', 'passed only on retry', 'another run will not clear',
                     'artifact://flaky-logs/t/0-test.log', 'it adds this target'):
            self.assertIn(text, world.annotations[-1])
        self.assertEqual([(s['state'], s['context']) for s in world.records],
                         [('failure', 'flaky-changed-test: //pkg:t')])
        self.assertEqual(world.records[0]['description'], 'Passed only on retry: case_one')
        self.assertEqual(world.records[0]['target_url'], 'https://buildkite.com/owner/pipeline/builds/1#job')

    def test_a_target_added_to_an_existing_package_is_new(self):
        world = self.world(shell_test(), base=[rule('//pkg:other')])
        self.assertEqual(world.build(t='FLAKY'), 1)
        self.assertIn('it adds this target', world.annotations[-1])

    def test_changed_flaky_test_fails(self):
        grouped = [rule('//pkg:t', srcs=['//pkg:t.sh'], data=['//pkg:files']), source('//pkg:t.sh'),
                   rule('//pkg:files', 'filegroup', srcs=['//pkg:fixture']), source('//pkg:fixture')]
        unit = [rule('//pkg:t', 'rust_test', crate='//pkg:lib'),
                rule('//pkg:lib', 'rust_library', srcs=['//pkg:src/lib.rs']), source('//pkg:src/lib.rs')]
        twin = [rule('//pkg:t', 'twin_test', binary='//pkg:unit'), *unit[1:],
                rule('//pkg:unit', 'rust_test', crate='//pkg:lib')]
        directory = [rule('//pkg:t', data=['//pkg:testdata']), source('//pkg:testdata')]
        for head, changed in ((shell_test(), 'pkg/t.sh'), (grouped, 'pkg/fixture'),
                              (unit, 'pkg/src/lib.rs'), (twin, 'pkg/src/lib.rs'),
                              (directory, 'pkg/testdata/case.txt')):
            world = self.world(head, changed=[changed])
            self.assertEqual(world.build(t='FLAKY'), 1, changed)
            self.assertIn('it changes ' + changed, world.annotations[-1])

    def test_a_build_file_edit_counts_only_when_it_rewrites_the_rule(self):
        base = shell_test(size='small', generator_location='pkg/BUILD.bazel:1', visibility=['//a:b'])
        moved = shell_test(size='small', generator_location='pkg/BUILD.bazel:9', visibility=['//c:d'])
        world = self.world(moved, base=base, changed=['pkg/BUILD.bazel'])
        self.assertEqual(world.build(t='FLAKY'), 0)
        world = self.world(shell_test(size='large'), base=shell_test(size='small'),
                           changed=['pkg/defs.bzl'])
        self.assertEqual(world.build(t='FLAKY'), 1)
        self.assertIn("it changes this target&#x27;s rule", world.annotations[-1])

    def test_unrelated_flaky_test_passes_and_records_nothing(self):
        # A dependency and a tool built from a changed file are not the test's own sources.
        head = shell_test(data=['//pkg:tool'], deps=['//pkg:lib']) + [
            rule('//pkg:tool', 'rust_binary', srcs=['//pkg:tool.rs']), source('//pkg:tool.rs'),
            rule('//pkg:lib', 'sh_library', srcs=['//pkg:lib.sh']), source('//pkg:lib.sh')]
        world = self.world(head, changed=['pkg/tool.rs', 'pkg/lib.sh'])
        self.assertEqual(world.build(t='FLAKY'), 0)
        self.assertEqual((world.records, world.annotations), ([], []))

    def test_cached_replay_of_the_same_commit_stays_red(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        self.assertEqual(world.build(t='FLAKY'), 1)
        # Bazel cached the passing retry, so the rebuild sees nothing flaky.
        self.assertEqual(world.build(t='PASSED'), 1)
        self.assertIn('Passed only on retry: case_one', world.annotations[-1])
        self.assertIn('https://buildkite.com/owner/pipeline/builds/1#job', world.annotations[-1])
        self.assertEqual(len(world.records), 1)
        # A replay that does still say FLAKY is one failure, not two.
        self.assertEqual(world.build(t='FLAKY'), 1)
        self.assertEqual(world.annotations[-1].count('<code>//pkg:t</code>'), 1)

    def test_undeterminable_targets_fail_and_are_decided_by_a_later_build(self):
        for changed, expected, state in (([], 0, 'success'), (['pkg/t.sh'], 1, 'failure')):
            world = self.world(shell_test(), changed=changed)
            world.broken.add('fetch')
            self.assertEqual(world.build(t='FLAKY'), 1)
            self.assertIn('cannot tell whether this pull request adds or changes //pkg:t',
                          world.annotations[-1])
            self.assertEqual(world.records[-1]['state'], 'error')
            # Still unreadable: still red, though the test now reports PASSED.
            self.assertEqual(world.build(t='PASSED'), 1)
            world.broken.clear()
            self.assertEqual(world.build(t='PASSED'), expected)
            self.assertEqual(world.records[-1]['state'], state)
            self.assertEqual(world.build(t='PASSED'), expected)

    def test_missing_records_or_events_fail_closed(self):
        world = self.world(shell_test())
        world.broken.add('gh')
        self.assertEqual(world.build(t='PASSED'), 1)
        self.assertIn('so no test was run', world.annotations[-1])
        bep = world.report_dir / 'events.json'
        self.assertEqual(gate.gate(bep, world.report_dir, str(world.root), PR_BUILD, run=world.run,
                                   sleep=lambda seconds: None, log=lambda message: None), 1)
        self.assertIn('cannot read what earlier builds', world.annotations[-1])
        world.broken.clear()
        bep = world.report_dir / 'events.json'
        for content in (None, '', '{'):
            bep.unlink(missing_ok=True)
            if content is not None:
                bep.write_text(content)
            self.assertEqual(gate.gate(bep, world.report_dir, str(world.root), PR_BUILD,
                                       run=world.run, sleep=lambda seconds: None,
                                       log=lambda message: None), 1, content)

    def test_a_lost_record_keeps_later_builds_of_the_commit_red(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        world.failing_writes = 3  # every attempt at the first build's record
        self.assertEqual(world.build(t='FLAKY'), 1)
        self.assertEqual(world.records, [])
        for _ in range(2):
            self.assertEqual(world.build(t='PASSED'), 1)
            self.assertIn('has not recorded its result: https://buildkite.com/owner/pipeline/builds/1#job',
                          world.annotations[-1])

    def test_a_record_write_is_retried(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        world.failing_writes = 2
        self.assertEqual(world.build(t='FLAKY'), 1)
        self.assertEqual([s['state'] for s in world.records], ['failure'])

    def test_a_killed_armed_job_does_not_poison_its_automatic_retry(self):
        for exit_status in (-1, 143):
            world = self.world(shell_test())
            self.assertEqual(world.arm(dict(PR_BUILD, BUILDKITE_JOB_ID='killed')), 0)
            world.job_results['killed'] = dict(state='finished', exit_status=exit_status,
                                               retry_type='automatic', retried_in_job_uuid='job')
            self.assertEqual(world.build(env=dict(PR_BUILD, BUILDKITE_RETRY_COUNT='1'), t='PASSED'), 0)
            self.assertIn('#killed', world.annotations[-1])
            self.assertEqual(world.annotation_styles[-1], 'warning')
            self.assertEqual(world.build(t='PASSED'), 0)

    def test_infrastructure_fault_allows_a_plain_rebuild(self):
        world = self.world(shell_test())
        self.assertEqual(world.arm(dict(PR_BUILD, BUILDKITE_JOB_ID='killed')), 0)
        world.job_results['killed'] = dict(state='finished', exit_status=-1)
        self.assertEqual(world.build(t='PASSED'), 0)

    def test_interrupted_job_does_not_query_cached_targets(self):
        world = self.world(shell_test())
        self.assertEqual(world.arm(dict(PR_BUILD, BUILDKITE_JOB_ID='killed')), 0)
        world.job_results['killed'] = dict(state='finished', exit_status=-1)
        with patch.object(gate, 'changed_targets',
                          side_effect=AssertionError('cached targets were queried')):
            self.assertEqual(world.build(t='PASSED', cached={'t': dict(cachedLocally=True)}), 0)

    def test_manual_retry_and_unknown_job_cannot_clear_a_failed_write(self):
        for result in (dict(state='finished', exit_status=1, retry_type='automatic',
                            retried_in_job_uuid='job'),
                       dict(state='canceled', exit_status=1),
                       dict(state='finished', exit_status=1, retry_type='manual',
                            retried_in_job_uuid='job'), None):
            world = self.world(shell_test())
            self.assertEqual(world.arm(dict(PR_BUILD, BUILDKITE_JOB_ID='other')), 0)
            if result:
                world.job_results['other'] = result
            self.assertEqual(world.build(env=dict(PR_BUILD, BUILDKITE_RETRY_COUNT='1'), t='PASSED'), 1)
            self.assertIn('has not recorded its result', world.annotations[-1])

    def test_unavailable_job_lookup_fails_closed(self):
        world = self.world(shell_test())
        self.assertEqual(world.arm(dict(PR_BUILD, BUILDKITE_JOB_ID='other')), 0)
        world.broken.add('curl')
        self.assertEqual(world.build(t='PASSED'), 1)
        self.assertIn('lookup failed', world.annotations[-1])

    def test_partial_events_record_flakes_and_allow_infrastructure_recovery(self):
        for flaky in (False, True):
            world = self.world(shell_test(), changed=['pkg/t.sh'])
            self.assertEqual(world.arm(), 0)
            bep = world.report_dir / 'events.json'
            events = [dict(id=dict(testResult=dict(label='//pkg:t')),
                           testResult=dict(status=status)) for status in ('FAILED', 'PASSED')] if flaky else []
            bep.write_text(''.join(json.dumps(event) + '\n' for event in events) + '{"id":')
            self.assertEqual(gate.gate(bep, world.report_dir, str(world.root), PR_BUILD,
                                       run=world.run, sleep=lambda seconds: None,
                                       log=lambda message: None, interrupted=True), 0)
            self.assertEqual(world.build(t='PASSED'), int(flaky))

    def interrupt(self, world, events):
        bep = world.report_dir / 'events.json'
        bep.write_text(''.join(json.dumps(event) + '\n' for event in events))
        return gate.gate(bep, world.report_dir, str(world.root), PR_BUILD, run=world.run,
                         sleep=lambda seconds: None, log=lambda message: None, interrupted=True)

    def test_an_interrupted_run_stores_the_flake_without_git_diffs_or_bazel(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        self.assertEqual(world.arm(), 0)
        run = world.run

        def quick_only(argv, **kwargs):
            self.assertTrue(argv[0] == 'gh' or argv[:2] == ['git', 'rev-parse']
                            or argv[:3] == ['git', 'remote', 'get-url'], argv)
            return run(argv, **kwargs)

        world.run = quick_only
        events = [dict(id=dict(testResult=dict(label='//pkg:t', attempt=attempt)),
                       testResult=dict(status=status))
                  for attempt, status in ((1, 'FAILED'), (2, 'PASSED'))]
        self.assertEqual(self.interrupt(world, events), 0)
        self.assertEqual([s['state'] for s in world.records], ['error'])
        self.assertEqual([s['state'] for s in world.statuses], ['pending', 'error', 'success'])
        world.run = run
        self.assertEqual(world.build(t='PASSED'), 1)
        self.assertEqual(world.records[-1]['state'], 'failure')

    def test_an_interrupted_run_that_cannot_store_the_flake_fails(self):
        world = self.world(shell_test())
        self.assertEqual(world.arm(), 0)
        world.failing_writes = 3
        summary = dict(id=dict(testSummary=dict(label='//pkg:t')),
                       testSummary=dict(overallStatus='FLAKY'))
        self.assertEqual(self.interrupt(world, [summary]), 1)
        self.assertEqual([s['state'] for s in world.statuses], ['pending'])

    def test_one_shard_passing_does_not_make_another_shards_failure_flaky(self):
        results = [dict(id=dict(testResult=dict(label='//pkg:t', run=1, shard=shard, attempt=attempt)),
                        testResult=dict(status=status))
                   for shard, attempt, status in ((1, 1, 'PASSED'), (2, 1, 'FAILED'), (2, 2, 'FAILED'))]
        summary = dict(id=dict(testSummary=dict(label='//pkg:t')),
                       testSummary=dict(overallStatus='FAILED'))
        # With the summary, and when Bazel died before writing it.
        for events in (results + [summary], results):
            world = self.world(shell_test(), changed=['pkg/t.sh'])
            self.assertEqual(world.arm(), 0)
            bep = world.report_dir / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events + [dict(finished={})])))
            self.assertEqual(gate.gate(bep, world.report_dir, str(world.root), PR_BUILD,
                                       run=world.run, sleep=lambda seconds: None,
                                       log=lambda message: None), 0)
            self.assertEqual(world.records, [])

    def test_incomplete_normal_run_fails_but_does_not_poison_the_rebuild(self):
        world = self.world(shell_test())
        self.assertEqual(world.arm(), 0)
        bep = world.report_dir / 'events.json'
        bep.write_text('')
        self.assertEqual(gate.gate(bep, world.report_dir, str(world.root), PR_BUILD,
                                   run=world.run, sleep=lambda seconds: None,
                                   log=lambda message: None), 1)
        self.assertEqual(world.build(t='PASSED'), 0)

    def test_a_generated_file_in_data_does_not_block_classification(self):
        out = ('//pkg:out', dict(type='GENERATED_FILE', generatedFile=dict(name='//pkg:out')))
        head = shell_test(data=['//pkg:out']) + [out]
        world = self.world(head, changed=['other/file'])
        self.assertEqual(world.build(t='FLAKY'), 0)
        self.assertEqual(world.records, [])

    def test_files_removed_from_the_test_count_as_changes(self):
        def grouped(*names):
            labels = ['//pkg:' + name for name in names]
            return shell_test(data=['//pkg:files']) + [
                rule('//pkg:files', 'filegroup', srcs=labels), *map(source, labels)]

        def unit(*names):
            labels = ['//pkg:' + name for name in names]
            return [rule('//pkg:t', 'rust_test', crate='//pkg:lib'),
                    rule('//pkg:lib', 'rust_library', srcs=labels), *map(source, labels)]

        for build in (grouped, unit):
            # Deleted from a glob, then only dropped from the list by a BUILD edit.
            for changed, expected in (('pkg/gone', 'it changes pkg/gone'),
                                      ('pkg/BUILD.bazel', 'files are this test&#x27;s: pkg/gone')):
                world = self.world(build('kept'), base=build('kept', 'gone'), changed=[changed])
                self.assertEqual(world.build(t='FLAKY'), 1, changed)
                self.assertIn(expected, world.annotations[-1])

    def test_first_push_is_gated_before_the_pull_request_exists(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        env = dict(PR_BUILD, BUILDKITE_PULL_REQUEST='false', BUILDKITE_GITHUB_EVENT='push')
        self.assertEqual(world.build(env=env, t='FLAKY'), 1)

    def test_first_push_error_follows_a_cached_commit_to_the_real_base(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        world.sha = 'a' * 40
        first_push = dict(PR_BUILD, BUILDKITE_PULL_REQUEST='false', BUILDKITE_GITHUB_EVENT='push')
        self.assertEqual(world.build(env=first_push, t='FLAKY'), 1)
        self.assertEqual(world.records[-1]['state'], 'error')
        world.history[world.sha] = world.statuses
        world.ancestors = [world.sha]

        # B changes only documentation on top of A, and Bazel serves A's
        # passing retry from cache.
        world.sha = 'b' * 40
        world.statuses = []
        world.changed = ['pkg/t.sh', 'docs/readme.md']
        self.assertEqual(world.build(t='PASSED', cached={'t': dict(cachedLocally=True)}), 1)
        self.assertIn('//pkg:t', world.annotations[-1])
        self.assertEqual(world.records[-1]['state'], 'failure')

        # The same cached replay is fine when the real pull request base
        # already contains the test change, both before and after a pull
        # request exists.
        for pull_request in ('7', 'false'):
            world = self.world(shell_test(), changed=['docs/readme.md'])
            world.sha = 'c' * 40
            world.ancestors = ['a' * 40]
            world.history['a' * 40] = [
                dict(context=gate.CONTEXT_PREFIX + '//pkg:t', state='error',
                     description='Passed only on retry', target_url='https://example.test/a'),
                dict(context=gate.MARKER_CONTEXT, state='success',
                     description='Test results recorded', target_url='https://example.test/a'),
            ]
            env = dict(PR_BUILD, BUILDKITE_PULL_REQUEST=pull_request,
                       BUILDKITE_PULL_REQUEST_BASE_BRANCH='parent')
            self.assertEqual(world.build(env=env, t='PASSED',
                                         cached={'t': dict(cachedLocally=True)}), 0)
            self.assertEqual(world.records[-1]['state'], 'success')

    def test_release_named_pull_request_is_gated(self):
        for branch in ('release-tooling-fix', 'releases-page', 'release-1.2'):
            world = self.world(shell_test(), changed=['pkg/t.sh'])
            self.assertEqual(world.build(env=dict(PR_BUILD, BUILDKITE_BRANCH=branch), t='FLAKY'), 1)

    def test_stacked_first_push_can_be_reclassified_with_its_real_base(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        self.assertEqual(world.build(env=dict(PR_BUILD, BUILDKITE_PULL_REQUEST='false'), t='FLAKY'), 1)
        self.assertEqual(world.records[-1]['state'], 'error')
        world.changed = ['docs/readme.md']
        self.assertEqual(world.build(env=dict(PR_BUILD, BUILDKITE_PULL_REQUEST_BASE_BRANCH='parent'),
                                     t='PASSED'), 0)
        self.assertEqual(world.records[-1]['state'], 'success')

    def test_ancestor_status_scan_skips_commits_without_flake_records(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        ancestor = 'a' * 40
        world.history[ancestor] = [
            dict(context=gate.MARKER_CONTEXT, state='success',
                 description='Test results recorded', target_url='https://example.test/a'),
        ]
        world.ancestors = [ancestor]
        world.sha = 'b' * 40
        self.assertEqual(world.build(t='PASSED', cached={'t': dict(cachedLocally=True)}), 0)
        self.assertNotIn(ancestor, world.status_reads)

    def test_earlier_failure_survives_local_and_remote_cache_hits(self):
        for cache in (dict(cachedLocally=True), dict(executionInfo=dict(cachedRemotely=True))):
            world = self.world(shell_test(), changed=['pkg/t.sh'])
            self.assertEqual(world.build(t='FLAKY'), 1)
            world.history[world.sha] = world.statuses
            world.ancestors = [world.sha]
            world.sha, world.statuses = 'decaf', []
            self.assertEqual(world.build(t='PASSED', cached={'t': cache}), 1)
            self.assertIn('//pkg:t', world.annotations[-1])
            # A real input change executes the test and can clear the historical failure.
            self.assertEqual(world.build(t='PASSED'), 0)
            self.assertEqual(world.build(t='PASSED', cached={'t': cache}), 0)
            world.history[world.sha] = world.statuses
            world.ancestors.insert(0, world.sha)
            world.sha, world.statuses = 'abcdef', []
            self.assertEqual(world.build(t='PASSED', cached={'t': cache}), 0)

    def test_running_job_only_blocks_changed_cached_tests(self):
        for changed, cached, expected in (([], {}, 0), (['pkg/t.sh'], {}, 0),
                                          ([], {'t': dict(cachedLocally=True)}, 0),
                                          (['pkg/t.sh'], {'t': dict(cachedLocally=True)}, 1)):
            world = self.world(shell_test(), changed=changed)
            self.assertEqual(world.arm(dict(PR_BUILD, BUILDKITE_JOB_ID='other')), 0)
            world.job_results['other'] = dict(state='running', exit_status=None)
            self.assertEqual(world.build(t='PASSED', cached=cached), expected)

    def test_failed_unrelated_classification_write_does_not_leave_pending_marker(self):
        world = self.world(shell_test())
        world.broken.add('diff')
        self.assertEqual(world.build(t='FLAKY'), 1)
        world.broken.clear()
        world.failing_writes = 3
        self.assertEqual(world.build(t='PASSED'), 1)
        self.assertEqual(world.statuses[-1]['state'], 'success')
        self.assertEqual(world.statuses[-1]['context'], gate.MARKER_CONTEXT)
        self.assertEqual(world.build(t='PASSED'), 0)

    def test_merge_queue_main_and_release_builds_are_left_alone(self):
        world = self.world(shell_test(), changed=['pkg/t.sh'])
        world.run = lambda *args, **kwargs: self.fail('the gate ran a command')
        for env in (dict(BUILDKITE_PULL_REQUEST='false', BUILDKITE_BRANCH='main'),
                    dict(BUILDKITE_PULL_REQUEST='false', BUILDKITE_BRANCH='release-1.2'),
                    dict(PR_BUILD, BUILDKITE_TAG='v1.2'),
                    dict(PR_BUILD, BUILDKITE_BRANCH='trunk-merge/pr-7/abc'),
                    dict(PR_BUILD, BUILDKITE_BRANCH='gh-readonly-queue/main/pr-7-abc'),
                    dict(PR_BUILD, BUILDKITE_GITHUB_EVENT='merge_group')):
            self.assertEqual(world.build(env=env, t='FLAKY'), 0, env)

    def _run_gate_with_fetch_behavior(self, world, fetch_outcomes):
        """Run the gate on a passing test with scripted `git fetch` outcomes."""
        self.assertEqual(world.arm(), 0)
        bep = world.report_dir / 'events.json'
        events = [
            dict(id=dict(testSummary=dict(label='//pkg:t')),
                 testSummary=dict(overallStatus='PASSED')),
            dict(id=dict(testResult=dict(label='//pkg:t')),
                 testResult=dict(status='PASSED')),
            dict(finished={}),
        ]
        bep.write_text('\n'.join(map(json.dumps, events)))
        (world.report_dir / 'flaky-tests.json').write_text(json.dumps(dict(tests=[])))
        outcomes = list(fetch_outcomes)
        fetch_calls = []
        sleeps = []
        log = []

        def run(argv, **kwargs):
            if argv[:2] == ['git', 'fetch']:
                fetch_calls.append(argv)
                outcome = outcomes.pop(0)
                if outcome == 'timeout':
                    raise subprocess.TimeoutExpired(argv, kwargs.get('timeout'))
                return subprocess.CompletedProcess(argv, outcome, b'', b'network hiccup')
            return world.run(argv, **kwargs)

        rc = gate.gate(bep, world.report_dir, str(world.root), PR_BUILD,
                       run=run, sleep=sleeps.append, log=log.append)
        return rc, fetch_calls, sleeps, [line for line in log if '[git-fetch]' in line]

    def test_fetch_timeout_then_success_passes_gate(self):
        world = self.world(shell_test(), changed=['docs/readme.md'])
        rc, calls, sleeps, markers = self._run_gate_with_fetch_behavior(world, ['timeout', 0])
        self.assertEqual(rc, 0)
        self.assertEqual(len(calls), 2)
        self.assertEqual(sleeps, [gate.decision.FETCH_RETRY_DELAYS_SECS[0]])
        self.assertEqual(len(markers), 2)
        self.assertIn('attempt=1/3', markers[0])
        self.assertIn('outcome=timeout', markers[0])
        self.assertIn('attempt=2/3', markers[1])
        self.assertIn('outcome=ok', markers[1])

    def test_fetch_nonzero_exit_then_success_passes_gate(self):
        world = self.world(shell_test(), changed=['docs/readme.md'])
        rc, calls, sleeps, markers = self._run_gate_with_fetch_behavior(world, [128, 0])
        self.assertEqual(rc, 0)
        self.assertEqual(len(calls), 2)
        self.assertEqual(sleeps, [gate.decision.FETCH_RETRY_DELAYS_SECS[0]])
        self.assertEqual(len(markers), 2)
        self.assertIn('attempt=1/3', markers[0])
        self.assertIn('outcome=exit:128', markers[0])
        self.assertIn('attempt=2/3', markers[1])
        self.assertIn('outcome=ok', markers[1])

    def test_fetch_all_attempts_fail_fails_gate(self):
        world = self.world(shell_test(), changed=['docs/readme.md'])
        rc, calls, sleeps, markers = self._run_gate_with_fetch_behavior(
            world, ['timeout', 'timeout', 'timeout'])
        self.assertEqual(rc, 1)
        self.assertEqual(len(calls), 3)
        self.assertEqual(sleeps, list(gate.decision.FETCH_RETRY_DELAYS_SECS))
        self.assertEqual(len(markers), 3)
        for index, marker in enumerate(markers, 1):
            self.assertIn('attempt=%d/3' % index, marker)
            self.assertIn('outcome=timeout', marker)
        self.assertIn('after 3 attempts', world.annotations[-1])


class ReportTest(unittest.TestCase):
    def test_flaky_attempts_and_publication(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            log = root / 'attempt log.txt'
            log.write_text('failed once')
            xml = root / 'test.xml'
            xml.write_text('<testsuite><testcase classname="suite" name="case">'
                           '<failure/></testcase></testsuite>')
            events = []
            for shard in (1, 2):
                for attempt, status in ((1, 'FAILED'), (2, 'PASSED')):
                    events.append(dict(
                        id=dict(testResult=dict(label='//pkg:flaky',
                                                configuration=dict(id='cfg'),
                                                shard=shard, attempt=attempt)),
                        testResult=dict(status=status, testActionOutput=[
                            dict(name='test.log', uri=log.as_uri()),
                            dict(name='test.xml', uri=xml.as_uri())])))
            for target, status in (('flaky', 'FLAKY'), ('red', 'FAILED'), ('green', 'PASSED')):
                events.append(dict(id=dict(testSummary=dict(label='//pkg:' + target,
                                                            configuration=dict(id='cfg'))),
                                   testSummary=dict(overallStatus=status, totalRunCount=4)))
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))
            with patch.dict(os.environ, BUILDKITE_COMMIT='abc', BUILDKITE_BRANCH='main',
                            BUILDKITE_BUILD_NUMBER='123'):
                report = reporter.collect(bep, root)
            self.assertEqual(report['commit'], 'abc')
            self.assertEqual(report['branch'], 'main')
            self.assertEqual(report['build_number'], '123')
            self.assertEqual(len(report['tests']), 1)
            test = report['tests'][0]
            self.assertEqual(test['target'], '//pkg:flaky')
            self.assertEqual(test['attempt_count'], 4)
            self.assertEqual(test['test_cases'], ['suite.case'])
            self.assertEqual(len(test['attempts']), 4)
            paths = [path for attempt in test['attempts'] for path in attempt['log_paths']]
            self.assertEqual(len(set(paths)), 8)
            for path in paths:
                self.assertTrue((root / path).is_file())
            with patch.object(reporter.subprocess, 'run') as run:
                reporter.publish(report, root)
            self.assertEqual(json.loads((root / 'flaky-tests.json').read_text()), report)
            self.assertEqual(run.call_count, 3)
            annotation = run.call_args.args[0][-1]
            self.assertIn('//pkg:flaky', annotation)
            self.assertIn('suite.case', annotation)
            for path in paths:
                self.assertIn('artifact://' + path, annotation)

    def test_rust_failure_is_named_from_the_failed_attempt_log(self):
        # A Rust test binary writes no XML: Bazel's stand-in names the wrapper
        # script, and only the failed attempt's log names the test that failed.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            xml = root / 'test.xml'
            xml.write_text('<testsuite><testcase name="pkg/flaky_test_wrapper.sh">'
                           '<error message="exited with error code 101"/></testcase></testsuite>')
            failed, passed = root / 'failed.log', root / 'passed.log'
            failed.write_text('test other::case ... ok\n'
                              'test suite::hangs has been running for over 60 seconds\n'
                              'test suite::hangs ... FAILED\n\nfailures:\n    suite::hangs\n')
            passed.write_text('test suite::hangs ... ok\ntest other::case ... ok\n')
            events = [dict(id=dict(testResult=dict(label='//pkg:flaky', attempt=attempt)),
                           testResult=dict(status=status, testActionOutput=[
                               dict(name='test.log', uri=log.as_uri()),
                               dict(name='test.xml', uri=xml.as_uri())]))
                      for attempt, status, log in ((1, 'FAILED', failed), (2, 'PASSED', passed))]
            events.append(dict(id=dict(testSummary=dict(label='//pkg:flaky')),
                               testSummary=dict(overallStatus='FLAKY', totalRunCount=2)))
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))
            report = reporter.collect(bep, root)
            self.assertEqual(report['tests'][0]['test_cases'], ['suite::hangs'])
            printed = io.StringIO()
            with patch.object(reporter.subprocess, 'run') as run, redirect_stdout(printed):
                reporter.publish(report, root)
            # The annotation and the step's own log both name the test.
            self.assertIn('suite::hangs', run.call_args.args[0][-1])
            self.assertNotIn('flaky_test_wrapper.sh', run.call_args.args[0][-1])
            lines = printed.getvalue().splitlines()
            self.assertEqual(lines[0], '+++ [bazel-test] 1 flaky test target: failed, then passed on the retry')
            self.assertIn('  //pkg:flaky (2 attempts)', lines)
            self.assertIn('    suite::hangs', lines)

    def test_failed_log_shared_with_a_non_failed_attempt_is_still_parsed(self):
        # A cached replay can report the failing log under a non-FAILED attempt
        # while summary.failed lists the same log; its names must still count.
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            failed = root / 'failed.log'
            failed.write_text('test suite::hangs ... FAILED\n\nfailures:\n    suite::hangs\n')
            events = [dict(id=dict(testResult=dict(label='//pkg:flaky', attempt=1)),
                           testResult=dict(status='PASSED', cachedLocally=True,
                                           testActionOutput=[dict(name='test.log', uri=failed.as_uri())])),
                      dict(id=dict(testSummary=dict(label='//pkg:flaky')),
                           testSummary=dict(overallStatus='FLAKY', totalRunCount=1,
                                            failed=[dict(name='test.log', uri=failed.as_uri())]))]
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))
            report = reporter.collect(bep, root)
            self.assertEqual(report['tests'][0]['test_cases'], ['suite::hangs'])

    def test_empty_report_uploads_artifact_without_warning(self):
        with tempfile.TemporaryDirectory() as temp:
            printed = io.StringIO()
            with patch.object(reporter.subprocess, 'run') as run, redirect_stdout(printed):
                reporter.publish(dict(tests=[]), Path(temp))
            self.assertEqual(run.call_count, 1)
            self.assertIn('flaky-tests.json', run.call_args.args[0])
            self.assertEqual(printed.getvalue(), '')

    def test_invalid_bep_fails_loudly(self):
        with tempfile.TemporaryDirectory() as temp:
            bep = Path(temp) / 'events.json'
            bep.write_text('{')
            with self.assertRaises(json.JSONDecodeError):
                reporter.collect(bep, Path(temp))

    def test_agent_failure_is_not_suppressed(self):
        with tempfile.TemporaryDirectory() as temp:
            with patch.object(reporter.subprocess, 'run', side_effect=OSError('agent unavailable')):
                with self.assertRaises(OSError):
                    reporter.publish(dict(tests=[]), Path(temp))

    def test_missing_attempt_evidence_fails_loudly(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bep = root / 'events.json'
            summary = dict(id=dict(testSummary=dict(label='//pkg:flaky')),
                           testSummary=dict(overallStatus='FLAKY'))
            bep.write_text(json.dumps(summary))
            with self.assertRaises(ValueError):
                reporter.collect(bep, root)
            result = dict(id=dict(testResult=dict(label='//pkg:flaky')),
                          testResult=dict(status='FAILED', testActionOutput=[
                              dict(name='test.log', uri=(root / 'missing.log').as_uri())]))
            bep.write_text(json.dumps(result) + '\n' + json.dumps(summary))
            with self.assertRaises(FileNotFoundError):
                reporter.collect(bep, root)

    def test_missing_optional_remote_outputs_are_recorded(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            log = root / 'test.log'
            log.write_text('recovered')
            outputs = [dict(name='test.log', uri=log.as_uri()),
                       dict(name='test.outputs__outputs.zip', uri=(root / 'outputs.zip').as_uri())]
            result = dict(id=dict(testResult=dict(label='//pkg:remote')),
                          testResult=dict(status='PASSED', testActionOutput=outputs))
            summary = dict(id=dict(testSummary=dict(label='//pkg:remote')),
                           testSummary=dict(overallStatus='FLAKY'))
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, [result, summary])))
            report = reporter.collect(bep, root)
            attempt = report['tests'][0]['attempts'][0]
            self.assertFalse(report['tests'][0]['replayed'])
            self.assertEqual(attempt['missing_outputs'], [outputs[1]['uri']])
            self.assertEqual((root / attempt['log_paths'][0]).read_text(), 'recovered')
            with patch.object(reporter.subprocess, 'run'):
                reporter.publish(report, root)
            outputs.append(dict(name='test.xml', uri=(root / 'test.xml').as_uri()))
            bep.write_text('\n'.join(map(json.dumps, [result, summary])))
            with self.assertRaises(FileNotFoundError):
                reporter.collect(bep, root)

    def test_cached_replay_and_missing_optional_output(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            passed, failed = root / 'test.log', root / 'failed.log'
            passed.write_text('passed on retry')
            failed_text = 'original failure\ntest suite::cached_flake ... FAILED\n'
            failed.write_text(failed_text)
            events = [dict(id=dict(testResult=dict(label='//pkg:cached')),
                           testResult=dict(status='FLAKY', cachedLocally=True, testActionOutput=[
                               dict(name='test.log', uri=passed.as_uri()),
                               dict(name='outputs.zip', uri=(root / 'absent.zip').as_uri())])),
                      dict(id=dict(testSummary=dict(label='//pkg:cached')),
                           testSummary=dict(overallStatus='FLAKY', totalRunCount=2,
                                            failed=[dict(uri=failed.as_uri())],
                                            passed=[dict(uri=passed.as_uri())]))]
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))
            report = reporter.collect(bep, root)
            test = report['tests'][0]
            self.assertTrue(test['replayed'])
            self.assertEqual(test['attempts'][0]['provenance'], 'local-cache')
            self.assertEqual(test['attempts'][0]['missing_outputs'], [(root / 'absent.zip').as_uri()])
            self.assertEqual(test['test_cases'], ['suite::cached_flake'])
            self.assertEqual(len(test['summary_logs']), 1)
            path = test['summary_logs'][0]['log_paths'][0]
            self.assertEqual((root / path).read_text(), failed_text)
            with patch.object(reporter.subprocess, 'run') as run:
                reporter.publish(report, root)
            annotation = run.call_args.args[0][-1]
            self.assertIn('local cache replay: aggregate FLAKY', annotation)
            self.assertNotIn('attempt 1: FLAKY', annotation)
            self.assertIn('artifact://' + path, annotation)
            self.assertIn('suite::cached_flake', annotation)
            self.assertIn('suite::cached_flake', '\n'.join(reporter.step_log_summary(report)))

    def test_step_status_and_ci_retry_config(self):
        root = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
        self.assertNotIn('--flaky_test_attempts', (root / '.ci.bazelrc').read_text())
        original = (root / '.buildkite/steps/bazel-build-test.sh').read_text()
        self.assertIn('test --flaky_test_attempts=2', original)
        self.assertIn("--remote_download_regex='.*testlogs/.*\\.(log|xml)$'", original)
        # Execute the real control flow with stand-ins for Bazel and the agent.
        # This covers the report running after a failed test and failing closed.
        with tempfile.TemporaryDirectory() as temp:
            folder = Path(temp)
            script = folder / 'step.sh'
            script.write_text(original)
            shutil.copyfile(root / '.buildkite/steps/clippy-manual-targets.sh',
                            folder / 'clippy-manual-targets.sh')
            ci_env = (root / '.buildkite/steps/ci-env.sh').read_text()
            finalizer = ci_env[ci_env.index('_CI_STEP_EXIT_TRAP='):ci_env.index('_ci_remote_on_term()')]
            (folder / 'ci-env.sh').write_text(finalizer + '''
_ci_remote_cleanup_step_watchdog() { :; }
_ci_execlog_print_summary() { :; }
trap 'exit 143' TERM
bazel_verify_only() {
  if [[ "$1" == "test" ]]; then
    if [[ "$TEST_STATUS" == term ]]; then kill -TERM "$$"; fi
    return "$TEST_STATUS"
  fi
}
''')
            (folder / 'report-flaky-tests.py').write_text('''import os, pathlib, sys
pathlib.Path(os.environ['REPORT_MARKER']).touch()
sys.exit(int(os.environ['REPORT_STATUS']))
''')
            (folder / 'upload-failed-test-logs.py').write_text(
                'import os, sys; sys.exit(int(os.environ["UPLOAD_STATUS"]))')
            query_bazel = folder / 'real-bazel'
            query_bazel.write_text('#!/bin/bash\nexit 0\n')
            query_bazel.chmod(0o755)
            (folder / 'flaky_test_gate.py').write_text('''import os, pathlib, sys
if sys.argv[1:] == ['arm']:
    sys.exit(int(os.environ['ARM_STATUS']))
pathlib.Path(os.environ['GATE_MARKER']).touch()
sys.exit(int(os.environ['GATE_STATUS']))
''')
            marker, gate_marker = folder / 'reported', folder / 'gated'
            for test_status, report_status, upload_status, gate_status, expected in (
                    (0, 0, 0, 0, 0), (1, 0, 0, 0, 1), (0, 1, 0, 0, 1), (1, 1, 0, 0, 1),
                    (0, 0, 1, 0, 1), (1, 0, 1, 0, 1), (0, 0, 0, 1, 1), (1, 0, 0, 1, 1)):
                marker.unlink(missing_ok=True)
                gate_marker.unlink(missing_ok=True)
                env = dict(os.environ, TEST_STATUS=str(test_status),
                           REPORT_STATUS=str(report_status), REPORT_MARKER=str(marker),
                           UPLOAD_STATUS=str(upload_status),
                           GATE_STATUS=str(gate_status), GATE_MARKER=str(gate_marker),
                           ARM_STATUS='0', CI_REAL_BAZEL=str(query_bazel))
                result = subprocess.run(['bash', str(script)], env=env, capture_output=True)
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertTrue(marker.exists())
                self.assertTrue(gate_marker.exists())
            # SIGTERM reaches the gate through the real CI finalizer, preserving
            # 143 for an infrastructure retry unless recording itself failed.
            for gate_status, expected in ((0, 143), (1, 1)):
                gate_marker.unlink(missing_ok=True)
                result = subprocess.run(['bash', str(script)],
                                        env=dict(env, TEST_STATUS='term', GATE_STATUS=str(gate_status)),
                                        capture_output=True)
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertTrue(gate_marker.exists())
            # A commit that cannot be marked stops the step before any test.
            marker.unlink()
            result = subprocess.run(['bash', str(script)], env=dict(env, ARM_STATUS='1'),
                                    capture_output=True)
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertFalse(marker.exists())


if __name__ == '__main__':
    unittest.main()
