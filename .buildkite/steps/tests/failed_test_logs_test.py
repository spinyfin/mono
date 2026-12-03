"""BEP artifact selection: failure shards, retries, cache hits and failure paths."""
import importlib.util
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

WORKSPACE = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
SPEC = importlib.util.spec_from_file_location(
    'uploader', WORKSPACE / '.buildkite/steps/upload-failed-test-logs.py')
uploader = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(uploader)


class FailedLogsTest(unittest.TestCase):
    def test_selection_and_upload(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            events = []
            expected = set()
            for label, overall, statuses, cache in (
                    ('pass', 'PASSED', ['PASSED'], {}),
                    ('fail', 'FAILED', ['FAILED', 'PASSED'], {}),
                    ('timeout', 'TIMEOUT', ['TIMEOUT'], {}),
                    ('flake', 'FLAKY', ['FAILED', 'PASSED'], {}),
                    ('local', 'FAILED', ['FAILED'], {'cachedLocally': True}),
                    ('remote', 'FAILED', ['FAILED'],
                     {'executionInfo': {'cachedRemotely': True}})):
                for index, status in enumerate(statuses):
                    outputs = []
                    for name in ('test.log', 'test.xml'):
                        source = root / 'bazel-testlogs' / label / f'shard_{index}' / name
                        source.parent.mkdir(parents=True, exist_ok=True)
                        source.write_text(label + status)
                        outputs.append(dict(name=name, uri=source.as_uri()))
                        if not cache and overall != 'PASSED' and (overall != 'FLAKY' or status == 'FAILED'):
                            expected.add(source)
                    events.append(dict(id=dict(testResult=dict(label=label, shard=index)),
                                       testResult=dict(status=status, testActionOutput=outputs, **cache)))
                events.append(dict(id=dict(testSummary=dict(label=label)),
                                   testSummary=dict(overallStatus=overall)))
            events.append(dict(finished={}))
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))
            self.assertEqual(set(uploader.collect(bep)), expected)
            output = root / 'staged'
            with patch.object(uploader.Path, 'resolve', autospec=True) as resolve:
                resolve.side_effect = lambda path: root / path if not path.is_absolute() else path
                with patch.object(uploader.subprocess, 'run') as run:
                    uploader.publish(bep, output)
                run.assert_called_once_with(
                    ['buildkite-agent', 'artifact', 'upload', 'bazel-testlogs/**/*'],
                    cwd=output, check=True)
            self.assertEqual(len(list(output.rglob('test.*'))), len(expected))
            for source in expected:
                self.assertEqual((output / source.relative_to(root)).read_text(), source.read_text())
            expected.pop().unlink()
            with self.assertRaisesRegex(ValueError, 'Missing test output'):
                uploader.collect(bep)

    def test_empty_cached_run_and_invalid_bep(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            bep = root / 'events.json'
            with self.assertRaises(OSError):
                uploader.collect(bep)
            for content in ('', '{', '{"testResult": {}}'):
                bep.write_text(content)
                with self.assertRaises((ValueError, KeyError)):
                    uploader.collect(bep)
            bep.write_text(json.dumps(dict(finished={})))
            with patch.object(uploader.subprocess, 'run') as run:
                uploader.publish(bep, root / 'out')
                run.assert_not_called()
            bep.write_text(json.dumps(dict(
                id=dict(testResult=dict(label='//missing:summary')),
                testResult=dict(status='FAILED'))))
            with self.assertRaises(ValueError):
                uploader.collect(bep)


if __name__ == '__main__':
    unittest.main()
