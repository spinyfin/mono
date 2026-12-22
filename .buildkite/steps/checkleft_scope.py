#!/usr/bin/env python3
"""Detect whether a change touches any CHECKS.yaml or CHECKS.toml config file.

Matches checkleft's scenario classification and base selection
(tools/checkleft/src/change_detection/base.rs, default_branch.rs,
merge_queue.rs, and scenario.rs) so PR, merge_group, Buildkite merge queue,
push, and local runs inspect the same changed paths — including additions,
edits, renames, deletions, and type changes at root or any subdirectory depth.

Outputs one line per affected CHECKS config entry to stdout when at least one
config file changed (empty stdout means fast path: no config file changed).
Diagnostics go to stderr. Exits non-zero with an explicit error on stderr
whenever scope cannot be resolved.
"""

import json
import os
import posixpath
import subprocess
import sys

CHECKS_CONFIG_NAMES = ('CHECKS.yaml', 'CHECKS.toml')
MERGE_QUEUE_PREFIX = 'gh-readonly-queue/'
DEFAULT_BRANCH_CANDIDATES = ('origin/main', 'origin/master', 'main', 'master')
GIT_TIMEOUT_SECS = 60


class ScopeError(Exception):
    """The changed file set could not be resolved reliably."""


def _nonempty(env, key):
    value = env.get(key)
    return value if value else None


def _flag(env, key):
    return env.get(key) in ('true', '1')


def is_checks_config_path(path):
    return posixpath.basename(path) in CHECKS_CONFIG_NAMES


def is_merge_queue_branch(branch):
    return branch.startswith(MERGE_QUEUE_PREFIX)


def target_from_queue_branch(branch):
    if not is_merge_queue_branch(branch):
        return None
    rest = branch[len(MERGE_QUEUE_PREFIX):]
    if '/' not in rest:
        return None
    target, _ = rest.rsplit('/', 1)
    return target if target else None


def branch_from_github_ref(github_ref):
    if not github_ref or not github_ref.startswith('refs/heads/'):
        return None
    branch = github_ref[len('refs/heads/'):]
    return branch if branch else None


def read_github_event_payload(env, required=False):
    path = _nonempty(env, 'GITHUB_EVENT_PATH')
    if not path:
        return None
    try:
        with open(path, encoding='utf-8') as handle:
            data = json.load(handle)
    except (OSError, ValueError) as error:
        if required:
            raise ScopeError('cannot read GITHUB_EVENT_PATH %s: %s' % (path, error))
        return None
    if not isinstance(data, dict):
        if required:
            raise ScopeError('GITHUB_EVENT_PATH %s must contain a JSON object' % path)
        return None
    return data


def _short_branch_from_remote_ref(symbolic_ref):
    value = symbolic_ref.strip()
    if value.startswith('refs/remotes/origin/'):
        value = value[len('refs/remotes/origin/'):]
    elif value.startswith('refs/heads/'):
        value = value[len('refs/heads/'):]
    value = value.strip()
    return value if value else None


class Git:
    """Thin wrapper around git invocations; tests may substitute a fake."""

    def __init__(self, root, run=subprocess.run, timeout=GIT_TIMEOUT_SECS):
        self.root = root
        self.run = run
        self.timeout = timeout

    def _exec(self, args):
        argv = ['git'] + list(args)
        try:
            return self.run(
                argv,
                cwd=self.root,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=self.timeout,
            )
        except subprocess.TimeoutExpired:
            raise ScopeError('git %s timed out after %ss' % (args[0], self.timeout))
        except OSError as error:
            raise ScopeError('git %s could not be started: %s' % (args[0], error))

    def output(self, *args, what=None):
        result = self._exec(args)
        if result.returncode != 0:
            stderr = result.stderr.decode('utf-8', 'replace').strip()
            detail = ': %s' % stderr if stderr else ''
            raise ScopeError('%s failed (exit %s)%s' % (what or ('git ' + args[0]), result.returncode, detail))
        return result.stdout

    def try_output(self, *args):
        result = self._exec(args)
        if result.returncode != 0:
            return None
        value = result.stdout.decode('utf-8', 'replace').strip()
        return value if value else None

    def ref_exists(self, refname):
        return self._exec(['rev-parse', '--verify', '--quiet', refname]).returncode == 0

    def commit_exists(self, rev):
        return self._exec(['rev-parse', '--verify', '--quiet', rev + '^{commit}']).returncode == 0

    def resolve_symbolic_ref(self, refname):
        return self.try_output('symbolic-ref', '--quiet', refname)

    def resolve(self, rev):
        return self.try_output('rev-parse', '--verify', '--quiet', rev)

    def merge_base(self, base_ref):
        return self.try_output('merge-base', base_ref, 'HEAD')


def resolve_default_branch(env, git):
    explicit = _nonempty(env, 'BUILDKITE_PIPELINE_DEFAULT_BRANCH')
    if explicit:
        return explicit

    bk_branch = _nonempty(env, 'BUILDKITE_BRANCH')
    if bk_branch:
        target = target_from_queue_branch(bk_branch)
        if target:
            return target

    if _flag(env, 'GITHUB_ACTIONS'):
        payload = read_github_event_payload(env, required=False)
        if payload:
            repo = payload.get('repository')
            if isinstance(repo, dict):
                default_branch = repo.get('default_branch')
                if isinstance(default_branch, str) and default_branch:
                    return default_branch

    symbolic = git.resolve_symbolic_ref('refs/remotes/origin/HEAD')
    if symbolic:
        short = _short_branch_from_remote_ref(symbolic)
        if short:
            return short

    for candidate in DEFAULT_BRANCH_CANDIDATES:
        if git.ref_exists(candidate):
            return candidate[len('origin/'):] if candidate.startswith('origin/') else candidate

    return 'main'


def classify(env, default_branch):
    event_name = _nonempty(env, 'GITHUB_EVENT_NAME')
    bk_flag = _flag(env, 'BUILDKITE')
    bk_pr = _nonempty(env, 'BUILDKITE_PULL_REQUEST')
    bk_branch = _nonempty(env, 'BUILDKITE_BRANCH')

    if event_name == 'merge_group':
        return ('merge_group', None)

    if bk_branch and is_merge_queue_branch(bk_branch):
        return ('merge_queue_bk', None)

    if event_name == 'pull_request':
        base_branch = _nonempty(env, 'GITHUB_BASE_REF') or default_branch
        return ('pull_request', base_branch)

    if bk_flag and bk_pr and bk_pr != 'false':
        base_branch = _nonempty(env, 'BUILDKITE_PULL_REQUEST_BASE_BRANCH') or default_branch
        return ('pull_request', base_branch)

    if event_name == 'push':
        branch = branch_from_github_ref(_nonempty(env, 'GITHUB_REF')) or default_branch
        if branch == default_branch:
            return ('push_to_default', None)
        return ('push_to_branch', default_branch)

    if bk_flag and bk_pr == 'false':
        branch = bk_branch or default_branch
        if branch == default_branch:
            return ('push_to_default', None)
        return ('push_to_branch', default_branch)

    return ('local', default_branch)


def _prefer_remote_ref(git, branch):
    remote_ref = 'origin/' + branch
    return remote_ref if git.ref_exists(remote_ref) else branch


def select_base(scenario, base_branch, env, git):
    """Return (base_sha, include_working_tree) or raise ScopeError."""
    if scenario == 'merge_group':
        payload = read_github_event_payload(env, required=True)
        base_sha = None
        if payload:
            mg = payload.get('merge_group')
            if isinstance(mg, dict):
                candidate = mg.get('base_sha')
                if isinstance(candidate, str) and candidate:
                    base_sha = candidate
        if base_sha:
            if not git.commit_exists(base_sha):
                raise ScopeError('merge_group.base_sha %s is not reachable in this checkout' % base_sha)
            return (base_sha, False)
        parent = git.resolve('HEAD^1')
        if not parent:
            raise ScopeError('cannot resolve HEAD^1 for merge_group')
        return (parent, False)

    if scenario == 'merge_queue_bk':
        # Merge queue uses HEAD^1 unconditionally (2-dot), matching checkleft.
        parent = git.resolve('HEAD^1')
        if not parent:
            raise ScopeError('cannot resolve HEAD^1 for Buildkite merge queue')
        return (parent, False)

    if scenario == 'push_to_default':
        parent = git.resolve('HEAD^1')
        if not parent:
            raise ScopeError('cannot resolve HEAD^1 for push to default branch')
        return (parent, False)

    if scenario in ('pull_request', 'push_to_branch'):
        base_ref = _prefer_remote_ref(git, base_branch)
        base_sha = git.merge_base(base_ref)
        if not base_sha:
            raise ScopeError('cannot compute merge-base between %s and HEAD for %s' % (base_ref, scenario))
        return (base_sha, False)

    if scenario == 'local':
        base_ref = _prefer_remote_ref(git, base_branch)
        base_sha = git.merge_base(base_ref) or git.resolve('HEAD^1')
        if not base_sha:
            raise ScopeError('cannot compute merge-base with %s or resolve HEAD^1 for local run' % base_ref)
        return (base_sha, True)

    raise ScopeError('unknown scenario: %s' % scenario)


def parse_name_status(data):
    """Parse NUL-delimited `git diff --name-status -z --no-renames` output."""
    fields = data.decode('utf-8', 'surrogateescape').split('\0')
    if fields and fields[-1] == '':
        fields.pop()
    entries = []
    index = 0
    while index < len(fields):
        raw_status = fields[index]
        if not raw_status:
            raise ScopeError('unparseable git diff output: empty status field')
        status = raw_status[:1]
        if status in ('R', 'C'):
            if index + 2 >= len(fields):
                raise ScopeError('truncated rename/copy entry in git diff output')
            old_path = fields[index + 1]
            new_path = fields[index + 2]
            if not old_path or not new_path:
                raise ScopeError('empty path in rename/copy entry in git diff output')
            entries.append(('D' if status == 'R' else 'C_SRC', old_path))
            entries.append(('A', new_path))
            index += 3
            continue
        if index + 1 >= len(fields):
            raise ScopeError('truncated entry in git diff output for status %s' % raw_status)
        path = fields[index + 1]
        if not path:
            raise ScopeError('empty path in git diff output for status %s' % raw_status)
        if status == 'U':
            raise ScopeError('unmerged path %s in git diff output' % path)
        entries.append((status, path))
        index += 2
    return entries


def parse_nul_paths(data):
    fields = data.decode('utf-8', 'surrogateescape').split('\0')
    if fields and fields[-1] == '':
        fields.pop()
    return [field for field in fields if field]


def find_changed_checks_configs(env, git):
    """Return (scenario, base_sha, matched_entries)."""
    if not git.commit_exists('HEAD'):
        raise ScopeError('cannot resolve HEAD in git checkout')

    default_branch = resolve_default_branch(env, git)
    scenario, base_branch = classify(env, default_branch)
    base_sha, include_working_tree = select_base(scenario, base_branch, env, git)

    if include_working_tree:
        diff_data = git.output('diff', '--name-status', '-z', '--no-renames', base_sha, what='git diff')
        entries = parse_name_status(diff_data)
        untracked_data = git.output('ls-files', '--others', '--exclude-standard', '-z', what='git ls-files')
        for path in parse_nul_paths(untracked_data):
            entries.append(('A', path))
    else:
        diff_data = git.output('diff', '--name-status', '-z', '--no-renames', base_sha, 'HEAD', what='git diff')
        entries = parse_name_status(diff_data)

    matched = [(status, path) for status, path in entries if is_checks_config_path(path)]
    return (scenario, base_sha, matched)


def _format_path_for_display(path):
    return path.replace('\\', '\\\\').replace('\n', '\\n').replace('\r', '\\r').replace('\t', '\\t')


def main(argv=None):
    del argv
    git = Git(os.getcwd())
    try:
        scenario, base_sha, matched = find_changed_checks_configs(os.environ, git)
    except ScopeError as error:
        print('[checks-scope] error: %s' % error, file=sys.stderr)
        return 2

    print('[checks-scope] scenario=%s base_sha=%s config_changes=%d' % (scenario, base_sha, len(matched)), file=sys.stderr)
    for status, path in matched:
        print('%s %s' % (status, _format_path_for_display(path)))
    return 0


if __name__ == '__main__':
    sys.exit(main())
