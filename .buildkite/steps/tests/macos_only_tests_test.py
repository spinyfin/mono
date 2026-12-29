"""Which tests macos_only_tests.py takes from a Bazel graph."""
import json
import os
from pathlib import Path
import sys
import unittest

WORKSPACE = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
sys.path.insert(0, str(WORKSPACE / '.buildkite' / 'steps'))

import macos_only_tests  # noqa: E402

MACOS = '@platforms//os:macos'
LINUX = '@platforms//os:linux'
NEVER = '@platforms//:incompatible'
DEFAULT = '//conditions:default'


def labels(name, *values):
    return dict(name=name, type='STRING_LIST' if name == 'tags' else 'LABEL_LIST',
                stringListValue=list(values))


def select(name, branches):
    """A select() as --proto:flatten_selects=false prints it."""
    entries = [dict(label=condition, stringListValue=list(values)) if values else dict(label=condition)
               for condition, values in branches.items()]
    return dict(name=name, type='SELECTOR_LIST',
                selectorList=dict(type='LABEL_LIST', elements=[dict(entries=entries)]))


def rule(name, kind='sh_test', inputs=(), outputs=(), attributes=()):
    body = dict(name=name, ruleClass=kind, ruleInput=list(inputs), ruleOutput=list(outputs),
                attribute=list(attributes))
    return json.dumps(dict(type='RULE', rule=body))


def mac_only(name, **kwargs):
    kwargs.setdefault('attributes', [labels('target_compatible_with', MACOS)])
    return rule(name, **kwargs)


# Every graph below has this one, so a test that expects nothing else to be
# selected is not an empty selection.
ANCHOR = '//a:anchor_test'


class SelectionTest(unittest.TestCase):
    def assert_selects(self, expected, *rules):
        graph = '\n'.join((mac_only(ANCHOR),) + rules)
        self.assertEqual(macos_only_tests.select_tests(graph), sorted([ANCHOR] + expected))

    def test_platform_constraint_on_the_test_itself(self):
        self.assert_selects(
            ['//a:osx_test'],
            rule('//a:osx_test', attributes=[labels('target_compatible_with', '@platforms//os:osx')]),
            rule('//a:linux_test', attributes=[labels('target_compatible_with', LINUX)]),
            rule('//a:portable_test'),
            rule('//a:never_test', attributes=[labels('target_compatible_with', NEVER)]))

    def test_incompatibility_is_inherited_through_dependencies_and_generated_files(self):
        self.assert_selects(
            ['//a:uses_output_test', '//a:uses_rule_test'],
            mac_only('//a:tool', kind='genrule', outputs=['//a:tool.out']),
            rule('//a:lib', kind='rust_library', inputs=['//a:tool']),
            rule('//a:uses_rule_test', inputs=['//a:lib']),
            rule('//a:uses_output_test', inputs=['//a:tool.out', '@zsh//:zsh']))

    def test_only_the_branch_a_platform_takes_is_followed(self):
        self.assert_selects(
            ['//a:needs_mac_on_every_platform_test'],
            mac_only('//a:mac_tool', kind='genrule'),
            rule('//a:anything', kind='genrule'),
            # A dependency only the Mac branch takes does not stop Linux.
            rule('//a:portable_test', inputs=['//a:mac_tool', '//a:anything'],
                 attributes=[select('data', {MACOS: ['//a:mac_tool'], DEFAULT: ['//a:anything']})]),
            # The same label outside the select() does.
            rule('//a:needs_mac_on_every_platform_test', inputs=['//a:mac_tool', '//a:anything'],
                 attributes=[select('data', {MACOS: ['//a:anything']}), labels('args', '//a:mac_tool')]))

    def test_selected_compatibility_and_config_settings(self):
        def setting(name, *constraints):
            return rule(name, kind='config_setting',
                        attributes=[labels('constraint_values', *constraints)])
        self.assert_selects(
            ['//a:swift_test', '//a:uses_mac_tool_test'],
            rule('//a:swift_test', attributes=[select(
                'target_compatible_with', {MACOS: [], '@platforms//os:ios': [], DEFAULT: [NEVER]})]),
            setting('//a:darwin_arm64', '@platforms//os:osx', '@platforms//cpu:aarch64'),
            setting('//a:linux_x64', LINUX, '@platforms//cpu:x86_64'),
            mac_only('//a:mac_tool', kind='genrule'),
            rule('//a:portable_tool', kind='genrule'),
            rule('//a:uses_mac_tool_test', inputs=['//a:mac_tool', '//a:portable_tool'], attributes=[
                select('data', {'//a:darwin_arm64': ['//a:portable_tool'],
                                '//a:linux_x64': ['//a:mac_tool'],
                                DEFAULT: ['//a:portable_tool']})]))

    def test_manual_tests_and_non_tests_are_left_out(self):
        self.assert_selects(
            [],
            mac_only('//a:live_test', attributes=[labels('target_compatible_with', MACOS),
                                                  labels('tags', 'manual')]),
            mac_only('//a:tool', kind='rust_binary'))

    def test_tests_the_apple_patterns_already_run_are_left_out(self):
        self.assert_selects(
            [],
            mac_only('//tools/boss/installer:payload_test'),
            mac_only('//lib/swift/viewer:viewer_test'),
            # A wildcard expands a test_suite, wherever its tests are.
            rule('//tools/boss/installer:contract_tests', kind='test_suite', attributes=[
                labels('tests', '//b:contract_test')]),
            mac_only('//b:contract_test'))

    def test_an_empty_selection_is_an_error(self):
        for graph in ['', rule('//a:portable_test'), mac_only('//a:tool', kind='genrule')]:
            with self.subTest(graph=graph):
                with self.assertRaisesRegex(macos_only_tests.SelectionError, 'no macOS-only test'):
                    macos_only_tests.select_tests(graph)

    def test_a_graph_it_cannot_read_is_an_error(self):
        for graph, because in [
            (mac_only(ANCHOR) + '\nWARNING: not a rule', 'not JSON'),
            (rule('//a:x_test', attributes=[labels('target_compatible_with', '//a:custom')]),
             'is compatible with //a:custom'),
            (rule('//a:x_test', attributes=[select('target_compatible_with', {'//a:unknown': [NEVER]})]),
             'cannot be evaluated'),
        ]:
            with self.subTest(because=because):
                with self.assertRaisesRegex(macos_only_tests.SelectionError, because):
                    macos_only_tests.select_tests(graph)


if __name__ == '__main__':
    unittest.main()
