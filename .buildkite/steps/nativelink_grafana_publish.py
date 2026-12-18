#!/usr/bin/env python3
"""Select NativeLink Grafana/Prometheus publication on main builds.

`if_changed` with `--git-diff-base=HEAD^` compares only a build commit with its
first parent. Buildkite builds the tip of a push, so a Grafana or Prometheus
change in an earlier commit of a multi-commit push is never published.

The base is the newest commit on this build's first-parent history whose
Buildkite publish job reported success. The publish job reports
`buildkite/mono/publish-nativelink-grafana`; this selector's own step reports
`buildkite/mono/nativelink-grafana-selection`, which records that the
selector has run. A skip also records `buildkite/mono/nativelink-grafana-skip`,
proving that build's inputs were already published. Only such a build is a
safe last-passed fallback: a build whose publication was cancelled or failed
is not.

When no publish status is available, a skip status makes the newest passed
main build a safe fallback: the selector only skips when a build changes no
publication inputs, so that build's inputs are already published.

An unknown base publishes. Skipping is only safe when the base is known.
"""

import json
import os
from pathlib import Path
import re
import subprocess
import sys

PUBLISH_CONTEXT = 'buildkite/mono/publish-nativelink-grafana'
SELECTION_CONTEXT = 'buildkite/mono/nativelink-grafana-selection'
SKIP_CONTEXT = 'buildkite/mono/nativelink-grafana-skip'
REQUIRED_CONTEXTS = (
    'buildkite/mono/bazel-build-test',
    'buildkite/mono/mac-app-build',
    'buildkite/mono/checks',
)
PUBLICATION_PREFIXES = (
    'tools/remote-execution/grafana/',
    'tools/remote-execution/prometheus/',
)
HISTORY_LIMIT = 100
STATUS_TIMEOUT_SECONDS = 60
GIT_TIMEOUT_SECONDS = 60
SHA_RE = re.compile(r'^[0-9a-f]{40}$')
REPO_RE = re.compile(r'github\.com[:/](?P<owner>[^/]+)/(?P<name>[^/]+?)(?:\.git)?$')
NAME_RE = re.compile(r'^[A-Za-z0-9_.-]+$')

# Buildkite uses StatusContext for github_commit_status. Accept check runs too
# so a future switch to github_check does not silently lose the base.
CHECK_RUN_STATES = {
    'SUCCESS': 'SUCCESS',
    'FAILURE': 'FAILURE',
    'TIMED_OUT': 'FAILURE',
    'CANCELLED': 'FAILURE',
    'ACTION_REQUIRED': 'FAILURE',
    'STARTUP_FAILURE': 'FAILURE',
    'STALE': 'FAILURE',
    'NEUTRAL': 'NEUTRAL',
    'SKIPPED': 'NEUTRAL',
}

GRAPHQL_QUERY = '''
query($owner: String!, $name: String!, $oid: GitObjectID!, $limit: Int!) {
  repository(owner: $owner, name: $name) {
    object(oid: $oid) {
      ... on Commit {
        history(first: $limit) {
          nodes {
            oid
            parents(first: 1) {
              nodes { oid }
            }
            statusCheckRollup {
              contexts(first: 100) {
                nodes {
                  __typename
                  ... on StatusContext { context state }
                  ... on CheckRun { name conclusion status startedAt completedAt }
                }
              }
            }
          }
        }
      }
    }
  }
}
'''


class CannotDecide(Exception):
    """The inputs needed for a decision could not be obtained."""


class UploadFailed(Exception):
    """The publish pipeline could not be uploaded; do not retry it blindly."""


class CommitStatus:
    """One commit's status contexts, newest context first as GitHub returns them."""

    def __init__(self, oid, contexts, first_parent=None):
        self.oid = oid
        self.contexts = contexts
        self.first_parent = first_parent

    def __repr__(self):
        return 'CommitStatus(%r, %r, %r)' % (
            self.oid, self.contexts, self.first_parent)


class BaseChoice:
    """The base commit to diff against, or None when it is unknown."""

    def __init__(self, base, reason, last_published=None, last_passed=None,
                 selection_seen=False):
        self.base = base
        self.reason = reason
        self.last_published = last_published
        self.last_passed = last_passed
        self.selection_seen = selection_seen

    def __repr__(self):
        return 'BaseChoice(%r, %r)' % (self.base, self.reason)


class Decision:
    def __init__(self, publish, reason, base=None, changed=()):
        self.publish = publish
        self.reason = reason
        self.base = base
        self.changed = list(changed)

    def __repr__(self):
        return 'Decision(%r, %r)' % (self.publish, self.reason)


class Workspace:
    """The checkout and its git commands. Tests substitute this."""

    def __init__(self, root, run=subprocess.run):
        self.root = str(root)
        self.run = run

    def git(self, *args):
        try:
            result = self.run(
                ['git', '-C', self.root, *args],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=GIT_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired:
            raise CannotDecide('git %s did not finish within %ss'
                               % (args[0], GIT_TIMEOUT_SECONDS))
        except OSError as error:
            raise CannotDecide('git %s could not be started: %s' % (args[0], error))
        if result.returncode != 0:
            tail = result.stderr.decode('utf-8', 'replace').strip().splitlines()[-10:]
            raise CannotDecide('git %s failed with exit status %s:\n%s'
                               % (args[0], result.returncode, '\n'.join(tail)))
        return result.stdout

    def head(self):
        head = self.git('rev-parse', 'HEAD').decode('ascii', 'replace').strip()
        if not SHA_RE.match(head):
            raise CannotDecide('HEAD is not a full commit id: %r' % head)
        return head

    def ensure_commit(self, commit):
        if not SHA_RE.match(commit):
            raise CannotDecide('base is not a full commit id: %r' % commit)
        try:
            self.git('cat-file', '-e', commit + '^{commit}')
        except CannotDecide:
            # A shallow checkout may not have the published commit. Fetching it
            # is safe; the id is validated above.
            self.git('fetch', '--no-tags', '--quiet', 'origin', commit)

    def changed_paths(self, base):
        output = self.git('diff', '-z', '--name-only', '--no-renames', base, 'HEAD', '--')
        return [path for path in output.decode('utf-8', 'surrogateescape').split('\0') if path]

    def remote_url(self):
        return self.git('remote', 'get-url', 'origin').decode('utf-8', 'replace').strip()


def touches_publication(path):
    return path.startswith(PUBLICATION_PREFIXES)


def parse_repo_slug(url):
    match = REPO_RE.search(url.strip())
    if not match:
        return None
    owner, name = match.group('owner'), match.group('name')
    if not NAME_RE.match(owner) or not NAME_RE.match(name):
        return None
    return owner, name


def repo_slug(env, workspace):
    url = env.get('BUILDKITE_REPO') or workspace.remote_url()
    slug = parse_repo_slug(url)
    if slug is None:
        raise CannotDecide('cannot determine the GitHub repository from %r' % url)
    return slug


def parse_graphql(payload):
    """Turn the GraphQL response into newest-first CommitStatus records."""
    try:
        nodes = payload['data']['repository']['object']['history']['nodes']
    except (KeyError, TypeError):
        raise CannotDecide('unexpected GraphQL response: %r' % (payload,))
    if not isinstance(nodes, list):
        raise CannotDecide('GraphQL response has no commit history: %r' % (payload,))
    commits = []
    for node in nodes:
        if not isinstance(node, dict) or not SHA_RE.match(node.get('oid', '')):
            continue
        contexts = {}
        check_ranks = {}
        rollup = node.get('statusCheckRollup') or {}
        context_nodes = ((rollup.get('contexts') or {}).get('nodes') or [])
        for item in context_nodes:
            if not isinstance(item, dict):
                continue
            if item.get('__typename') == 'StatusContext':
                name, state = item.get('context'), item.get('state')
                # StatusContext entries are unique per context; GitHub returns
                # the newest first. Keep the first occurrence.
                if name and name not in contexts:
                    contexts[name] = state
                continue
            if item.get('__typename') != 'CheckRun':
                continue
            name = item.get('name')
            if not name:
                continue
            if item.get('status') != 'COMPLETED':
                state = 'PENDING'
            else:
                state = CHECK_RUN_STATES.get(item.get('conclusion'), item.get('conclusion'))
            # Retried CheckRun entries share a name and are oldest-first in
            # the contexts connection. Prefer a later timestamp; when GitHub
            # omits times, later entries overwrite earlier ones.
            rank = item.get('completedAt') or item.get('startedAt') or ''
            previous = check_ranks.get(name)
            if previous is None or rank >= previous:
                contexts[name] = state
                check_ranks[name] = rank
        parent_nodes = ((node.get('parents') or {}).get('nodes') or [])
        first_parent = None
        if parent_nodes and isinstance(parent_nodes[0], dict):
            candidate = parent_nodes[0].get('oid', '')
            if SHA_RE.match(candidate):
                first_parent = candidate
        commits.append(CommitStatus(node['oid'], contexts, first_parent))
    return commits


def first_parent_chain(commits, current_oid):
    """First-parent ancestors of current_oid, newest first.

    GraphQL history includes every parent of merge commits, including
    PR-branch commits whose PR builds report the same required statuses. Only
    the first-parent chain is main's build history.
    """
    by_oid = {commit.oid: commit for commit in commits}
    if current_oid not in by_oid:
        raise CannotDecide('current commit %s is not in its GitHub history' % current_oid)
    chain = []
    seen = set()
    oid = current_oid
    while oid and oid in by_oid and oid not in seen:
        chain.append(oid)
        seen.add(oid)
        oid = by_oid[oid].first_parent
    return chain


def fetch_statuses(slug, head, run=subprocess.run):
    owner, name = slug
    command = [
        'gh', 'api', 'graphql',
        '-f', 'query=' + GRAPHQL_QUERY,
        '-F', 'owner=' + owner,
        '-F', 'name=' + name,
        '-F', 'oid=' + head,
        '-F', 'limit=%d' % HISTORY_LIMIT,
    ]
    try:
        result = run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                     timeout=STATUS_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        raise CannotDecide('GitHub status query did not finish within %ss'
                           % STATUS_TIMEOUT_SECONDS)
    except OSError as error:
        raise CannotDecide('gh could not be started: %s' % error)
    if result.returncode != 0:
        tail = result.stderr.decode('utf-8', 'replace').strip().splitlines()[-10:]
        raise CannotDecide('gh api graphql failed with exit status %s:\n%s'
                           % (result.returncode, '\n'.join(tail)))
    try:
        payload = json.loads(result.stdout.decode('utf-8', 'replace'))
    except ValueError as error:
        raise CannotDecide('GitHub status response is not JSON: %s' % error)
    if not isinstance(payload, dict):
        raise CannotDecide('GitHub status response is not a JSON object')
    if payload.get('errors'):
        raise CannotDecide('GitHub status query failed: %s' % (payload['errors'],))
    return parse_graphql(payload)


def record_skip(slug, head, base, run=subprocess.run):
    """Record that this build proved its publication inputs are already live."""
    owner, name = slug
    description = 'no publication changes since %s' % (base or 'unknown')
    command = [
        'gh', 'api', 'repos/%s/%s/statuses/%s' % (owner, name, head),
        '-f', 'state=success',
        '-f', 'context=' + SKIP_CONTEXT,
        '-f', 'description=' + description,
    ]
    try:
        result = run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                     timeout=STATUS_TIMEOUT_SECONDS)
    except subprocess.TimeoutExpired:
        raise CannotDecide('recording the skip timed out')
    except OSError as error:
        raise CannotDecide('gh could not be started: %s' % error)
    if result.returncode != 0:
        tail = result.stderr.decode('utf-8', 'replace').strip().splitlines()[-10:]
        raise CannotDecide('recording the skip failed with exit status %s:\n%s'
                           % (result.returncode, '\n'.join(tail)))


def _is_passed_main_build(commit):
    contexts = commit.contexts
    if any(contexts.get(context) != 'SUCCESS' for context in REQUIRED_CONTEXTS):
        return False
    # A failed publish or selector means that build did not pass. Release
    # statuses are deliberately ignored: they do not change what is published.
    for context in (PUBLISH_CONTEXT, SELECTION_CONTEXT):
        if contexts.get(context) in ('FAILURE', 'ERROR'):
            return False
    # Only a build that proved it had nothing to publish is a safe fallback.
    # A build whose publish job was cancelled or failed may have no publish
    # status, but it is not proof that its inputs reached headcrash.
    return contexts.get(SKIP_CONTEXT) == 'SUCCESS'


def choose_base(commits, current_oid, first_parent=None):
    """Pick the base commit from newest-first commit statuses.

    The current build's own required statuses are already green by the time
    this selector runs, so the current commit is not a candidate for the
    last-passed fallback. A publish status on the current commit is valid: a
    rebuild of an already-published commit has nothing to publish.

    Only first-parent ancestors are considered. A merge commit's other parents
    are PR-branch commits, whose PR builds report the same required statuses;
    using one as a base would hide the PR's own changes from the diff.
    """
    if first_parent is not None:
        order = {oid: index for index, oid in enumerate(first_parent)}
        commits = sorted(
            (commit for commit in commits if commit.oid in order),
            key=lambda commit: order[commit.oid])
    last_published = next(
        (commit.oid for commit in commits
         if commit.contexts.get(PUBLISH_CONTEXT) == 'SUCCESS'), None)
    selection_seen = any(
        commit.contexts.get(SELECTION_CONTEXT) == 'SUCCESS' for commit in commits)
    last_passed = next(
        (commit.oid for commit in commits
         if commit.oid != current_oid and _is_passed_main_build(commit)), None)
    if last_published:
        return BaseChoice(last_published, 'last successful publication',
                          last_published, last_passed, selection_seen)
    if selection_seen and last_passed:
        return BaseChoice(last_passed, 'last passed main build',
                          None, last_passed, selection_seen)
    if not selection_seen:
        return BaseChoice(None, 'publication selection has not run before',
                          None, last_passed, False)
    return BaseChoice(None, 'no passed main build is recorded',
                      None, last_passed, True)


def decide(workspace, commits, current_oid, first_parent=None):
    if first_parent is None:
        try:
            first_parent = first_parent_chain(commits, current_oid)
        except CannotDecide as error:
            return Decision(True, 'cannot determine first-parent history: %s' % error, None)
    choice = choose_base(commits, current_oid, first_parent)
    if choice.base is None:
        return Decision(True, choice.reason, None)
    try:
        workspace.ensure_commit(choice.base)
        changed = workspace.changed_paths(choice.base)
    except CannotDecide as error:
        return Decision(True, 'cannot diff base %s: %s' % (choice.base, error), None)
    matches = [path for path in changed if touches_publication(path)]
    if matches:
        return Decision(True, '%d publication path(s) changed since %s'
                        % (len(matches), choice.base), choice.base, matches)
    return Decision(False, 'no publication changes since %s' % choice.base,
                    choice.base, changed)


def upload_pipeline(root, run=subprocess.run):
    pipeline = os.path.join(str(root), 'tools/remote-execution/grafana/pipeline.yml')
    # The selector is authoritative. Disable if_changed so the uploaded
    # publish step runs exactly when this script decided to publish.
    command = ['buildkite-agent', 'pipeline', 'upload',
               '--apply-if-changed=false', pipeline]
    try:
        result = run(command, cwd=str(root))
    except OSError as error:
        raise UploadFailed('buildkite-agent could not be started: %s' % error)
    if result.returncode != 0:
        raise UploadFailed('buildkite-agent pipeline upload failed with exit status %s'
                           % result.returncode)


def select(root, env, workspace=None, commits=None, run=subprocess.run, log=print):
    workspace = workspace or Workspace(root, run=run)
    current_oid = workspace.head()
    slug = None
    if commits is None:
        try:
            slug = repo_slug(env, workspace)
            commits = fetch_statuses(slug, current_oid, run=run)
        except CannotDecide as error:
            decision = Decision(True, 'cannot read build statuses: %s' % error)
            log('NativeLink Grafana publication: %s' % decision.reason)
            upload_pipeline(root, run=run)
            return decision
    decision = decide(workspace, commits, current_oid)
    log('NativeLink Grafana publication: %s' % decision.reason)
    if decision.publish:
        for path in decision.changed:
            log('  changed: ' + path)
        upload_pipeline(root, run=run)
    else:
        log('NativeLink Grafana publication: skipped')
        # Prove this build's publication inputs are already live. Without this
        # watermark the next build cannot safely use this build as a fallback
        # base: a publish decision may have been cancelled or failed.
        if slug is None:
            try:
                slug = repo_slug(env, workspace)
            except CannotDecide as error:
                log('NativeLink Grafana publication: cannot record skip: %s' % error)
        if slug is not None:
            try:
                record_skip(slug, current_oid, decision.base, run=run)
            except CannotDecide as error:
                log('NativeLink Grafana publication: cannot record skip: %s' % error)
    return decision


def main(argv=None):
    argv = sys.argv if argv is None else argv
    if len(argv) != 2 or argv[1] != 'select':
        print('usage: nativelink_grafana_publish.py select', file=sys.stderr)
        return 2
    root = Path(os.environ.get('BUILDKITE_BUILD_CHECKOUT_PATH') or os.getcwd())
    try:
        select(root, os.environ)
    except UploadFailed as error:
        print('NativeLink Grafana publication: %s' % error, file=sys.stderr)
        return 1
    except CannotDecide as error:
        # Fail safe toward publishing: an error must never be a silent skip.
        print('NativeLink Grafana publication: cannot decide: %s' % error,
              file=sys.stderr)
        try:
            upload_pipeline(root)
        except UploadFailed as upload_error:
            print('NativeLink Grafana publication: %s' % upload_error, file=sys.stderr)
            return 1
    return 0


if __name__ == '__main__':
    sys.exit(main())