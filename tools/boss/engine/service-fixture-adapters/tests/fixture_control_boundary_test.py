"""Keep production callers out of fixture seams, including provider files."""

import os
from pathlib import Path
import re
import sys
import unittest

SYMBOL_PATTERN = re.compile(
    r"\b(?:__fixture_\w+|LiveWorkerFixtureControl|RunCostFixtureControl|"
    r"CoordinatorFixtureControl|BuildInfoFixtureControl)\b"
)
APP_TEST_API_PATTERN = re.compile(
    r"\b(?:test_api|TestServer|TestPane|TestTmux|TestCoordinator)\b"
)
APP_GLOB_REEXPORT = re.compile(r"pub\s+use\s+boss_engine_app::app::\*")
CORE_TEST_API_PATTERN = re.compile(r"\bboss_engine::app::test_api\b")
PROVIDERS = {
    "core/src/audit.rs": None,
    "dispatch/src/coordinator/config.rs": None,
    "execution-contracts/src/lib.rs": None,
    "completion/src/review_guide_capture.rs": None,
    "completion/src/review_guide_wait.rs": None,
    "completion/src/handler_build.rs": None,
    "live-worker-state/src/lib.rs": "LiveWorkerFixtureControl",
    "core/src/run_cost_adapter.rs": "RunCostFixtureControl",
    "dispatch/src/coordinator.rs": "CoordinatorFixtureControl",
    "worker-settings/src/build_info.rs": "BuildInfoFixtureControl",
}
APP_TEST_API_PROVIDER = "app/src/app.rs"
APP_TEST_API_IMPL_PREFIX = "app/src/app/test_api/"
# engine_lib visibility packages. A new visibility entry must be added here
# and wired into the py_test `data` attribute, or the graph check fails.
ENGINE_LIB_CONSUMER_ROOTS = {
    "//tools/boss/cli:__pkg__": "tools/boss/cli",
    "//tools/boss/client:__pkg__": "tools/boss/client",
    "//tools/boss/engine/spawn-setup-probe:__pkg__": "tools/boss/engine/spawn-setup-probe",
}
ENGINE_LIB_VISIBILITY = re.compile(
    r'name\s*=\s*"engine_lib".*?visibility\s*=\s*\[(?P<body>[^\]]*)\]',
    re.DOTALL,
)
VISIBILITY_LABEL = re.compile(r'"([^"]+)"')
# Preserve offsets while removing comments and literals so braces inside them
# cannot extend an approved item's range into a following production function.
# Match char and byte-char literals before strings so `'"'` cannot start a
# bogus string span; the single-char/escape body leaves lifetimes alone.
LEXEMES = re.compile(
    r'//[^\n]*|/\*.*?\*/|r(?P<hashes>\#*)".*?"(?P=hashes)|'
    r"b?'(?:\\.[^'\n]*|[^'\\\n])'|\"(?:\\.|[^\"\\])*\"",
    re.DOTALL,
)
ITEM = re.compile(
    # Start at a token: retrying from each byte of blanked comments or literals
    # makes an unanchored leading whitespace repetition quadratic.
    r'(?P<attrs>(?:\#\[[^\]]*\]\s*)*)'
    r'(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?'
    r'(?P<kind>fn|struct|impl|mod|use|type)\s+(?P<name>\w+)'
)
CFG_TEST_MOD = re.compile(
    r'\#\[cfg\((?:test|any\(test,\s*feature\s*=\s*"test-support"\))\)\]\s*'
    r'(?:\#\[path\s*=\s*"(?P<path>[^"]+)"\]\s*)?'
    r'(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*(?P<delim>[;{])'
)
INNER_MOD_DECL = re.compile(r"\bmod\s+(?P<inner>\w+)\s*;")
PATH_ATTR_MOD = re.compile(r'\#\[path\s*=\s*"(?P<path>[^"]+)"\]\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+\w+\s*;')
FIXTURE_CONTROL_ATTR = re.compile(r'#\[doc\(alias\s*=\s*"fixture_control"\)\]')


def _blank_lexemes(source: str) -> str:
    return LEXEMES.sub(lambda m: re.sub(r"[^\n]", " ", m.group()), source)


def _find_violations(
    source: str,
    code: str,
    pattern: re.Pattern[str],
    approved: list[tuple[int, int]],
) -> list[int]:
    return [
        code.count("\n", 0, match.start()) + 1
        for match in pattern.finditer(code)
        if not any(start <= match.start() < end for start, end in approved)
    ]


def collect_fixture_control_names(source: str) -> set[str]:
    """Names of functions whose definition carries `#[doc(alias = "fixture_control")]`."""
    markers = list(FIXTURE_CONTROL_ATTR.finditer(source))
    if not markers:
        return set()
    code = _blank_lexemes(source)
    names: set[str] = set()
    for marker in markers:
        if code[marker.start():marker.start() + 2] != "#[":
            continue
        # Match only at the attribute, rather than searching every byte of
        # every source file with ITEM's optional whitespace/attribute prefix.
        match = ITEM.match(code, marker.start())
        if match and match["kind"] == "fn":
            names.add(match["name"])
    return names


def _approved_spans(
    source: str,
    code: str,
    relative: str,
    cfg_test_files: frozenset[str],
) -> tuple[list[tuple[int, int]], list[tuple[int, int]], list[tuple[int, int]]]:
    approved_symbols: list[tuple[int, int]] = []
    approved_test_api: list[tuple[int, int]] = []
    approved_fixture: list[tuple[int, int]] = []
    handle = PROVIDERS.get(relative)
    is_app_provider = relative == APP_TEST_API_PROVIDER
    is_test_api_impl = relative.startswith(APP_TEST_API_IMPL_PREFIX)
    is_cfg_test_file = relative in cfg_test_files
    if is_test_api_impl or is_cfg_test_file:
        whole = (0, len(code))
        approved_test_api.append(whole)
        approved_fixture.append(whole)
    for match in ITEM.finditer(code):
        # Read attributes from the original text: literals have been blanked.
        attrs = source[match.start():match.start("kind")]
        test_only = bool(re.search(r'#\[cfg\((?:test|any\(test,\s*feature\s*=\s*"test-support"\))\)\]', attrs))
        fixture_def = match["kind"] == "fn" and bool(FIXTURE_CONTROL_ATTR.search(attrs))
        seam = handle and (
            (match["kind"] in ("struct", "impl") and match["name"] == handle)
            or (match["kind"] == "fn" and match["name"] == "__fixture_control"
                and "#[doc(hidden)]" in attrs)
        )
        seam = seam or (relative in PROVIDERS and match["kind"] == "fn"
                            and match["name"].startswith("__fixture_")
                            and "#[doc(hidden)]" in attrs)
        test_api_decl = (
            is_app_provider
            and match["kind"] == "mod"
            and match["name"] == "test_api"
            and "#[doc(hidden)]" in attrs
        )
        if not (test_only or seam or test_api_decl or fixture_def):
            continue
        opening = code.find("{", match.end())
        semicolon = code.find(";", match.end())
        if semicolon >= 0 and (opening < 0 or semicolon < opening):
            span = (match.start(), semicolon + 1)
        elif test_api_decl:
            # Inline `mod test_api { ... }` is never exempted; only the
            # `#[doc(hidden)] pub mod test_api;` declaration is.
            continue
        elif opening >= 0:
            depth = 1
            end = opening + 1
            while end < len(code) and depth:
                depth += (code[end] == "{") - (code[end] == "}")
                end += 1
            span = (match.start(), end)
        else:
            continue
        if test_only or seam or fixture_def:
            approved_symbols.append(span)
        if test_only or test_api_decl:
            approved_test_api.append(span)
        if test_only or fixture_def:
            approved_fixture.append(span)
    return approved_symbols, approved_test_api, approved_fixture


def _fixture_name_pattern(fixture_names: frozenset[str]) -> re.Pattern[str] | None:
    if not fixture_names:
        return None
    names = sorted(fixture_names, key=len, reverse=True)
    return re.compile(r"\b(?:" + "|".join(re.escape(n) for n in names) + r")\b")


def violations(
    source: str,
    relative: str,
    cfg_test_files: frozenset[str] = frozenset(),
    fixture_names: frozenset[str] = frozenset(),
    fixture_pattern: re.Pattern[str] | None = None,
) -> list[int]:
    check_symbols = bool(SYMBOL_PATTERN.search(source))
    is_test_api_impl = relative.startswith(APP_TEST_API_IMPL_PREFIX)
    is_cfg_test_file = relative in cfg_test_files
    check_test_api = (
        not is_test_api_impl
        and not is_cfg_test_file
        and bool(
            APP_TEST_API_PATTERN.search(source)
            or APP_GLOB_REEXPORT.search(source)
            or CORE_TEST_API_PATTERN.search(source)
        )
    )
    check_fixture = (
        bool(fixture_names)
        and not is_test_api_impl
        and not is_cfg_test_file
        and any(name in source for name in fixture_names)
    )
    if not (check_symbols or check_test_api or check_fixture):
        return []
    code = _blank_lexemes(source)
    approved_symbols, approved_test_api, approved_fixture = _approved_spans(
        source, code, relative, cfg_test_files,
    )
    lines: set[int] = set()
    if check_symbols:
        lines.update(_find_violations(source, code, SYMBOL_PATTERN, approved_symbols))
    if check_test_api:
        lines.update(_find_violations(source, code, APP_TEST_API_PATTERN, approved_test_api))
        lines.update(_find_violations(source, code, APP_GLOB_REEXPORT, approved_test_api))
        lines.update(_find_violations(source, code, CORE_TEST_API_PATTERN, approved_test_api))
    if check_fixture:
        pattern = fixture_pattern or _fixture_name_pattern(fixture_names)
        if pattern is not None:
            lines.update(_find_violations(source, code, pattern, approved_fixture))
    return sorted(lines)


def _cfg_test_mod_matches(source: str, code: str):
    """Yield CFG_TEST_MOD matches that are not inside comments or string literals."""
    for match in CFG_TEST_MOD.finditer(source):
        blanked = code[match.start():match.end()]
        if "mod" not in blanked:
            continue
        yield match


def _collect_cfg_test_files(engine: Path, packages: list[str]) -> frozenset[str]:
    """Discover submodule files whose parent file explicitly gates them with cfg(test)."""
    allowed: set[str] = set()
    queue: list[Path] = []
    for package in packages:
        for path in sorted((engine / package / "src").rglob("*.rs")):
            text = path.read_text()
            if "cfg(" not in text or "mod " not in text:
                continue
            code = _blank_lexemes(text)
            for match in _cfg_test_mod_matches(text, code):
                name = match["name"]
                if match["delim"] == ";":
                    stem_dir = (
                        path.parent
                        if path.name in ("lib.rs", "main.rs", "mod.rs")
                        else path.with_suffix("")
                    )
                    explicit_path = match["path"]
                    candidates = (
                        (path.parent / explicit_path, stem_dir / explicit_path)
                        if explicit_path
                        else (stem_dir / f"{name}.rs", stem_dir / name / "mod.rs")
                    )
                    for candidate in candidates:
                        if candidate.is_file():
                            rel = candidate.relative_to(engine).as_posix()
                            if rel not in allowed:
                                allowed.add(rel)
                                queue.append(candidate)
                else:
                    opening = match.end() - 1
                    depth = 1
                    end = opening + 1
                    while end < len(code) and depth:
                        depth += (code[end] == "{") - (code[end] == "}")
                        end += 1
                    body = code[opening:end]
                    stem_dir = path.with_suffix("") / name
                    for inner in INNER_MOD_DECL.finditer(body):
                        sub = inner["inner"]
                        for candidate in (stem_dir / f"{sub}.rs", stem_dir / sub / "mod.rs"):
                            if candidate.is_file():
                                rel = candidate.relative_to(engine).as_posix()
                                if rel not in allowed:
                                    allowed.add(rel)
                                    queue.append(candidate)
    # Any `.rs` file inside a cfg(test)-gated submodule directory (e.g.
    # `app/src/app/tests/**`) inherits the parent module's cfg(test) gate,
    # as does any sibling file linked via `#[path = "..."]` from a cfg(test) file.
    idx = 0
    while idx < len(queue):
        path = queue[idx]
        idx += 1
        if path.name == "mod.rs":
            for child in path.parent.rglob("*.rs"):
                allowed.add(child.relative_to(engine).as_posix())
        else:
            sub_dir = path.with_suffix("")
            if sub_dir.is_dir():
                for child in sub_dir.rglob("*.rs"):
                    allowed.add(child.relative_to(engine).as_posix())
        text = path.read_text()
        if "#[path" in text:
            code = _blank_lexemes(text)
            for pmatch in PATH_ATTR_MOD.finditer(text):
                if "mod" not in code[pmatch.start():pmatch.end()]:
                    continue
                candidate = path.parent / pmatch["path"]
                if candidate.is_file():
                    rel = candidate.relative_to(engine).as_posix()
                    if rel not in allowed:
                        allowed.add(rel)
                        queue.append(candidate)
    return frozenset(allowed)


def _engine_lib_visibility_labels(build_text: str) -> list[str]:
    match = ENGINE_LIB_VISIBILITY.search(build_text)
    if not match:
        return []
    return VISIBILITY_LABEL.findall(match["body"])


def _workspace_root() -> Path:
    return Path(os.environ.get("TEST_SRCDIR", ".")) / os.environ.get("TEST_WORKSPACE", "_main")


class BoundaryRegressionTests(unittest.TestCase):
    def test_items_start_at_tokens_after_blanked_literals(self):
        source = ('const TEXT: &str = "' + ' ' * 10000 + '";\n'
                  '#[cfg(test)]\nfn helper() { capture.__fixture_control(); }\n'
                  'fn ordinary() { capture.__fixture_control(); }\n')
        code = _blank_lexemes(source)
        self.assertTrue(all(not code[m.start()].isspace() for m in ITEM.finditer(code)))
        self.assertEqual(violations(source, "core/src/other.rs"), [4])

    def test_provider_ordinary_function_is_checked(self):
        source = '''#[doc(hidden)]
        pub fn __fixture_control(&self) -> RunCostFixtureControl<'_> {
            RunCostFixtureControl { capture: self }
        }
        fn ordinary(capture: &RunCostCapture) {
            capture.__fixture_control().set_persist_blocked(true);
        }'''
        self.assertEqual(violations(source, "core/src/run_cost_adapter.rs"), [6])

    def test_hidden_accessor_references_are_restricted_in_all_provider_files(self):
        source = '''#[doc(hidden)]
        pub fn __fixture_idle_count(&self) { self.inner.len() }
        fn ordinary(pool: &WorkerPool) { pool.__fixture_idle_count(); }
        '''
        self.assertEqual(violations(source, "execution-contracts/src/lib.rs"), [3])
        self.assertEqual(violations(
            "use boss_engine_runtime::audit::__fixture_lock_audit_globals_for_tests;",
            "core/src/other.rs",
        ), [1])

    def test_core_ordinary_function_is_checked(self):
        self.assertEqual(violations(
            'fn ordinary() { coordinator.__fixture_control(); }',
            'core/src/other.rs',
        ), [1])

    def test_test_wrappers_and_modules_are_allowed(self):
        self.assertEqual(violations('''#[cfg(any(test, feature = "test-support"))]
        fn wrapper() { coordinator.__fixture_control(); }
        #[cfg(test)]
        mod tests { fn test() { capture.__fixture_control(); } }
        ''', 'core/src/other.rs'), [])

    def test_comments_and_strings_do_not_hide_production_calls(self):
        self.assertEqual(violations('''#[cfg(test)]
        fn wrapper() { let s = "}"; /* { */ capture.__fixture_control(); }
        fn ordinary() { capture.__fixture_control(); }
        ''', 'core/src/other.rs'), [3])

    def test_char_literals_do_not_hide_production_calls(self):
        self.assertEqual(violations('''fn before() { let _ = '"'; }
        fn ordinary() { capture.__fixture_control(); }
        fn after() { let _ = "x"; }
        ''', 'core/src/other.rs'), [2])
        self.assertEqual(violations('''#[cfg(test)]
        fn wrapper() { let _ = '{'; let _ = b'{'; }
        fn ordinary() { capture.__fixture_control(); }
        ''', 'core/src/other.rs'), [3])

    def test_app_test_api_declaration_requires_doc_hidden(self):
        self.assertEqual(violations(
            '#[doc(hidden)]\npub mod test_api;\n',
            'app/src/app.rs',
        ), [])
        self.assertEqual(violations(
            'pub mod test_api;\n',
            'app/src/app.rs',
        ), [1])

    def test_app_test_api_alias_and_reexport_are_rejected(self):
        self.assertEqual(violations(
            'use boss_engine_app::app::test_api as hidden_api;\n',
            'core/src/facade.rs',
        ), [1])
        self.assertEqual(violations(
            'pub use boss_engine_app::app::test_api::TestServer;\n',
            'core/src/facade.rs',
        ), [1])
        self.assertEqual(violations(
            'pub use test_api::TestServer;\n',
            'app/src/app.rs',
        ), [1])

    def test_app_test_api_ordinary_functions_in_consumer_and_provider_are_rejected(self):
        self.assertEqual(violations(
            'fn ordinary() { boss_engine_app::app::test_api::build_engine_health_report(&s); }\n',
            'core/src/other.rs',
        ), [1])
        self.assertEqual(violations(
            'fn ordinary() { crate::app::test_api::TestServer::new(); }\n',
            'app/src/app/server.rs',
        ), [1])

    def test_app_test_api_test_only_imports_are_allowed(self):
        self.assertEqual(violations('''#[cfg(test)]
        use boss_engine_app::app::test_api::TestServer;
        #[cfg(test)]
        mod tests {
            use crate::app::test_api as api;
            fn helper() { api::TestServer::new(); }
        }
        ''', 'core/src/other.rs'), [])

    def test_glob_reexport_of_app_module_is_rejected(self):
        self.assertEqual(violations(
            'pub use boss_engine_app::app::*;\n',
            'core/bootstrap.rs',
        ), [1])

    def test_core_facade_test_api_import_alias_and_call_are_rejected(self):
        self.assertEqual(violations(
            'use boss_engine::app::test_api::TestServer;\n',
            'tools/boss/bossctl/src/lib.rs',
        ), [1])
        self.assertEqual(violations(
            'use boss_engine::app::test_api as fixtures;\n',
            'tools/boss/cli/src/lib.rs',
        ), [1])
        self.assertEqual(violations(
            'fn ordinary() { let _ = boss_engine::app::test_api::TestServer::from_config_with_credentials; }\n',
            'tools/boss/engine/spawn-setup-probe/src/main.rs',
        ), [1])

    def test_marked_fixture_control_ordinary_call_is_rejected(self):
        source = '''#[doc(alias = "fixture_control")]
        pub(super) fn pop_pending_probe(&self, run_id: &str) -> Option<PendingProbe> {
            None
        }
        fn ordinary(state: &ServerState) {
            let _ = self.pop_pending_probe("run");
        }
        '''
        names = frozenset(collect_fixture_control_names(source))
        self.assertEqual(names, {"pop_pending_probe"})
        self.assertEqual(violations(source, "app/src/app/probes.rs", fixture_names=names), [6])

    def test_control_markers_in_comments_and_strings_are_ignored(self):
        self.assertEqual(collect_fixture_control_names(
            '// #[doc(alias = "fixture_control")]\nfn ordinary() {}\n'
            'const TEXT: &str = r##"#[doc(alias = "fixture_control")] fn fake() {}"##;'
        ), set())

    def test_service_controls_reject_shipped_callers_including_providers(self):
        for provider, name in [
            ("live-status-runtime/src/live_status_loop.rs", "__fixture_has_slot"),
            ("merge-poller/src/lib.rs", "__fixture_sweep_deferred_review_admission"),
            ("core/src/board_invalidation_metrics.rs", "__fixture_pushes"),
            ("core/src/board_invalidation_metrics.rs", "__fixture_pushes_of_class"),
            ("core/src/board_invalidation_metrics.rs", "__fixture_full_assemblies"),
            ("core/src/board_invalidation_metrics.rs", "__fixture_runtime_patches"),
            ("rpc-session-queue/src/frontend_metrics.rs", "__fixture_test_registry"),
            ("rpc-session-queue/src/session_queue.rs", "__fixture_next"),
            ("rpc-session-queue/src/session_queue.rs", "__fixture_backdate_oldest_bulk_entry"),
            ("execution-contracts/src/lib.rs", "__fixture_claim_working"),
        ]:
            source = ('#[doc(hidden)]\n#[doc(alias = "fixture_control")]\n'
                      f'pub fn {name}() {{}}\n'
                      f'fn shipped() {{ {name}(); }}\n')
            names = frozenset(collect_fixture_control_names(source))
            self.assertEqual(violations(source, provider, fixture_names=names), [4])
            self.assertEqual(violations(f'use provider::{name};', "app/src/app.rs",
                                        fixture_names=names), [1])

    def test_marked_fixture_control_cfg_test_call_is_allowed(self):
        source = '''#[doc(alias = "fixture_control")]
        pub(super) fn pop_pending_probe(&self, run_id: &str) -> Option<PendingProbe> {
            None
        }
        #[cfg(test)]
        fn helper(state: &ServerState) {
            let _ = self.pop_pending_probe("run");
        }
        '''
        names = frozenset(collect_fixture_control_names(source))
        self.assertEqual(violations(source, "app/src/app/probes.rs", fixture_names=names), [])

    def test_cfg_any_test_support_mod_matches_original_text(self):
        source = '''#[cfg(any(test, feature = "test-support"))]
mod fixture_helpers;
'''
        code = _blank_lexemes(source)
        self.assertIsNone(CFG_TEST_MOD.search(code))
        matches = list(_cfg_test_mod_matches(source, code))
        self.assertEqual(len(matches), 1)
        self.assertEqual(matches[0]["name"], "fixture_helpers")

    def test_cfg_any_test_support_mod_in_comment_is_ignored(self):
        source = '''// #[cfg(any(test, feature = "test-support"))]
// mod fixture_helpers;
fn production() {}
'''
        code = _blank_lexemes(source)
        self.assertEqual(list(_cfg_test_mod_matches(source, code)), [])


def _collect_fixture_control_names(engine: Path, packages: list[str]) -> frozenset[str]:
    names: set[str] = set()
    for package in packages:
        for path in sorted((engine / package / "src").rglob("*.rs")):
            names.update(collect_fixture_control_names(path.read_text()))
    return frozenset(names)


def _scan_file(
    path: Path,
    relative: str,
    cfg_test_files: frozenset[str],
    fixture_names: frozenset[str],
    fixture_pattern: re.Pattern[str] | None,
) -> list[str]:
    return [
        f"{relative}:{line}"
        for line in violations(
            path.read_text(), relative, cfg_test_files, fixture_names, fixture_pattern
        )
    ]


def main() -> int:
    manifest = sys.argv[1]
    packages = sys.argv[2:]
    if not packages:
        print("ERROR: expected package names as arguments", file=sys.stderr)
        return 1
    result = unittest.TextTestRunner().run(
        unittest.defaultTestLoader.loadTestsFromTestCase(BoundaryRegressionTests)
    )
    if not result.wasSuccessful():
        return 1
    root = _workspace_root()
    engine = root / "tools/boss/engine"
    manifest_paths = (root / manifest).read_text().splitlines()
    graph_packages = sorted({
        path.split("/")[3] for path in manifest_paths
        if path.startswith("tools/boss/engine/") and "/src/" in path
    })
    cfg_test_files = _collect_cfg_test_files(engine, sorted(set(packages) | set(graph_packages)))
    fixture_names = _collect_fixture_control_names(engine, packages)
    if not fixture_names:
        print("ERROR: no #[doc(alias = \"fixture_control\")] markers found in provider sources", file=sys.stderr)
        return 1
    fixture_pattern = _fixture_name_pattern(fixture_names)

    failures = []
    scanned = 0
    for package in packages:
        paths = sorted((engine / package / "src").rglob("*.rs"))
        if not paths:
            print(f"ERROR: missing sources for {package}", file=sys.stderr)
            return 1
        print(f"Checking {package}: {len(paths)} source files", flush=True)
        for path in paths:
            relative = path.relative_to(engine).as_posix()
            scanned += 1
            failures.extend(_scan_file(path, relative, cfg_test_files, fixture_names, fixture_pattern))

    bootstrap = engine / "core" / "bootstrap.rs"
    if not bootstrap.is_file():
        print("ERROR: missing core/bootstrap.rs", file=sys.stderr)
        return 1
    scanned += 1
    failures.extend(
        _scan_file(bootstrap, "core/bootstrap.rs", cfg_test_files, fixture_names, fixture_pattern)
    )

    build_text = (engine / "core" / "BUILD.bazel").read_text()
    labels = _engine_lib_visibility_labels(build_text)
    if not labels:
        print("ERROR: could not parse engine_lib visibility from core/BUILD.bazel", file=sys.stderr)
        return 1
    unknown = [label for label in labels if label not in ENGINE_LIB_CONSUMER_ROOTS]
    if unknown:
        print(
            "ERROR: engine_lib visibility packages missing from ENGINE_LIB_CONSUMER_ROOTS: "
            + ", ".join(unknown),
            file=sys.stderr,
        )
        return 1
    stale = [label for label in ENGINE_LIB_CONSUMER_ROOTS if label not in labels]
    if stale:
        print(
            "ERROR: ENGINE_LIB_CONSUMER_ROOTS entries not in engine_lib visibility: "
            + ", ".join(stale),
            file=sys.stderr,
        )
        return 1
    for label, rel in ENGINE_LIB_CONSUMER_ROOTS.items():
        src = root / rel / "src"
        paths = sorted(src.rglob("*.rs")) if src.is_dir() else []
        if not paths:
            print(f"ERROR: missing sources for engine_lib consumer {label} at {rel}/src", file=sys.stderr)
            return 1
        print(f"Checking consumer {rel}: {len(paths)} source files", flush=True)
        for path in paths:
            relative = path.relative_to(root).as_posix()
            scanned += 1
            failures.extend(_scan_file(path, relative, cfg_test_files, fixture_names, fixture_pattern))
    # The real dependency graph covers additional callers of broadly shared
    # providers such as execution-contracts, without maintaining source lists.
    for short_path in manifest_paths:
        path = root / short_path
        if not path.is_file():
            print(f"ERROR: missing production source {short_path}", file=sys.stderr)
            return 1
        relative = path.relative_to(engine).as_posix() if path.is_relative_to(engine) else short_path
        scanned += 1
        failures.extend(_scan_file(path, relative, cfg_test_files, fixture_names, fixture_pattern))
    if failures:
        print("Production fixture-control references:\n" + "\n".join(failures), file=sys.stderr)
        return 1
    print(
        f"OK: scanned {scanned} Rust sources, including provider bodies, "
        f"core/bootstrap.rs, and {len(ENGINE_LIB_CONSUMER_ROOTS)} engine_lib consumers; "
        f"{len(fixture_names)} marked fixture-control names"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
