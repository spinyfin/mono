"""BEP artifact selection: failure shards, retries, cache hits and failure paths."""
from contextlib import redirect_stderr
import importlib.util
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

WORKSPACE = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
SCRIPT = WORKSPACE / '.buildkite/steps/upload-failed-test-logs.py'
SPEC = importlib.util.spec_from_file_location('uploader', SCRIPT)
uploader = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(uploader)


class FailedLogsTest(unittest.TestCase):
    def test_selection_and_upload_across_configs_without_symlink_dependency(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            fastbuild_logs = root / 'bazel-out' / 'k8-fastbuild' / 'testlogs'
            opt_logs = root / 'bazel-out' / 'k8-opt' / 'testlogs'
            fastbuild_logs.mkdir(parents=True)
            opt_logs.mkdir(parents=True)
            # Real convenience symlink pointing only to the default config.
            (root / 'bazel-testlogs').symlink_to(fastbuild_logs)

            events = []
            expected = {}
            for label, cfg_id, base_logs, overall, statuses, cache in (
                    ('pass', 'fast', fastbuild_logs, 'PASSED', ['PASSED'], {}),
                    ('fail', 'fast', fastbuild_logs, 'FAILED', ['FAILED', 'PASSED'], {}),
                    ('timeout', 'fast', fastbuild_logs, 'TIMEOUT', ['TIMEOUT'], {}),
                    ('flake', 'fast', fastbuild_logs, 'FLAKY', ['FAILED', 'PASSED'], {}),
                    ('altcfg', 'opt', opt_logs, 'FAILED', ['FAILED'], {}),
                    ('local', 'fast', fastbuild_logs, 'FAILED', ['FAILED'], {'cachedLocally': True}),
                    ('remote', 'fast', fastbuild_logs, 'FAILED', ['FAILED'],
                     {'executionInfo': {'cachedRemotely': True}})):
                for index, status in enumerate(statuses):
                    outputs = []
                    for name in ('test.log', 'test.xml'):
                        rel = Path(label) / f'shard_{index}' / name
                        source = base_logs / rel
                        source.parent.mkdir(parents=True, exist_ok=True)
                        source.write_text(label + status)
                        outputs.append(dict(name=name, uri=source.as_uri()))
                        if not cache and overall != 'PASSED' and (overall != 'FLAKY' or status == 'FAILED'):
                            expected[source] = rel
                    events.append(dict(
                        id=dict(testResult=dict(label=label, configuration=dict(id=cfg_id), shard=index)),
                        testResult=dict(status=status, testActionOutput=outputs, **cache)))
                events.append(dict(
                    id=dict(testSummary=dict(label=label, configuration=dict(id=cfg_id))),
                    testSummary=dict(overallStatus=overall)))
            events.append(dict(finished={}))
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))

            entries, problems = uploader.collect(bep)
            self.assertEqual(problems, [])
            self.assertEqual(dict(entries), expected)

            output = root / 'staged'
            with patch.object(uploader.subprocess, 'run') as run:
                rc = uploader.publish(bep, output)
            self.assertEqual(rc, 0)
            run.assert_called_once_with(
                ['buildkite-agent', 'artifact', 'upload', 'bazel-testlogs/**/*'],
                cwd=output, check=True)
            self.assertEqual(len(list(output.rglob('test.*'))), len(expected))
            for source, rel in expected.items():
                self.assertEqual((output / 'bazel-testlogs' / rel).read_text(), source.read_text())

    def test_partial_failure_uploads_good_targets_and_exits_nonzero(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            testlogs = root / 'bazel-out' / 'k8-fastbuild' / 'testlogs'
            good_log = testlogs / 'pkg' / 'good_test' / 'test.log'
            good_xml = testlogs / 'pkg' / 'good_test' / 'test.xml'
            good_log.parent.mkdir(parents=True)
            good_log.write_text('good failure log')
            good_xml.write_text('<testsuite/>')

            missing_log = testlogs / 'pkg' / 'missing_test' / 'test.log'
            outside_log = root / 'not_testlogs' / 'pkg' / 'outside_test' / 'test.log'
            outside_log.parent.mkdir(parents=True)
            outside_log.write_text('outside')

            events = [
                # Good failed target: must still be staged and uploaded.
                dict(id=dict(testResult=dict(label='//pkg:good_test')),
                     testResult=dict(status='FAILED', testActionOutput=[
                         dict(name='test.log', uri=good_log.as_uri()),
                         dict(name='test.xml', uri=good_xml.as_uri()),
                     ])),
                dict(id=dict(testSummary=dict(label='//pkg:good_test')),
                     testSummary=dict(overallStatus='FAILED')),
                # Bad target 1: missing local file.
                dict(id=dict(testResult=dict(label='//pkg:missing_test')),
                     testResult=dict(status='FAILED', testActionOutput=[
                         dict(name='test.log', uri=missing_log.as_uri()),
                     ])),
                dict(id=dict(testSummary=dict(label='//pkg:missing_test')),
                     testSummary=dict(overallStatus='FAILED')),
                # Bad target 2: non-file URI.
                dict(id=dict(testResult=dict(label='//pkg:remote_uri_test')),
                     testResult=dict(status='FAILED', testActionOutput=[
                         dict(name='test.log', uri='bytestream://cache/blobs/abc/12'),
                     ])),
                dict(id=dict(testSummary=dict(label='//pkg:remote_uri_test')),
                     testSummary=dict(overallStatus='FAILED')),
                # Bad target 3: path outside /testlogs/.
                dict(id=dict(testResult=dict(label='//pkg:outside_test')),
                     testResult=dict(status='FAILED', testActionOutput=[
                         dict(name='test.log', uri=outside_log.as_uri()),
                     ])),
                dict(id=dict(testSummary=dict(label='//pkg:outside_test')),
                     testSummary=dict(overallStatus='FAILED')),
                # Bad target 4: no test.log entry at all.
                dict(id=dict(testResult=dict(label='//pkg:no_log_test')),
                     testResult=dict(status='FAILED', testActionOutput=[])),
                dict(id=dict(testSummary=dict(label='//pkg:no_log_test')),
                     testSummary=dict(overallStatus='FAILED')),
                dict(finished={}),
            ]
            bep = root / 'events.json'
            bep.write_text('\n'.join(map(json.dumps, events)))

            output = root / 'staged'
            stderr = io.StringIO()
            with patch.object(uploader.subprocess, 'run') as run, redirect_stderr(stderr):
                rc = uploader.publish(bep, output)
            self.assertEqual(rc, 1)
            run.assert_called_once_with(
                ['buildkite-agent', 'artifact', 'upload', 'bazel-testlogs/**/*'],
                cwd=output, check=True)
            self.assertEqual(
                (output / 'bazel-testlogs/pkg/good_test/test.log').read_text(),
                'good failure log')
            self.assertEqual(
                (output / 'bazel-testlogs/pkg/good_test/test.xml').read_text(),
                '<testsuite/>')
            err_text = stderr.getvalue()
            self.assertIn('+++ [failed-test-logs]', err_text)
            self.assertIn('//pkg:missing_test', err_text)
            self.assertIn('//pkg:remote_uri_test', err_text)
            self.assertIn('//pkg:outside_test', err_text)
            self.assertIn('//pkg:no_log_test', err_text)

            # Also verify CLI exit code is nonzero while uploading good files.
            cli_out = root / 'cli_staged'
            fake_bin = root / 'bin'
            fake_bin.mkdir()
            upload_marker = root / 'uploaded'
            agent = fake_bin / 'buildkite-agent'
            agent.write_text(
                f'#!/bin/bash\nprintf "%s\\n" "$*" > "{upload_marker}"\nexit 0\n')
            agent.chmod(0o755)
            env = dict(os.environ, PATH=f'{fake_bin}:{os.environ.get("PATH", "")}')
            proc = subprocess.run(
                [sys.executable, str(SCRIPT), str(bep), str(cli_out)],
                cwd=root, env=env, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 1)
            self.assertIn('+++ [failed-test-logs]', proc.stderr)
            self.assertEqual(upload_marker.read_text().strip(), 'artifact upload bazel-testlogs/**/*')
            self.assertTrue((cli_out / 'bazel-testlogs/pkg/good_test/test.log').is_file())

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
                self.assertEqual(uploader.publish(bep, root / 'out'), 0)
                run.assert_not_called()
            bep.write_text(json.dumps(dict(
                id=dict(testResult=dict(label='//missing:summary')),
                testResult=dict(status='FAILED'))))
            with self.assertRaises(ValueError):
                uploader.collect(bep)


if __name__ == '__main__':
    unittest.main()
