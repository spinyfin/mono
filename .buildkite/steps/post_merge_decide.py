#!/usr/bin/env python3
"""Reuse a completed queue build only for an identical main webhook commit.

Use the existing bk CLI for API access and authentication. An unavailable CLI,
credential, API, or receipt always selects the ordinary verification fragment.
No source tree, commit message, GitHub status, or PR number substitutes for SHA
identity. In particular trunk-temp is assembly work, not Trunk's gating build.
"""

import argparse
import json
import os
from pathlib import Path
import re
import shlex
import subprocess


ROOT = Path(__file__).resolve().parents[2]
FULL_PIPELINE = ROOT / '.buildkite/pipeline-post-merge.yml'
API_PIPELINE = 'https://api.buildkite.com/v2/organizations/flunge/pipelines/mono'
CHECKS = ('bazel-build-test', 'mac-app-build', 'checks')


def eligible(env):
    return (env.get('BUILDKITE_BRANCH') == 'main'
            and env.get('BUILDKITE_SOURCE') == 'webhook'
            and env.get('BUILDKITE_PIPELINE_SLUG') == 'mono'
            and env.get('BUILDKITE_ORGANIZATION_SLUG') == 'flunge'
            and not env.get('BUILDKITE_TAG')
            and env.get('BUILDKITE_PULL_REQUEST', 'false') == 'false'
            and env.get('BOSS_SIGNING_PREFLIGHT') != '1'
            and env.get('BOSS_VERIFY_TAG_CACHE') != '1'
            and re.fullmatch(r'[0-9a-f]{40}', env.get('BUILDKITE_COMMIT', '')) is not None)


def matching_build(builds, sha, current_id):
    if not isinstance(builds, list):
        raise ValueError('expected a build list')
    for build in builds:
        if not isinstance(build, dict):
            continue
        branch = build.get('branch', '')
        if not isinstance(branch, str) or not branch.startswith(
                ('gh-readonly-queue/main/', 'trunk-merge/')):
            continue
        number = build.get('number')
        if (build.get('commit') != sha or build.get('state') != 'passed'
                or build.get('source') != 'webhook'
                or type(number) is not int or number <= 0
                or not build.get('id') or build['id'] == current_id
                or build.get('url') != f'{API_PIPELINE}/builds/{number}'):
            continue
        jobs = build.get('jobs')
        if not isinstance(jobs, list):
            continue
        passed = {job.get('step_key') for job in jobs if isinstance(job, dict)
                  and isinstance(job.get('step_key'), str)
                  and job.get('state') == 'passed' and job.get('exit_status') == 0}
        if ('bazel-build-test' in passed and 'checks' in passed
                and passed.intersection(('mac-app-build', 'mac-app-build-branch'))):
            return number
    return None


def decide(env, run=subprocess.run):
    if not eligible(env):
        return None, 'not an ordinary main webhook build with a full commit SHA'
    # Bound the lookup, including bk retries. A truncated page can only miss a
    # receipt and run full CI; it can never manufacture a successful match.
    endpoint = (f"/pipelines/mono/builds?commit={env['BUILDKITE_COMMIT']}"
                '&state=passed&per_page=100')
    try:
        result = run(['bk', '--no-input', '--no-pager', 'api', endpoint],
                     env=env, capture_output=True, text=True, timeout=45, check=True)
        number = matching_build(json.loads(result.stdout), env['BUILDKITE_COMMIT'],
                                env.get('BUILDKITE_BUILD_ID'))
    except (OSError, subprocess.SubprocessError, ValueError) as error:
        # Do not print subprocess output: authentication diagnostics may carry
        # secrets. The error class and fallback are enough to diagnose routing.
        return None, f'queue verification unavailable ({type(error).__name__})'
    if number is None:
        return None, 'no passed merge-queue build for this exact SHA'
    return number, (f"matched merge-queue build https://buildkite.com/flunge/mono/builds/{number} "
                    f"for {env['BUILDKITE_COMMIT']}; skipping build, test and Boss.app assembly")


def pipeline(number, reason, env):
    if number is None:
        return FULL_PIPELINE.read_text()
    # A real passing job reports the same required contexts through Buildkite,
    # and is the dependency for post-merge consumers in either routing path.
    return json.dumps({'steps': [{
        'label': ':white_check_mark: post-merge verified by merge queue',
        'key': 'post-merge-verified',
        'command': 'echo ' + shlex.quote('[post-merge] ' + reason),
        'agents': {'queue': env.get('BUILDKITE_ANY_QUEUE') or 'bazel-any'},
        'notify': [{'github_commit_status': {'context': f'buildkite/mono/{key}'}}
                   for key in CHECKS],
    }]})


def step_exists():
    try:
        result = subprocess.run(['buildkite-agent', 'step', 'get', 'id', '--step',
                                 'post-merge-verified'], capture_output=True, timeout=30)
    except (OSError, subprocess.SubprocessError):
        return False
    return result.returncode == 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--dry-run', action='store_true',
                        help='query real queue evidence and print the pipeline without uploading')
    args = parser.parse_args()
    if not args.dry_run and step_exists():
        print('[post-merge] verification already uploaded; nothing to do', flush=True)
        return
    number, reason = decide(dict(os.environ))
    print('[post-merge] ' + ('running full CI: ' if number is None else '') + reason,
          flush=True)
    content = pipeline(number, reason, os.environ)
    if args.dry_run:
        print(content)
        return
    result = subprocess.run(['buildkite-agent', 'pipeline', 'upload'],
                            input=content, text=True, timeout=60)
    if result.returncode and not step_exists():
        raise SystemExit(result.returncode)


if __name__ == '__main__':
    main()
