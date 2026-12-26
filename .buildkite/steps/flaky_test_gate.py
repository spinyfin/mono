#!/usr/bin/env python3
"""Fail a pull request's build when a test it adds or changes passed only on retry.

bazel-build-test retries a failed test once, so a test that fails and then
passes is FLAKY and the test command succeeds. This runs after it in branch
builds only: not main, a merge queue or a tag, and not a release branch push
unless it carries pull request metadata. A pull request from a release-named
branch is gated. It fails the step when a FLAKY target is a test the pull
request adds or changes. A target is changed when, compared with the merge base
with the pull request's base branch (the default branch while there is no pull
request yet):

* a file it lists in `srcs` or `data` changed, directly or through a filegroup
  or alias, or the set of those files differs (one deleted, or dropped from a
  filegroup). A test that runs another target's code (`rust_test(crate = ...)`,
  `twin_test(binary = ...)`) lists that target's `srcs` and `data` too. Other
  dependencies do not count; or
* its own rule differs: the rule class, or any attribute the rule was given,
  after macros ran. So a BUILD or macro edit counts for the targets whose rules
  it rewrites and no others. An edit to a rule's implementation does not count.
  A target the merge base does not have is added.

The failure is recorded as a commit status, because Bazel caches the passing
retry: a rebuild of the same commit reports the test PASSED, not FLAKY. Every
later build of the commit reads those records and fails on them. Later commits
also retain earlier failures when the target is served from cache.

A record that cannot be stored would be lost for good, so `flaky_test_gate.py
arm`, run before the tests, first writes a pending marker for the job. The gate
resolves it only once it has stored everything the test run showed. A build
that finds another job's marker unresolved checks its Buildkite result. An
infrastructure interruption warns and permits recovery; ordinary failures
and unknown job results remain blocking. A gate run by an interrupted step only
stores the flaky targets, for a later build to classify.

Anything this cannot determine fails the step.
"""

import contextlib
import html
import json
import os
import posixpath
import shlex
import shutil
import subprocess
import sys
import time
from pathlib import Path

_STEPS_DIR = str(Path(__file__).resolve().parent)
if _STEPS_DIR not in sys.path:
    sys.path.insert(0, _STEPS_DIR)

import bep_test_events
import mac_app_build_decision as decision
from flaky_gate_interruptions import interrupted_job, warn_interrupted
from github_commit_status import gh_api as _gh, repo_slug, write_commit_status as write_status

CannotDecide = decision.CannotDecide

# One status per target: `failure` is final for the commit; `error` says the
# target was FLAKY but could not be classified, and the next build tries again.
CONTEXT_PREFIX = 'flaky-changed-test: '
# One pending then one success status per job, told apart by the job's URL.
MARKER_CONTEXT = 'flaky-gate-run'
DESCRIPTION_LIMIT = 140
UNCHECKED_SUFFIX = ' (changed-test check failed)'
# Merge-queue branches are never gated, even with pull request metadata.
UNGATED_BRANCH_PREFIXES = ('gh-readonly-queue/', 'trunk-merge/', 'trunk-temp/')

# Attributes naming files of the test itself, and attributes naming the target
# whose compiled code the test runs.
FILE_ATTRIBUTES = ('srcs', 'data')
CODE_ATTRIBUTES = ('crate', 'binary')
GROUP_RULES = ('filegroup', 'alias')
# A rule's output file, as query_targets reports it.
GENERATED = 'generated file'
# Attributes that differ without the target differing.
IGNORED_ATTRIBUTES = ('generator_function', 'generator_location', 'generator_name', 'visibility')

QUERY_TIMEOUT_SECS = 600


def is_branch_build(env):
    """Whether this builds a branch that a pull request proposes to merge.

    BUILDKITE_PULL_REQUEST cannot say: Buildkite builds a new branch's first
    push before its pull request exists, and that build reports the required
    check on the pull request all the same.
    """
    branch = env.get('BUILDKITE_BRANCH', '')
    return (env.get('BUILDKITE_GITHUB_EVENT') != 'merge_group'
            and not env.get('BUILDKITE_TAG')
            and not branch.startswith(UNGATED_BRANCH_PREFIXES)
            and (env.get('BUILDKITE_PULL_REQUEST', '').isdigit()
                 or (not branch.startswith('release')
                     and branch != (env.get('BUILDKITE_PIPELINE_DEFAULT_BRANCH') or 'main'))))


def flaky_targets(bep):
    """The labels Bazel marked FLAKY in this test run, and whether it finished."""
    try:
        events = bep_test_events.load_test_events(bep, allow_partial=True)
    except (OSError, ValueError, KeyError) as error:
        raise CannotDecide('cannot read the test events: %s' % error)
    flaky = {label for (label, _), summary in events.summaries.items()
             if summary.get('overallStatus') == 'FLAKY'}
    # The summary can be missing if Bazel died just after caching the retry.
    # Only the attempts of one shard of one run are retries of each other.
    retries = {}
    for key, attempts in events.results.items():
        if key in events.summaries:
            continue
        for event in attempts:
            attempt = event['id']['testResult']
            retries.setdefault((key, attempt.get('run'), attempt.get('shard')), set()).add(
                event['testResult'].get('status'))
    for ((label, _), _, _), statuses in retries.items():
        if 'FLAKY' in statuses or ('PASSED' in statuses and statuses - {'PASSED'}):
            flaky.add(label)
    return sorted(flaky), events.finished


# --- The records kept on the commit -----------------------------------------


def read_records(slug, sha, run, sleep):
    """What earlier jobs left on `sha`.

    Returns ({target: status}: any failure, else the newest status) and the
    URLs of the jobs whose marker is still pending.
    """
    output = _gh(run, ['--paginate', 'repos/%s/%s/commits/%s/statuses?per_page=100' % (slug + (sha,)),
                       '--jq', '.[] | select(.context == "%s" or (.context | startswith("%s"))) | @json'
                       % (MARKER_CONTEXT, CONTEXT_PREFIX)], sleep)
    records, markers = {}, {}
    for line in output.splitlines():  # newest first
        status = json.loads(line)
        if status['context'] == MARKER_CONTEXT:
            markers.setdefault(status.get('target_url', ''), status['state'])
            continue
        target = status['context'][len(CONTEXT_PREFIX):]
        if target not in records or status['state'] == 'failure':
            records[target] = status
    return records, sorted(url for url, state in markers.items() if state == 'pending')


def commits_with_flake_records(slug, shas, run, sleep):
    """Which of `shas` have a flaky-target commit status.

    One GraphQL call covers a page of commits, avoiding one paginated REST
    call per ancestor. Those commits are then read with `read_records`, which
    keeps every status written to the commit; a combined status view may keep
    only the newest status for a context.
    """
    found = set()
    shas = list(dict.fromkeys(shas))
    for start in range(0, len(shas), 50):
        chunk = shas[start:start + 50]
        declarations = []
        aliases = []
        arguments = ['graphql', '-f', '', '-F', 'owner=' + slug[0], '-F', 'name=' + slug[1]]
        for index, sha in enumerate(chunk):
            variable = 'oid%d' % index
            declarations.append('$%s: GitObjectID!' % variable)
            aliases.append('''c%d: object(oid: $%s) {
      ... on Commit {
        status { contexts { context } }
      }
    }''' % (index, variable))
            arguments += ['-F', '%s=%s' % (variable, sha)]
        query = '''query($owner: String!, $name: String!, %s) {
  repository(owner: $owner, name: $name) {
    %s
  }
}''' % (', '.join(declarations), '\n    '.join(aliases))
        arguments[2] = 'query=' + query
        output = _gh(run, arguments, sleep)
        try:
            payload = json.loads(output)
        except ValueError as error:
            raise CannotDecide('GitHub status query is not JSON: %s' % error)
        if not isinstance(payload, dict) or payload.get('errors'):
            raise CannotDecide('GitHub status query failed: %s' % (payload,))
        repository = (payload.get('data') or {}).get('repository')
        if not isinstance(repository, dict):
            raise CannotDecide('GitHub status query has no repository: %r' % (payload,))
        for index, sha in enumerate(chunk):
            commit = repository.get('c%d' % index)
            if not isinstance(commit, dict):
                raise CannotDecide('GitHub status query did not return commit %s' % sha)
            status = commit.get('status')
            if status is None:
                continue
            contexts = status.get('contexts') if isinstance(status, dict) else None
            if not isinstance(contexts, list):
                raise CannotDecide('GitHub status query has no contexts for %s' % sha)
            if any(isinstance(context, dict)
                   and str(context.get('context', '')).startswith(CONTEXT_PREFIX)
                   for context in contexts):
                found.add(sha)
    return found


# --- Whether the pull request changes a target ------------------------------


def query_targets(workspace, expressions):
    """{label: rule, None for a source file, or GENERATED} for `set(expressions)`."""
    output = workspace.query('set(%s)' % ' '.join('"%s"' % e for e in expressions),
                             '--output=streamed_jsonproto')
    targets = {}
    for line in output.splitlines():
        entry = json.loads(line)
        if entry['type'] == 'RULE':
            targets[entry['rule']['name']] = entry['rule']
        elif entry['type'] == 'SOURCE_FILE':
            targets[entry['sourceFile']['name']] = None
        elif entry['type'] == 'GENERATED_FILE':
            targets[entry['generatedFile']['name']] = GENERATED
    return targets


def _labels(attribute):
    values = attribute.get('stringListValue') or [attribute.get('stringValue')]
    return [value for value in values if value and value.startswith('//')]


def own_sources_many(workspace, targets):
    """{target: (its rule, its own source files)} for all of `targets` at once.

    One Bazel query per dependency depth covers every target, rather than one
    per target per depth.
    """
    targets = list(dict.fromkeys(targets))
    states = {target: dict(rule=None, files=set(), pending={(target, True)}, seen=set())
              for target in targets}
    active = set(targets)
    while active:
        labels = sorted({label for target in active for label, _ in states[target]['pending']})
        found_targets = {}
        for start in range(0, len(labels), 500):
            found_targets.update(query_targets(workspace, labels[start:start + 500]))
        following_active = set()
        for target in sorted(active):
            state = states[target]
            pending = state['pending']
            state['seen'] |= pending
            following = set()
            for label, is_code in pending:
                if label not in found_targets:
                    raise CannotDecide('bazel query did not report %s' % label)
                found = found_targets[label]
                if found is None:
                    state['files'].add(label)
                    continue
                if found == GENERATED:
                    continue
                if label == target:
                    state['rule'] = found
                if not is_code and found['ruleClass'] not in GROUP_RULES:
                    continue
                for attribute in found.get('attribute', []):
                    name = attribute['name']
                    if name in FILE_ATTRIBUTES:
                        following.update((value, False) for value in _labels(attribute))
                    elif name in CODE_ATTRIBUTES:
                        following.update((value, True) for value in _labels(attribute))
                    elif name == 'actual' and found['ruleClass'] == 'alias':
                        following.update((value, is_code) for value in _labels(attribute))
            state['pending'] = following - state['seen']
            if state['pending']:
                following_active.add(target)
            elif state['rule'] is None:
                raise CannotDecide('%s is not a rule' % target)
        active = following_active
    return {target: (state['rule'], state['files']) for target, state in states.items()}


def own_sources(workspace, target):
    """The rule of `target` in `workspace` and the source files that are its own."""
    return own_sources_many(workspace, [target])[target]


def rule_definition(rule):
    """What makes two versions of a rule the same target."""
    attributes = {}
    for attribute in rule.get('attribute', []):
        name = attribute['name']
        if (attribute.get('explicitlySpecified') and not name.startswith(('$', ':'))
                and name not in IGNORED_ATTRIBUTES):
            attributes[name] = {key: value for key, value in attribute.items()
                                if key not in ('explicitlySpecified', 'nodep')}
    return rule['ruleClass'], attributes


@contextlib.contextmanager
def base_checkout(workspace, sha, bazel):
    """A checkout of `sha` beside the build's own, so Bazel can load it."""
    # A fixed path, so a later build on this agent reuses its output base.
    path = workspace.root.rstrip(os.sep) + '-flaky-base'
    shutil.rmtree(path, ignore_errors=True)
    workspace.git('worktree', 'prune')
    workspace.git('worktree', 'add', '--force', '--detach', path, sha)
    try:
        yield decision.Workspace(path, bazel=bazel, run=workspace.run,
                                 query_timeout=workspace.query_timeout, log=workspace.log)
    finally:
        workspace.run(bazel + ['shutdown'], cwd=path, check=False)
        shutil.rmtree(path, ignore_errors=True)
        workspace.git('worktree', 'prune')


def changed_targets(workspace, base_branch, targets, base_bazel, base_changes=None,
                    first_only=False):
    """{target: why the pull request adds or changes it}, omitting the others.

    `base_changes` is a previous `decision.changed_files()` result to reuse. With
    `first_only`, stop as soon as one changed target is known.
    """
    base, changes = base_changes or decision.changed_files(workspace, base_branch)
    changed_paths = sorted(change.path for change in changes)

    def touched(files):
        return [path for path in changed_paths
                if any(decision.under(path, decision.label_path(label)) for label in files)]

    def changes_reason(paths):
        return 'it changes %s' % ', '.join(paths[:3])

    reasons, unmatched = {}, {}
    sources = own_sources_many(workspace, targets)
    for target in targets:
        rule, files = sources[target]
        paths = touched(files)
        if paths:
            reasons[target] = changes_reason(paths)
            if first_only:
                return reasons
        else:
            unmatched[target] = (rule, files)
    if not unmatched:
        return reasons
    # The head graph no longer names a file the pull request deleted or
    # dropped, so the rest are compared with the merge base.
    with base_checkout(workspace, base, base_bazel) as at_base:
        packages = {decision.label_package(target) for target in unmatched}
        existing = sorted(
            package for package in packages
            if any(at_base.is_file(posixpath.join(package, name)) for name in decision.BUILD_FILE_NAMES))
        before = query_targets(at_base, ['//%s:*' % package for package in existing]) if existing else {}
        base_targets = [target for target in unmatched if isinstance(before.get(target), dict)]
        base_sources = own_sources_many(at_base, base_targets)
        for target, (rule, files) in unmatched.items():
            if not isinstance(before.get(target), dict):
                reasons[target] = 'it adds this target'
                if first_only:
                    return reasons
                continue
            _, base_files = base_sources[target]
            differing = sorted(decision.label_path(label) for label in files ^ base_files)
            base_touched = touched(base_files)
            if base_touched:
                reasons[target] = changes_reason(base_touched)
            elif differing:
                reasons[target] = "it changes which files are this test's: %s" % ', '.join(differing[:3])
            elif rule_definition(before[target]) != rule_definition(rule):
                reasons[target] = "it changes this target's rule"
            if first_only and target in reasons:
                return reasons
    return reasons


def base_startup_flags(flags, root):
    """The startup flags for a Bazel run outside `root`, which holds the rc files they name."""
    return ['--bazelrc=' + os.path.join(root, flag[len('--bazelrc='):])
            if flag.startswith('--bazelrc=') else flag for flag in flags]


# --- Reporting ----------------------------------------------------------------


def flaky_details(report_dir, target):
    """The failing cases and first failed attempts' logs from the flaky report."""
    try:
        report = json.loads((report_dir / 'flaky-tests.json').read_text())
    except (OSError, ValueError):
        return [], []
    cases, logs = set(), []
    for test in report['tests']:
        if test['target'] != target:
            continue
        cases.update(test['test_cases'])
        failed = [a['log_paths'] for a in test['attempts'] if a['status'] == 'FAILED']
        failed += [s['log_paths'] for s in test['summary_logs'] if s['status'] == 'FAILED']
        found = [path for paths in failed for path in paths if path.endswith('.log')]
        logs.extend(found[:1])
    return sorted(cases), logs


def publish_failure(failures, problems, sha, run, env, log):
    """Say what failed in the step's log and in an error annotation."""
    lines = ['+++ [flaky-gate] failed']
    markdown = []
    if failures:
        title = 'A test this pull request adds or changes passed only on retry'
        advice = ('It failed, then passed on the retry. Fix the test or the code it tests; '
                  'another run will not clear this. The result is recorded against commit %s, '
                  'so rebuilding that commit stays red.' % sha[:12])
        lines += ['  %s.' % title, '  ' + advice]
        markdown += ['### ' + title, '', advice, '']
        for failure in failures:
            lines.append('  %s: %s' % (failure['target'], failure['why']))
            markdown.append('- <code>%s</code>: %s' % (html.escape(failure['target']), html.escape(failure['why'])))
            for case in failure['cases']:
                lines.append('    failing case: ' + case)
                markdown.append('  - Failing case: <code>%s</code>' % html.escape(case))
            for path in failure['logs']:
                lines.append("    first attempt's log: " + path)
                markdown.append('  - <a href="artifact://%s">First attempt\'s log</a>' % html.escape(path))
            if failure['url']:
                lines.append('    recorded by: ' + failure['url'])
                markdown.append('  - <a href="%s">The build that saw it fail</a>' % html.escape(failure['url']))
    for problem in problems:
        lines.append('  error: ' + problem)
        markdown += ['', '**Error:** ' + html.escape(problem)]
    log('\n'.join(lines))
    try:
        run(['buildkite-agent', 'annotate', '--style', 'error', '--context',
             'bazel-flaky-gate-' + env.get('BUILDKITE_JOB_ID', 'step'), '\n'.join(markdown)], check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        log('[flaky-gate] could not annotate the build: %s' % error)


# --- The gate -----------------------------------------------------------------


def record_interrupted(bep, report_dir, slug, sha, job_url, env, run, sleep, log):
    """Store this run's flaky targets, unclassified, before the job is killed.

    A cancelled job has only seconds left, too few for git or Bazel, so a later
    build of the commit classifies these records.
    """
    try:
        flaky, _ = flaky_targets(bep)
    except CannotDecide as error:
        flaky = []
        log('[flaky-gate] interrupted before readable test events: %s' % error)
    problems = []
    for target in flaky:
        cases, _ = flaky_details(report_dir, target)
        summary = 'Passed only on retry' + (': ' + ', '.join(cases) if cases else '')
        try:
            write_status(slug, sha, CONTEXT_PREFIX + target, 'error', summary, job_url, run, sleep)
        except CannotDecide as error:
            problems.append('could not record %s on the commit; later builds of it will fail: %s'
                            % (target, error))
    if not problems:
        try:
            write_status(slug, sha, MARKER_CONTEXT, 'success', 'Test results recorded', job_url, run, sleep)
        except CannotDecide as error:
            problems.append('could not mark this job as recorded: %s' % error)
    if not problems:
        log('[flaky-gate] interrupted: stored %d flaky targets for a later build to classify' % len(flaky))
        return 0
    publish_failure([], problems, sha, run, env, log)
    return 1


def _workspace(root, env, run, log, sleep=time.sleep):
    startup = shlex.split(env.get('CI_BAZEL_STARTUP_FLAGS', ''))
    return startup, decision.Workspace(root, bazel=['bazel'] + startup, run=run,
                                       query_timeout=QUERY_TIMEOUT_SECS, log=log, sleep=sleep)


def _commit(workspace, env):
    """The GitHub repository and commit whose statuses hold the records."""
    sha = workspace.git('rev-parse', 'HEAD').decode('ascii').strip()
    return repo_slug(env, lambda: workspace.git('remote', 'get-url', 'origin').decode().strip()), sha


def _job_url(env):
    return '%s#%s' % (env.get('BUILDKITE_BUILD_URL', ''), env.get('BUILDKITE_JOB_ID', ''))


def arm(root, env, run=subprocess.run, sleep=time.sleep,
        log=lambda message: print(message, flush=True)):
    """Before the tests, mark the commit as having results not yet recorded.

    Failing here stops the step before any test can run, and so before Bazel
    can cache a passing retry that nothing would record.
    """
    if not is_branch_build(env):
        return 0
    _, workspace = _workspace(root, env, run, log, sleep=sleep)
    try:
        slug, sha = _commit(workspace, env)
        write_status(slug, sha, MARKER_CONTEXT, 'pending', 'Tests running; results not yet recorded',
                     _job_url(env), run, sleep)
    except CannotDecide as error:
        publish_failure([], ['cannot write a commit status, so no test was run: %s' % error],
                        env.get('BUILDKITE_COMMIT', ''), run, env, log)
        return 1
    return 0


def gate(bep, report_dir, root, env, run=subprocess.run, sleep=time.sleep,
         log=lambda message: print(message, flush=True), interrupted=False):
    """Return the step's exit status: 0 to leave it as it is, 1 to fail it."""
    if not is_branch_build(env):
        log('[flaky-gate] main, merge-queue, release or tag build: retried tests do not fail this step')
        return 0
    startup, workspace = _workspace(root, env, run, log, sleep=sleep)
    problems = []
    try:
        slug, sha = _commit(workspace, env)
    except CannotDecide as error:
        publish_failure([], [str(error)], env.get('BUILDKITE_COMMIT', ''), run, env, log)
        return 1
    job_url = _job_url(env)
    if interrupted:
        return record_interrupted(bep, report_dir, slug, sha, job_url, env, run, sleep, log)

    records, unresolved = {}, []
    try:
        records, unresolved = read_records(slug, sha, run, sleep)
    except (CannotDecide, ValueError, KeyError) as error:
        problems.append('cannot read what earlier builds of this commit recorded: %s' % error)
    # Whether something this run's tests showed did not reach the commit.
    lost = False
    flaky = []
    try:
        flaky, finished = flaky_targets(bep)
        if not finished:
            problems.append('the test events are incomplete: %s' % bep)
    except CannotDecide as error:
        problems.append(str(error))

    cached = set()
    base_branch = (env.get('BUILDKITE_PULL_REQUEST_BASE_BRANCH')
                   or env.get('BUILDKITE_PIPELINE_DEFAULT_BRANCH') or 'main')
    base_snapshot = None

    def current_changes():
        nonlocal base_snapshot
        if base_snapshot is None:
            base_snapshot = decision.changed_files(workspace, base_branch)
        return base_snapshot

    cached_changes = {}
    cached_changes_checked = False
    try:
        events = bep_test_events.load_test_events(bep, allow_partial=True)
        cached = {label for (label, _), attempts in events.results.items()
                  if any(bep_test_events.is_cached(event['testResult']) for event in attempts)}
        executed_passes = {label for (label, config), summary in events.summaries.items()
                           if summary.get('overallStatus') == 'PASSED' and label not in cached
                           and events.results.get((label, config))}
        if cached or executed_passes:
            base, _ = current_changes()
            ancestors = [ancestor for ancestor in
                         workspace.git('rev-list', '--topo-order', base + '..HEAD').decode().splitlines()
                         if ancestor != sha]
            try:
                with_records = commits_with_flake_records(slug, ancestors, run, sleep)
            except (CannotDecide, ValueError, KeyError) as error:
                # Batching is an optimisation. If GraphQL cannot answer, the
                # per-commit status reads below remain authoritative.
                log('[flaky-gate] cannot batch ancestor status reads: %s' % error)
                with_records = set(ancestors)
            # A record on this commit is newer than any ancestor's, including
            # an error awaiting classification. Do not replace it with an
            # older commit's status.
            decided = set(records)
            for ancestor in ancestors:
                if ancestor not in with_records:
                    continue
                earlier, _ = read_records(slug, ancestor, run, sleep)
                for target, status in earlier.items():
                    state = status['state']
                    if target in decided or state not in ('failure', 'success', 'error'):
                        continue
                    decided.add(target)
                    if state == 'success':
                        continue
                    if target in cached:
                        # `error` is an unclassified first-push flake. Carry
                        # it into the pending set so the real pull request
                        # base can decide whether this target belongs here.
                        records[target] = status
                    elif target in executed_passes:
                        write_status(slug, sha, CONTEXT_PREFIX + target, 'success',
                                     'Passed after executing again', job_url, run, sleep)
    except (CannotDecide, OSError, ValueError, KeyError) as error:
        problems.append('cannot check cached test history: %s' % error)

    for other in unresolved:
        if other == job_url:
            continue
        try:
            interrupted_result = interrupted_job(other, job_url, run)
            if interrupted_result is None:
                if cached and not cached_changes_checked:
                    cached_changes_checked = True
                    try:
                        cached_changes = changed_targets(
                            workspace, base_branch, sorted(cached),
                            ['bazel'] + base_startup_flags(startup, root),
                            base_changes=current_changes(), first_only=True)
                    except (CannotDecide, OSError, ValueError, KeyError) as error:
                        problems.append('cannot check cached test history: %s' % error)
                if not cached_changes:
                    log('[flaky-gate] warning: another job is still running: ' + other)
                    continue
            elif interrupted_result:
                warn_interrupted(other, env, run, log)
                write_status(slug, sha, MARKER_CONTEXT, 'success',
                             'Infrastructure interruption; warning reported', other, run, sleep)
                continue
        except CannotDecide as error:
            problems.append(str(error))
        problems.append('another job ran tests on this commit and has not recorded its result: %s. '
                        'If it is still running, rebuild once it finishes. An ordinary failed '
                        'record write requires a new commit.' % other)

    failures = [{'target': target, 'why': record.get('description', ''), 'cases': [], 'logs': [],
                 'url': record.get('target_url', '')}
                for target, record in sorted(records.items()) if record['state'] == 'failure']
    recorded = {failure['target'] for failure in failures}
    unclassified = {target for target, record in records.items() if record['state'] == 'error'}
    pending = sorted((set(flaky) | unclassified) - recorded)
    # A target recorded earlier and FLAKY again still gets this run's cases and logs.
    for failure in failures:
        if failure['target'] in flaky:
            failure['cases'], failure['logs'] = flaky_details(report_dir, failure['target'])

    reasons, undetermined = {}, None
    if pending:
        try:
            reasons = changed_targets(workspace, base_branch, pending,
                                      ['bazel'] + base_startup_flags(startup, root),
                                      base_changes=current_changes())
        except (CannotDecide, OSError, ValueError, KeyError) as error:
            undetermined = str(error)
            problems.append('cannot tell whether this pull request adds or changes %s, which '
                            'passed only on retry: %s' % (', '.join(pending), undetermined))

    def record(target, state, description, url):
        nonlocal lost
        try:
            write_status(slug, sha, CONTEXT_PREFIX + target, state, description, url, run, sleep)
        except CannotDecide as error:
            lost |= state != 'success'
            consequence = ('classification will be retried' if state == 'success'
                           else 'later builds of it will fail')
            problems.append('could not record %s on the commit; %s: %s'
                            % (target, consequence, error))

    for target in pending:
        cases, logs = flaky_details(report_dir, target)
        summary = 'Passed only on retry' + (': ' + ', '.join(cases) if cases else '')
        url, earlier_url = job_url, ''
        if target not in flaky:
            # Only an earlier build saw it fail, so keep that record's cases and link.
            summary = records[target].get('description', '').replace(UNCHECKED_SUFFIX, '') or summary
            url = earlier_url = records[target].get('target_url') or job_url
        if undetermined is not None:
            record(target, 'error',
                   summary[:DESCRIPTION_LIMIT - len(UNCHECKED_SUFFIX)] + UNCHECKED_SUFFIX, url)
        elif target in reasons:
            record(target, 'failure' if env.get('BUILDKITE_PULL_REQUEST', '').isdigit() else 'error',
                   summary, url)
            failures.append({'target': target, 'why': reasons[target], 'cases': cases,
                             'logs': logs, 'url': earlier_url})
        else:
            log('[flaky-gate] %s is flaky, but this pull request does not add or change it' % target)
            if target in unclassified:
                record(target, 'success', 'Not a test this pull request adds or changes', url)

    if not lost:
        try:
            write_status(slug, sha, MARKER_CONTEXT, 'success', 'Test results recorded', job_url, run, sleep)
        except CannotDecide as error:
            problems.append('could not mark this job as recorded; later builds of the commit will '
                            'fail: %s' % error)

    if not failures and not problems:
        log('[flaky-gate] ok: no test this pull request adds or changes passed only on retry')
        return 0
    publish_failure(failures, problems, sha, run, env, log)
    return 1


if __name__ == '__main__':
    if sys.argv[1:] == ['arm']:
        sys.exit(arm(os.getcwd(), os.environ))
    interrupted = sys.argv[1:2] == ['--interrupted']
    arguments = sys.argv[2:] if interrupted else sys.argv[1:]
    sys.exit(gate(Path(arguments[0]), Path(arguments[1]), os.getcwd(), os.environ,
                  interrupted=interrupted))
