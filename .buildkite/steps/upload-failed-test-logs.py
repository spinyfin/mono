#!/usr/bin/env python3
"""Upload individual failed-test outputs selected solely from this invocation's BEP."""

from pathlib import Path
import shutil
import subprocess
import sys
import time

_STEPS_DIR = str(Path(__file__).resolve().parent)
if _STEPS_DIR not in sys.path:
    sys.path.insert(0, _STEPS_DIR)

import bep_test_events


def artifact_rel_path(source):
    _, sep, rel = source.as_posix().rpartition('/testlogs/')
    if not sep or not rel:
        raise ValueError(f'Test output path has no /testlogs/ segment: {source}')
    rel_path = Path(rel)
    if rel_path.is_absolute() or '..' in rel_path.parts:
        raise ValueError(f'Unsafe relative test output path: {source}')
    return rel_path


def collect(bep):
    events = bep_test_events.load_test_events(bep)
    if not events.finished:
        raise ValueError('BEP is incomplete: no buildFinished event')
    if events.results.keys() - events.summaries.keys():
        raise ValueError('BEP is incomplete: test results without summaries')
    selected = {}
    problems = []
    for key, summary in sorted(events.summaries.items()):
        status = summary['overallStatus']
        if status not in ('FAILED', 'TIMEOUT', 'FLAKY'):
            continue
        attempts = events.results.get(key, [])
        if not attempts:
            problems.append(f'Missing test results for {key[0]}')
            continue
        for event in attempts:
            result = event['testResult']
            if bep_test_events.is_cached(result):
                continue
            if status == 'FLAKY' and result['status'] not in ('FAILED', 'TIMEOUT'):
                continue
            outputs = result.get('testActionOutput', [])
            logs = [item for item in outputs if item.get('name') in ('test.log', 'test.xml')]
            if not any(item.get('name') == 'test.log' for item in logs):
                problems.append(f'Missing test.log for {key[0]}')
            for item in logs:
                uri = item.get('uri', '')
                try:
                    source = bep_test_events.local_output_path(uri)
                except ValueError as error:
                    problems.append(f'{key[0]}: {error}')
                    continue
                if not source.is_file():
                    problems.append(f'Missing test output for {key[0]}: {source}')
                    continue
                try:
                    rel = artifact_rel_path(source)
                except ValueError as error:
                    problems.append(f'{key[0]}: {error}')
                    continue
                selected[source] = rel
    return sorted(selected.items()), problems


def publish(bep, output):
    start = time.monotonic()
    entries, problems = collect(bep)
    # Stage only BEP-selected files. Preserve shard/attempt names without
    # scanning bazel-testlogs, including leftovers from earlier invocations.
    staged = 0
    for source, rel in entries:
        destination = output / 'bazel-testlogs' / rel
        try:
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, destination)
            staged += 1
        except OSError as error:
            problems.append(f'Failed to stage {source}: {error}')
    if staged:
        subprocess.run(['buildkite-agent', 'artifact', 'upload', 'bazel-testlogs/**/*'],
                       cwd=output, check=True)
    print(f'[failed-test-logs] files={staged} problems={len(problems)} '
          f'duration_seconds={time.monotonic() - start:.3f}', flush=True)
    if problems:
        print('+++ [failed-test-logs] selection/upload had problems:', file=sys.stderr)
        for problem in problems:
            print(f'  - {problem}', file=sys.stderr)
        return 1
    return 0


if __name__ == '__main__':
    try:
        sys.exit(publish(Path(sys.argv[1]), Path(sys.argv[2])))
    except (OSError, ValueError, KeyError, subprocess.CalledProcessError) as error:
        print(f'+++ [failed-test-logs] selection/upload FAILED: {error}', file=sys.stderr)
        sys.exit(1)
