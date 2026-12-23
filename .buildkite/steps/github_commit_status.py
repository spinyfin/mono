"""GitHub API and commit-status transport shared by CI steps."""

import re
import subprocess
import time

from mac_app_build_decision import CannotDecide

DESCRIPTION_LIMIT = 140
GH_TIMEOUT_SECS = 60
GH_RETRY_DELAYS_SECS = (5, 15)
REPO_RE = re.compile(r'github\.com[:/](?P<owner>[^/]+)/(?P<name>[^/]+?)(?:\.git)?$')
NAME_RE = re.compile(r'^[A-Za-z0-9_.-]+$')


def parse_repo_slug(url):
    match = REPO_RE.search(url.strip())
    if not match:
        return None
    owner, name = match.group('owner'), match.group('name')
    if not NAME_RE.match(owner) or not NAME_RE.match(name):
        return None
    return owner, name


def repo_slug(env, remote_url):
    url = env.get('BUILDKITE_REPO') or remote_url()
    slug = parse_repo_slug(url)
    if slug is None:
        raise CannotDecide('cannot determine the GitHub repository from %r' % url)
    return slug



def gh_api(run, arguments, sleep=time.sleep):
    """Run `gh api`, retrying with backoff. A repeated status write is harmless."""
    delays = list(GH_RETRY_DELAYS_SECS)
    while True:
        try:
            return _gh_once(run, arguments)
        except CannotDecide:
            if not delays:
                raise
            sleep(delays.pop(0))


def _gh_once(run, arguments):
    try:
        result = run(['gh', 'api'] + arguments, stdout=subprocess.PIPE,
                     stderr=subprocess.PIPE, timeout=GH_TIMEOUT_SECS)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise CannotDecide('gh api could not run: %s' % error)
    if result.returncode != 0:
        tail = result.stderr.decode('utf-8', 'replace').strip().splitlines()[-5:]
        raise CannotDecide('gh api failed with exit status %s:\n%s' % (result.returncode, '\n'.join(tail)))
    return result.stdout.decode('utf-8', 'replace')



def write_commit_status(slug, sha, context, state, description, url, run, sleep=time.sleep):
    arguments = ['repos/%s/%s/statuses/%s' % (slug + (sha,)),
                 '-f', 'state=' + state,
                 '-f', 'context=' + context,
                 '-f', 'description=' + description[:DESCRIPTION_LIMIT]]
    if url:
        arguments += ['-f', 'target_url=' + url]
    gh_api(run, arguments, sleep)


