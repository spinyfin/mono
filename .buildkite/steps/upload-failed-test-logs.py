#!/usr/bin/env python3
"""Upload individual failed-test outputs selected solely from this invocation's BEP."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import time
from urllib.parse import unquote, urlparse


def identity(event_id):
    return event_id['label'], event_id.get('configuration', {}).get('id', '')


def collect(bep):
    results, summaries = {}, {}
    finished = False
    with bep.open() as stream:
        for line in stream:
            event = json.loads(line)
            finished |= 'finished' in event
            if 'testResult' in event:
                key = identity(event['id']['testResult'])
                results.setdefault(key, []).append(event['testResult'])
            if 'testSummary' in event:
                summaries[identity(event['id']['testSummary'])] = event['testSummary']
    if not finished:
        raise ValueError('BEP is incomplete: no buildFinished event')
    if results.keys() - summaries.keys():
        raise ValueError('BEP is incomplete: test results without summaries')
    selected = set()
    for key, summary in summaries.items():
        status = summary['overallStatus']
        if status not in ('FAILED', 'TIMEOUT', 'FLAKY'):
            continue
        attempts = results.get(key, [])
        if not attempts:
            raise ValueError(f'Missing test results for {key[0]}')
        for result in attempts:
            if (result.get('cachedLocally', False)
                    or result.get('executionInfo', {}).get('cachedRemotely', False)):
                continue
            if status == 'FLAKY' and result['status'] not in ('FAILED', 'TIMEOUT'):
                continue
            outputs = result.get('testActionOutput', [])
            logs = [item for item in outputs if item.get('name') in ('test.log', 'test.xml')]
            if not any(item['name'] == 'test.log' for item in logs):
                raise ValueError(f'Missing test.log for {key[0]}')
            for item in logs:
                uri = urlparse(item['uri'])
                if uri.scheme != 'file':
                    raise ValueError(f'Expected downloaded local test output: {item["uri"]}')
                source = Path(unquote(uri.path))
                if not source.is_file():
                    raise ValueError(f'Missing test output: {source}')
                selected.add(source)
    return sorted(selected)


def publish(bep, output):
    start = time.monotonic()
    sources = collect(bep)
    # Stage only BEP-selected files. Preserve shard/attempt names without
    # scanning bazel-testlogs, including leftovers from earlier invocations.
    root = Path('bazel-testlogs').resolve()
    for source in sources:
        destination = output / 'bazel-testlogs' / source.resolve().relative_to(root)
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, destination)
    if sources:
        subprocess.run(['buildkite-agent', 'artifact', 'upload', 'bazel-testlogs/**/*'],
                       cwd=output, check=True)
    print(f'[failed-test-logs] files={len(sources)} '
          f'duration_seconds={time.monotonic() - start:.3f}', flush=True)


if __name__ == '__main__':
    try:
        publish(Path(sys.argv[1]), Path(sys.argv[2]))
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f'+++ [failed-test-logs] selection/upload FAILED: {error}', file=sys.stderr)
        sys.exit(1)
