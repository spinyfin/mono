"""Release output selection fails closed instead of signing an unrelated zip."""

import importlib.util
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

STEPS = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE'] / '.buildkite/steps'
sys.path.insert(0, str(STEPS))
SPEC = importlib.util.spec_from_file_location('release_output', STEPS / 'boss-release-output.py')
OUTPUT = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(OUTPUT)


class ReleaseOutputTest(unittest.TestCase):
    def events(self, mode='opt', success=True, finished=True):
        uri = f'file:///tmp/execroot/mono/bazel-out/darwin_arm64-{mode}/bin/tools/boss/app-macos/Boss.zip'
        events = [
            {'id': {'namedSet': {'id': 'zip'}}, 'namedSetOfFiles': {
                'files': [{'name': 'Boss.zip', 'uri': uri}]}},
            {'id': {'namedSet': {'id': 'root'}}, 'namedSetOfFiles': {
                'fileSets': [{'id': 'zip'}]}},
            {'id': {'targetCompleted': {'label': '//tools/boss/app-macos:Boss'}},
             'completed': {'success': success, 'outputGroup': [
                 {'name': 'default', 'fileSets': [{'id': 'root'}]}]}},
        ]
        if finished:
            events.append({'finished': {'overallSuccess': True, 'exitCode': {'name': 'SUCCESS'}}})
        return events

    def select(self, events, **options):
        with tempfile.TemporaryDirectory() as directory:
            report = Path(directory) / 'events.json'
            report.write_text(''.join(json.dumps(event) + '\n' for event in events))
            return OUTPUT.release_zip(report, **options)

    def test_nested_output_sets_and_configuration_suffix(self):
        for mode in ['opt', 'opt-ST-1234']:
            self.assertIn(f'darwin_arm64-{mode}', str(self.select(self.events(mode))))

    def test_stale_fastbuild_output_rejected(self):
        with self.assertRaisesRegex(ValueError, 'not an opt'):
            self.select(self.events('fastbuild'))

    def test_feasibility_allows_fastbuild_but_still_requires_success(self):
        self.assertIn('fastbuild', str(self.select(self.events('fastbuild'), require_opt=False)))
        with self.assertRaisesRegex(ValueError, 'did not finish'):
            self.select(self.events('fastbuild', success=False), require_opt=False)
        events = self.events('fastbuild')
        events[0]['namedSetOfFiles']['files'][0]['uri'] = 'bytestream://cache/Boss.zip'
        with self.assertRaises(ValueError):
            self.select(events, require_opt=False)

    def test_incomplete_or_failed_build_rejected(self):
        for options in [{'success': False}, {'finished': False}]:
            with self.assertRaisesRegex(ValueError, 'did not finish'):
                self.select(self.events(**options))

    def test_failed_or_missing_exit_code_rejected(self):
        for finished in [{}, {'overallSuccess': True},
                         {'exitCode': {'name': 'BUILD_FAILURE', 'code': 1}}]:
            events = self.events()
            events[-1]['finished'] = finished
            with self.assertRaisesRegex(ValueError, 'did not finish'):
                self.select(events)

    def test_unrelated_target_does_not_supply_output(self):
        events = self.events()
        events[2]['id']['targetCompleted']['label'] = '//other:Boss'
        with self.assertRaises(ValueError):
            self.select(events)

    def test_non_default_output_not_selected(self):
        events = self.events()
        events[2]['completed']['outputGroup'][0]['name'] = 'unrelated'
        with self.assertRaisesRegex(ValueError, 'exactly one'):
            self.select(events)

    def test_remote_output_rejected(self):
        events = self.events()
        events[0]['namedSetOfFiles']['files'][0]['uri'] = 'bytestream://cache/Boss.zip'
        with self.assertRaises(ValueError):
            self.select(events)


if __name__ == '__main__':
    unittest.main()
