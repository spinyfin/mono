"""Behavioral coverage for Checkleft's automatic config scope expansion."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

BIN = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE'] / 'tools/checkleft/checkleft'


def git(root, *args):
    result = subprocess.run(['git', *args], cwd=root, capture_output=True, text=True, check=True)
    return result.stdout.strip()


def write(root, path, text):
    target = root / path
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(text)


def rule(extension, pattern='BAD', exclude=False):
    if extension == 'yaml':
        return ("checks:\n  - id: test/content\n    check: text/forbidden-pattern\n"
                "    include: ['**/*.txt']\n    policy:\n      changed_lines_only: true\n"
                "    config:\n      surfaces: [files]\n      patterns:\n"
                "        - name: bad\n          pattern: '" + pattern + "'\n"
                "          message: bad content\n          severity: error\n"
                + ("exclude_files: ['**/*.txt']\n" if exclude else ""))
    return (("exclude_files = ['**/*.txt']\n" if exclude else "")
            + "[[checks]]\nid = 'test/content'\ncheck = 'text/forbidden-pattern'\n"
            "include = ['**/*.txt']\n[checks.policy]\nchanged_lines_only = true\n"
            "[checks.config]\nsurfaces = ['files']\n[[checks.config.patterns]]\n"
            "name = 'bad'\npattern = '" + pattern + "'\nmessage = 'bad content'\nseverity = 'error'\n")


class ConfigScopeTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ['TEST_TMPDIR'])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        git(self.root, 'init', '-q')
        git(self.root, 'symbolic-ref', 'HEAD', 'refs/heads/main')
        git(self.root, 'config', 'user.email', 'test@example.com')
        git(self.root, 'config', 'user.name', 'Test User')

    def commit(self, message):
        git(self.root, 'add', '-A')
        git(self.root, 'commit', '-qm', message)
        return git(self.root, 'rev-parse', 'HEAD')

    def run_checks(self, env=None, args=()):
        clean = {key: os.environ[key] for key in ('PATH', 'TEST_TMPDIR')}
        clean.update(HOME=str(self.root), TMPDIR=os.environ['TEST_TMPDIR'], GIT_CONFIG_NOSYSTEM='1', CI='true')
        # Match the existing Rust test shards: deserialize the Bazel-built
        # bundled checks instead of JIT-compiling them for every fixture HOME.
        cache = Path(os.environ['TEST_SRCDIR']) / os.environ['CHECKLEFT_PRECOMPILED_CWASM_DIR']
        self.assertTrue(cache.is_dir(), 'precompiled checks must be staged')
        clean['CHECKLEFT_CWASM_CACHE_DIR'] = str(cache)
        clean.update(env or {})
        return subprocess.run([str(BIN), 'run', '--format=json', *args], cwd=self.root,
                              env=clean, capture_output=True, text=True)

    def assert_violation(self, output, path):
        self.assertEqual(output.returncode, 1, output.stdout + output.stderr)
        json.loads(output.stdout)  # Expanded coverage must still emit one JSON document.
        self.assertIn(path, output.stdout)

    def test_config_operations_and_scoped_untouched_lines(self):
        # Every format, placement and operation exercises real resolution and execution.
        for extension in ('yaml', 'toml'):
            for directory in ('', 'sub/'):
                for operation in ('add', 'edit', 'rename-in', 'rename-out', 'move', 'delete'):
                    with self.subTest(extension=extension, directory=directory, operation=operation):
                        with tempfile.TemporaryDirectory(dir=os.environ['TEST_TMPDIR']) as name:
                            old_root = self.root
                            self.root = Path(name)
                            git(self.root, 'init', '-q')
                            git(self.root, 'symbolic-ref', 'HEAD', 'refs/heads/main')
                            git(self.root, 'config', 'user.email', 'test@example.com')
                            git(self.root, 'config', 'user.name', 'Test User')
                            config = directory + 'CHECKS.' + extension
                            # Parent rule becomes effective on deleting/renaming an override.
                            if directory:
                                write(self.root, 'CHECKS.' + extension, rule(extension))
                            write(self.root, directory + 'untouched.txt', 'BAD\n')
                            write(self.root, directory + 'changed.txt', 'BAD\nold clean line\n')
                            if directory:
                                write(self.root, 'outside.txt', 'BAD\n')
                            exposed = not directory and operation in ('delete', 'rename-out', 'move')
                            target = 'retained/' if exposed else directory
                            if exposed:
                                write(self.root, 'retained/CHECKS.' + extension, rule(extension))
                                write(self.root, 'retained/untouched.txt', 'BAD\n')
                                write(self.root, 'retained/changed.txt', 'BAD\nold clean line\n')
                            if operation == 'rename-in':
                                write(self.root, directory + 'saved', rule(extension))
                            elif operation in ('rename-out', 'move', 'delete'):
                                write(self.root, config, rule(extension, exclude=True))
                            elif operation == 'edit':
                                write(self.root, config, rule(extension, 'UNUSED'))
                            base = self.commit('base')
                            git(self.root, 'checkout', '-qb', 'feature')
                            if operation in ('add', 'edit'):
                                write(self.root, config, rule(extension))
                            elif operation == 'rename-in':
                                git(self.root, 'mv', directory + 'saved', config)
                            elif operation == 'rename-out':
                                git(self.root, 'mv', config, directory + 'saved')
                            elif operation == 'move':
                                # Moving out exposes inherited rules in the old directory;
                                # the new config also changes rules in its destination.
                                write(self.root, directory + 'new/untouched.txt', 'BAD\n')
                                git(self.root, 'mv', config, directory + 'new/CHECKS.' + extension)
                                write(self.root, directory + 'new/CHECKS.' + extension, rule(extension))
                            else:
                                git(self.root, 'rm', config)
                            write(self.root, target + 'changed.txt', 'BAD\nnew clean line\n')
                            self.commit('change config')
                            output = self.run_checks(args=('--base-ref', base))
                            self.assert_violation(output, target + 'untouched.txt')
                            self.assertIn(target + 'changed.txt', output.stdout)
                            if directory:
                                self.assertNotIn('outside.txt', output.stdout)
                            self.root = old_root

    def test_ordinary_diff_and_integrity_scan(self):
        write(self.root, 'CHECKS.yaml', rule('yaml'))
        write(self.root, 'untouched.txt', 'BAD\n')
        write(self.root, 'changed.txt', 'BAD\nclean\n')
        base = self.commit('base')
        write(self.root, 'changed.txt', 'BAD\nnew clean\n')
        self.commit('ordinary edit')
        output = self.run_checks(args=('--base-ref', base))
        self.assertEqual(output.returncode, 0, output.stdout + output.stderr)
        self.assert_violation(self.run_checks(args=('--all',)), 'untouched.txt')

    def test_local_uncommitted_and_untracked_configs(self):
        write(self.root, 'CHECKS.yaml', rule('yaml', 'UNUSED'))
        write(self.root, 'sub/untouched.txt', 'BAD\n')
        self.commit('base')
        write(self.root, 'clean.txt', 'clean\n')
        self.commit('ordinary main edit')
        write(self.root, 'CHECKS.yaml', rule('yaml'))
        self.assert_violation(self.run_checks(), 'sub/untouched.txt')
        write(self.root, 'CHECKS.yaml', rule('yaml', 'UNUSED'))
        write(self.root, 'sub/CHECKS.toml', rule('toml'))
        self.assert_violation(self.run_checks(), 'sub/untouched.txt')

    def test_change_size_uses_original_diff_during_expansion(self):
        config = rule('yaml', 'UNUSED') + "  - id: change/file-count\n    config:\n      max_files: 1\n"
        write(self.root, 'CHECKS.yaml', config)
        for name in ('one.txt', 'two.txt', 'three.txt'):
            write(self.root, name, 'clean\n')
        base = self.commit('base')
        write(self.root, 'CHECKS.yaml', config + '# config edit\n')
        self.commit('only config changes')
        output = self.run_checks(args=('--base-ref', base))
        self.assertEqual(output.returncode, 0, output.stdout + output.stderr)
        write(self.root, 'one.txt', 'new clean\n')
        write(self.root, 'two.txt', 'new clean\n')
        self.commit('two changed content files')
        output = self.run_checks(args=('--base-ref', base))
        self.assertEqual(output.returncode, 1, output.stdout + output.stderr)
        self.assertIn('change/file-count', output.stdout)

    def test_native_buildkite_batch_and_missing_base(self):
        write(self.root, 'CHECKS.yaml', rule('yaml', 'UNUSED'))
        write(self.root, 'untouched.txt', 'BAD\n')
        base = self.commit('base')
        write(self.root, 'CHECKS.yaml', rule('yaml'))
        self.commit('first PR changes config')
        write(self.root, 'clean.txt', 'clean\n')
        self.commit('second PR')
        env = dict(BUILDKITE='true', BUILDKITE_GITHUB_EVENT='merge_group', BUILDKITE_PULL_REQUEST='false',
                   BUILDKITE_BRANCH='batch', BUILDKITE_MERGE_QUEUE_BASE_COMMIT=base)
        self.assert_violation(self.run_checks(env), 'untouched.txt')
        del env['BUILDKITE_MERGE_QUEUE_BASE_COMMIT']
        missing = self.run_checks(env)
        self.assertEqual(missing.returncode, 3, missing.stdout + missing.stderr)
        self.assertIn('BUILDKITE_MERGE_QUEUE_BASE_COMMIT', missing.stderr)
        env['BUILDKITE_MERGE_QUEUE_BASE_COMMIT'] = 'not-a-sha'
        malformed = self.run_checks(env)
        self.assertEqual(malformed.returncode, 3, malformed.stdout + malformed.stderr)
        self.assertIn('full commit SHA', malformed.stderr)
        env['BUILDKITE_MERGE_QUEUE_BASE_COMMIT'] = 'f' * 40
        unreachable = self.run_checks(env)
        self.assertEqual(unreachable.returncode, 3, unreachable.stdout + unreachable.stderr)
        self.assertIn('base', unreachable.stderr.lower())

    def test_native_shallow_fetch(self):
        write(self.root, 'CHECKS.yaml', rule('yaml', 'UNUSED'))
        write(self.root, 'untouched.txt', 'BAD\n')
        base = self.commit('base')
        write(self.root, 'CHECKS.yaml', rule('yaml'))
        self.commit('first PR')
        write(self.root, 'clean.txt', 'clean\n')
        self.commit('second PR')
        with tempfile.TemporaryDirectory(dir=os.environ['TEST_TMPDIR']) as name:
            clone = Path(name) / 'clone'
            git(self.root, 'clone', '-q', '--depth=1', self.root.as_uri(), str(clone))
            old_root, self.root = self.root, clone
            output = self.run_checks(dict(BUILDKITE='true', BUILDKITE_GITHUB_EVENT='merge_group',
                                         BUILDKITE_MERGE_QUEUE_BASE_COMMIT=base))
            self.assert_violation(output, 'untouched.txt')
            self.root = old_root


if __name__ == '__main__':
    unittest.main()
