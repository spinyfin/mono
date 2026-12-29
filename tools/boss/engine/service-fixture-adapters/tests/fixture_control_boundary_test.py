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
PROVIDERS = {
    "live-worker-state/src/lib.rs": "LiveWorkerFixtureControl",
    "core/src/run_cost_adapter.rs": "RunCostFixtureControl",
    "dispatch/src/coordinator.rs": "CoordinatorFixtureControl",
    "worker-settings/src/build_info.rs": "BuildInfoFixtureControl",
}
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
    r'(?P<kind>fn|struct|impl|mod)\s+(?P<name>\w+)'
)


def violations(source: str, relative: str) -> list[int]:
    if not SYMBOL_PATTERN.search(source):
        return []
    code = LEXEMES.sub(lambda m: re.sub(r"[^\n]", " ", m.group()), source)
    approved = []
    handle = PROVIDERS.get(relative)
    for match in ITEM.finditer(code):
        # Read attributes from the original text: literals have been blanked.
        attrs = source[match.start():match.start("kind")]
        test_only = bool(re.search(r'#\[cfg\((?:test|any\(test,\s*feature\s*=\s*"test-support"\))\)\]', attrs))
        seam = handle and (
            (match["kind"] in ("struct", "impl") and match["name"] == handle)
            or (match["kind"] == "fn" and match["name"] == "__fixture_control"
                and "#[doc(hidden)]" in attrs)
        )
        if not (test_only or seam):
            continue
        opening = code.find("{", match.end())
        semicolon = code.find(";", match.end())
        if semicolon >= 0 and (opening < 0 or semicolon < opening):
            approved.append((match.start(), semicolon + 1))
            continue
        if opening < 0:
            continue
        depth = 1
        end = opening + 1
        while end < len(code) and depth:
            depth += (code[end] == "{") - (code[end] == "}")
            end += 1
        approved.append((match.start(), end))
    return [
        code.count("\n", 0, match.start()) + 1
        for match in SYMBOL_PATTERN.finditer(code)
        if not any(start <= match.start() < end for start, end in approved)
    ]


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
            failures.extend(f"{relative}:{line}" for line in violations(path.read_text(), relative))
    if failures:
        print("Production fixture-control references:\n" + "\n".join(failures), file=sys.stderr)
        return 1
    print(f"OK: scanned {scanned} Rust sources, including provider bodies")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
