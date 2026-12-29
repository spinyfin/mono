#!/usr/bin/env python3
"""Decide whether a branch build needs the mac-app-build step.

mac-app-build.sh builds and tests ROOT_PATTERNS on a macOS agent, tests the
macOS-only tests that macos_only_tests.py selects, and lints the same
manual-tagged rust_* rules as integrity-bazel.sh (MANUAL_RUST_QUERY).
A build needs that only when a file it changes is an input of those targets,
and this script answers that on any agent, without building anything. It is
run by mac-app-build-decide.sh, which acts on the answer and runs the step in
full whenever this script does not give one.

The answer is `skip` only when all of the following hold, and `run` otherwise:

* the build is of a branch that cannot land or release code by itself (not the
  default branch, a merge-queue branch, a release branch or a tag);
* the changed files, relative to the merge base with the default branch, were
  determined;
* no changed file is Bazel or CI configuration (always_run_path below), is
  under a directory the step builds, or is named by MODULE.bazel;
* Bazel's own dependency graph was read, and no changed file is a source file,
  BUILD file or .bzl file of the step's targets or of anything they depend on.

The last condition is `bazel query 'rdeps(<step targets>, set(<changed
files>))'` being empty, computed the other way round: the files `deps(<step
targets>)` reaches are collected once and compared with the changed files.
That avoids naming a deleted or untracked file to Bazel, and it avoids loading
the packages of external repositories. `deps()` of the app reaches the Swift
package repositories, and resolving those runs the Swift toolchain, which a
Linux agent does not have. Instead one `bazel query //...` lists every rule of
this repository with its direct inputs, which loads only this repository's
packages and fetches only rule sets, and the walk from the step's targets is
done here.

Bazel's graph does not record two kinds of input, so they are added from the
files that declare them: files MODULE.bazel names (patches, lockfiles and
manifests read by module extensions, repository rules), and targets that
MODULE.bazel registers as toolchains or that an rc file passes to a flag such
as --run_under.
"""

import argparse
import json
import os
import posixpath
import re
import shlex
import signal
import subprocess
import sys
import tempfile
import threading
import time

import macos_only_tests
from exec_with_timeout import TERM_GRACE_SECS, terminate_group

# The target patterns mac-app-build.sh builds and tests. A test compares this
# with that script. The macOS-only tests it runs besides are not listed: they
# come from macos_only_tests, which the step runs too.
ROOT_PATTERNS = macos_only_tests.APPLE_PATTERNS

# Manual-tagged rust_* rules that `//...` skips. Must match the cquery in
# clippy-manual-targets.sh (integrity-bazel.sh and mac-app-build.sh both call
# that helper with no exclusions). Extra roots of the walk: a protocol-only
# edit, or any other input of a macOS-only live test, still runs the step.
MANUAL_RUST_QUERY = "attr(tags, '\\bmanual\\b', kind('rust_.* rule', //...))"

# Branches whose builds always run the step. pipeline.yml states the same rule
# as the `if` of the static mac-app-build step, so on these branches this
# script does not run at all; a test evaluates both against the same builds.
ALWAYS_RUN_BRANCHES = (
    (re.compile(r'^gh-readonly-queue'), 'a merge-queue build'),
    (re.compile(r'^release'), 'a release branch build'),
)

SKIP_SUMMARY = 'skipped: no macOS app/installer targets affected'

BUILD_FILE_NAMES = ('BUILD.bazel', 'BUILD')

# How long one bazel query, one git command, and one git fetch attempt may take
# before the step runs in full instead. The fetch is retried on timeout,
# non-zero exit, or start failure with FETCH_RETRY_DELAYS_SECS between attempts
# (3 attempts total). Worst case inside mac-app-build-decide's 15-minute (900s)
# timeout_in_minutes (pipeline.yml):
#   3 queries * 200s                   = 600s
#   3 fetch attempts * (40s + 5s)      = 135s  (40s timeout + TERM_GRACE_SECS)
#   fetch delays (5s + 15s)            =  20s
#   2 other git cmds * 60s             = 120s  (merge-base, diff)
#   total                              = 875s  (25s headroom under 900s)
QUERY_TIMEOUT_SECS = 200
GIT_TIMEOUT_SECS = 60
FETCH_TIMEOUT_SECS = 40
FETCH_RETRY_DELAYS_SECS = (5, 15)

# Every label in MODULE.bazel that names something in this repository.
_MAIN_LABEL = re.compile(r'''["'](?:@@|@)?//([^"':\s]*)(?::([^"'\s]*))?["']''')
_RELATIVE_LABEL = re.compile(r'''(?:\bLabel|\bload)\(\s*["']:([^"'\s]+)["']''')
_INCLUDE = re.compile(r'''\binclude\(\s*["'](?:@@|@)?//([^"':\s]*):([^"'\s]+)["']''')
_REGISTER = re.compile(r'\bregister_(?:toolchains|execution_platforms)\s*\(([^)]*)\)')
# A label of this repository in an rc file: `//pkg:name` that is not part of
# `@repo//pkg:name`, of a URL or of a path.
_RC_LABEL = re.compile(r'(?<![\w@:/.%-])//[\w.+/-]*(?::[\w.+/-]+)?')


class CannotDecide(Exception):
    """The inputs needed for a decision could not be obtained."""


class Change:
    """One changed path. `status` is A (added), D (deleted) or M (anything else)."""

    def __init__(self, status, path):
        self.status = status
        self.path = path

    def __repr__(self):
        return 'Change(%r, %r)' % (self.status, self.path)


class Decision:
    """`verdict` is `skip`, `run`, or `undecided`, which also runs the step."""

    def __init__(self, verdict, summary, reasons=()):
        self.verdict = verdict
        self.summary = summary  # one line
        self.reasons = list(reasons)  # for the log

    @classmethod
    def undecided(cls, error):
        return cls('undecided', 'runs in full: could not decide', [str(error)])


def always_run_build(branch, tag, default_branch):
    """Why a build of `branch` always runs the step, or None if it may skip."""
    if tag:
        return 'a tag build'
    if not branch:
        return 'a build with no branch name'
    if branch == default_branch:
        return 'a build of the default branch'
    for pattern, why in ALWAYS_RUN_BRANCHES:
        if pattern.search(branch):
            return why
    return None


def is_rc_name(name):
    """Whether a file name is a Bazel rc file: `.bazelrc`, `.bazelrc.user`, `.ci.bazelrc`."""
    return name.startswith('.bazelrc') or name.endswith('.bazelrc')


def always_run_path(path):
    """Why a change to `path` always runs the step, or None.

    This is the fixed list: Bazel's own configuration, CI configuration and
    platform definitions. None of it is in the dependency graph, and all of it
    can change what every target builds.
    """
    name = posixpath.basename(path)
    if path.startswith('.buildkite/'):
        return 'CI configuration'
    if path.startswith('platforms/'):
        return 'platform definitions'
    if name in ('MODULE.bazel', 'MODULE.bazel.lock') or name.endswith('.MODULE.bazel'):
        return 'Bazel module configuration'
    if is_rc_name(name):
        return 'Bazel rc file'
    if path in ('.bazelversion', '.bazelignore', 'WORKSPACE', 'WORKSPACE.bazel', 'REPO.bazel'):
        return 'Bazel workspace configuration'
    return None


def parse_name_status(data):
    """Parse `git diff --name-status -z --no-renames` output into Changes."""
    fields = data.decode('utf-8', 'surrogateescape').split('\0')
    if fields and fields[-1] == '':
        fields.pop()
    changes = []
    index = 0
    while index < len(fields):
        status = fields[index][:1]
        if status in ('R', 'C'):
            # Not produced with --no-renames; handled so a config change cannot
            # make a rename look like one unrelated path.
            if index + 2 >= len(fields):
                raise CannotDecide('truncated rename entry in git diff output')
            changes.append(Change('D' if status == 'R' else 'M', fields[index + 1]))
            changes.append(Change('A', fields[index + 2]))
            index += 3
            continue
        if not status or index + 1 >= len(fields):
            raise CannotDecide('unparseable git diff output')
        changes.append(Change(status if status in ('A', 'D') else 'M', fields[index + 1]))
        index += 2
    return changes


def label_path(label):
    """The repository-relative path a `//pkg:name` label would name as a file."""
    package, _, name = label[2:].partition(':')
    if not name:
        name = posixpath.basename(package)
    return posixpath.join(package, name) if package else name


def label_package(label):
    return label[2:].partition(':')[0]


def canonical_label(label):
    if ':' in label:
        return label
    return '%s:%s' % (label, posixpath.basename(label[2:]))


def under(path, directory):
    return path == directory or path.startswith(directory + '/')


def pattern_directory(pattern):
    """The directory containing a target or covered by a recursive pattern."""
    if pattern.startswith('//') and ':' in pattern:
        return label_package(pattern)
    if not pattern.endswith('/...'):
        raise CannotDecide('root pattern %s is not of the form //dir/...' % pattern)
    return pattern[2:-len('/...')]


def _cleanup_process_group(process):
    """Terminate `process`'s group with SIGTERM->SIGKILL and drain pipes with a bound."""
    terminate_group(process)
    try:
        process.communicate(timeout=1)
    except (subprocess.TimeoutExpired, OSError, ValueError):
        for stream in (process.stdout, process.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass


def _run_with_process_group(argv, cwd, timeout):
    """Run `argv` in its own session so timeouts and interrupts kill its children."""
    restore_sigterm = False
    previous_sigterm = None
    if threading.current_thread() is threading.main_thread():
        previous_sigterm = signal.getsignal(signal.SIGTERM)
        if previous_sigterm == signal.SIG_DFL:
            def _handle_sigterm(signum, _frame):
                raise SystemExit(128 + signum)
            signal.signal(signal.SIGTERM, _handle_sigterm)
            restore_sigterm = True
    try:
        process = subprocess.Popen(
            argv,
            cwd=cwd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            stdout, stderr = process.communicate(timeout=timeout)
        except BaseException:
            _cleanup_process_group(process)
            raise
        return subprocess.CompletedProcess(argv, process.returncode, stdout, stderr)
    finally:
        if restore_sigterm:
            signal.signal(signal.SIGTERM, previous_sigterm)


def _remove_stale_fetch_locks(root, ref):
    """Remove lock files a timed-out `git fetch` may have left behind."""
    git_dir = os.path.join(root, '.git')
    if not os.path.isdir(git_dir):
        return
    candidates = [
        os.path.join(git_dir, 'FETCH_HEAD.lock'),
        os.path.join(git_dir, 'shallow.lock'),
        os.path.join(git_dir, 'packed-refs.lock'),
        os.path.join(git_dir, 'refs', 'remotes', 'origin', ref + '.lock'),
    ]
    for path in candidates:
        try:
            os.unlink(path)
        except OSError:
            pass


class Workspace:
    """The checkout, git and bazel. Tests replace `run` and point `root` at a fixture."""

    def __init__(self, root, bazel=('bazel',), run=subprocess.run,
                 query_timeout=QUERY_TIMEOUT_SECS, log=None,
                 sleep=time.sleep, clock=time.monotonic):
        self.root = root
        self.bazel = list(bazel)
        self.run = run
        self.query_timeout = query_timeout
        self.log = log or (lambda message: print(message, flush=True))
        self.sleep = sleep
        self.clock = clock

    def read_text(self, path):
        try:
            with open(os.path.join(self.root, path), encoding='utf-8', errors='replace') as handle:
                return handle.read()
        except OSError:
            return None

    def is_file(self, path):
        return os.path.isfile(os.path.join(self.root, path))

    def root_files(self):
        try:
            return sorted(name for name in os.listdir(self.root) if self.is_file(name))
        except OSError as error:
            raise CannotDecide('cannot list the repository root: %s' % error)

    def nearest_package(self, directory):
        """The package that owns `directory`: the nearest one at or above it."""
        while True:
            if any(self.is_file(posixpath.join(directory, name)) for name in BUILD_FILE_NAMES):
                return directory
            if not directory:
                return None
            directory = posixpath.dirname(directory)

    def _command(self, argv, what, timeout):
        self.log('$ ' + ' '.join(shlex.quote(arg) for arg in argv))
        try:
            result = self.run(argv, cwd=self.root, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, timeout=timeout)
        except subprocess.TimeoutExpired:
            raise CannotDecide('%s did not finish within %ss' % (what, timeout))
        except OSError as error:
            raise CannotDecide('%s could not be started: %s' % (what, error))
        if result.returncode != 0:
            tail = result.stderr.decode('utf-8', 'replace').strip().splitlines()[-15:]
            raise CannotDecide('%s failed with exit status %s:\n%s'
                               % (what, result.returncode, '\n'.join(tail)))
        return result.stdout

    def git(self, *args):
        return self._command(['git'] + list(args), 'git ' + args[0], GIT_TIMEOUT_SECS)

    def fetch(self, ref, timeout=FETCH_TIMEOUT_SECS, retry_delays=FETCH_RETRY_DELAYS_SECS):
        """Fetch `ref` from `origin` with bounded retries and per-attempt logging."""
        argv = ['git', 'fetch', '--no-tags', '--quiet', 'origin', ref]
        delays = list(retry_delays)
        total_attempts = len(delays) + 1
        last_error = None
        for attempt in range(1, total_attempts + 1):
            started = self.clock()
            self.log('$ ' + ' '.join(shlex.quote(arg) for arg in argv))
            timed_out = False
            try:
                if self.run is subprocess.run:
                    result = _run_with_process_group(argv, cwd=self.root, timeout=timeout)
                else:
                    result = self.run(argv, cwd=self.root, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, timeout=timeout)
            except subprocess.TimeoutExpired:
                timed_out = True
                outcome = 'timeout'
                last_error = 'git fetch did not finish within %ss' % timeout
            except OSError as error:
                outcome = 'oserror'
                last_error = 'git fetch could not be started: %s' % error
            else:
                if result.returncode == 0:
                    duration = self.clock() - started
                    self.log('[git-fetch] attempt=%d/%d duration=%.1fs outcome=ok'
                             % (attempt, total_attempts, duration))
                    return result.stdout
                outcome = 'exit:%s' % result.returncode
                tail = result.stderr.decode('utf-8', 'replace').strip().splitlines()[-15:]
                last_error = 'git fetch failed with exit status %s:\n%s' % (
                    result.returncode, '\n'.join(tail))
            duration = self.clock() - started
            self.log('[git-fetch] attempt=%d/%d duration=%.1fs outcome=%s'
                     % (attempt, total_attempts, duration, outcome))
            if timed_out:
                _remove_stale_fetch_locks(self.root, ref)
            if attempt < total_attempts:
                self.sleep(delays[attempt - 1])
        raise CannotDecide('%s (after %d attempts)' % (last_error, total_attempts))

    def query(self, expression, *options):
        """Run `bazel query` on `expression` and return its standard output."""
        with tempfile.NamedTemporaryFile('w', suffix='.query', delete=False) as handle:
            handle.write(expression)
        try:
            argv = self.bazel + ['query', '--color=no', '--curses=no', '--noshow_progress']
            argv += list(options) + ['--query_file=' + handle.name]
            return self._command(argv, 'bazel query', self.query_timeout).decode('utf-8', 'replace')
        finally:
            os.unlink(handle.name)


def changed_files(workspace, default_branch):
    """The files this build changes relative to its merge base with the default branch.

    Buildkite fetches only the commit it builds, so the checkout's own copy of
    the default branch can be days old. A stale one gives an older merge base
    and so a larger diff, which is safe but would run the step for changes that
    are already on the default branch; fetch it first.
    """
    workspace.fetch(default_branch)
    base = workspace.git('merge-base', 'FETCH_HEAD', 'HEAD').decode('ascii', 'replace').strip()
    if not base:
        raise CannotDecide('no merge base with origin/%s' % default_branch)
    return base, parse_name_status(
        workspace.git('diff', '--name-status', '-z', '--no-renames', base, 'HEAD'))


class ModuleInputs:
    def __init__(self):
        self.paths = {}  # path a label names -> the file that names it
        self.toolchains = []  # labels and patterns given to register_toolchains


def _without_comment_lines(text):
    return '\n'.join(line for line in text.splitlines() if not line.lstrip().startswith('#'))


def _matched_label(match):
    """The `//pkg:name` label a _MAIN_LABEL or _INCLUDE match holds."""
    return '//%s%s' % (match.group(1), ':' + match.group(2) if match.group(2) else '')


def module_inputs(workspace):
    """What MODULE.bazel names in this repository.

    Module extensions and repository rules read these files when Bazel resolves
    external repositories, before there is a target graph, so `bazel query`
    never reports them: a patch for a dependency, the Cargo and Swift package
    manifests and lockfiles, a .bzl file that defines a repository rule. The
    .bzl files are read in turn for the files they name.
    """
    inputs = ModuleInputs()
    text = workspace.read_text('MODULE.bazel')
    if text is None:
        raise CannotDecide('cannot read MODULE.bazel')
    pending = [('MODULE.bazel', text)]
    seen = {'MODULE.bazel'}
    while pending:
        source, text = pending.pop()
        text = _without_comment_lines(text)
        package = posixpath.dirname(source)
        found = [label_path(_matched_label(m)) for m in _MAIN_LABEL.finditer(text)]
        if source.endswith('.bzl'):
            found += [posixpath.join(package, m.group(1)) for m in _RELATIVE_LABEL.finditer(text)]
        else:
            for call in _REGISTER.finditer(text):
                inputs.toolchains += [_matched_label(m) for m in _MAIN_LABEL.finditer(call.group(1))]
        followed = {label_path(_matched_label(m)) for m in _INCLUDE.finditer(text)}
        for path in found:
            if not path or posixpath.basename(path).startswith('__') or path.startswith('visibility/'):
                continue  # a visibility specification, not a file
            inputs.paths.setdefault(path, source)
            if path in seen or not (path.endswith('.bzl') or path in followed):
                continue
            seen.add(path)
            nested = workspace.read_text(path)
            if nested is not None:
                pending.append((path, nested))
    _add_extension_files(workspace, inputs)
    return inputs


_LOCK_FILE_INPUT = re.compile(r'^FILE:@@//([^\s]+)')
_CARGO_MEMBERS = re.compile(r'^\s*members\s*=\s*\[(.*?)\]', re.M | re.S)


def _add_extension_files(workspace, inputs):
    """The files module extensions read that MODULE.bazel does not name.

    rules_rs reads the Cargo.toml of every workspace member, not only the
    root one `crate.from_cargo` names, and those manifests decide the features
    and versions of the crates.io dependencies every Rust target is built with.
    Bazel records every file an extension read in MODULE.bazel.lock, so the
    list is taken from there rather than kept by hand. The members of the root
    Cargo.toml are added as well, since the lockfile can be stale (CI does not
    require it to be current) and a new member is not in it yet.
    """
    text = workspace.read_text('MODULE.bazel.lock')
    if text is None:
        raise CannotDecide('cannot read MODULE.bazel.lock')
    try:
        extensions = json.loads(text)['moduleExtensions']
        recorded = [entry for extension in extensions.values() for variant in extension.values()
                    for entry in variant.get('recordedInputs', [])]
    except (ValueError, KeyError, AttributeError, TypeError) as error:
        raise CannotDecide('cannot parse MODULE.bazel.lock: %s' % error)
    for entry in recorded:
        match = _LOCK_FILE_INPUT.match(entry) if isinstance(entry, str) else None
        if match:
            inputs.paths.setdefault(match.group(1), 'MODULE.bazel.lock')
    cargo = workspace.read_text('Cargo.toml')
    for block in _CARGO_MEMBERS.findall(_without_comment_lines(cargo or '')):
        for member in re.findall(r'"([^"]+)"', block):
            if any(char in member for char in '*?['):
                raise CannotDecide('Cargo.toml lists the workspace member pattern %s' % member)
            inputs.paths.setdefault(posixpath.join(member, 'Cargo.toml'), 'Cargo.toml')


_RC_IMPORT = re.compile(r'^\s*(?:try-)?import\s+%workspace%/(\S+)')


def rc_files(workspace):
    """Every rc file of the build: those at the root and what they import.

    Returns {path: the file that names it}; the root ones name themselves.
    `import %workspace%/path` and `try-import` pull in more configuration that
    is just as much a part of every build as the root file.
    """
    found = {}
    pending = [name for name in workspace.root_files() if is_rc_name(name)]
    found.update((name, name) for name in pending)
    while pending:
        name = pending.pop()
        for line in (workspace.read_text(name) or '').splitlines():
            match = _RC_IMPORT.match(line.split('#', 1)[0])
            if match and match.group(1) not in found:
                found[match.group(1)] = name
                pending.append(match.group(1))
    return found


def rc_targets(workspace):
    """Labels of this repository that an rc file passes to a flag.

    `--run_under=//tools/test-sandbox:hermetic_test_wrapper` makes that target
    an input of every test without any BUILD file saying so.
    """
    targets = {}
    for name in sorted(rc_files(workspace)):
        for line in (workspace.read_text(name) or '').splitlines():
            for match in _RC_LABEL.finditer(line.split('#', 1)[0]):
                targets.setdefault(match.group(0), name)
    return targets


class Graph:
    """Every rule of this repository with its direct inputs."""

    def __init__(self, rules, outputs):
        self.rules = rules  # rule label -> list of input labels
        self.outputs = outputs  # generated file label -> the rule that makes it

    @classmethod
    def parse(cls, text):
        rules, outputs = {}, {}
        for line in text.splitlines():
            if not line.strip():
                continue
            try:
                target = json.loads(line)
            except ValueError as error:
                raise CannotDecide('bazel query printed a line that is not JSON: %s' % error)
            rule = target.get('rule') if target.get('type') == 'RULE' else None
            if not rule or not rule.get('name', '').startswith('//'):
                continue
            rules[rule['name']] = rule.get('ruleInput', [])
            for output in rule.get('ruleOutput', []):
                outputs[output] = rule['name']
        if not rules:
            raise CannotDecide('bazel query listed no rules')
        return cls(rules, outputs)

    def in_directory(self, directory):
        return [label for label in self.rules if under(label_package(label), directory)]


class Closure:
    """The files of this repository that a set of targets is built from."""

    def __init__(self):
        self.rules = set()
        self.source_labels = set()
        self.files = set()  # repository-relative paths
        self.packages = set()

    def add_file(self, label):
        self.source_labels.add(label)
        self.files.add(label_path(label))
        self.packages.add(label_package(label))

    def contains(self, path):
        """Whether `path` is one of the files, or is inside a directory that is."""
        while path:
            if path in self.files:
                return True
            path = posixpath.dirname(path)
        return False


def walk(graph, rules, files=()):
    """Everything `rules` depend on inside this repository, as a Closure.

    The same set `bazel query 'deps(...)'` gives, restricted to this
    repository: inputs that are rules or generated files are followed, inputs
    that are neither are source files, and labels of other repositories are
    dropped. A source file here cannot be reached only through another
    repository, because no external repository depends on this one.
    """
    closure = Closure()
    for label in files:
        closure.add_file(label)
    pending = list(rules)
    closure.rules.update(pending)
    while pending:
        rule = pending.pop()
        closure.packages.add(label_package(rule))
        for label in graph.rules[rule]:
            if not label.startswith('//'):
                continue
            label = graph.outputs.get(label, label)
            if label not in graph.rules:
                closure.add_file(label)
            elif label not in closure.rules:
                closure.rules.add(label)
                pending.append(label)
    return closure


def resolve_target(workspace, graph, label, declared_in):
    """The rules and source-file labels a label or pattern from a config file names."""
    if label.endswith('/...'):
        rules = graph.in_directory(label[2:-len('/...')])
    elif label.endswith((':all', ':*', ':all-targets')):
        package = label_package(label)
        rules = [rule for rule in graph.rules if label_package(rule) == package]
    else:
        label = canonical_label(label)
        label = graph.outputs.get(label, label)
        if label in graph.rules:
            return [label], []
        if workspace.is_file(label_path(label)):
            return [], [label]
        rules = []
    if not rules:
        raise CannotDecide('%s names %s, which is neither a target nor a file' % (declared_in, label))
    return rules, []


def step_closure(workspace, module):
    """The Closure of everything the step builds, from bazel queries."""
    text = workspace.query('//...', *macos_only_tests.GRAPH_OPTIONS)
    graph = Graph.parse(text)
    # The tests the step runs outside its patterns, selected by the same code
    # from the same query, so a change to any of their inputs runs the step.
    try:
        extra_roots = macos_only_tests.select_tests(text)
    except macos_only_tests.SelectionError as error:
        raise CannotDecide('selecting the macOS-only tests: %s' % error)
    # `//...` omits `manual` rules. Merge them so a live-test source or a
    # dependency used only by those tests is visible to the walk.
    manual_text = workspace.query(
        MANUAL_RUST_QUERY, '--output=streamed_jsonproto', '--proto:output_rule_attrs=',
        '--noproto:default_values')
    if manual_text.strip():
        manual_graph = Graph.parse(manual_text)
        graph.rules.update(manual_graph.rules)
        graph.outputs.update(manual_graph.outputs)
        extra_roots += list(manual_graph.rules)
    rules, files = [], []
    for pattern in ROOT_PATTERNS:
        directory = pattern_directory(pattern)
        found = graph.in_directory(directory)
        if not found:
            raise CannotDecide('no rules under %s; the step builds %s' % (directory, pattern))
        rules += found
    rules += extra_roots
    configured = [(label, 'MODULE.bazel') for label in module.toolchains]
    configured += sorted(rc_targets(workspace).items())
    for label, declared_in in configured:
        more_rules, more_files = resolve_target(workspace, graph, label, declared_in)
        rules += more_rules
        files += more_files
    closure = walk(graph, rules, files)

    # The BUILD file of every package those rules and files are in, and every
    # .bzl file those BUILD files load.
    targets = sorted(closure.rules | closure.source_labels)
    build_files = workspace.query(
        'buildfiles(set(%s))' % ' '.join('"%s"' % target for target in targets), '--output=label')
    for label in build_files.split():
        if label.startswith('//'):
            closure.add_file(label)
    for pattern in ROOT_PATTERNS:
        directory = pattern_directory(pattern)
        if not any(under(path, directory) and posixpath.basename(path) in BUILD_FILE_NAMES
                   for path in closure.files):
            raise CannotDecide('bazel query reported no BUILD file under %s' % directory)
    return closure


def fixed_reasons(changes, module):
    """Reasons to run that need no dependency graph."""
    reasons = []
    directories = [pattern_directory(pattern) for pattern in ROOT_PATTERNS]
    for change in changes:
        why = always_run_path(change.path)
        if why:
            reasons.append('%s changed: %s' % (why, change.path))
            continue
        directory = next((d for d in directories if under(change.path, d)), None)
        if directory:
            reasons.append('%s is under %s, which the step builds' % (change.path, directory))
        elif change.path in module.paths:
            reasons.append('%s is named by %s' % (change.path, module.paths[change.path]))
    return reasons


def graph_reasons(workspace, changes, closure):
    """Reasons to run that come from Bazel's dependency graph."""
    reasons = []
    for change in changes:
        path = change.path
        if closure.contains(path):
            reasons.append('%s is an input of the step\'s targets' % path)
            continue
        # A file that no longer exists is not in today's graph, and adding or
        # removing a BUILD file moves every file beside it to another package.
        # Both change the package that used to own the path.
        build_file = posixpath.basename(path) in BUILD_FILE_NAMES
        if change.status == 'D':
            owner = workspace.nearest_package(posixpath.dirname(path))
        elif change.status == 'A' and build_file and posixpath.dirname(path):
            owner = workspace.nearest_package(posixpath.dirname(posixpath.dirname(path)))
        else:
            continue
        if owner is not None and owner in closure.packages:
            what = 'removed from' if change.status == 'D' else 'splits'
            reasons.append('%s %s package //%s, which the step\'s targets depend on'
                           % (path, what, owner))
    return reasons


def decide(workspace, branch, tag, default_branch):
    """Decide for the checkout in `workspace`. Never raises CannotDecide."""
    log = workspace.log
    why = always_run_build(branch, tag, default_branch)
    if why:
        return Decision('run', 'runs in full: this is %s' % why)

    try:
        base, changes = changed_files(workspace, default_branch)
        if not changes:
            raise CannotDecide('HEAD changes no file relative to its merge base %s' % base)
        log('--- [mac-app-build-decide] %d changed file(s) since merge base %s' % (len(changes), base))
        for change in changes:
            log('%s\t%s' % (change.status, change.path))
        module = module_inputs(workspace)
        for path, declared_in in rc_files(workspace).items():
            module.paths.setdefault(path, declared_in)
    except CannotDecide as error:
        return Decision.undecided(error)

    reasons = fixed_reasons(changes, module)
    # The graph is read even when a fixed reason already settles the answer, so
    # that every decision is logged with the same evidence.
    try:
        log('--- [mac-app-build-decide] reading the dependency graph')
        closure = step_closure(workspace, module)
        log('the step\'s targets are built from %d rules, %d files and %d packages of this repository'
            % (len(closure.rules), len(closure.files), len(closure.packages)))
        reasons += graph_reasons(workspace, changes, closure)
    except CannotDecide as error:
        if not reasons:
            return Decision.undecided(error)
        log('could not read the dependency graph (the decision does not depend on it): %s' % error)

    if reasons:
        return Decision('run', 'runs in full: %d of %d changed files can affect what mac-app-build runs'
                        % (len(reasons), len(changes)), reasons)
    return Decision('skip', SKIP_SUMMARY, ['none of the %d changed files is an input of %s '
                                           'or of a macOS-only test'
                                           % (len(changes), ' or '.join(ROOT_PATTERNS))])


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--output', required=True,
                        help='file to write three lines to: the verdict (`skip`, `run` or '
                             '`undecided`), a summary, and the first reason')
    parser.add_argument('--repo-root', default='.')
    args = parser.parse_args(argv)

    startup = shlex.split(os.environ.get('CI_BAZEL_STARTUP_FLAGS', ''))
    workspace = Workspace(os.path.abspath(args.repo_root), bazel=['bazel'] + startup)
    try:
        decision = decide(workspace,
                          branch=os.environ.get('BUILDKITE_BRANCH', ''),
                          tag=os.environ.get('BUILDKITE_TAG', ''),
                          default_branch=os.environ.get('BUILDKITE_PIPELINE_DEFAULT_BRANCH') or 'main')
    except Exception as error:  # Any bug here must run the step, not skip it.
        decision = Decision.undecided('%s: %s' % (type(error).__name__, error))

    print('+++ [mac-app-build-decide] mac-app-build %s' % decision.summary, flush=True)
    shown = decision.reasons[:25]
    for reason in shown:
        print('  ' + reason.replace('\n', '\n  '))
    if len(decision.reasons) > len(shown):
        print('  ... and %d more' % (len(decision.reasons) - len(shown)))
    # One line for the build page: what failed and the last thing it said.
    lines = [line.strip() for line in ''.join(decision.reasons[:1]).splitlines() if line.strip()]
    detail = ' '.join(lines[:1] + lines[1:][-1:])
    with open(args.output, 'w', encoding='utf-8') as handle:
        handle.write('%s\n%s\n%s\n' % (decision.verdict, decision.summary, detail))
    return 0


if __name__ == '__main__':
    sys.exit(main())
