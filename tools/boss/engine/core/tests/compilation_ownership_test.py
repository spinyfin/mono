#!/usr/bin/env python3
"""Mutation tests for the compilation ownership guard.

Each test starts from a small synthetic engine that passes, applies one way of
growing or hiding a large crate, and checks that the guard says so. The sources
are real files read by the real ``source_ownership`` parser; only the query
graph is written by hand.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from xml.sax.saxutils import quoteattr

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import compilation_ownership as guard  # noqa: E402

ENGINE = "tools/boss/engine"
BIG = f"//{ENGINE}/big:big"
SMALL = f"//{ENGINE}/small:small"
BIG_ROOT = f"{ENGINE}/big/src/lib.rs"
TOOL = os.path.abspath(os.environ.get("SOURCE_OWNERSHIP_TOOL", ""))


def filler(prefix: str, count: int) -> str:
    return "".join(f"const {prefix}_{index}: u8 = 0;\n" for index in range(count))


class Workspace:
    """A temporary source tree plus the query graph that describes it."""

    def __init__(self) -> None:
        self.directory = tempfile.mkdtemp(dir=os.environ.get("TEST_TMPDIR"))
        self.files: set[str] = set()
        self.rules: dict[str, tuple[str, dict]] = {}
        self.generated: dict[str, str] = {}

    def write(self, path: str, text: str) -> None:
        target = Path(self.directory, path)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
        self.files.add(path)

    def append(self, path: str, text: str) -> None:
        target = Path(self.directory, path)
        self.write(path, target.read_text(encoding="utf-8") + text)

    def move(self, source: str, destination: str) -> None:
        text = Path(self.directory, source).read_text(encoding="utf-8")
        Path(self.directory, source).unlink()
        self.files.remove(source)
        self.write(destination, text)

    def rule(self, label: str, rule_class: str, **attrs) -> None:
        self.rules[label] = (rule_class, attrs)

    def attrs(self, label: str) -> dict:
        return self.rules[label][1]

    def xml(self) -> str:
        parts = ["<query version='2'>"]
        for path in sorted(self.files):
            package, _, name = path.partition(f"{ENGINE}/")[2].partition("/")
            parts.append(f"<source-file name={quoteattr(f'//{ENGINE}/{package}:{name}')}/>")
        for output, rule in self.generated.items():
            parts.append(f"<generated-file name={quoteattr(output)} generating-rule={quoteattr(rule)}/>")
        for label, (rule_class, attrs) in self.rules.items():
            parts.append(f"<rule class={quoteattr(rule_class)} name={quoteattr(label)}>")
            for key, value in attrs.items():
                parts.append(render_attribute(key, value))
            parts.append("</rule>")
        parts.append("</query>")
        return "".join(parts)

    def check(self, budgets: dict, complete: bool = True) -> list[str]:
        found = guard.check(self.xml(), TOOL, self.directory, budgets, complete)
        return [f"{finding.path}: {finding.message}" for finding in found]


def render_attribute(key: str, value) -> str:
    name = quoteattr(key)
    if isinstance(value, bool):
        return f"<boolean name={name} value='{str(value).lower()}'/>"
    if isinstance(value, dict):
        pairs = "".join(
            f"<pair><string value={quoteattr(k)}/><string value={quoteattr(v)}/></pair>" for k, v in value.items()
        )
        return f"<dict name={name}>{pairs}</dict>"
    if isinstance(value, list):
        if key == "crate_features":
            items = "".join(f"<string value={quoteattr(item)}/>" for item in value)
        else:
            items = "".join(f"<label value={quoteattr(item)}/>" for item in value)
        return f"<list name={name}>{items}</list>"
    tag = "string" if key == "crate_name" else "label"
    return f"<{tag} name={name} value={quoteattr(value)}/>"


def source(package: str, path: str) -> str:
    return f"//{ENGINE}/{package}:{path}"


def baseline() -> tuple[Workspace, dict]:
    """A large legacy library, a small crate on top of it and an honest suite."""
    workspace = Workspace()
    workspace.write(BIG_ROOT, "mod a;\n" + filler("BIG", 29))
    workspace.write(f"{ENGINE}/big/src/a.rs", filler("A", 10))
    workspace.rule(BIG, "rust_library", srcs=[source("big", "src/lib.rs"), source("big", "src/a.rs")])
    workspace.write(f"{ENGINE}/small/src/lib.rs", "pub fn small() {}\n")
    workspace.rule(SMALL, "rust_library", srcs=[source("small", "src/lib.rs")], deps=[BIG])
    workspace.write(f"{ENGINE}/small/tests/it.rs", "#[test]\nfn works() {}\n")
    workspace.rule(
        f"//{ENGINE}/small:it", "rust_test", srcs=[source("small", "tests/it.rs")], deps=[BIG, SMALL]
    )
    budgets = {
        "ceilings": {"production": 20, "suite": 20, "unit_test": 60, "fixture": 60},
        "upper_roots": [],
        "legacy": [{"target": BIG, "root": BIG_ROOT, "lines": 40}],
        "legacy_shared_sources": [],
        "legacy_unreachable_sources": [],
        "legacy_upward_dependencies": [],
        "legacy_mixed_variants": [],
        "legacy_orphan_sources": [],
    }
    return workspace, budgets


class GuardTest(unittest.TestCase):
    def setUp(self) -> None:
        self.workspace, self.budgets = baseline()
        self.addCleanup(shutil.rmtree, self.workspace.directory)

    def assert_passes(self) -> None:
        self.assertEqual(self.workspace.check(self.budgets), [])

    def assert_finding(self, *fragments: str) -> None:
        findings = self.workspace.check(self.budgets)
        self.assertTrue(
            any(all(fragment in finding for fragment in fragments) for finding in findings),
            f"no finding mentions {fragments}: {findings}",
        )

    def add_suite(self, name: str, text: str, **attrs) -> None:
        path = f"tests/{name}.rs"
        self.workspace.write(f"{ENGINE}/small/{path}", text)
        srcs = [source("small", path), *attrs.pop("srcs", [])]
        self.workspace.rule(f"//{ENGINE}/small:{name}", "rust_test", srcs=srcs, **attrs)

    def test_baseline_passes(self) -> None:
        self.assert_passes()


class CheckleftOutputTest(GuardTest):
    def test_finding_survives_when_only_another_file_changed(self) -> None:
        # checkleft keeps a finding only if it has no location or names a changed
        # file. Growth is reported against the crate, so it must have none.
        self.workspace.append(f"{ENGINE}/big/src/a.rs", filler("MORE", 5))
        root = Path(self.workspace.directory)
        (root / "graph.xml").write_text(self.workspace.xml(), encoding="utf-8")
        (root / "budgets.json").write_text(json.dumps(self.budgets), encoding="utf-8")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            status = guard.main(
                ["--graph", str(root / "graph.xml"), "--tool", TOOL, "--root", str(root)]
                + ["--budgets", "budgets.json", "--complete", "--format", "checkleft"]
            )
        findings = json.loads(output.getvalue())["findings"]
        self.assertEqual(status, 0)
        self.assertEqual([finding["location"] for finding in findings], [None])
        self.assertIn(BIG_ROOT, findings[0]["message"])


class InheritanceTest(GuardTest):
    def test_new_unit_test_of_a_large_crate_fails(self) -> None:
        self.workspace.rule(f"//{ENGINE}/big:big_test", "rust_test", crate=BIG)
        self.assert_finding("big_test newly takes the sources", BIG)

    def test_bazel_alias_does_not_hide_the_large_crate(self) -> None:
        alias = f"//{ENGINE}/big:innocuous"
        self.workspace.rule(alias, "alias", actual=BIG)
        self.workspace.rule(f"//{ENGINE}/big:sneaky_test", "rust_test", crate=alias)
        self.assert_finding("sneaky_test newly takes the sources", BIG)

    def test_filegroup_behind_an_alias_does_not_hide_the_sources(self) -> None:
        group = f"//{ENGINE}/big:helpers"
        alias = f"//{ENGINE}/big:shared"
        self.workspace.rule(group, "filegroup", srcs=[source("big", "src/a.rs")])
        self.workspace.rule(alias, "alias", actual=group)
        self.add_suite("borrow", "#[test]\nfn works() {}\n", compile_data=[alias])
        self.assert_finding("borrow newly takes the sources", BIG)

    def test_path_module_does_not_hide_the_large_root(self) -> None:
        self.add_suite("evade", '#[path = "../../big/src/lib.rs"]\nmod renamed;\n')
        self.assert_finding("evade newly takes the sources", BIG)
        self.assert_finding("evade reaches", "which it does not declare")

    def test_include_of_code_generated_from_a_large_crate_fails(self) -> None:
        generator = f"//{ENGINE}/small:gen"
        output = f"//{ENGINE}/small:out.rs"
        self.workspace.rule(generator, "genrule", srcs=[source("big", "src/a.rs")])
        self.workspace.generated[output] = generator
        self.add_suite(
            "generated",
            'include!(env!("GENERATED"));\n',
            compile_data=[output],
            rustc_env={"GENERATED": f"$(execpath {output})"},
        )
        self.assert_finding("generated newly takes the sources", BIG)

    def test_depending_on_a_large_crate_is_allowed(self) -> None:
        self.add_suite("api", "#[test]\nfn works() {}\n", deps=[BIG])
        self.assert_passes()


class SizeTest(GuardTest):
    def test_growth_of_a_legacy_crate_fails_at_once(self) -> None:
        self.workspace.append(f"{ENGINE}/big/src/a.rs", "const ONE_MORE: u8 = 0;\n")
        self.assert_finding("compiles 41 lines", "recorded legacy ceiling of 40")

    def test_new_crate_is_held_to_the_default_ceiling(self) -> None:
        self.workspace.append(f"{ENGINE}/small/src/lib.rs", filler("NEW", 25))
        self.assert_finding("small:small compiles 26 lines", "production ceiling of 20")

    def test_extraction_must_lower_the_ceiling(self) -> None:
        self.workspace.write(f"{ENGINE}/big/src/a.rs", "")
        self.assert_finding("lower its ceiling from 40 to 30")

    def test_removing_a_single_line_must_lower_the_ceiling(self) -> None:
        self.workspace.write(f"{ENGINE}/big/src/a.rs", filler("A", 9))
        self.assert_finding("lower its ceiling from 40 to 39")

    def test_renaming_a_large_root_forfeits_its_recorded_ceiling(self) -> None:
        renamed = source("big", "src/engine.rs")
        self.workspace.move(BIG_ROOT, f"{ENGINE}/big/src/engine.rs")
        attrs = self.workspace.attrs(BIG)
        attrs["srcs"] = [renamed, source("big", "src/a.rs")]
        attrs["crate_root"] = renamed
        self.assert_finding("big:big compiles 40 lines", "production ceiling of 20")
        self.assert_finding("matches no compilation unit")

    def test_renaming_a_large_target_forfeits_its_recorded_ceiling(self) -> None:
        self.workspace.rules[f"//{ENGINE}/big:bigger"] = self.workspace.rules.pop(BIG)
        self.workspace.attrs(SMALL)["deps"] = [f"//{ENGINE}/big:bigger"]
        self.workspace.attrs(f"//{ENGINE}/small:it")["deps"] = [SMALL]
        self.assert_finding("big:bigger compiles 40 lines", "production ceiling of 20")

    def test_include_hidden_in_a_function_body_is_counted(self) -> None:
        self.workspace.write(f"{ENGINE}/big/data/more.rs", filler("MORE", 3))
        self.workspace.append(f"{ENGINE}/big/src/a.rs", 'fn f() { include!("../data/more.rs"); }\n')
        self.assert_finding("big:big reaches", "data/more.rs, which it does not declare")
        self.workspace.attrs(BIG)["compile_data"] = [source("big", "data/more.rs")]
        self.assert_finding("compiles 44 lines", "ceiling of 40")

    def test_module_declared_inside_a_macro_call_is_counted(self) -> None:
        self.workspace.write(f"{ENGINE}/big/src/a/hidden.rs", filler("HIDDEN", 3))
        self.workspace.append(f"{ENGINE}/big/src/a.rs", "wrap! { mod hidden; }\n")
        self.workspace.attrs(BIG)["srcs"].append(source("big", "src/a/hidden.rs"))
        self.assert_finding("compiles 44 lines", "ceiling of 40")

    def test_cfg_test_and_disabled_features_are_not_production_code(self) -> None:
        self.workspace.write(f"{ENGINE}/small/src/checks.rs", filler("CHECKS", 30))
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs",
            '#[cfg(test)]\nmod checks;\n#[cfg(feature = "extra")]\nmod extra;\n',
        )
        self.workspace.attrs(SMALL)["srcs"].append(source("small", "src/checks.rs"))
        self.workspace.rule(f"//{ENGINE}/small:small_test", "rust_test", crate=SMALL)
        self.assert_passes()
        self.workspace.write(f"{ENGINE}/small/src/extra.rs", filler("EXTRA", 30))
        self.workspace.attrs(SMALL)["srcs"].append(source("small", "src/extra.rs"))
        self.workspace.attrs(SMALL)["crate_features"] = ["extra"]
        self.assert_finding("small:small compiles 35 lines", "production ceiling of 20")


class FailClosedTest(GuardTest):
    def test_include_that_cannot_be_followed_fails(self) -> None:
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs", 'include!(concat!(env!("OUT_DIR"), "/x.rs"));\n'
        )
        self.assert_finding("neither a literal nor env!")

    def test_include_forwarded_through_a_macro_fails(self) -> None:
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs",
            "macro_rules! pull { ($p:literal) => { include!($p); } }\n",
        )
        self.assert_finding("neither a literal nor env!")

    def test_renamed_include_fails(self) -> None:
        self.workspace.append(f"{ENGINE}/small/src/lib.rs", "use std::include as pull;\n")
        self.assert_finding("importing include! under a `use` is unsupported")

    def test_environment_include_of_a_checked_in_file_fails(self) -> None:
        checked_in = source("small", "tests/it.rs")
        self.add_suite(
            "env",
            'include!(env!("BORROWED"));\n',
            compile_data=[checked_in],
            rustc_env={"BORROWED": f"$(execpath {checked_in})"},
        )
        self.assert_finding("only allowed when rustc_env points it at a generated file")

    def test_module_named_by_a_macro_fails(self) -> None:
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs",
            "macro_rules! declare { ($name:ident) => { mod $name; } }\n",
        )
        self.assert_finding("small/src/lib.rs", "module named by a macro variable")

    def test_inline_module_named_by_a_macro_is_walked(self) -> None:
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs",
            "macro_rules! cases { (mod $name:ident;) => { mod $name { fn case() {} } } }\n",
        )
        self.assert_passes()

    def test_external_module_inside_a_macro_named_module_fails(self) -> None:
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs",
            "macro_rules! wrap { ($name:ident) => { mod $name { mod hidden; } } }\n",
        )
        self.assert_finding("module hidden", "inside a module named by a macro variable")

    def test_missing_module_fails(self) -> None:
        self.workspace.append(f"{ENGINE}/small/src/lib.rs", "mod nowhere;\n")
        self.assert_finding("cannot resolve module nowhere")


class OwnershipTest(GuardTest):
    def test_broadened_glob_fails(self) -> None:
        self.workspace.write(f"{ENGINE}/big/src/stray.rs", "")
        self.workspace.attrs(SMALL)["srcs"].append(source("big", "src/stray.rs"))
        self.assert_finding("big/src/stray.rs", "not reachable from")

    def test_test_case_left_behind_in_a_production_source_set_fails(self) -> None:
        # The library leaves out tests.rs, so the case it declares can never be
        # compiled from the library's sources; editing it still rebuilds them.
        self.workspace.write(f"{ENGINE}/small/src/tests.rs", "mod case;\n")
        self.workspace.write(f"{ENGINE}/small/src/tests/case.rs", "#[test]\nfn works() {}\n")
        self.workspace.append(f"{ENGINE}/small/src/lib.rs", "#[cfg(test)]\nmod tests;\n")
        self.workspace.attrs(SMALL)["srcs"].append(source("small", "src/tests/case.rs"))
        own_sources = [source("small", path) for path in ("src/lib.rs", "src/tests.rs", "src/tests/case.rs")]
        self.workspace.rule(
            f"//{ENGINE}/small:small_test",
            "rust_test",
            srcs=own_sources,
            crate_root=source("small", "src/lib.rs"),
            deps=[BIG],
        )
        # A suite elsewhere in the graph must not excuse it, seen or unseen.
        for complete in (True, False):
            findings = self.workspace.check(self.budgets, complete)
            self.assertTrue(
                any("small/src/tests/case.rs" in finding and "not reachable" in finding for finding in findings),
                f"complete={complete}: {findings}",
            )

    def test_module_a_fixture_variant_enables_may_share_the_source_set(self) -> None:
        self.workspace.write(f"{ENGINE}/small/src/fixtures.rs", "pub fn fixture() {}\n")
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs", '#[cfg(feature = "test-support")]\nmod fixtures;\n'
        )
        self.workspace.attrs(SMALL)["srcs"].append(source("small", "src/fixtures.rs"))
        self.workspace.rule(
            f"//{ENGINE}/small:small_test_support",
            "rust_library",
            testonly=True,
            crate_features=["test-support"],
            **self.workspace.attrs(SMALL),
        )
        self.assert_passes()

    def test_second_production_owner_through_a_path_module_fails(self) -> None:
        self.workspace.append(
            f"{ENGINE}/small/src/lib.rs", '#[path = "../../big/src/a.rs"]\nmod borrowed;\n'
        )
        self.workspace.attrs(SMALL)["compile_data"] = [source("big", "src/a.rs")]
        self.assert_finding("big/src/a.rs", "compiled by 2 independent production crates")

    def test_twin_crate_over_the_same_root_fails(self) -> None:
        twin = f"//{ENGINE}/big:twin"
        self.workspace.rule(twin, "rust_library", **self.workspace.attrs(BIG))
        self.budgets["legacy"].append({"target": twin, "root": BIG_ROOT, "lines": 40})
        self.assert_finding("compiled by 2 independent production crates", twin)

    def test_new_unregistered_crate_fails(self) -> None:
        self.workspace.write(f"{ENGINE}/unregistered/src/lib.rs", "pub fn lost() {}\n")
        self.assert_finding("unregistered/src/lib.rs", "no engine target compiles or reads")

    def test_removing_a_test_target_orphans_its_test_sources(self) -> None:
        self.workspace.write(f"{ENGINE}/small/src/checks.rs", "#[test]\nfn works() {}\n")
        self.workspace.append(f"{ENGINE}/small/src/lib.rs", "#[cfg(test)]\nmod checks;\n")
        self.workspace.attrs(SMALL)["srcs"].append(source("small", "src/checks.rs"))
        target = f"//{ENGINE}/small:small_test"
        self.workspace.rule(target, "rust_test", crate=SMALL)
        self.assert_passes()
        del self.workspace.rules[target]
        self.assert_finding("small/src/checks.rs", "no engine target compiles or reads")

    def test_only_engine_targets_keep_an_engine_source_alive(self) -> None:
        self.workspace.write(f"{ENGINE}/elsewhere/src/lib.rs", "pub fn lost() {}\n")
        self.workspace.rule(
            "//tools/other:reader", "genrule", srcs=[source("elsewhere", "src/lib.rs")]
        )
        self.assert_finding("elsewhere/src/lib.rs", "no engine target compiles or reads")

    def test_alias_outside_the_engine_does_not_hide_an_upward_dependency(self) -> None:
        self.budgets["upper_roots"] = [BIG_ROOT]
        self.workspace.rule("//tools/other:innocuous", "alias", actual=BIG)
        self.workspace.attrs(SMALL)["deps"] = ["//tools/other:innocuous"]
        self.assert_finding("small:small depends upward on", BIG)

    def test_filegroup_outside_the_engine_does_not_hide_the_sources(self) -> None:
        group = "//tools/other:helpers"
        self.workspace.rule(group, "filegroup", srcs=[source("big", "src/a.rs")])
        self.add_suite("borrow", "#[test]\nfn works() {}\n", compile_data=[group])
        self.assert_finding("borrow newly takes the sources", BIG)

    def test_unresolved_workspace_label_fails(self) -> None:
        for attr in ("compile_data", "deps"):
            with self.subTest(attr=attr):
                self.add_suite("lost", "#[test]\nfn works() {}\n", **{attr: ["//tools/other:unknown"]})
                self.assert_finding(f"cannot resolve {attr} entry //tools/other:unknown")

    def test_partial_graph_does_not_report_orphans(self) -> None:
        self.workspace.write(f"{ENGINE}/elsewhere/src/lib.rs", "pub fn other() {}\n")
        self.assertEqual(self.workspace.check(self.budgets, complete=False), [])

    def test_extracted_crate_must_not_depend_upward(self) -> None:
        self.budgets["upper_roots"] = [BIG_ROOT]
        self.assert_finding("small:small depends upward on", BIG)

    def test_linking_production_and_fixture_twins_fails(self) -> None:
        support = f"//{ENGINE}/big:big_test_support"
        self.workspace.rule(support, "rust_library", testonly=True, **self.workspace.attrs(BIG))
        self.budgets["legacy"].append(
            {"target": support, "root": BIG_ROOT, "lines": 40, "inherits": [BIG_ROOT]}
        )
        self.add_suite("mixed", "#[test]\nfn works() {}\n", deps=[SMALL, support])
        self.assert_finding("small:mixed links both the production and the fixture build", BIG_ROOT)


def load_tests(loader: unittest.TestLoader, _tests, _pattern) -> unittest.TestSuite:
    """Run the inherited baseline once rather than once per group."""
    suite = unittest.TestSuite()
    suite.addTest(GuardTest("test_baseline_passes"))
    for group in GuardTest.__subclasses__():
        for name in loader.getTestCaseNames(group):
            if name != "test_baseline_passes":
                suite.addTest(group(name))
    return suite


if __name__ == "__main__":
    unittest.main()
