"""Guard that live-status-runtime never acquires an upward runtime/app dependency."""

from __future__ import annotations

import sys
import xml.etree.ElementTree as ET
from pathlib import Path

ROOTS = (
    "//tools/boss/engine/live-status-runtime:live-status-runtime",
    "//tools/boss/engine/live-status-runtime:live_status_runtime_test_support",
    "//tools/boss/engine/live-status-runtime:live_status_runtime_test",
)

FORBIDDEN_LABELS = (
    "//tools/boss/engine/core:runtime",
    "//tools/boss/engine/core:runtime_test_support",
    "//tools/boss/engine/core:engine_lib",
    "//tools/boss/engine/core:engine_lib_test",
    "//tools/boss/engine/app:app",
    "//tools/boss/engine/app:app_test",
)

REQUIRED_SOURCES = (
    "//tools/boss/engine/live-status-runtime:src/live_status.rs",
    "//tools/boss/engine/live-status-runtime:src/live_status_loop.rs",
    "//tools/boss/engine/live-status-runtime:src/worker_refresh_liveness.rs",
)

COMPILE_LIST_ATTRS = ("deps", "proc_macro_deps", "srcs", "compile_data")
COMPILE_LABEL_ATTRS = ("crate", "crate_root", "actual")


def canonical_label(label: str) -> str:
    if label.startswith("@@//"):
        return label[2:]
    if label.startswith("@//"):
        return label[1:]
    return label


def label_forms(label: str) -> tuple[str, ...]:
    label = canonical_label(label)
    forms = [label]
    if ":" in label:
        pkg, name = label.rsplit(":", 1)
        if pkg.rsplit("/", 1)[-1] == name:
            forms.append(pkg)
    elif label.startswith("//"):
        forms.append(f"{label}:{label.rsplit('/', 1)[-1]}")
    return tuple(dict.fromkeys(forms))


def parse_graph(xml_text: str) -> dict[str, tuple[str, ...]]:
    nodes: dict[str, tuple[str, ...]] = {}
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
        labels = tuple(canonical_label(label) for label in compile_labels if label)
        for form in label_forms(name):
            nodes[form] = labels
    return nodes


def compile_closure(nodes: dict[str, tuple[str, ...]], root: str) -> set[str]:
    seen: set[str] = set()
    pending = [root]
    while pending:
        name = canonical_label(pending.pop())
        if name in seen:
            continue
        seen.add(name)
        deps = next((nodes[form] for form in label_forms(name) if form in nodes), None)
        if deps is None:
            continue
        pending.extend(label for label in deps if label.startswith(("//", "@")))
    return seen


def boundary_violations(nodes: dict[str, tuple[str, ...]]) -> list[str]:
    errors: list[str] = []
    forbidden_forms = {
        form for label in FORBIDDEN_LABELS for form in label_forms(label)
    }
    for root in ROOTS:
        if not any(form in nodes for form in label_forms(root)):
            errors.append(f"graph is missing root {root}; query/filter rotted")
            continue
        closure = compile_closure(nodes, root)
        missing_required = [
            label for label in REQUIRED_SOURCES if not (closure & set(label_forms(label)))
        ]
        for label in missing_required:
            errors.append(f"{root} compile closure is missing {label}")
        for label in sorted(closure):
            if label in forbidden_forms:
                errors.append(f"{root} compile closure contains forbidden upward dep {label}")
    return errors


def verify_guard() -> None:
    valid = {
        root: REQUIRED_SOURCES for root in ROOTS
    }
    for source in REQUIRED_SOURCES:
        valid[source] = ()
    if boundary_violations(valid):
        raise AssertionError("guard rejected valid synthetic graph")

    for root in ROOTS:
        for forbidden in FORBIDDEN_LABELS:
            mutated = dict(valid)
            mutated[root] = REQUIRED_SOURCES + (forbidden,)
            if not boundary_violations(mutated):
                raise AssertionError(f"guard missed forbidden dep {forbidden} from {root}")

    missing_required = dict(valid)
    missing_required[ROOTS[0]] = ()
    if not boundary_violations(missing_required):
        raise AssertionError("guard missed absent positive control")


def main() -> int:
    if len(sys.argv) != 2:
        print(f"usage: {sys.argv[0]} <genquery-xml>", file=sys.stderr)
        return 2
    verify_guard()
    nodes = parse_graph(Path(sys.argv[1]).read_text(encoding="utf-8"))
    errors = boundary_violations(nodes)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print("OK: live-status-runtime library, fixture, and private tests have no upward runtime/app dependency.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
