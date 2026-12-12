"""Guard the native credential compile-input boundary.

The Bazel graph in ``argv[1]`` is produced by the
``credential_compile_boundary_graph`` genquery in ``core/BUILD.bazel``.  The
query emits the *full* dependency closure of the runtime and app roots; this
test deliberately walks only compile attributes (``deps``, ``proc_macro_deps``,
``srcs``, ``compile_data``, ``crate``, ``crate_root`` and alias ``actual``), never ``data``.

That distinction is load-bearing: app tests legitimately carry ``bossctl`` in
``data``, which reaches the native facade, without making native keychain
source an input of the app test's Rustc action.  Following ``data`` would
reject a valid graph; ignoring compile attributes would let a fixture alias,
test dependency, or source glob silently re-expose the native implementation.

Invariants:

* runtime, its ``runtime_test_support`` fixture, and the runtime unit-test
  crate must be free of ``//tools/boss/keychain``; the native-free
  ``//tools/boss/credential-store`` contract must be present, proving the
  check has teeth;
* app remains a native consumer, so the app roots must still reach keychain
  (positive control for the composition path). If native construction moves
  above app, invert this assertion.
"""

from __future__ import annotations

import sys
import xml.etree.ElementTree as ET
from pathlib import Path

RUNTIME_ROOTS = (
    "//tools/boss/engine/core:runtime",
    "//tools/boss/engine/core:runtime_test_support",
    "//tools/boss/engine/core:engine_lib_test",
)
GITHUB_ROOTS = (
    "//tools/boss/github_tracker:github_tracker",
    "//tools/boss/github_tracker:github_tracker_test",
)
APP_ROOTS = (
    "//tools/boss/engine/app:app",
    "//tools/boss/engine/app:app_test",
)
ALL_ROOTS = RUNTIME_ROOTS + GITHUB_ROOTS + APP_ROOTS

NATIVE_PACKAGE = "//tools/boss/keychain"
CONTRACT_RULE = "//tools/boss/credential-store:credential-store"
CONTRACT_SOURCE = "//tools/boss/credential-store:src/lib.rs"

# Attributes whose labels are inputs to the Rustc action.  ``data`` is
# deliberately absent: it stages runfiles and does not recompile the crate.
COMPILE_LIST_ATTRS = ("deps", "proc_macro_deps", "srcs", "compile_data")
COMPILE_LABEL_ATTRS = ("crate", "crate_root", "actual")


def canonical_label(label: str) -> str:
    """Drop the main-repo bzlmod prefix so comparisons use the //pkg:name form.

    Registry crate labels such as ``@@rules_rs++crate+...//:keyring`` must keep
    their repository prefix; only ``@@//pkg:name`` (this workspace) is folded.
    """
    if label.startswith("@@//"):
        return label[2:]
    if label.startswith("@//"):
        return label[1:]
    return label


def label_forms(label: str) -> tuple[str, ...]:
    """Both //pkg:name and the abbreviated //pkg form Bazel emits for default targets."""
    label = canonical_label(label)
    forms = [label]
    if ":" in label:
        pkg, name = label.rsplit(":", 1)
        if pkg.rsplit("/", 1)[-1] == name:
            forms.append(pkg)
    elif label.startswith("//"):
        forms.append(f"{label}:{label.rsplit('/', 1)[-1]}")
    return tuple(dict.fromkeys(forms))


def is_native(label: str) -> bool:
    label = canonical_label(label)
    if label == NATIVE_PACKAGE or label.startswith(NATIVE_PACKAGE + ":"):
        return True
    # rules_rs exposes registry crates through @mono_crates_rs aliases (and
    # canonical @@rules_rs++crate+... labels). Catch a direct native crate
    # dependency too, not only the repository's keychain wrapper.
    if label.startswith("@") or "++crate+" in label:
        # security-framework also provides TLS certificate verification;
        # only credential persistence is forbidden by this boundary.
        native_crates = ("keyring",)
        return any(native in label for native in native_crates)
    return False


def parse_graph(xml_text: str) -> dict[str, dict[str, tuple[str, ...]]]:
    """Normalize the query XML to name -> {compile, data} label tuples."""
    nodes: dict[str, dict[str, tuple[str, ...]]] = {}
    for element in ET.fromstring(xml_text):
        if element.tag not in ("rule", "source-file", "package-group"):
            continue
        name = element.get("name")
        if not name:
            continue
        compile_labels: list[str] = []
        for attr in COMPILE_LIST_ATTRS:
            for listing in element.findall(f"./list[@name='{attr}']"):
                compile_labels.extend(
                    label.get("value", "") for label in listing.findall("label")
                )
        for attr in COMPILE_LABEL_ATTRS:
            compile_labels.extend(
                label.get("value", "")
                for label in element.findall(f"./label[@name='{attr}']")
            )
        data_labels: list[str] = []
        for listing in element.findall("./list[@name='data']"):
            data_labels.extend(
                label.get("value", "") for label in listing.findall("label")
            )
        node = {
            "compile": tuple(canonical_label(label) for label in compile_labels if label),
            # Retained only so the self-test can prove data edges are ignored.
            "data": tuple(canonical_label(label) for label in data_labels if label),
        }
        for form in label_forms(name):
            nodes[form] = node
    return nodes


def compile_closure(
    nodes: dict[str, dict[str, tuple[str, ...]]], roots: tuple[str, ...]
) -> set[str]:
    """Follow compile attributes only; ``data`` never enters this closure."""
    seen: set[str] = set()
    pending = list(roots)
    while pending:
        name = canonical_label(pending.pop())
        if name in seen:
            continue
        seen.add(name)
        node = next((nodes[form] for form in label_forms(name) if form in nodes), None)
        if node is None:
            continue
        pending.extend(
            label
            for label in node["compile"]
            if label.startswith(("//", "@"))
        )
    return seen


def closure_contains(closure: set[str], label: str) -> bool:
    return any(form in closure for form in label_forms(label))


def boundary_violations(
    nodes: dict[str, dict[str, tuple[str, ...]]]
) -> list[str]:
    errors: list[str] = []
    for root in ALL_ROOTS:
        if not any(form in nodes for form in label_forms(root)):
            errors.append(f"graph is missing root {root}; the query/filter rotted")

    runtime = compile_closure(nodes, RUNTIME_ROOTS)
    for label in sorted(runtime):
        if is_native(label):
            errors.append(
                f"runtime compile closure contains native credential target {label}"
            )
    for required in (CONTRACT_RULE, CONTRACT_SOURCE):
        if not closure_contains(runtime, required):
            errors.append(
                f"runtime compile closure is missing {required}; "
                "the GitHub credential seam is not exercised"
            )

    github = compile_closure(nodes, GITHUB_ROOTS)
    for label in sorted(github):
        if is_native(label):
            errors.append(
                f"github_tracker compile closure contains native target {label}; "
                "it must depend on the contract only"
            )
    for required in (CONTRACT_RULE, CONTRACT_SOURCE):
        if not closure_contains(github, required):
            errors.append(f"github_tracker compile closure is missing {required}")

    app = compile_closure(nodes, APP_ROOTS)
    if not any(is_native(label) for label in app):
        errors.append(
            "app no longer reaches //tools/boss/keychain; native construction "
            "must remain exercised in the app composition root"
        )
    return errors


def synthetic_node(
    compile_inputs: tuple[str, ...] = (), data: tuple[str, ...] = ()
) -> dict[str, tuple[str, ...]]:
    return {"compile": compile_inputs, "data": data}


def verify_guard() -> None:
    """Negative controls: every forbidden shape must be rejected."""
    base = {
        RUNTIME_ROOTS[0]: synthetic_node((CONTRACT_RULE,)),
        RUNTIME_ROOTS[1]: synthetic_node(),
        RUNTIME_ROOTS[2]: synthetic_node(),
        GITHUB_ROOTS[0]: synthetic_node((CONTRACT_RULE,)),
        GITHUB_ROOTS[1]: synthetic_node(),
        APP_ROOTS[0]: synthetic_node((NATIVE_PACKAGE + ":keychain",)),
        APP_ROOTS[1]: synthetic_node(),
        CONTRACT_RULE: synthetic_node((CONTRACT_SOURCE,)),
        CONTRACT_SOURCE: synthetic_node(),
    }
    if boundary_violations(base):
        raise AssertionError("guard rejected the valid synthetic graph")

    mutations = {
        "runtime direct native dep": (
            RUNTIME_ROOTS[0],
            synthetic_node((CONTRACT_RULE, NATIVE_PACKAGE + ":keychain")),
        ),
        "runtime direct registry keyring dep": (
            RUNTIME_ROOTS[0],
            synthetic_node(
                (
                    CONTRACT_RULE,
                    "@@rules_rs++crate+mono_crates_rs__keyring-3.6.3//:keyring",
                )
            ),
        ),
        "runtime canonical bzlmod native dep": (
            RUNTIME_ROOTS[0],
            synthetic_node((CONTRACT_RULE, "@@//tools/boss/keychain:keychain")),
        ),
        "runtime fixture native dep": (
            RUNTIME_ROOTS[1],
            synthetic_node((NATIVE_PACKAGE + ":keychain",)),
        ),
        "runtime unit-test native dep": (
            RUNTIME_ROOTS[2],
            synthetic_node((NATIVE_PACKAGE + ":keychain",)),
        ),
        "native source in runtime srcs": (
            RUNTIME_ROOTS[0],
            synthetic_node((CONTRACT_RULE, NATIVE_PACKAGE + ":src/lib.rs")),
        ),
        "github tracker native dep": (
            GITHUB_ROOTS[0],
            synthetic_node((CONTRACT_RULE, NATIVE_PACKAGE + ":keychain")),
        ),
        "missing contract": (
            CONTRACT_RULE,
            synthetic_node(),
        ),
        "app stopped constructing native store": (
            APP_ROOTS[0],
            synthetic_node(),
        ),
    }
    for description, (path, replacement) in mutations.items():
        mutated = dict(base)
        mutated[path] = replacement
        if not boundary_violations(mutated):
            raise AssertionError(f"guard accepted regression: {description}")

    # A data-only edge is not a compile input and must not be flagged.
    data_only = dict(base)
    data_only[RUNTIME_ROOTS[2]] = synthetic_node(
        data=(NATIVE_PACKAGE + ":keychain",)
    )
    if boundary_violations(data_only):
        raise AssertionError("guard treated a runfiles-only data edge as compile input")

    # Exercise query XML parsing as well as traversal: aliases can hide a
    # native dependency behind a harmless name, including registry hub aliases.
    for attribute in (*COMPILE_LIST_ATTRS, *COMPILE_LABEL_ATTRS, "data"):
        query = ET.Element("query")
        for name, node in base.items():
            rule = ET.SubElement(query, "rule", name=name)
            deps = ET.SubElement(rule, "list", name="deps")
            for dependency in node["compile"]:
                ET.SubElement(deps, "label", value=dependency)
            if name == RUNTIME_ROOTS[0]:
                if attribute in COMPILE_LABEL_ATTRS:
                    ET.SubElement(rule, "label", name=attribute, value="//fixture:alias")
                else:
                    listing = ET.SubElement(rule, "list", name=attribute)
                    ET.SubElement(listing, "label", value="//fixture:alias")
        alias = ET.SubElement(query, "rule", name="//fixture:alias", **{"class": "alias"})
        ET.SubElement(alias, "label", name="actual", value="@hub//:credentials")
        hub = ET.SubElement(query, "rule", name="@hub//:credentials", **{"class": "alias"})
        ET.SubElement(hub, "label", name="actual", value="@@//fixture:library")
        library = ET.SubElement(query, "rule", name="@@//fixture:library")
        deps = ET.SubElement(library, "list", name="deps")
        ET.SubElement(deps, "label", value=NATIVE_PACKAGE + ":keychain")
        # Certificate verification is permitted even through the same aliases.
        native_dependency = deps.find("label")
        assert native_dependency is not None
        for certificate_label in (
            "@hub//:security-framework",
            "@@rules_rs++crate+mono_crates_rs//security-framework-3.7.0:security-framework-3.7.0",
            "@hub//:security_framework",
        ):
            native_dependency.set("value", certificate_label)
            certificate_errors = boundary_violations(
                parse_graph(ET.tostring(query, encoding="unicode"))
            )
            if certificate_errors:
                raise AssertionError(f"guard rejected certificate verification: {certificate_errors}")
        native_dependency.set("value", NATIVE_PACKAGE + ":keychain")
        errors = boundary_violations(parse_graph(ET.tostring(query, encoding="unicode")))
        native_errors = [error for error in errors if "runtime compile closure contains native" in error]
        if attribute == "data":
            if errors:
                raise AssertionError(f"guard rejected a data-only alias: {errors}")
        elif not native_errors:
            raise AssertionError(f"guard missed native alias through {attribute}: {errors}")


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <genquery-xml>", file=sys.stderr)
        return 2
    verify_guard()
    graph_path = Path(sys.argv[1])
    nodes = parse_graph(graph_path.read_text(encoding="utf-8"))
    errors = boundary_violations(nodes)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    runtime = compile_closure(nodes, RUNTIME_ROOTS)
    app = compile_closure(nodes, APP_ROOTS)
    print(
        "OK: runtime/fixture/unit-test and github_tracker compile inputs are "
        f"native-free ({len(runtime)} labels); app retains the native "
        f"composition path ({len(app)} labels)."
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())