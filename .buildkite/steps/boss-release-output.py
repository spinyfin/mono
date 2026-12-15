"""Find the opt Boss.zip in the successful build's default BEP output group."""

import argparse
import json
from pathlib import Path
import re
import sys

from bep_test_events import local_output_path


def release_zip(report, *, require_opt=True):
    sets = {}
    roots = []
    completed = False
    finished = False
    with Path(report).open() as stream:
        for line in stream:
            event = json.loads(line)
            if 'namedSetOfFiles' in event:
                sets[event['id']['namedSet']['id']] = event['namedSetOfFiles']
            target = event.get('id', {}).get('targetCompleted', {})
            if target.get('label') == '//tools/boss/app-macos:Boss':
                result = event.get('completed', {})
                completed = result.get('success', False)
                for group in result.get('outputGroup', []):
                    if group['name'] == 'default':
                        roots.extend(item['id'] for item in group.get('fileSets', []))
            if 'finished' in event:
                exit_code = event['finished'].get('exitCode')
                # Protobuf JSON omits the default int32 value on success.
                finished = isinstance(exit_code, dict) and exit_code.get('code', 0) == 0
    if not completed or not finished:
        raise ValueError('Boss release build did not finish successfully')
    paths = set()
    seen = set()
    while roots:
        key = roots.pop()
        if key in seen:
            continue
        seen.add(key)
        output = sets[key]
        roots.extend(item['id'] for item in output.get('fileSets', []))
        for item in output.get('files', []):
            if item.get('name', '').endswith('Boss.zip'):
                path = local_output_path(item.get('uri', ''))
                if require_opt and not re.search(r'/bazel-out/[^/]+-opt(?:-[^/]+)?/bin/tools/boss/app-macos/Boss\.zip$', str(path)):
                    raise ValueError('Boss.zip is not an opt build output')
                paths.add(path)
    if len(paths) != 1:
        raise ValueError('Expected exactly one Boss.zip in the build output')
    return paths.pop()


if __name__ == '__main__':
    try:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("report")
        parser.add_argument("--allow-non-opt", action="store_true")
        args = parser.parse_args()
        print(release_zip(args.report, require_opt=not args.allow_non_opt))
    except (ValueError, KeyError, OSError) as error:
        # Do not dump the BEP: its command-line event contains credentials.
        sys.exit(f'Unable to locate release Boss.zip ({type(error).__name__})')
