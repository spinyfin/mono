"""Keep production callers out of fixture seams, including provider files."""

import os
from pathlib import Path
import re
import sys
import unittest

SYMBOL_PATTERN = re.compile(
    r"\b(?:__fixture_control|LiveWorkerFixtureControl|RunCostFixtureControl|"
    r"CoordinatorFixtureControl|BuildInfoFixtureControl)\b"
)
APP_TEST_API_PATTERN = re.compile(
    r"\b(?:test_api|TestServer|TestPane|TestTmux|TestCoordinator)\b"
)
PROVIDERS = {
    "live-worker-state/src/lib.rs": "LiveWorkerFixtureControl",
    "core/src/run_cost_adapter.rs": "RunCostFixtureControl",
    "dispatch/src/coordinator.rs": "CoordinatorFixtureControl",
    "worker-settings/src/build_info.rs": "BuildInfoFixtureControl",
}
APP_TEST_API_PROVIDER = "app/src/app.rs"
APP_TEST_API_IMPL_PREFIX = "app/src/app/test_api/"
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
    r'(?P<attrs>(?:\s*\#\[[^\]]*\])*)\s*'
    r'(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?'
    r'(?P<kind>fn|struct|impl|mod|use|type)\s+(?P<name>\w+)'
)
CFG_TEST_MOD = re.compile(
    r'\#\[cfg\((?:test|any\(test,\s*feature\s*=\s*"test-support"\))\)\]\s*'
    r'(?:pub(?:\([^)]*\))?\s+)?mod\s+(?P<name>\w+)\s*(?P<delim>[;{])'
)
INNER_MOD_DECL = re.compile(r"\bmod\s+(?P<inner>\w+)\s*;")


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


def violations(
    source: str,
    relative: str,
    cfg_test_files: frozenset[str] = frozenset(),
) -> list[int]:
    check_symbols = bool(SYMBOL_PATTERN.search(source))
    is_test_api_impl = relative.startswith(APP_TEST_API_IMPL_PREFIX)
    is_cfg_test_file = relative in cfg_test_files
    check_test_api = (
        not is_test_api_impl
        and not is_cfg_test_file
        and bool(APP_TEST_API_PATTERN.search(source))
    )
    if not (check_symbols or check_test_api):
        return []
    code = LEXEMES.sub(lambda m: re.sub(r"[^\n]", " ", m.group()), source)
    approved_symbols: list[tuple[int, int]] = []
    approved_test_api: list[tuple[int, int]] = []
    handle = PROVIDERS.get(relative)
    is_app_provider = relative == APP_TEST_API_PROVIDER
    for match in ITEM.finditer(code):
        # Read attributes from the original text: literals have been blanked.
        attrs = source[match.start():match.start("kind")]
        test_only = bool(re.search(r'#\[cfg\((?:test|any\(test,\s*feature\s*=\s*"test-support"\))\)\]', attrs))
        seam = handle and (
            (match["kind"] in ("struct", "impl") and match["name"] == handle)
            or (match["kind"] == "fn" and match["name"] == "__fixture_control"
                and "#[doc(hidden)]" in attrs)
        )
        test_api_decl = (
            is_app_provider
            and match["kind"] == "mod"
            and match["name"] == "test_api"
            and "#[doc(hidden)]" in attrs
        )
        if not (test_only or seam or test_api_decl):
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
        if test_only or seam:
            approved_symbols.append(span)
        if test_only or test_api_decl:
            approved_test_api.append(span)
    lines: set[int] = set()
    if check_symbols:
        lines.update(_find_violations(source, code, SYMBOL_PATTERN, approved_symbols))
    if check_test_api:
        lines.update(_find_violations(source, code, APP_TEST_API_PATTERN, approved_test_api))
    return sorted(lines)


def _collect_cfg_test_files(engine: Path, packages: list[str]) -> frozenset[str]:
    """Discover submodule files whose parent file explicitly gates them with cfg(test)."""
    allowed: set[str] = set()
    queue: list[Path] = []
    for package in packages:
        for path in sorted((engine / package / "src").rglob("*.rs")):
            text = path.read_text()
            if "cfg(" not in text or "mod " not in text:
                continue
            code = LEXEMES.sub(lambda m: re.sub(r"[^\n]", " ", m.group()), text)
            for match in CFG_TEST_MOD.finditer(code):
                name = match["name"]
                if match["delim"] == ";":
                    stem_dir = (
                        path.parent
                        if path.name in ("lib.rs", "main.rs", "mod.rs")
                        else path.with_suffix("")
                    )
                    for candidate in (stem_dir / f"{name}.rs", stem_dir / name / "mod.rs"):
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
    # `app/src/app/tests/**`) inherits the parent module's cfg(test) gate.
    for path in list(queue):
        if path.name == "mod.rs":
            for child in path.parent.rglob("*.rs"):
                allowed.add(child.relative_to(engine).as_posix())
        else:
            sub_dir = path.with_suffix("")
            if sub_dir.is_dir():
                for child in sub_dir.rglob("*.rs"):
                    allowed.add(child.relative_to(engine).as_posix())
    return frozenset(allowed)


class BoundaryRegressionTests(unittest.TestCase):
    def test_provider_ordinary_function_is_checked(self):
        source = '''#[doc(hidden)]
        pub fn __fixture_control(&self) -> RunCostFixtureControl<'_> {
            RunCostFixtureControl { capture: self }
        }
        fn ordinary(capture: &RunCostCapture) {
            capture.__fixture_control().set_persist_blocked(true);
        }'''
        self.assertEqual(violations(source, "core/src/run_cost_adapter.rs"), [6])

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


def main() -> int:
    packages = sys.argv[1:]
    if not packages:
        print("ERROR: expected package names as arguments", file=sys.stderr)
        return 1
    result = unittest.TextTestRunner().run(
        unittest.defaultTestLoader.loadTestsFromTestCase(BoundaryRegressionTests)
    )
    if not result.wasSuccessful():
        return 1
    root = Path(os.environ.get("TEST_SRCDIR", ".")) / os.environ.get("TEST_WORKSPACE", "_main")
    engine = root / "tools/boss/engine"
    cfg_test_files = _collect_cfg_test_files(engine, packages)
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
            failures.extend(
                f"{relative}:{line}"
                for line in violations(path.read_text(), relative, cfg_test_files)
            )
    if failures:
        print("Production fixture-control references:\n" + "\n".join(failures), file=sys.stderr)
        return 1
    print(f"OK: scanned {scanned} Rust sources, including provider bodies")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
