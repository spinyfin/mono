"""Shared Bazel Build Event Protocol (BEP) test-event parsing helpers."""

import json
from pathlib import Path
from typing import NamedTuple
from urllib.parse import unquote, urlparse


class BepTestEvents(NamedTuple):
    results: dict
    summaries: dict
    finished: bool


def identity(event_id):
    return event_id['label'], event_id.get('configuration', {}).get('id', '')


def load_test_events(bep):
    results, summaries = {}, {}
    finished = False
    with Path(bep).open() as stream:
        for line in stream:
            event = json.loads(line)
            finished |= 'finished' in event
            if 'testResult' in event:
                key = identity(event['id']['testResult'])
                results.setdefault(key, []).append(event)
            if 'testSummary' in event:
                summaries[identity(event['id']['testSummary'])] = event['testSummary']
    return BepTestEvents(results=results, summaries=summaries, finished=finished)


def is_cached(result):
    return (result.get('cachedLocally', False)
            or result.get('executionInfo', {}).get('cachedRemotely', False))


def local_output_path(uri):
    parsed = urlparse(uri)
    if parsed.scheme != 'file':
        raise ValueError(f'Expected a local BEP output, got {uri}')
    return Path(unquote(parsed.path))
