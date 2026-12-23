"""Guard that live-status-runtime never acquires an upward runtime/app dependency."""

from __future__ import annotations

import sys
from pathlib import Path

from compile_query_graph import (
    closure_contains,
    compile_closure,
    emit_query_jsonproto,
    graph_has_root,
    label_forms,
    parse_graph,
    parse_graphs,
    synthetic_node,
    verify_walker,
)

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

# Crate root proves the globbed sources are owned here. live-worker-state
# proves compile-attribute edges are walked (production vs fixture swap).
CRATE_ROOT = "//tools/boss/engine/live-status-runtime:src/lib.rs"
PRODUCTION_DEP = "//tools/boss/engine/live-worker-state"
TEST_SUPPORT_DEP = "//tools/boss/engine/live-worker-state:live_worker_state_test_support"


def known_dep(root: str) -> str:
    if root == ROOTS[0]:
        return PRODUCTION_DEP
    return TEST_SUPPORT_DEP


def boundary_violations(
    nodes: dict[str, dict[str, tuple[str, ...]]],
) -> list[str]:
    errors: list[str] = []
    forbidden_forms = {
        form for label in FORBIDDEN_LABELS for form in label_forms(label)
    }
    for root in ROOTS:
        if not graph_has_root(nodes, root):
            errors.append(f"graph is missing root {root}; query/filter rotted")
            continue
        closure = compile_closure(nodes, (root,))
        if not closure_contains(closure, CRATE_ROOT):
            errors.append(f"{root} compile closure is missing {CRATE_ROOT}")
        dep = known_dep(root)
        if not closure_contains(closure, dep):
            errors.append(f"{root} compile closure is missing {dep}")
        for label in sorted(closure):
            if label in forbidden_forms:
                errors.append(f"{root} compile closure contains forbidden upward dep {label}")
    return errors


def verify_guard() -> None:
    verify_walker()
    valid = {
        root: synthetic_node((CRATE_ROOT, known_dep(root))) for root in ROOTS
    }
    valid[CRATE_ROOT] = synthetic_node()
    valid[PRODUCTION_DEP] = synthetic_node()
    valid[TEST_SUPPORT_DEP] = synthetic_node()
    if boundary_violations(parse_graph(emit_query_jsonproto(valid))):
        raise AssertionError("guard rejected valid synthetic graph")

    for root in ROOTS:
        for forbidden in FORBIDDEN_LABELS:
            mutated = dict(valid)
            mutated[root] = synthetic_node((CRATE_ROOT, known_dep(root), forbidden))
            if not boundary_violations(parse_graph(emit_query_jsonproto(mutated))):
                raise AssertionError(f"guard missed forbidden dep {forbidden} from {root}")

    missing_required = dict(valid)
    missing_required[ROOTS[0]] = synthetic_node()
    if not boundary_violations(parse_graph(emit_query_jsonproto(missing_required))):
        raise AssertionError("guard missed absent crate root and known dep")


def main() -> int:
    if len(sys.argv) != 3:
        print(
            f"usage: {sys.argv[0]} <dependency-boundary-graph> <dependency-boundary-srcs>",
            file=sys.stderr,
        )
        return 2
    verify_guard()
    nodes = parse_graphs(Path(arg).read_text(encoding="utf-8") for arg in sys.argv[1:])
    errors = boundary_violations(nodes)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print("OK: live-status-runtime library, fixture, and private tests have no upward runtime/app dependency.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
