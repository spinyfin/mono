"""Verify interrupted jobs using the public Buildkite pipeline's job data.

This endpoint needs no new agent credential. Unknown responses fail closed;
a retry count alone cannot distinguish automatic from manual retries.
"""

import json
import re
import subprocess
from urllib.parse import urlsplit

from mac_app_build_decision import CannotDecide


def interrupted_job(url, current_url, run):
    parsed = urlsplit(url)
    if (parsed.scheme != 'https' or parsed.netloc != 'buildkite.com'
            or not re.fullmatch(r'/[\w-]+/[\w-]+/builds/[0-9]+', parsed.path)
            or not re.fullmatch(r'[\w-]+', parsed.fragment) or parsed.query):
        raise CannotDecide('not a Buildkite job URL: %s' % url)
    endpoint = 'https://buildkite.com%s/data/jobs.json?include_retried_jobs=true' % parsed.path
    try:
        result = run(['curl', '--fail', '--silent', '--show-error', '--retry', '2',
                      '--max-time', '60', endpoint], stdout=subprocess.PIPE,
                     stderr=subprocess.PIPE, timeout=200)
        if result.returncode:
            raise CannotDecide('Buildkite job lookup failed with exit status %s' % result.returncode)
        jobs = json.loads(result.stdout)['records']
        job = next(job for job in jobs if job['id'] == parsed.fragment)
        if job['state'] == 'running':
            return None  # The caller checks whether cached results could depend on it.
        # Never exempt an ordinary gate failure, including a manual retry of it.
        # agent_stop can carry a different exit status; only the automatic retry
        # of that exact job is evidence that the infrastructure retry rule fired.
        automatic = (job.get('retry_type') == 'automatic'
                     and job.get('retried_in_job_uuid') is not None
                     and current_url == url.split('#')[0] + '#' + job['retried_in_job_uuid'])
        return (job['state'] in ('finished', 'canceled', 'timed_out', 'broken')
                and job['exit_status'] != 1
                and (job['exit_status'] in (-1, 143)
                     or job['state'] in ('canceled', 'timed_out', 'broken') or automatic))
    except (OSError, subprocess.TimeoutExpired, ValueError, KeyError, TypeError, StopIteration) as error:
        raise CannotDecide('cannot determine the earlier Buildkite job result: %s' % error)


def warn_interrupted(url, env, run, log):
    message = ('An earlier test job was interrupted by infrastructure: %s. '
               'Its unrecorded results are unavailable; this run evaluates the commit again. '
               'Recorded flaky-test failures still apply.' % url)
    log('[flaky-gate] warning: ' + message)
    try:
        run(['buildkite-agent', 'annotate', '--style', 'warning', '--context',
             'bazel-flaky-interrupted-' + env.get('BUILDKITE_JOB_ID', 'step'), message], check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        raise CannotDecide('cannot annotate the interrupted job: %s' % error)
