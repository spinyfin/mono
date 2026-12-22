#!/usr/bin/env python3
"""Probe CHECKS config paths using Checkleft's authoritative change plan."""

import os
import posixpath
import re
import subprocess
import sys

from mac_app_build_decision import CannotDecide, parse_name_status_entries

CHECKS_CONFIG_NAMES = ('CHECKS.yaml', 'CHECKS.toml')
GIT_TIMEOUT_SECS = 60


class ScopeError(Exception):
    """The changed file set could not be resolved reliably."""


def is_checks_config_path(path):
    return posixpath.basename(path) in CHECKS_CONFIG_NAMES


def parse_name_status(data):
    try:
        return parse_name_status_entries(data)
    except CannotDecide as error:
        raise ScopeError(str(error)) from error


def read_plan(root):
    try:
        result = subprocess.run(
            ['bin/checkleft', 'show-plan'], cwd=root,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
    except OSError as error:
        raise ScopeError('cannot start bin/checkleft show-plan: %s' % error) from error
    if result.returncode:
        raise ScopeError('bin/checkleft show-plan failed (exit %s): %s' %
                         (result.returncode, result.stderr.strip()))
    fields = {}
    for line in result.stdout.splitlines():
        key, sep, value = line.partition('=')
        if not sep or key in fields:
            raise ScopeError('malformed checkleft show-plan output: %r' % result.stdout)
        fields[key] = value
    base = fields.get('base_sha', '')
    scenario = fields.get('scenario', '')
    known_scenario = (scenario in ('local', 'merge-queue', 'push-to-default')
                      or re.fullmatch(r'(pull-request|push-to-branch)\(.+\)', scenario))
    if (not re.fullmatch(r'[0-9a-f]{40}|[0-9a-f]{64}', base)
            or not known_scenario or not fields.get('changed_files', '').isdigit()
            or 'plan' in fields):
        raise ScopeError('empty or malformed checkleft show-plan: %r' % result.stdout)
    return scenario, base


class Git:
    """Thin wrapper around git invocations; tests may substitute a fake."""

    def __init__(self, root, run=subprocess.run, timeout=GIT_TIMEOUT_SECS):
        self.root = root
        self.run = run
        self.timeout = timeout

    def _exec(self, args):
        argv = ['git'] + list(args)
        try:
            return self.run(
                argv,
                cwd=self.root,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=self.timeout,
            )
        except subprocess.TimeoutExpired:
            raise ScopeError('git %s timed out after %ss' % (args[0], self.timeout))
        except OSError as error:
            raise ScopeError('git %s could not be started: %s' % (args[0], error))

    def output(self, *args, what=None):
        result = self._exec(args)
        if result.returncode != 0:
            stderr = result.stderr.decode('utf-8', 'replace').strip()
            detail = ': %s' % stderr if stderr else ''
            raise ScopeError('%s failed (exit %s)%s' % (what or ('git ' + args[0]), result.returncode, detail))
        return result.stdout


def parse_nul_paths(data):
    fields = data.decode('utf-8', 'surrogateescape').split('\0')
    if fields and fields[-1] == '':
        fields.pop()
    return [field for field in fields if field]


def find_changed_checks_configs(git):
    """Return (scenario, base_sha, matched_entries)."""
    scenario, base_sha = read_plan(git.root)
    include_working_tree = scenario == 'local'

    if include_working_tree:
        diff_data = git.output('diff', '--name-status', '-z', '--no-renames', base_sha, what='git diff')
        entries = parse_name_status(diff_data)
        untracked_data = git.output('ls-files', '--others', '--exclude-standard', '-z', what='git ls-files')
        for path in parse_nul_paths(untracked_data):
            entries.append(('A', path))
    else:
        diff_data = git.output('diff', '--name-status', '-z', '--no-renames', base_sha, 'HEAD', what='git diff')
        entries = parse_name_status(diff_data)

    matched = [(status, path) for status, path in entries if is_checks_config_path(path)]
    return (scenario, base_sha, matched)


def _format_path_for_display(path):
    return path.replace('\\', '\\\\').replace('\n', '\\n').replace('\r', '\\r').replace('\t', '\\t')


def main(argv=None):
    del argv
    git = Git(os.getcwd())
    try:
        scenario, base_sha, matched = find_changed_checks_configs(git)
    except ScopeError as error:
        print('[checks-scope] error: %s' % error, file=sys.stderr)
        return 2

    print('[checks-scope] scenario=%s base_sha=%s config_changes=%d' % (scenario, base_sha, len(matched)), file=sys.stderr)
    for status, path in matched:
        print('%s %s' % (status, _format_path_for_display(path)))
    return 0


if __name__ == '__main__':
    sys.exit(main())
