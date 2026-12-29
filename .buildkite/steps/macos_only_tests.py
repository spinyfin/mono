#!/usr/bin/env python3
"""The tests outside the Apple directories that only mac-app-build can run.

bazel-build-test runs `//...`, less the Apple directories, on the bazel-any
queue, which mixes macOS and Linux agents. On a Linux agent Bazel skips every
target that is incompatible with Linux, directly or through a dependency, and
the step still passes. mac-app-build always runs on a Mac, so it runs those
tests. This is the one definition of which they are: mac-app-build.sh runs
this file as a script, and mac_app_build_decision.py imports it, so what the
step tests and what selects the step cannot differ.

A selected test is a test rule that is not tagged `manual`, is incompatible
with Linux, is compatible with macOS, and is not already tested by one of
mac-app-build.sh's `/...` patterns: it is neither under one of those
directories nor listed by a test_suite there. Nothing here lists a test.

`bazel query` does not evaluate platforms: it follows every branch of every
`select()`, so a test that depends on a macOS-only target on macOS alone would
look incompatible with Linux. `cquery` for a Linux platform needs Linux
toolchains. So the graph is read with `--proto:flatten_selects=false`, which
keeps the branches apart, and each platform's branches are followed here. A
condition that cannot be evaluated from the platform alone is followed on both.

As a script it prints one label per line, and exits non-zero if the query
fails or selects nothing: an empty selection means the selection is broken, not
that there is nothing to test.
"""

import json
import os
import shlex
import shutil
import subprocess
import sys

# The directories mac-app-build.sh builds and tests with `/...`.
APPLE_PATTERNS = ('//tools/boss/app-macos/...', '//tools/boss/app-ios/...', '//tools/boss/installer/...',
                  '//lib/swift/...', '//tools/capture-service/macos/...')

# What `bazel query //...` needs for `select_tests` to read its output.
GRAPH_OPTIONS = ('--output=streamed_jsonproto', '--noproto:default_values',
                 '--proto:flatten_selects=false')

# The constraint values of the Linux agents bazel-build-test can land on, and of
# the macos-arm64 queue.
LINUX = frozenset({'@platforms//os:linux', '@platforms//cpu:x86_64'})
MACOS = frozenset({'@platforms//os:macos', '@platforms//os:osx',
                   '@platforms//cpu:arm64', '@platforms//cpu:aarch64'})

_DEFAULT = '//conditions:default'


class SelectionError(Exception):
    """The set of macOS-only tests could not be determined."""


def _strings(value):
    """Every string anywhere inside a decoded JSON value."""
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from _strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from _strings(item)


def _labels(mapping, *ignored):
    """The labels in a proto attribute or select entry, less the `ignored` keys."""
    for key, value in mapping.items():
        if key not in ignored:
            yield from (text for text in _strings(value) if text.startswith(('//', '@')))


def _values(rule, name):
    for attribute in rule.get('attribute', []):
        if attribute.get('name') == name:
            return list(_labels(attribute, 'name', 'type'))
    return []


def _tags(rule):
    for attribute in rule.get('attribute', []):
        if attribute.get('name') == 'tags':
            return attribute.get('stringListValue', [])
    return []


def _matches(condition, platform, rules):
    """Whether `platform` satisfies a select() condition; None if that cannot be told."""
    if condition.startswith('@platforms//'):
        return condition in platform
    rule = rules.get(condition)
    if rule is None or rule.get('ruleClass') != 'config_setting':
        return None
    constraints = _values(rule, 'constraint_values')
    if any(value.startswith('@platforms//') and value not in platform for value in constraints):
        return False
    other = {'values', 'flag_values', 'define_values'} & {a.get('name') for a in rule.get('attribute', [])}
    if other or not constraints or not all(value.startswith('@platforms//') for value in constraints):
        return None
    return True


def _branches(element, platform, rules):
    """The entries of one select() that `platform` may take."""
    matched, unknown, default = [], [], []
    for entry in element.get('entries', []):
        if entry.get('label') == _DEFAULT:
            default.append(entry)
            continue
        result = _matches(entry.get('label', ''), platform, rules)
        if result:
            matched.append(entry)
        elif result is None:
            unknown.append(entry)
    return matched + unknown + ([] if matched else default)


def _elements(attribute):
    return attribute.get('selectorList', {}).get('elements', [])


def _directly_incompatible(name, platform, rules):
    """Whether `name`'s own target_compatible_with rules out `platform`."""
    constraints = []
    for attribute in rules[name].get('attribute', []):
        if attribute.get('name') != 'target_compatible_with':
            continue
        if attribute.get('type') != 'SELECTOR_LIST':
            constraints += _labels(attribute, 'name', 'type')
            continue
        for element in _elements(attribute):
            for entry in _branches(element, platform, rules):
                condition = entry.get('label', '')
                if condition != _DEFAULT and _matches(condition, platform, rules) is None:
                    raise SelectionError('%s selects its target_compatible_with on %s, which cannot be '
                                         'evaluated here' % (name, condition))
                constraints += _labels(entry, 'label')
    for constraint in constraints:
        if not constraint.startswith('@platforms//'):
            raise SelectionError('%s is compatible with %s, which this does not know for either '
                                 'platform' % (name, constraint))
    return any(constraint not in platform for constraint in constraints)


def _dependencies(rule, platform, rules):
    """The inputs of `rule` on `platform`: all of them, less other platforms' branches."""
    taken, not_taken = set(), set()
    for attribute in rule.get('attribute', []):
        if attribute.get('type') != 'SELECTOR_LIST':
            taken.update(_labels(attribute, 'name', 'type'))
            continue
        for element in _elements(attribute):
            branches = _branches(element, platform, rules)
            for entry in element.get('entries', []):
                (taken if entry in branches else not_taken).update(_labels(entry, 'label'))
    return [label for label in rule.get('ruleInput', []) if label in taken or label not in not_taken]


def _incompatible(roots, platform, rules, outputs):
    """{rule: whether Bazel skips it on `platform`} for `roots` and what they depend on."""
    result, expanded = {}, {}
    pending = list(roots)
    while pending:
        name = pending[-1]
        if name in result:
            pending.pop()
            continue
        if name not in expanded:
            found = (outputs.get(label, label) for label in _dependencies(rules[name], platform, rules))
            expanded[name] = [label for label in found if label in rules and label != name]
            pending.extend(label for label in expanded[name]
                           if label not in result and label not in expanded)
            continue
        pending.pop()
        result[name] = (_directly_incompatible(name, platform, rules)
                        or any(result.get(label, False) for label in expanded[name]))
    return result


def _under_apple_patterns(label):
    package = label.partition(':')[0]
    return any(package == pattern[:-len('/...')] or package.startswith(pattern[:-len('...')])
               for pattern in APPLE_PATTERNS)


def _covered(rules):
    """The rules mac-app-build.sh's `/...` patterns already test.

    A wildcard expands the test_suites it matches, so a suite there covers
    its tests wherever they are.
    """
    covered = {name for name in rules if _under_apple_patterns(name)}
    pending = [name for name in covered
               if rules[name].get('ruleClass') == 'test_suite' and 'manual' not in _tags(rules[name])]
    while pending:
        for label in _values(rules[pending.pop()], 'tests'):
            if label in rules and label not in covered:
                covered.add(label)
                if rules[label].get('ruleClass') == 'test_suite':
                    pending.append(label)
    return covered


def select_tests(graph):
    """The macOS-only test labels in `graph`, the output of a GRAPH_OPTIONS query."""
    rules, outputs = {}, {}
    for line in graph.splitlines():
        if not line.strip():
            continue
        try:
            target = json.loads(line)
        except ValueError as error:
            raise SelectionError('bazel query printed a line that is not JSON: %s' % error)
        if target.get('type') != 'RULE':
            continue
        rule = target.get('rule', {})
        name = rule.get('name', '')
        if not name.startswith('//'):
            continue
        rules[name] = rule
        for output in rule.get('ruleOutput', []):
            outputs[output] = name
    covered = _covered(rules)
    # Bazel requires the class of every test rule, and of no other, to end in _test.
    tests = [name for name, rule in rules.items()
             if rule.get('ruleClass', '').endswith('_test')
             and 'manual' not in _tags(rule) and name not in covered]
    linux = _incompatible(tests, LINUX, rules, outputs)
    macos = _incompatible(tests, MACOS, rules, outputs)
    selected = sorted(name for name in tests if linux[name] and not macos[name])
    if not selected:
        raise SelectionError('no macOS-only test among the %d test rules bazel query listed; '
                             'the selection is broken' % len(tests))
    return selected


def main():
    bazel = os.environ.get('CI_REAL_BAZEL') or shutil.which('bazel')
    if not bazel:
        print('[macos-only-tests] error: bazel binary not found', file=sys.stderr)
        return 1
    argv = [bazel] + shlex.split(os.environ.get('CI_BAZEL_STARTUP_FLAGS', ''))
    argv += ['query', '--color=no', '--curses=no', '--noshow_progress', *GRAPH_OPTIONS, '//...']
    # stderr is left on the step log; only stdout is the graph.
    result = subprocess.run(argv, stdout=subprocess.PIPE)
    if result.returncode != 0:
        print('[macos-only-tests] error: bazel query FAILED (exit %s)' % result.returncode, file=sys.stderr)
        return 1
    try:
        selected = select_tests(result.stdout.decode('utf-8', 'replace'))
    except SelectionError as error:
        print('[macos-only-tests] error: %s' % error, file=sys.stderr)
        return 1
    print('\n'.join(selected))
    return 0


if __name__ == '__main__':
    sys.exit(main())
