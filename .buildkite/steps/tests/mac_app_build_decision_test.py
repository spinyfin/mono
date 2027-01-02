"""Unit tests for the decision mac-app-build-decide.sh acts on.

The rule is exercised on changed-file sets against a small repository on disk
and a recorded dependency graph; git and bazel are replaced by a function. The
last class checks that pipeline.yml, the release fragment, the two
uploaded fragments, mac-app-build.sh and the rule in the script still
describe the same thing.
"""
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

WORKSPACE = Path(os.environ['TEST_SRCDIR']) / os.environ['TEST_WORKSPACE']
BUILDKITE = WORKSPACE / '.buildkite'
sys.path.insert(0, str(BUILDKITE / 'steps'))

spec = importlib.util.spec_from_file_location(
    'decision', BUILDKITE / 'steps' / 'mac_app_build_decision.py')
decision = importlib.util.module_from_spec(spec)
spec.loader.exec_module(decision)

MODULE_BAZEL = '''
# "//commented/out:label.patch" is not an input.
single_version_override(
    module_name = "rules_rust",
    patches = ["//third_party/patches:rules_rust.patch"],
)
bazel_dep(name = "rules_cc", version = "1.0")  # "@rules_cc//cc:defs.bzl" is external
tmux = use_repo_rule("//tools/test-sandbox:repositories.bzl", "host_tmux_repository")
tmux(name = "host_tmux", visible_to = ["@@//tools/cube:__pkg__"])
crate.from_cargo(cargo_lockfile = "//:Cargo.lock", manifests = ["//:Cargo.toml"])
register_toolchains("@rust_toolchains//:all")
register_toolchains(
    "//third_party/prost:prost_toolchain",
)
include("//tools:extra.MODULE.bazel")
'''

FILES = {
    'MODULE.bazel': MODULE_BAZEL,
    'tools/extra.MODULE.bazel': 'register_toolchains("//tools/wasm:all")\n',
    '.bazelrc': '\n'.join([
        '# test --run_under=//tools/commented:out',
        'build:ci-strip --@rules_rust//rust/settings:extra_rustc_flag=-Cstrip=symbols',
        'common --registry=https://bcr.bazel.build/',
        'test --run_under=//tools/test-sandbox:hermetic_test_wrapper  # see //not/a:target',
        'import %workspace%/.ci.bazelrc',
    ]),
    '.ci.bazelrc': 'build:ci --color=yes\ntry-import %workspace%/tools/ci/remote.rc\n',
    'tools/ci/remote.rc': 'build --remote_timeout=60\n',
    'BUILD.bazel': '',
    'CHECKS.yaml': '',
    'Cargo.lock': '',
    'Cargo.toml': '[workspace]\nmembers = [\n  "lib/rust/util",  # a member the lockfile below does not know\n  "tools/boss/engine/core",\n]\n',
    'MODULE.bazel.lock': json.dumps({'moduleExtensions': {'crate': {'general': {'recordedInputs': [
        'FILE:@@//Cargo.toml 00', 'FILE:@@//Cargo.lock 00', 'FILE:@@//tools/boss/engine/core/Cargo.toml 00',
        'FILE:@@//tools/wasm/Cargo.toml 00', 'FILE:@@other+//Cargo.toml 00', 'REPO_MAPPING:@@//,foo bar']}}}}),
    'docs/guide.md': '',
    'third_party/patches/BUILD.bazel': '',
    'third_party/patches/rules_rust.patch': '',
    'third_party/prost/BUILD.bazel': '',
    'tools/BUILD.bazel': '',
    'tools/wasm/BUILD.bazel': '',
    'tools/wasm/toolchain.bzl': '',
    'tools/test-sandbox/BUILD.bazel': '',
    'tools/test-sandbox/hermetic_test_wrapper.sh': '',
    'tools/test-sandbox/repositories.bzl': 'load(":helpers.bzl", "x")\nTMUX = Label(":bundle_tmux.py")\n',
    'tools/test-sandbox/helpers.bzl': 'PIN = Label("//tools/cube:testdata/pin.json")\n',
    'tools/test-sandbox/bundle_tmux.py': '',
    'tools/cube/testdata/pin.json': '',
    'lib/swift/diff-viewer/BUILD.bazel': '',
    'lib/swift/diff-viewer/Model.swift': '',
    'tools/capture-service/macos/BUILD.bazel': '',
    'tools/capture-service/macos/Helper.swift': '',
    'tools/boss/app-ios/ClientKit/BUILD.bazel': '',
    'tools/boss/app-ios/ClientKit/Sources/Client.swift': '',
    'tools/boss/app-macos/BUILD.bazel': '',
    'tools/boss/app-macos/Sources/App.swift': '',
    'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh': '',
    'tools/boss/installer/BUILD.bazel': '',
    'tools/boss/installer/pkg.bzl': '',
    'tools/boss/installer/postinstall.sh': '',
    'tools/boss/build-info/BUILD.bazel': '',
    'tools/boss/build-info/version.in': '',
    'tools/boss/engine/core/BUILD.bazel': '',
    'tools/boss/engine/core/engine_binary.bzl': '',
    'tools/boss/engine/core/NOTES.md': '',
    'tools/boss/engine/core/src/main.rs': '',
    'tools/boss/engine/core/tests/opencode_dispatch.rs': '',
    'tools/boss/engine/core/testdata/fixtures/a.json': '',
    'tools/boss/engine/core/tests/coordinator_acceptance_scenarios.rs': '',
    'tools/boss/engine/core/tests/coordinator_codex_live.rs': '',
    'tools/boss/engine/app/BUILD.bazel': '',
    'tools/boss/engine/app/src/app.rs': '',
    'tools/boss/engine/app/src/app/tests/codex_handoff_transport.rs': '',
    'tools/boss/protocol/BUILD.bazel': '',
    'tools/boss/protocol/src/lib.rs': '',
    'tools/boss/docs/BUILD.bazel': '',
    'tools/boss/docs/designs/embedded.md': '',
    'tools/boss/docs/designs/other.md': '',
    'tools/checkleft/BUILD.bazel': '',
    'tools/checkleft/src/main.rs': '',
}

# What `bazel query //... --output=streamed_jsonproto` prints: every rule with
# its direct inputs. The app bundles the engine binary, as the real one does.
MACOS_ONLY = ['@platforms//os:macos']
RULES = {
    # The tests no line of CI names: the graph says only a Mac can run them.
    '//tools/boss/engine/core:opencode_dispatch_test': dict(
        kind='rust_test', compatible=['@platforms//os:osx'], inputs=[
            '//tools/boss/engine/core:tests/opencode_dispatch.rs',
            '//tools/boss/engine/core:engine',
        ]),
    '//tools/boss/engine/core:codex_handoff_transport_test': dict(
        kind='twin_test', compatible=MACOS_ONLY, inputs=['//tools/boss/engine/app:app_test']),
    '//tools/boss/engine/app:app_test': dict(kind='rust_test', inputs=[
        '//tools/boss/engine/app:src/app/tests/codex_handoff_transport.rs',
        '//tools/boss/engine/app:app',
    ]),
    '//tools/boss/engine/app:app': dict(inputs=['//tools/boss/engine/app:src/app.rs']),
    '//lib/swift/diff-viewer:DiffModel': dict(inputs=['//lib/swift/diff-viewer:Model.swift']),
    '//tools/capture-service/macos:capture-helper': dict(
        inputs=['//tools/capture-service/macos:Helper.swift']),
    '//tools/boss/app-ios/ClientKit:boss_client_kit': dict(
        inputs=['//tools/boss/app-ios/ClientKit:Sources/Client.swift']),
    '//tools/boss/app-macos:Boss': dict(inputs=[
        '//tools/boss/app-macos:Sources/App.swift',
        '//tools/boss/engine/core:engine',
        '@swiftpkg_sparkle//:Sparkle',
    ]),
    '//tools/boss/app-macos:BossTests': dict(inputs=['//tools/boss/app-macos:Boss']),
    '//tools/boss/installer:boss_pkg_payload': dict(inputs=[
        '//tools/boss/app-macos:Boss',
        '//tools/boss/installer:postinstall.sh',
        '//tools/boss/installer:version.txt',
    ]),
    '//tools/boss/installer:version': dict(
        inputs=['//tools/boss/build-info:version.in'],
        outputs=['//tools/boss/installer:version.txt']),
    '//tools/boss/engine/core:engine': dict(inputs=[
        '//tools/boss/engine/core:src/main.rs',
        '//tools/boss/engine/core:testdata',
        '//tools/boss/protocol:protocol',
        '//:CHECKS.yaml',
        '@@rules_rust++crate+mono_crates__serde-1.0.228//:serde',
    ]),
    '//tools/boss/protocol:protocol': dict(inputs=[
        '//tools/boss/protocol:src/lib.rs',
        '//tools/boss/docs:designs/embedded.md',
    ]),
    '//tools/checkleft:checkleft': dict(inputs=['//tools/checkleft:src/main.rs']),
    '//tools/test-sandbox:hermetic_test_wrapper': dict(
        inputs=['//tools/test-sandbox:hermetic_test_wrapper.sh']),
    '//third_party/prost:prost_toolchain': dict(inputs=['@protobuf//:protoc']),
    '//tools/wasm:wasm_toolchain': dict(inputs=[]),
}

# `//...` omits `manual` rules. The decision script queries these separately
# with MANUAL_RUST_QUERY (the same expression integrity uses) and walks them
# as extra roots, so a protocol-only edit still selects mac-app-build even
# when the live test itself is unchanged.
MANUAL_RULES = {
    '//tools/boss/engine/core:coordinator_codex_live_test': dict(inputs=[
        '//tools/boss/engine/core:tests/coordinator_acceptance_scenarios.rs',
        '//tools/boss/engine/core:tests/coordinator_codex_live.rs',
        '//tools/boss/protocol:protocol',
    ]),
}

# The .bzl files each package's BUILD file loads, for `buildfiles(...)`.
LOADS = {
    'tools/boss/installer': ['//tools/boss/installer:pkg.bzl'],
    'tools/boss/engine/core': ['//tools/boss/engine/core:engine_binary.bzl',
                               '@rules_rust//rust:defs.bzl'],
    'tools/wasm': ['//tools/wasm:toolchain.bzl'],
}

BASE = 'b' * 40


def graph_lines(rules=None):
    lines = []
    for name, rule in (RULES if rules is None else rules).items():
        body = dict(name=name, ruleClass=rule.get('kind', 'rule'), ruleInput=rule['inputs'])
        if rule.get('compatible'):
            body['attribute'] = [dict(name='target_compatible_with', type='LABEL_LIST',
                                      stringListValue=rule['compatible'])]
        if rule.get('outputs'):
            body['ruleOutput'] = rule['outputs']
        lines.append(json.dumps(dict(type='RULE', rule=body)))
    return '\n'.join(lines) + '\n'


class FakeTools:
    """Stands in for subprocess.run: answers the git and bazel commands the script runs."""

    def __init__(self, changes, graph=None, bazel_status=0, git_status=None, raises=None):
        self.diff = ''.join('%s\0%s\0' % change for change in changes).encode()
        self.graph = graph_lines() if graph is None else graph
        self.bazel_status = bazel_status
        self.git_status = git_status or {}
        self.raises = raises
        self.commands = []

    def __call__(self, argv, cwd=None, stdout=None, stderr=None, timeout=None):
        self.commands.append(argv)
        if argv[0] == 'git':
            status = self.git_status.get(argv[1], 0)
            out = {'merge-base': (BASE + '\n').encode(), 'diff': self.diff}.get(argv[1], b'')
            return subprocess.CompletedProcess(argv, status, out, b'git said no')
        assert 'query' in argv, argv
        if self.raises:
            raise self.raises
        if self.bazel_status:
            return subprocess.CompletedProcess(argv, self.bazel_status, b'', b'ERROR: no such package')
        query_file = next(arg.split('=', 1)[1] for arg in argv if arg.startswith('--query_file='))
        expression = Path(query_file).read_text()
        if '--output=streamed_jsonproto' in argv:
            if expression == decision.MANUAL_RUST_QUERY:
                return subprocess.CompletedProcess(
                    argv, 0, graph_lines(MANUAL_RULES).encode(), b'')
            assert expression == '//...', expression
            return subprocess.CompletedProcess(argv, 0, self.graph.encode(), b'')
        assert '--output=label' in argv and expression.startswith('buildfiles(set('), argv
        labels = set()
        for package in {label[2:].split(':')[0] for label in re.findall(r'"(//[^"]+)"', expression)}:
            labels.add('//%s:BUILD.bazel' % package)
            labels.update(LOADS.get(package, []))
        return subprocess.CompletedProcess(argv, 0, ('\n'.join(sorted(labels)) + '\n').encode(), b'')


class DecisionTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for path, text in FILES.items():
            self.write(path, text)

    def write(self, path, text=''):
        (self.root / path).parent.mkdir(parents=True, exist_ok=True)
        (self.root / path).write_text(text)

    def decide(self, changes, branch='boss/exec_1', tag='', sleep=None, clock=None, **tools):
        self.tools = FakeTools(changes, **tools)
        self.log = []
        self.sleeps = []
        kwargs = dict(run=self.tools, log=self.log.append,
                      sleep=sleep if sleep is not None else self.sleeps.append)
        if clock is not None:
            kwargs['clock'] = clock
        workspace = decision.Workspace(str(self.root), bazel=['bazel', '--max_idle_secs=300'],
                                       **kwargs)
        return decision.decide(workspace, branch=branch, tag=tag, default_branch='main')

    def assert_runs(self, changes, because, **kwargs):
        result = self.decide(changes, **kwargs)
        self.assertEqual(result.verdict, 'run', result.reasons)
        self.assertTrue(any(because in reason for reason in result.reasons), result.reasons)
        return result

    def assert_skips(self, changes, **kwargs):
        result = self.decide(changes, **kwargs)
        self.assertEqual(result.verdict, 'skip', result.reasons)
        self.assertEqual(result.summary, 'skipped: no macOS app/installer targets affected')
        return result

    def assert_undecided(self, changes, because, **kwargs):
        result = self.decide(changes, **kwargs)
        self.assertEqual(result.verdict, 'undecided', result.reasons)
        self.assertIn(because, result.reasons[0])
        return result

    # The cases the rule exists for.

    def test_app_only_change_runs(self):
        self.assert_runs([('M', 'tools/boss/app-macos/Sources/App.swift')],
                         'is under tools/boss/app-macos, which the step builds')

    def test_ios_only_change_runs_on_macos(self):
        self.assert_runs([('M', 'tools/boss/app-ios/ClientKit/Sources/Client.swift')],
                         'is under tools/boss/app-ios, which the step builds')

    def test_standalone_swift_change_runs(self):
        self.assert_runs([('M', 'lib/swift/diff-viewer/Model.swift')], 'is under lib/swift')

    def test_capture_helper_change_runs(self):
        self.assert_runs([('M', 'tools/capture-service/macos/Helper.swift')],
                         'is under tools/capture-service/macos')

    def test_opencode_dispatch_regression_runs_on_macos(self):
        self.assert_runs([('M', 'tools/boss/engine/core/tests/opencode_dispatch.rs')],
                         'is an input')

    def test_installer_change_runs(self):
        self.assert_runs([('M', 'tools/boss/installer/postinstall.sh')], 'tools/boss/installer')

    def test_file_the_step_script_uses_without_a_target_runs(self):
        self.assert_runs([('M', 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh')],
                         'which the step builds')

    def test_engine_only_change_runs_because_the_app_bundles_the_engine(self):
        result = self.assert_runs([('M', 'tools/boss/engine/core/src/main.rs')],
                                  "tools/boss/engine/core/src/main.rs is an input of the step's targets")
        self.assertEqual(result.summary,
                         'runs in full: 1 of 1 changed files can affect what mac-app-build runs')

    def test_transitive_dependency_change_runs(self):
        # Protocol is an input of the app-bundled engine and of the macOS-only
        # manual live test. Either root is enough; the test file is not edited.
        self.assert_runs([('M', 'tools/boss/protocol/src/lib.rs')], 'is an input')

    def test_macos_only_manual_live_test_source_runs(self):
        self.assert_runs(
            [('M', 'tools/boss/engine/core/tests/coordinator_acceptance_scenarios.rs')],
            'is an input of the step\'s targets')

    def test_transitive_dependency_of_a_macos_only_test_selects_the_step(self):
        # Two hops below codex_handoff_transport_test, through the test binary
        # of another package, and an input of nothing the patterns build.
        change = [('M', 'tools/boss/engine/app/src/app.rs')]
        self.assert_runs(change, 'tools/boss/engine/app/src/app.rs is an input')
        for branch in ['gh-readonly-queue/main/pr-4082', 'gh-readonly-queue/main/pr-4083']:
            result = self.decide(change, branch=branch)
            self.assertEqual((result.verdict, result.summary),
                             ('run', 'runs in full: this is a merge-queue build'))

    def test_new_macos_only_test_selects_the_step_without_being_named(self):
        self.write('tools/new/BUILD.bazel')
        self.write('tools/new/check.sh')
        rules = dict(RULES)
        rules['//tools/new:check_test'] = dict(
            kind='sh_test', compatible=MACOS_ONLY, inputs=['//tools/new:check.sh'])
        self.assert_runs([('M', 'tools/new/check.sh')], 'tools/new/check.sh is an input',
                         graph=graph_lines(rules))

    def test_change_to_a_test_that_also_runs_on_linux_skips(self):
        rules = dict(RULES)
        rules['//tools/checkleft:test'] = dict(
            kind='rust_test', inputs=['//tools/checkleft:src/main.rs'])
        self.assert_skips([('M', 'tools/checkleft/src/main.rs')], graph=graph_lines(rules))

    def test_graph_without_a_macos_only_test_cannot_be_decided(self):
        rules = {name: rule for name, rule in RULES.items() if not rule.get('compatible')}
        self.assert_undecided([('M', 'docs/guide.md')], 'selecting the macOS-only tests: no macOS-only test',
                              graph=graph_lines(rules))

    def test_manual_rust_query_matches_integrity_helper(self):
        script = (BUILDKITE / 'steps' / 'clippy-manual-targets.sh').read_text()
        # Shell source keeps extra backslashes inside the double-quoted query;
        # after expansion it is the same expression MANUAL_RUST_QUERY passes to
        # `bazel query`.
        self.assertIn(
            r"attr(tags, '\\bmanual\\b', kind('rust_.* rule', ${scope}))", script)
        self.assertEqual(
            decision.MANUAL_RUST_QUERY,
            r"attr(tags, '\bmanual\b', kind('rust_.* rule', //...))")
        integrity = (BUILDKITE / 'steps' / 'integrity-bazel.sh').read_text()
        mac = (BUILDKITE / 'steps' / 'mac-app-build.sh').read_text()
        for text in (integrity, mac):
            self.assertIn('source "$(dirname "${BASH_SOURCE[0]}")/clippy-manual-targets.sh"', text)
            self.assertRegex(text, r'if ! clippy_manual_targets; then')
        linux = (BUILDKITE / 'steps' / 'bazel-build-test.sh').read_text()
        self.assertIn('clippy_manual_targets -//tools/boss/app-macos/...', linux)

    def test_docs_only_change_skips(self):
        result = self.assert_skips([('M', 'docs/guide.md'), ('A', 'docs/new.md'),
                                    ('M', 'tools/boss/docs/designs/other.md')])
        self.assertIn('none of the 3 changed files is an input', result.reasons[0])

    def test_doc_compiled_into_the_engine_runs(self):
        self.assert_runs([('M', 'docs/guide.md'), ('M', 'tools/boss/docs/designs/embedded.md')],
                         'tools/boss/docs/designs/embedded.md is an input')

    def test_change_to_a_tool_the_step_does_not_build_skips(self):
        self.assert_skips([('M', 'tools/checkleft/src/main.rs'), ('M', 'tools/checkleft/BUILD.bazel')])

    def test_file_beside_an_input_that_no_target_uses_skips(self):
        self.assert_skips([('M', 'tools/boss/engine/core/NOTES.md')])

    # The fixed always-run list.

    def test_bazel_and_ci_configuration_changes_run(self):
        for path, why in [
            ('MODULE.bazel.lock', 'Bazel module configuration'),
            ('MODULE.bazel', 'Bazel module configuration'),
            ('tools/extra.MODULE.bazel', 'Bazel module configuration'),
            ('.bazelrc', 'Bazel rc file'),
            ('.ci.bazelrc', 'Bazel rc file'),
            ('.ci.darwin.startup.bazelrc', 'Bazel rc file'),
            ('.bazelrc.user', 'Bazel rc file'),
            ('.bazelversion', 'Bazel workspace configuration'),
            ('.bazelignore', 'Bazel workspace configuration'),
            ('.buildkite/pipeline.yml', 'CI configuration'),
            ('.buildkite/pipeline-verify.yml', 'CI configuration'),
            ('.buildkite/steps/mac-app-build.sh', 'CI configuration'),
            ('platforms/BUILD.bazel', 'platform definitions'),
        ]:
            with self.subTest(path=path):
                self.assert_runs([('M', 'docs/guide.md'), ('M', path)], '%s changed: %s' % (why, path))

    def test_similar_names_are_not_configuration(self):
        self.assert_skips([('M', 'docs/MODULE.bazel.md'), ('M', 'docs/bazelrc-notes.md'),
                           ('M', 'tools/buildkite/readme.md'), ('M', 'docs/platforms/x.md')])

    # Inputs Bazel's graph does not record.

    def test_file_named_by_module_bazel_runs(self):
        for path in ['third_party/patches/rules_rust.patch', 'Cargo.lock', 'Cargo.toml']:
            with self.subTest(path=path):
                self.assert_runs([('M', path)], '%s is named by MODULE.bazel' % path)

    def test_workspace_member_manifest_runs(self):
        # An engine member, a non-engine member the lockfile records, and a member only the
        # root Cargo.toml lists: crate_universe unifies features across all of them.
        for path in ['tools/boss/engine/core/Cargo.toml', 'tools/wasm/Cargo.toml', 'lib/rust/util/Cargo.toml']:
            with self.subTest(path=path):
                self.assert_runs([('M', path)], '%s is named by' % path)

    def test_manifest_of_another_repository_is_not_an_input(self):
        self.assertNotIn('Cargo.toml@other', decision.module_inputs(decision.Workspace(str(self.root))).paths)
        self.assert_skips([('M', 'docs/guide.md')])

    def test_unusable_lockfile_cannot_be_decided(self):
        self.write('MODULE.bazel.lock', '{not json')
        self.assert_undecided([('M', 'docs/guide.md')], 'cannot parse MODULE.bazel.lock')
        (self.root / 'MODULE.bazel.lock').unlink()
        self.assert_undecided([('M', 'docs/guide.md')], 'cannot read MODULE.bazel.lock')

    def test_file_read_by_a_repository_rule_runs(self):
        self.assert_runs([('M', 'tools/test-sandbox/repositories.bzl')], 'is named by MODULE.bazel')
        self.assert_runs([('M', 'tools/test-sandbox/bundle_tmux.py')],
                         'is named by tools/test-sandbox/repositories.bzl')
        self.assert_runs([('M', 'tools/cube/testdata/pin.json')],
                         'is named by tools/test-sandbox/helpers.bzl')

    def test_labels_in_comments_and_visibility_lists_are_not_inputs(self):
        workspace = decision.Workspace(str(self.root))
        inputs = decision.module_inputs(workspace)
        self.assertNotIn('commented/out/label.patch', inputs.paths)
        self.assertNotIn('tools/cube/__pkg__', inputs.paths)
        self.assertEqual(inputs.toolchains, ['//third_party/prost:prost_toolchain', '//tools/wasm:all'])

    def test_registered_toolchain_definition_runs(self):
        self.assert_runs([('M', 'third_party/prost/BUILD.bazel')], 'is an input')
        # Registered from an included module file, as a `:all` pattern.
        self.assert_runs([('M', 'tools/wasm/toolchain.bzl')], 'is an input')

    def test_target_an_rc_file_passes_to_a_flag_runs(self):
        workspace = decision.Workspace(str(self.root))
        self.assertEqual(decision.rc_targets(workspace),
                         {'//tools/test-sandbox:hermetic_test_wrapper': '.bazelrc'})
        self.assert_runs([('M', 'tools/test-sandbox/hermetic_test_wrapper.sh')], 'is an input')

    def test_imported_rc_file_runs_and_its_targets_are_inputs(self):
        self.assert_runs([('M', 'tools/ci/remote.rc')], 'is named by .ci.bazelrc')
        # A label passed to a flag in an imported file is a root of the walk.
        self.write('tools/ci/remote.rc', 'test --run_under=//tools/test-sandbox:hermetic_test_wrapper\n')
        self.write('.bazelrc', 'import %workspace%/.ci.bazelrc\n')
        workspace = decision.Workspace(str(self.root))
        self.assertEqual(decision.rc_targets(workspace),
                         {'//tools/test-sandbox:hermetic_test_wrapper': 'tools/ci/remote.rc'})

    def test_rc_target_that_does_not_exist_cannot_be_decided(self):
        self.write('.bazelrc', 'test --run_under=//tools/gone:wrapper\n')
        self.assert_undecided([('M', 'docs/guide.md')],
                              '.bazelrc names //tools/gone:wrapper, which is neither a target nor a file')

    # What the graph walk has to get right.

    def test_build_and_bzl_files_of_dependencies_run(self):
        for path in ['tools/boss/engine/core/BUILD.bazel', 'tools/boss/engine/core/engine_binary.bzl',
                     'tools/boss/protocol/BUILD.bazel',
                     # A package that contributes only a source file.
                     'tools/boss/docs/BUILD.bazel', 'BUILD.bazel']:
            with self.subTest(path=path):
                self.assert_runs([('M', path)], '%s is an input' % path)

    def test_generated_file_is_followed_to_its_rule(self):
        self.assert_runs([('M', 'tools/boss/build-info/version.in')], 'is an input')

    def test_file_inside_a_directory_input_runs(self):
        self.assert_runs([('M', 'tools/boss/engine/core/testdata/fixtures/a.json')], 'is an input')

    def test_deleted_file_in_a_package_the_targets_depend_on_runs(self):
        # A deleted file is in no graph; a glob may have picked it up.
        self.assert_runs([('D', 'tools/boss/engine/core/src/old.rs')],
                         'removed from package //tools/boss/engine/core')
        self.assert_runs([('D', 'tools/boss/protocol/nested/BUILD.bazel')],
                         'removed from package //tools/boss/protocol')

    def test_deleted_file_elsewhere_skips(self):
        self.assert_skips([('D', 'tools/checkleft/src/old.rs')])

    def test_new_build_file_inside_a_package_the_targets_depend_on_runs(self):
        self.write('tools/boss/protocol/generated/BUILD.bazel')
        self.assert_runs([('A', 'tools/boss/protocol/generated/BUILD.bazel')],
                         'splits package //tools/boss/protocol')

    def test_new_package_elsewhere_skips(self):
        self.write('tools/checkleft/newcheck/BUILD.bazel')
        self.assert_skips([('A', 'tools/checkleft/newcheck/BUILD.bazel'),
                           ('A', 'tools/checkleft/newcheck/lib.rs')])

    def test_rename_is_a_deletion_and_an_addition(self):
        changes = decision.parse_name_status(
            b'R100\0tools/boss/protocol/src/a.rs\0docs/a.rs\0M\0docs/b c.md\0')
        self.assertEqual([(c.status, c.path) for c in changes],
                         [('D', 'tools/boss/protocol/src/a.rs'), ('A', 'docs/a.rs'), ('M', 'docs/b c.md')])
        with self.assertRaises(decision.CannotDecide):
            decision.parse_name_status(b'M\0')

    # Builds that never skip.

    def test_default_branch_merge_queue_release_and_tag_builds_run_without_looking(self):
        for branch, tag, why in [
            ('main', '', 'a build of the default branch'),
            ('gh-readonly-queue/main/pr-4005-98cf2a4cff36', '', 'a merge-queue build'),
            ('release/2026-12', '', 'a release branch build'),
            ('boss/exec_1', 'boss-v1.0.1163', 'a tag build'),
            ('', '', 'a build with no branch name'),
        ]:
            with self.subTest(branch=branch, tag=tag):
                result = self.decide([('M', 'docs/guide.md')], branch=branch, tag=tag)
                self.assertEqual((result.verdict, result.summary), ('run', 'runs in full: this is ' + why))
                self.assertEqual(self.tools.commands, [])

    # Failing open.

    def test_query_failure_runs(self):
        self.assert_undecided([('M', 'docs/guide.md')], 'bazel query failed with exit status 7',
                              bazel_status=7)

    def test_query_timeout_runs(self):
        self.assert_undecided([('M', 'docs/guide.md')], 'bazel query did not finish within',
                              raises=subprocess.TimeoutExpired('bazel', 240))

    def test_missing_bazel_runs(self):
        self.assert_undecided([('M', 'docs/guide.md')], 'bazel query could not be started',
                              raises=FileNotFoundError('bazel'))

    def test_unusable_query_output_runs(self):
        self.assert_undecided([('M', 'docs/guide.md')], 'not JSON', graph='Loading: 0 packages\n')
        self.assert_undecided([('M', 'docs/guide.md')], 'listed no rules', graph='\n')

    def test_graph_without_the_steps_targets_runs(self):
        rules = {name: rule for name, rule in RULES.items() if 'installer' not in name}
        self.assert_undecided([('M', 'docs/guide.md')], 'no rules under tools/boss/installer',
                              graph=graph_lines(rules))

    def test_git_failure_runs(self):
        for command in ['fetch', 'merge-base', 'diff']:
            with self.subTest(command=command):
                self.assert_undecided([('M', 'docs/guide.md')], 'git %s failed' % command,
                                      git_status={command: 128})
                calls = [argv for argv in self.tools.commands if argv[:2] == ['git', command]]
                expected = len(decision.FETCH_RETRY_DELAYS_SECS) + 1 if command == 'fetch' else 1
                self.assertEqual(len(calls), expected)

    def test_fetch_retries_on_timeout_then_succeeds(self):
        attempts = []

        def run_with_timeout_once(argv, cwd=None, stdout=None, stderr=None, timeout=None):
            if argv[:2] == ['git', 'fetch']:
                attempts.append(argv)
                if len(attempts) == 1:
                    raise subprocess.TimeoutExpired(argv, timeout)
            return base_tools(argv, cwd=cwd, stdout=stdout, stderr=stderr, timeout=timeout)

        base_tools = FakeTools([('M', 'docs/guide.md')])
        ticks = iter([10.0, 50.0, 55.0, 56.5])
        sleeps = []
        log = []
        workspace = decision.Workspace(str(self.root), bazel=['bazel', '--max_idle_secs=300'],
                                       run=run_with_timeout_once, log=log.append,
                                       sleep=sleeps.append, clock=lambda: next(ticks))
        result = decision.decide(workspace, branch='boss/exec_1', tag='', default_branch='main')
        self.assertEqual(result.verdict, 'skip', result.reasons)
        self.assertEqual(len(attempts), 2)
        self.assertEqual(sleeps, [decision.FETCH_RETRY_DELAYS_SECS[0]])
        markers = [line for line in log if '[git-fetch]' in line]
        self.assertEqual(markers, [
            '[git-fetch] attempt=1/3 duration=40.0s outcome=timeout',
            '[git-fetch] attempt=2/3 duration=1.5s outcome=ok',
        ])

    def test_fetch_retries_on_nonzero_exit_then_succeeds(self):
        attempts = []

        def run_with_exit_once(argv, cwd=None, stdout=None, stderr=None, timeout=None):
            if argv[:2] == ['git', 'fetch']:
                attempts.append(argv)
                if len(attempts) == 1:
                    return subprocess.CompletedProcess(argv, 128, b'', b'connection reset')
            return base_tools(argv, cwd=cwd, stdout=stdout, stderr=stderr, timeout=timeout)

        base_tools = FakeTools([('M', 'docs/guide.md')])
        sleeps = []
        log = []
        workspace = decision.Workspace(str(self.root), bazel=['bazel', '--max_idle_secs=300'],
                                       run=run_with_exit_once, log=log.append,
                                       sleep=sleeps.append, clock=lambda: 0.0)
        result = decision.decide(workspace, branch='boss/exec_1', tag='', default_branch='main')
        self.assertEqual(result.verdict, 'skip', result.reasons)
        self.assertEqual(len(attempts), 2)
        self.assertEqual(sleeps, [decision.FETCH_RETRY_DELAYS_SECS[0]])
        markers = [line for line in log if '[git-fetch]' in line]
        self.assertEqual(markers, [
            '[git-fetch] attempt=1/3 duration=0.0s outcome=exit:128',
            '[git-fetch] attempt=2/3 duration=0.0s outcome=ok',
        ])

    def test_fetch_all_attempts_timeout_is_undecided(self):
        def run_always_timeout(argv, cwd=None, stdout=None, stderr=None, timeout=None):
            if argv[:2] == ['git', 'fetch']:
                raise subprocess.TimeoutExpired(argv, timeout)
            return base_tools(argv, cwd=cwd, stdout=stdout, stderr=stderr, timeout=timeout)

        base_tools = FakeTools([('M', 'docs/guide.md')])
        sleeps = []
        log = []
        workspace = decision.Workspace(str(self.root), bazel=['bazel', '--max_idle_secs=300'],
                                       run=run_always_timeout, log=log.append,
                                       sleep=sleeps.append, clock=lambda: 0.0)
        result = decision.decide(workspace, branch='boss/exec_1', tag='', default_branch='main')
        self.assertEqual(result.verdict, 'undecided', result.reasons)
        self.assertIn('git fetch did not finish within %ss (after 3 attempts)'
                      % decision.FETCH_TIMEOUT_SECS, result.reasons[0])
        self.assertEqual(sleeps, list(decision.FETCH_RETRY_DELAYS_SECS))
        markers = [line for line in log if '[git-fetch]' in line]
        self.assertEqual(markers, [
            '[git-fetch] attempt=1/3 duration=0.0s outcome=timeout',
            '[git-fetch] attempt=2/3 duration=0.0s outcome=timeout',
            '[git-fetch] attempt=3/3 duration=0.0s outcome=timeout',
        ])

    def test_fetch_timeout_cleans_stale_lock_files(self):
        git_dir = self.root / '.git'
        (git_dir / 'refs' / 'remotes' / 'origin').mkdir(parents=True)
        locks = [
            git_dir / 'FETCH_HEAD.lock',
            git_dir / 'shallow.lock',
            git_dir / 'packed-refs.lock',
            git_dir / 'refs' / 'remotes' / 'origin' / 'main.lock',
        ]
        for lock in locks:
            lock.write_text('stale')

        attempts = []

        def run_timeout_then_ok(argv, cwd=None, stdout=None, stderr=None, timeout=None):
            if argv[:2] == ['git', 'fetch']:
                attempts.append(argv)
                if len(attempts) == 1:
                    raise subprocess.TimeoutExpired(argv, timeout)
                for lock in locks:
                    self.assertFalse(lock.exists(), lock)
                return subprocess.CompletedProcess(argv, 0, b'', b'')
            return subprocess.CompletedProcess(argv, 0, b'', b'')

        workspace = decision.Workspace(str(self.root), run=run_timeout_then_ok,
                                       log=lambda _msg: None, sleep=lambda _s: None)
        workspace.fetch('main')
        self.assertEqual(len(attempts), 2)

    def test_fetch_retry_budget_fits_decide_step_timeout(self):
        decide_step = '\n'.join(step('pipeline.yml', 'mac-app-build-decide'))
        match = re.search(r'timeout_in_minutes:\s*(\d+)', decide_step)
        self.assertIsNotNone(match, decide_step)
        limit_secs = int(match.group(1)) * 60
        fetch_attempts = len(decision.FETCH_RETRY_DELAYS_SECS) + 1
        worst_case = (
            3 * decision.QUERY_TIMEOUT_SECS
            + fetch_attempts * (decision.FETCH_TIMEOUT_SECS + decision.TERM_GRACE_SECS)
            + sum(decision.FETCH_RETRY_DELAYS_SECS)
            + 2 * decision.GIT_TIMEOUT_SECS
        )
        self.assertLessEqual(worst_case, limit_secs)

    def test_run_with_process_group_timeout_terminates_and_drains(self):
        process = mock.Mock()
        process.pid = 4321
        process.stdout = mock.Mock()
        process.stderr = mock.Mock()
        process.communicate.side_effect = [
            subprocess.TimeoutExpired(['git', 'fetch'], 40),
            (b'', b''),
        ]
        with mock.patch.object(decision.subprocess, 'Popen', return_value=process) as popen, \
                mock.patch.object(decision, 'terminate_group') as terminate_group:
            with self.assertRaises(subprocess.TimeoutExpired):
                decision._run_with_process_group(['git', 'fetch'], str(self.root), timeout=40)
        self.assertTrue(popen.call_args.kwargs['start_new_session'])
        terminate_group.assert_called_once_with(process)
        self.assertEqual(process.communicate.call_args_list, [
            mock.call(timeout=40),
            mock.call(timeout=1),
        ])

    def test_run_with_process_group_closes_pipes_if_drain_times_out(self):
        process = mock.Mock()
        process.pid = 4321
        process.stdout = mock.Mock()
        process.stderr = mock.Mock()
        process.communicate.side_effect = [
            subprocess.TimeoutExpired(['git', 'fetch'], 40),
            subprocess.TimeoutExpired(['git', 'fetch'], 1),
        ]
        with mock.patch.object(decision.subprocess, 'Popen', return_value=process), \
                mock.patch.object(decision, 'terminate_group') as terminate_group:
            with self.assertRaises(subprocess.TimeoutExpired):
                decision._run_with_process_group(['git', 'fetch'], str(self.root), timeout=40)
        terminate_group.assert_called_once_with(process)
        process.stdout.close.assert_called_once()
        process.stderr.close.assert_called_once()

    def test_run_with_process_group_interrupt_terminates_and_restores_sigterm(self):
        process = mock.Mock()
        process.pid = 4321
        process.stdout = mock.Mock()
        process.stderr = mock.Mock()
        process.communicate.side_effect = [
            KeyboardInterrupt(),
            (b'', b''),
        ]
        registered = []

        def fake_signal(signum, handler):
            registered.append((signum, handler))

        with mock.patch.object(decision.subprocess, 'Popen', return_value=process), \
                mock.patch.object(decision, 'terminate_group') as terminate_group, \
                mock.patch.object(decision.signal, 'getsignal', return_value=signal.SIG_DFL), \
                mock.patch.object(decision.signal, 'signal', side_effect=fake_signal):
            with self.assertRaises(KeyboardInterrupt):
                decision._run_with_process_group(['git', 'fetch'], str(self.root), timeout=40)
        terminate_group.assert_called_once_with(process)
        self.assertEqual(process.communicate.call_args_list, [
            mock.call(timeout=40),
            mock.call(timeout=1),
        ])
        self.assertEqual(len(registered), 2)
        self.assertEqual(registered[0][0], signal.SIGTERM)
        self.assertTrue(callable(registered[0][1]))
        self.assertEqual(registered[1], (signal.SIGTERM, signal.SIG_DFL))
        with self.assertRaises(SystemExit) as exit_info:
            registered[0][1](signal.SIGTERM, None)
        self.assertEqual(exit_info.exception.code, 128 + signal.SIGTERM)

    def test_remove_stale_fetch_locks_ignores_git_file(self):
        git_dir = self.root / 'linked-gitdir'
        git_dir.mkdir()
        lock = git_dir / 'FETCH_HEAD.lock'
        lock.write_text('stale')
        (self.root / '.git').write_text('gitdir: %s\n' % git_dir)
        decision._remove_stale_fetch_locks(str(self.root), 'main')
        self.assertTrue(lock.exists())

    def test_no_changed_files_runs(self):
        self.assert_undecided([], 'HEAD changes no file relative to its merge base')

    def test_unreadable_module_file_runs(self):
        (self.root / 'MODULE.bazel').unlink()
        self.assert_undecided([('M', 'docs/guide.md')], 'cannot read MODULE.bazel')

    def test_fixed_reason_stands_when_the_graph_cannot_be_read(self):
        result = self.assert_runs([('M', 'MODULE.bazel.lock')], 'Bazel module configuration changed',
                                  bazel_status=1)
        self.assertEqual(len(result.reasons), 1)
        self.assertTrue(any('could not read the dependency graph' in line for line in self.log))

    # How git and bazel are asked.

    def test_commands(self):
        self.assert_skips([('M', 'docs/guide.md')])
        git = [argv[1:] for argv in self.tools.commands if argv[0] == 'git']
        self.assertEqual(git, [
            ['fetch', '--no-tags', '--quiet', 'origin', 'main'],
            ['merge-base', 'FETCH_HEAD', 'HEAD'],
            ['diff', '--name-status', '-z', '--no-renames', BASE, 'HEAD'],
        ])
        queries = [argv for argv in self.tools.commands if argv[0] == 'bazel']
        self.assertEqual(len(queries), 3)
        for argv in queries:
            # CI's startup options come before the command, so the query uses
            # the server the other steps use.
            self.assertEqual(argv[:3], ['bazel', '--max_idle_secs=300', 'query'])
        jsonproto = [argv for argv in queries if '--output=streamed_jsonproto' in argv]
        self.assertEqual(len(jsonproto), 2)

    def test_main_writes_the_verdict_and_never_skips_on_an_error(self):
        output = self.root / 'decision.txt'
        env = dict(BUILDKITE_BRANCH='gh-readonly-queue/main/pr-1-abc', BUILDKITE_TAG='',
                   BUILDKITE_PIPELINE_DEFAULT_BRANCH='main', CI_BAZEL_STARTUP_FLAGS='')
        with mock.patch.dict(os.environ, env):
            self.assertEqual(decision.main(['--output', str(output), '--repo-root', str(self.root)]), 0)
        self.assertEqual(output.read_text().splitlines()[:2],
                         ['run', 'runs in full: this is a merge-queue build'])
        with mock.patch.dict(os.environ, env), \
                mock.patch.object(decision, 'decide', side_effect=KeyError('bug')):
            self.assertEqual(decision.main(['--output', str(output), '--repo-root', str(self.root)]), 0)
        self.assertEqual(output.read_text().splitlines(),
                         ['undecided', 'runs in full: could not decide', "KeyError: 'bug'"])
        # A failed command is reported on one line: what failed and its last words.
        failure = decision.Decision.undecided(
            'bazel query failed with exit status 7:\nLoading\nERROR: no such package')
        with mock.patch.dict(os.environ, env), mock.patch.object(decision, 'decide', return_value=failure):
            decision.main(['--output', str(output), '--repo-root', str(self.root)])
        self.assertEqual(output.read_text().splitlines()[2],
                         'bazel query failed with exit status 7: ERROR: no such package')


def steps(path):
    """The steps of a pipeline file, as text, without comments and blank lines."""
    found, current = [], None
    for line in (BUILDKITE / path).read_text().splitlines():
        if line.startswith('  - '):
            current = []
            found.append(current)
        if current is not None and line.strip() and not line.lstrip().startswith('#'):
            current.append(line)
    return found


def step(path, key):
    matching = [lines for lines in steps(path) if '    key: "%s"' % key in lines]
    if len(matching) != 1:
        raise AssertionError('%s has %d steps with the key %s' % (path, len(matching), key))
    return matching[0]


def condition(lines):
    return next(line.split('if: ', 1)[1] for line in lines if line.startswith('    if: '))


_IF_TOKEN = re.compile(
    r'\s+|'
    r'&&|\|\||==|!=|=~|!~|[()]|'
    r'build\.env\("[^"]*"\)|'
    r'build\.[A-Za-z_.]+|'
    r'"[^"]*"|'
    r'/[^/]*/|'
    r'null'
)


def tokenize_if(expression):
    tokens = []
    pos = 0
    while pos < len(expression):
        match = _IF_TOKEN.match(expression, pos)
        if not match:
            raise AssertionError('unparsed Buildkite if at %r' % expression[pos:pos + 40])
        token = match.group()
        pos = match.end()
        if token.strip():
            tokens.append(token)
    return tokens


class IfParser:
    """Evaluates the Buildkite `if` forms pipeline.yml uses for these steps."""

    def __init__(self, tokens, branch, tag, source, env, pr_id=None):
        self.tokens = tokens
        self.i = 0
        self.branch = branch
        self.tag = tag
        self.source = source
        self.env = env
        self.pr_id = pr_id

    def peek(self):
        return self.tokens[self.i] if self.i < len(self.tokens) else None

    def take(self, expected=None):
        token = self.peek()
        if expected is not None and token != expected:
            raise AssertionError('expected %r got %r' % (expected, token))
        if token is None:
            raise AssertionError('unexpected end of Buildkite if')
        self.i += 1
        return token

    def parse(self):
        value = self.parse_or()
        if self.peek() is not None:
            raise AssertionError('trailing %r' % self.tokens[self.i:])
        return value

    def parse_or(self):
        value = self.parse_and()
        while self.peek() == '||':
            self.take()
            rhs = self.parse_and()
            value = value or rhs
        return value

    def parse_and(self):
        value = self.parse_primary()
        while self.peek() == '&&':
            self.take()
            rhs = self.parse_primary()
            value = value and rhs
        return value

    def parse_primary(self):
        if self.peek() == '(':
            self.take()
            value = self.parse_or()
            self.take(')')
            return value
        return self.parse_comparison()

    def parse_comparison(self):
        subject = self.take()
        operator = self.take()
        operand = self.take()
        value = self.resolve(subject)
        if operand == 'null':
            result = value is None
        elif operand.startswith('/'):
            result = re.search(operand.strip('/'), value or '') is not None
        else:
            result = value == operand.strip('"')
        if operator in ('==', '=~'):
            return result
        if operator in ('!=', '!~'):
            return not result
        raise AssertionError(operator)

    def resolve(self, subject):
        if subject == 'build.pull_request.id':
            return self.pr_id
        if subject == 'build.branch':
            return self.branch
        if subject == 'build.tag':
            return self.tag
        if subject == 'build.source':
            return self.source
        match = re.match(r'^build\.env\("([^"]*)"\)$', subject)
        if match:
            return self.env.get(match.group(1))
        raise AssertionError(subject)


def evaluate(expression, branch, tag='', source='webhook', env=None, pr_id=None):
    """Evaluate the Buildkite conditional forms pipeline.yml uses for these steps."""
    return IfParser(tokenize_if(expression), branch, tag, source, env or {}, pr_id).parse()


class PipelineTest(unittest.TestCase):
    """The pipeline files and the script agree, and exactly one step reports the check."""

    def test_capture_feasibility_trigger_conditions(self):
        selector = next(lines for lines in steps('pipeline.yml')
                        if any(':mag: select capture feasibility probe' in line for line in lines))
        expr = condition(selector)
        enabled = {"CAPTURE_FEASIBILITY": "1"}
        self.assertTrue(evaluate(expr, 'main', source='api', env=enabled))
        self.assertFalse(evaluate(expr, 'main', source='api'))
        self.assertFalse(evaluate(expr, 'main', source='api', env=enabled, pr_id='1234'))
        self.assertFalse(evaluate(expr, 'feature', source='api', env=enabled))
        release = condition(step('pipeline.yml', 'boss-release-decide'))
        for source in ('schedule', 'ui', 'api'):
            self.assertFalse(evaluate(release, 'main', source=source, env=enabled))
            self.assertTrue(evaluate(release, 'main', source=source))

    def test_capture_release_trigger_conditions(self):
        selector = next(lines for lines in steps('pipeline.yml')
                        if any(':camera: select capture-service release' in line for line in lines))
        expr = condition(selector)
        enabled = {"CAPTURE_RELEASE": "1"}
        self.assertTrue(evaluate(expr, 'main', source='api', env=enabled))
        self.assertFalse(evaluate(expr, 'main', source='api'))
        self.assertFalse(evaluate(expr, 'main', source='api', env=enabled, pr_id='1234'))
        self.assertFalse(evaluate(expr, 'feature', source='api', env=enabled))
        release = condition(step('pipeline.yml', 'boss-release-decide'))
        for source in ('schedule', 'ui', 'api'):
            self.assertFalse(evaluate(release, 'main', source=source, env=enabled))
            self.assertTrue(evaluate(release, 'main', source=source))

    def test_release_upload_and_verification_gates(self):
        bootstrap = steps('pipeline.yml')
        self.assertFalse(any("boss-release.sh" in line for lines in bootstrap for line in lines))
        native_release = bootstrap[0]
        self.assertIn('  - label: ":package: select NativeLink release"', native_release)
        self.assertIn('NATIVELINK_RELEASE") == "1"', condition(native_release))
        for key in ['bazel-build-test', 'mac-app-build', 'checks']:
            self.assertIn('      - "%s"' % key, native_release)
        bootstrap = bootstrap[1:]
        self.assertTrue(
            any(':grafana: select NativeLink publication' in line for line in bootstrap[0]),
            bootstrap[0][:3],
        )
        self.assertTrue(
            any(':grafana: select NativeLink catch-up publication' in line for line in bootstrap[1]),
            bootstrap[1][:3],
        )
        self.assertFalse(any(line.startswith('    key: ') for line in bootstrap[0]))
        self.assertFalse(any(line.startswith('    key: ') for line in bootstrap[1]))
        self.assertIn('    depends_on:', bootstrap[0])
        self.assertNotIn('    depends_on:', bootstrap[1])
        self.assertIn('NATIVELINK_GRAFANA_PUBLISH") != "1"', condition(bootstrap[0]))
        self.assertIn('NATIVELINK_GRAFANA_PUBLISH") == "1"', condition(bootstrap[1]))
        self.assertIn('pipeline-force.yml', '\n'.join(bootstrap[1]))
        self.assertNotIn('pipeline-force.yml', '\n'.join(bootstrap[0]))
        self.assertIn('nativelink_grafana_publish.py select', '\n'.join(bootstrap[0]))
        self.assertIn('buildkite/mono/nativelink-grafana-selection', '\n'.join(bootstrap[0]))
        self.assertIn('build.source == "webhook"', condition(bootstrap[0]))
        self.assertFalse(any(line.startswith('        if:') for line in bootstrap[0]))
        self.assertTrue(
            any(':mag: select capture feasibility probe' in line for line in bootstrap[2]),
            bootstrap[2][:3],
        )
        self.assertFalse(any(line.startswith('    key: ') for line in bootstrap[2]))
        self.assertNotIn('    depends_on:', bootstrap[2])
        self.assertIn('build.branch == "main"', condition(bootstrap[2]))
        self.assertIn('build.pull_request.id == null', condition(bootstrap[2]))
        self.assertIn('CAPTURE_FEASIBILITY") == "1"', condition(bootstrap[2]))
        self.assertIn('capture-feasibility.sh select', '\n'.join(bootstrap[2]))
        self.assertTrue(
            any(':camera: select capture-service release' in line for line in bootstrap[3]),
            bootstrap[3][:3],
        )
        self.assertFalse(any(line.startswith('    key: ') for line in bootstrap[3]))
        self.assertNotIn('    depends_on:', bootstrap[3])
        self.assertIn('build.branch == "main"', condition(bootstrap[3]))
        self.assertIn('build.pull_request.id == null', condition(bootstrap[3]))
        self.assertIn('CAPTURE_RELEASE") == "1"', condition(bootstrap[3]))
        self.assertIn('capture-release.sh select', '\n'.join(bootstrap[3]))
        keys = [line.split(chr(34))[1] for lines in bootstrap for line in lines
                if line.startswith("    key: " )]
        self.assertEqual(len(keys), len(set(keys)), "bootstrap keys must be unique")
        decide = step('pipeline.yml', 'boss-release-decide')
        decide_text = '\n'.join(decide)
        self.assertIn('pipeline upload .buildkite/pipeline-verify.yml',
                      (BUILDKITE / 'steps' / 'boss-release-decide.sh').read_text())
        self.assertIn('    retry:\n      automatic:\n        - exit_status: "*"\n          limit: 2\n        - signal_reason: agent_stop\n          limit: 2', decide_text)
        release = step('pipeline-verify.yml', 'boss-release')
        warm = step('pipeline-boss-release-warm.yml', 'boss-release-warm')
        self.assertEqual(condition(warm), condition(release))
        release_text = '\n'.join(release)
        for key in ['bazel-build-test-release', 'mac-app-build-release',
                    'checks-release']:
            self.assertIn('      - "%s"' % key, release_text)
        self.assertNotIn('      - "boss-release-warm"', release_text)
        self.assertIn('    soft_fail: true', warm)
        self.assertNotIn('allow_dependency_failure', release_text)
        self.assertNotIn('depends_on:', '\n'.join(warm))
        self.assertIn('queue: "${BUILDKITE_MACOS_QUEUE:-macos-arm64}"', '\n'.join(warm))
        self.assertIn('queue: "${BUILDKITE_MACOS_QUEUE:-macos-arm64}"', release_text)
        warm_text = '\n'.join(warm)
        self.assertIn('        - exit_status: -1 # agent lost\n          limit: 1', warm_text)
        self.assertIn('        - exit_status: 143 # job killed / SIGTERM\n          limit: 1', warm_text)
        self.assertIn('        - signal_reason: agent_stop\n          limit: 1', warm_text)

    def test_webhooks_verify_without_releasing(self):
        for branch, pr_id in [('main', None), ('feature', '1234'),
                              ('gh-readonly-queue/main/pr-1234-abcdef', None)]:
            for key in ['bazel-build-test', 'checks']:
                with self.subTest(branch=branch, key=key):
                    self.assertTrue(evaluate(condition(step('pipeline.yml', key)),
                                             branch, source='webhook', pr_id=pr_id))
        for pipeline, key in [('pipeline.yml', 'boss-release-decide'),
                              ('pipeline-verify.yml', 'boss-release')]:
            with self.subTest(key=key):
                self.assertFalse(evaluate(condition(step(pipeline, key)),
                                          'main', source='webhook'))

    def test_r2_preflight_runs_without_admitting_a_release(self):
        probe = condition(step("pipeline.yml", "boss-r2-preflight"))
        for source in ("schedule", "ui", "api"):
            for env, probe_expected, release_expected in [
                ({}, False, True),
                ({"BOSS_R2_PREFLIGHT": "1"}, True, False),
                ({"BOSS_SIGNING_PREFLIGHT": "1"}, False, False),
                ({"BOSS_R2_PREFLIGHT": "1", "BOSS_SIGNING_PREFLIGHT": "1"}, True, False),
            ]:
                with self.subTest(source=source, env=env):
                    self.assertEqual(evaluate(probe, "main", source=source, env=env), probe_expected)
                    for pipeline, key in [("pipeline.yml", "boss-release-decide"),
                                          ("pipeline-verify.yml", "boss-release"),
                                          ("pipeline-boss-release-warm.yml", "boss-release-warm")]:
                        self.assertEqual(evaluate(condition(step(pipeline, key)), "main",
                                                  source=source, env=env), release_expected)
                        self.assertFalse(evaluate(condition(step(pipeline, key)), "feature",
                                                  source=source, env=env))
                    self.assertFalse(evaluate(probe, "feature", source=source, env=env))

    BUILDS = [
        ('main', None, True),
        ('gh-readonly-queue/main/pr-4005-98cf2a4cff36a3f902f', None, True),
        ('release/2026-12', None, True),
        ('boss/exec_18ed06927ac59d38_1244', 'boss-v1.0.1163', True),
        ('boss/exec_18ed06927ac59d38_1244', None, False),
        ('dev-remote-by-default', None, False),
        ('maintenance', None, False),
    ]

    def test_each_ordinary_build_gets_the_static_step_or_the_decision_never_both(self):
        static = condition(step('pipeline.yml', 'mac-app-build'))
        decide = condition(step('pipeline.yml', 'mac-app-build-decide'))
        for branch, tag, always in self.BUILDS:
            with self.subTest(branch=branch, tag=tag):
                self.assertEqual(evaluate(static, branch, tag, source='webhook'), always)
                self.assertEqual(evaluate(decide, branch, tag, source='webhook'), not always)
                # The script holds the same rule, for a build that reaches it anyway.
                self.assertEqual(decision.always_run_build(branch, tag or '', 'main') is not None, always)

    def test_release_builds_exclude_static_verification(self):
        for source in ['schedule', 'ui', 'api']:
            with self.subTest(source=source):
                for key in ['bazel-build-test', 'mac-app-build', 'checks']:
                    self.assertFalse(
                        evaluate(condition(step('pipeline.yml', key)),
                                 branch='main', tag=None, source=source),
                        key)
                self.assertTrue(
                    evaluate(condition(step('pipeline.yml', 'boss-release-decide')),
                             branch='main', tag=None, source=source))
                self.assertFalse(
                    evaluate(condition(step('pipeline.yml', 'mac-app-build-decide')),
                             branch='main', tag=None, source=source))
        preflight = {'BOSS_SIGNING_PREFLIGHT': '1'}
        self.assertTrue(
            evaluate(condition(step('pipeline.yml', 'bazel-build-test')),
                     branch='main', tag=None, source='schedule', env=preflight))
        self.assertFalse(
            evaluate(condition(step('pipeline.yml', 'boss-release-decide')),
                     branch='main', tag=None, source='schedule', env=preflight))
        grafana_publish = {'NATIVELINK_GRAFANA_PUBLISH': '1'}
        grafana_selector = next(
            lines for lines in steps('pipeline.yml')
            if any(':grafana: select NativeLink publication' in line for line in lines)
            and 'catch-up' not in '\n'.join(lines))
        grafana_catch_up = next(
            lines for lines in steps('pipeline.yml')
            if any(':grafana: select NativeLink catch-up publication' in line for line in lines))
        self.assertTrue(
            evaluate(condition(grafana_selector), 'main', source='webhook'))
        self.assertFalse(
            evaluate(condition(grafana_selector), 'main', source='webhook', env=grafana_publish))
        self.assertTrue(
            evaluate(condition(grafana_catch_up), 'main', source='webhook', env=grafana_publish))
        for source in ['schedule', 'ui', 'api']:
            self.assertFalse(
                evaluate(condition(grafana_selector), 'main', source=source), source)
            self.assertFalse(
                evaluate(condition(grafana_selector), 'main', source=source, env=grafana_publish),
                source)
            self.assertTrue(
                evaluate(condition(grafana_catch_up), 'main', source=source, env=grafana_publish),
                source)
        self.assertFalse(
            evaluate(condition(step('pipeline.yml', 'boss-release-decide')),
                     branch='main', tag=None, source='ui', env=grafana_publish))
        self.assertFalse(
            evaluate(condition(step('pipeline.yml', 'bazel-build-test')),
                     branch='main', tag=None, source='ui', env=grafana_publish))
        self.assertFalse(
            evaluate(condition(step('pipeline.yml', 'boss-release-decide')),
                     branch='main', tag=None, source='api', env={'NATIVELINK_RELEASE': '1'}))
        capture_feasibility = {'CAPTURE_FEASIBILITY': '1'}
        for source in ['schedule', 'ui', 'api']:
            self.assertFalse(
                evaluate(condition(step('pipeline.yml', 'boss-release-decide')),
                         branch='main', tag=None, source=source, env=capture_feasibility),
                source)
            self.assertFalse(
                evaluate(condition(step('pipeline.yml', 'bazel-build-test')),
                         branch='main', tag=None, source=source, env=capture_feasibility),
                source)
        capture_release = {'CAPTURE_RELEASE': '1'}
        for source in ['schedule', 'ui', 'api']:
            self.assertFalse(
                evaluate(condition(step('pipeline.yml', 'boss-release-decide')),
                         branch='main', tag=None, source=source, env=capture_release),
                source)
            self.assertFalse(
                evaluate(condition(step('pipeline.yml', 'bazel-build-test')),
                         branch='main', tag=None, source=source, env=capture_release),
                source)

    def test_uploaded_step_is_the_static_step_under_another_key(self):
        static = [line.replace('key: "mac-app-build"', 'key: "mac-app-build-branch"')
                  for line in step('pipeline.yml', 'mac-app-build') if not line.startswith('    if: ')]
        self.assertEqual(static, step('pipeline-mac-app-build.yml', 'mac-app-build-branch'))
        self.assertEqual(len(steps('pipeline-mac-app-build.yml')), 1)

    def test_release_fragment_verification_matches_static_under_other_keys(self):
        for static_key, release_key in [
            ('bazel-build-test', 'bazel-build-test-release'),
            ('mac-app-build', 'mac-app-build-release'),
            ('checks', 'checks-release'),
        ]:
            static = [line.replace('key: "%s"' % static_key, 'key: "%s"' % release_key)
                      for line in step('pipeline.yml', static_key) if not line.startswith('    if: ')]
            self.assertEqual(static, step('pipeline-verify.yml', release_key), static_key)

    def test_uploaded_steps_do_not_reuse_a_key_of_pipeline_yml(self):
        # A step excluded by its `if` still holds its key, and Buildkite
        # rejects an upload that uses it again.
        taken = {line.split('"')[1] for lines in steps('pipeline.yml') for line in lines
                 if line.startswith('    key: ')}
        self.assertIn('mac-app-build', taken)
        self.assertIn('bazel-build-test', taken)
        self.assertIn('checks', taken)
        for path in ['pipeline-verify.yml', 'pipeline-mac-app-build.yml',
                     'pipeline-mac-app-build-skipped.yml',
                     'pipeline-capture-feasibility.yml',
                     'pipeline-capture-release.yml']:
            for lines in steps(path):
                key = next(line.split('"')[1] for line in lines if line.startswith('    key: '))
                self.assertNotIn(key, taken, '%s %s' % (path, key))

    def test_skipped_step_reports_the_required_check_without_a_mac(self):
        self.assertEqual(len(steps('pipeline-mac-app-build-skipped.yml')), 1)
        skipped = '\n'.join(step('pipeline-mac-app-build-skipped.yml', 'mac-app-build-branch'))
        self.assertIn('          context: "buildkite/mono/mac-app-build"', skipped)
        self.assertIn('label: ":apple: mac-app-build (%s)"' % decision.SKIP_SUMMARY, skipped)
        self.assertIn('queue: "${BUILDKITE_ANY_QUEUE:-bazel-any}"', skipped)
        self.assertNotIn('macos-arm64', skipped)
        self.assertNotIn('.sh', skipped)  # it runs no step script, so no bazel

    def test_only_mac_app_build_steps_report_the_required_check(self):
        for path in ['pipeline.yml', 'pipeline-verify.yml',
                     'pipeline-mac-app-build.yml', 'pipeline-mac-app-build-skipped.yml',
                     'pipeline-capture-feasibility.yml',
                     'pipeline-capture-release.yml']:
            for lines in steps(path):
                reports = any('context: "buildkite/mono/mac-app-build"' in line for line in lines)
                expected = ('    key: "mac-app-build"' in lines
                            or '    key: "mac-app-build-branch"' in lines
                            or '    key: "mac-app-build-release"' in lines)
                self.assertEqual(reports, expected, lines[0])

    def test_decision_runs_on_any_agent(self):
        decide = '\n'.join(step('pipeline.yml', 'mac-app-build-decide'))
        self.assertIn('queue: "${BUILDKITE_ANY_QUEUE:-bazel-any}"', decide)
        self.assertIn('command: ".buildkite/steps/mac-app-build-decide.sh"', decide)

    def test_script_names_the_fragments_and_the_step_key(self):
        script = (BUILDKITE / 'steps' / 'mac-app-build-decide.sh').read_text()
        self.assertIn('RUN_PIPELINE=".buildkite/pipeline-mac-app-build.yml"', script)
        self.assertIn('SKIPPED_PIPELINE=".buildkite/pipeline-mac-app-build-skipped.yml"', script)
        self.assertIn('STEP_KEY="mac-app-build-branch"', script)

    def test_rule_covers_the_targets_the_step_builds(self):
        script = (BUILDKITE / 'steps' / 'mac-app-build.sh').read_text()
        built = set()
        for line in script.splitlines():
            if line.strip().startswith('bazel_verify_only '):
                built.update(word for word in line.split() if word.startswith('//'))
        self.assertEqual(built, set(decision.ROOT_PATTERNS))


PR_BUILD = {'BUILDKITE_BRANCH': 'feature', 'BUILDKITE_PULL_REQUEST': '4082'}
MERGE_QUEUE_BUILD = {'BUILDKITE_BRANCH': 'gh-readonly-queue/main/pr-4082',
                     'BUILDKITE_PULL_REQUEST': 'false', 'BUILDKITE_GITHUB_EVENT': 'merge_group'}


class AssemblySelectionTest(unittest.TestCase):
    def commands(self, script_name="mac-app-build.sh", fail_phase="", fail_target="", graph=None,
                 query_status=0, host_incompatible="", **metadata):
        """The bazel commands the step ran, or CalledProcessError carrying them."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            script = BUILDKITE / 'steps' / script_name
            (root / script.name).write_text(script.read_text())
            (root / 'upload-failed-test-logs.py').write_text('')
            shutil.copyfile(BUILDKITE / 'steps' / 'clippy-manual-targets.sh',
                            root / 'clippy-manual-targets.sh')
            shutil.copyfile(BUILDKITE / 'steps' / 'macos_only_tests.py',
                            root / 'macos_only_tests.py')
            (root / 'ci-env.sh').write_text(
                'bazel_verify_only() { printf "%s\\t" "$@" >> "$COMMANDS"; '
                'printf "\\n" >> "$COMMANDS"; [[ "$1" != "$FAIL_PHASE" ]] && '
                '[[ -z "$FAIL_TARGET" || " $* " != *" $FAIL_TARGET "* ]] && '
                # Bazel aborts on a listed target the host cannot build,
                # unless it is told to skip those.
                '[[ -z "$HOST_INCOMPATIBLE" || " $* " != *" $HOST_INCOMPATIBLE "* || '
                '" $* " == *" --skip_incompatible_explicit_targets "* ]]; }\n')
            stub = root / 'tools/boss/app-macos/scripts/stub-ghosttykit-xcframework.sh'
            stub.parent.mkdir(parents=True)
            stub.write_text('#!/bin/bash\nexit 0\n')
            stub.chmod(0o755)
            query_bazel = root / 'real-bazel'
            query_bazel.write_text('#!/bin/bash\n'
                                   'if [[ " $* " == *" --output=streamed_jsonproto "* ]]; then\n'
                                   '  cat "$GRAPH"; exit "$QUERY_STATUS"\n'
                                   'fi\n')
            (root / 'graph.jsonl').write_text(graph_lines() if graph is None else graph)
            query_bazel.chmod(0o755)
            log = root / 'commands'
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith('BUILDKITE_')}
            env.update(metadata, COMMANDS=str(log), CI_REAL_BAZEL=str(query_bazel),
                       FAIL_PHASE=fail_phase, FAIL_TARGET=fail_target,
                       HOST_INCOMPATIBLE=host_incompatible,
                       GRAPH=str(root / 'graph.jsonl'), QUERY_STATUS=str(query_status))
            result = subprocess.run(['bash', str(root / script.name)], cwd=root,
                                    env=env, capture_output=True, text=True)
            ran = [line.rstrip('\t').split('\t')
                   for line in (log.read_text().splitlines() if log.exists() else [])]
            if result.returncode:
                error = subprocess.CalledProcessError(result.returncode, result.args,
                                                      result.stdout, result.stderr)
                error.commands = ran
                raise error
            return ran

    def assert_selection(self, assemble, **metadata):
        commands = self.commands(**metadata)
        expected_cmds = ['build', 'test', 'test']
        self.assertEqual([command[0] for command in commands], expected_cmds)
        self.assertIn('//tools/boss/app-macos/...', commands[0])
        self.assertIn('//tools/boss/installer/...', commands[0])
        self.assertIn('--build_tests_only', commands[1])
        self.assertIn('--build_tests_only', commands[2])
        self.assertIn('//tools/boss/app-macos/...', commands[1])
        self.assertIn('//tools/boss/app-ios/...', commands[0])
        self.assertIn('//tools/boss/app-ios/...', commands[1])
        self.assertIn('//tools/boss/engine/core:opencode_dispatch_test', commands[1])
        self.assertIn('//tools/boss/engine/core:codex_handoff_transport_test', commands[1])
        self.assertIn('//tools/boss/installer/...', commands[2])
        excluded = {word[1:] for word in commands[0] if word.startswith('-//')}
        assembly = {'//tools/boss/app-macos:Boss',
                    '//tools/boss/installer:boss_pkg_payload',
                    '//tools/boss/installer:boss_pkg_unsigned',
                    '//tools/boss/installer:release',
                    '//tools/boss/installer:boss_pkg_payload_contains_engine_binary_test',
                    '//tools/boss/installer:sign_boss_app_plan_test'}
        self.assertEqual(excluded, set() if assemble else assembly)
        payload_test = '-//tools/boss/installer:boss_pkg_payload_contains_engine_binary_test'
        self.assertEqual(payload_test in commands[2], not assemble)
        sign_test = '-//tools/boss/installer:sign_boss_app_plan_test'
        self.assertEqual(sign_test in commands[2], not assemble)
        if not assemble:
            self.assert_installer_closure(excluded)

    def assert_installer_closure(self, excluded):
        # Read the real rule dependencies, so adding another local consumer of
        # the payload also requires updating the skip selection.
        build = (WORKSPACE / 'tools/boss/installer/BUILD.bazel').read_text()
        graph = {}
        prefix = '//tools/boss/installer:'
        for block in re.findall(r'^\w+\(\n(.*?)^\)', build, re.M | re.S):
            name = re.search(r'^    name = "([^"]+)"', block, re.M)
            if name:
                graph[prefix + name[1]] = {
                    prefix + label[1:] if label.startswith(':') else label
                    for label in re.findall(r'"((?::|//)[^"]+)"', block)}
        self.assertIn(prefix + "boss_pkg_payload", graph)
        self.assertIn(prefix + "release", graph)

        def reaches_app(label, seen):
            if label == '//tools/boss/app-macos:Boss':
                return True
            if label in seen:
                return False
            return any(reaches_app(dep, seen | {label}) for dep in graph.get(label, ()))
        for target in graph.keys() - excluded:
            self.assertFalse(reaches_app(target, set()), target)
        self.assertIn(prefix + 'build_info_stamp_test', graph.keys() - excluded)

    def test_step_tests_a_macos_only_test_it_does_not_name(self):
        rules = dict(RULES)
        rules['//tools/new:check_test'] = dict(kind='sh_test', compatible=MACOS_ONLY, inputs=[])
        for metadata in [PR_BUILD, MERGE_QUEUE_BUILD]:
            with self.subTest(metadata=metadata):
                commands = self.commands(graph=graph_lines(rules), **metadata)
                self.assertEqual(commands[1][0], 'test')
                self.assertIn('//tools/new:check_test', commands[1])

    def test_failing_macos_only_test_fails_the_step(self):
        target = '//tools/boss/engine/core:codex_handoff_transport_test'
        for metadata in [PR_BUILD, MERGE_QUEUE_BUILD]:
            with self.subTest(metadata=metadata):
                with self.assertRaises(subprocess.CalledProcessError) as failure:
                    self.commands(fail_target=target, **metadata)
                self.assertEqual([command[0] for command in failure.exception.commands],
                                 ['build', 'test'])
                self.assertIn(target, failure.exception.commands[-1])

    def test_selected_test_the_host_cannot_run_does_not_abort_the_step(self):
        # Compatible by the graph, but an external repository rule makes a
        # dependency incompatible on a host that lacks a tool.
        target = '//tools/test-sandbox:host_tmux_bundle_guard_test'
        rules = dict(RULES)
        rules[target] = dict(kind='sh_test', compatible=MACOS_ONLY,
                             inputs=['@host_tmux//:macos_bundle'])
        for metadata in [PR_BUILD, MERGE_QUEUE_BUILD]:
            with self.subTest(metadata=metadata):
                commands = self.commands(graph=graph_lines(rules), host_incompatible=target,
                                         **metadata)
                self.assertEqual([command[0] for command in commands], ['build', 'test', 'test'])
                self.assertIn(target, commands[1])

    def test_failed_or_empty_selection_fails_the_step(self):
        linux_only_graph = graph_lines(
            {name: rule for name, rule in RULES.items() if not rule.get('compatible')})
        for metadata in [PR_BUILD, MERGE_QUEUE_BUILD]:
            for name, kwargs, because in [
                ('failed', dict(query_status=7), 'bazel query FAILED (exit 7)'),
                ('no output', dict(graph=''), 'no macOS-only test among the 0 test rules'),
                ('nothing selected', dict(graph=linux_only_graph), 'no macOS-only test among'),
            ]:
                with self.subTest(name, metadata=metadata):
                    with self.assertRaises(subprocess.CalledProcessError) as failure:
                        self.commands(**kwargs, **metadata)
                    self.assertIn(because, failure.exception.stderr)
                    self.assertIn('selecting the macOS-only tests FAILED', failure.exception.stdout)
                    self.assertEqual([command[0] for command in failure.exception.commands], ['build'])

    def test_integrity_pipeline_dry_run_keeps_full_assembly(self):
        commands = self.commands(script_name='integrity-bazel.sh',
                                 BUILDKITE_BRANCH='feature', BUILDKITE_PULL_REQUEST='4082')
        self.assertEqual([command[0] for command in commands], ['build', 'test', 'test'])
        for command in commands[:2]:
            self.assertIn('//...', command)
            self.assertFalse(any(word.startswith('-//') for word in command))
            self.assertNotIn('--build_tests_only', command)
        perf_opt = commands[2]
        self.assertIn('--compilation_mode=opt', perf_opt)
        self.assertIn('//tools/boss/engine/router-fleet:perf_opt_test', perf_opt)

    def test_pr_and_queue_skip(self):
        for metadata in [
            {'BUILDKITE_BRANCH': 'feature', 'BUILDKITE_PULL_REQUEST': '4082'},
            {'BUILDKITE_BRANCH': 'gh-readonly-queue/main/pr-4082', 'BUILDKITE_PULL_REQUEST': 'false'},
            {'BUILDKITE_BRANCH': 'gh-readonly-queue/main/pr-4082'},
        ]:
            with self.subTest(metadata=metadata):
                self.assert_selection(False, **metadata)

    def test_native_merge_group_skips_assembly_and_runs_tests(self):
        # The event must take precedence even if branch/PR metadata is absent.
        for branch in ['gh-readonly-queue/main/pr-4407', '', 'main']:
            with self.subTest(branch=branch):
                self.assert_selection(False,
                                      BUILDKITE_GITHUB_EVENT='merge_group',
                                      BUILDKITE_BRANCH=branch, BUILDKITE_PULL_REQUEST='false')
                with self.assertRaises(subprocess.CalledProcessError) as failure:
                    self.commands(fail_phase='test', BUILDKITE_GITHUB_EVENT='merge_group',
                                  BUILDKITE_BRANCH=branch, BUILDKITE_PULL_REQUEST='false')
                self.assertNotEqual(failure.exception.returncode, 0)

    def test_release_checks_run_bundle_dependent_installer_tests(self):
        for source in ['schedule', 'ui', 'api']:
            self.assert_selection(True, BUILDKITE_BRANCH='main', BUILDKITE_SOURCE=source)
        self.assert_selection(True, BUILDKITE_BRANCH='main', BUILDKITE_SOURCE='webhook')
        self.assert_selection(True, BUILDKITE_BRANCH='main', BUILDKITE_SOURCE='ui',
                              BOSS_SIGNING_PREFLIGHT='1')

    def test_main_release_tags_and_unknown_metadata_assemble(self):
        for metadata in [
            {}, {'BUILDKITE_BRANCH': 'feature'},
            {'BUILDKITE_BRANCH': 'feature', 'BUILDKITE_PULL_REQUEST': 'false'},
            {'BUILDKITE_BRANCH': 'main', 'BUILDKITE_PULL_REQUEST': '4082'},
            {'BUILDKITE_BRANCH': 'release-next', 'BUILDKITE_PULL_REQUEST': '4082'},
            {'BUILDKITE_BRANCH': 'feature', 'BUILDKITE_PULL_REQUEST': '4082', 'BUILDKITE_TAG': 'boss-v1.0.1'},
            {'BUILDKITE_BRANCH': 'gh-readonly-queue/main/pr-4082', 'BUILDKITE_TAG': 'boss-v1.0.1'},
        ]:
            with self.subTest(metadata=metadata):
                self.assert_selection(True, **metadata)


if __name__ == '__main__':
    unittest.main()
