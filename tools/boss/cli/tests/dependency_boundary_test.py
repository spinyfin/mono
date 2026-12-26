"""Guard that the `boss` command line never links the engine again.

`boss` does its work through requests to the engine (`boss-client`,
`boss-protocol`). Linking the engine core, app, or work database crates into it
makes almost every engine change rebuild `boss`, last in the build. The guard
walks the compile closure of the library and the binary and fails if any of
those crates is reachable.

Test targets (`boss_test` and the integration tests) are deliberately not
roots: they may depend on the engine to start a real one.
"""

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
    "//tools/boss/cli:boss_lib",
    "//tools/boss/cli:boss",
)

FORBIDDEN_LABELS = (
    "//tools/boss/engine/core:engine_lib",
    "//tools/boss/engine/core:engine_lib_test",
    "//tools/boss/engine/core:runtime",
    "//tools/boss/engine/core:runtime_test_support",
    "//tools/boss/engine/app:app",
    "//tools/boss/engine/app:app_test_support",
    "//tools/boss/engine/work-db:work-db",
    "//tools/boss/engine/work-db:work_db_test_support",
)

# Crate root proves the globbed sources are owned here. boss-client proves
# compile-attribute edges are walked through the library into the binary.
CRATE_ROOTS = {
    ROOTS[0]: "//tools/boss/cli:src/lib.rs",
    ROOTS[1]: "//tools/boss/cli:src/main.rs",
}
KNOWN_DEP = "//tools/boss/client"


def boundary_violations(
    nodes: dict[str, dict[str, tuple[str, ...]]],
) -> list[str]:
    errors: list[str] = []
    forbidden_forms = {form for label in FORBIDDEN_LABELS for form in label_forms(label)}
    for root in ROOTS:
        if not graph_has_root(nodes, root):
            errors.append(f"graph is missing root {root}; query/filter rotted")
            continue
        closure = compile_closure(nodes, (root,))
        if not closure_contains(closure, CRATE_ROOTS[root]):
            errors.append(f"{root} compile closure is missing {CRATE_ROOTS[root]}")
        if not closure_contains(closure, KNOWN_DEP):
            errors.append(f"{root} compile closure is missing {KNOWN_DEP}")
        for label in sorted(closure):
            if label in forbidden_forms:
                errors.append(f"{root} compile closure contains forbidden engine dep {label}")
    return errors


def verify_guard() -> None:
    verify_walker()
    valid = {root: synthetic_node((CRATE_ROOTS[root], KNOWN_DEP)) for root in ROOTS}
    valid[KNOWN_DEP] = synthetic_node()
    for crate_root in CRATE_ROOTS.values():
        valid[crate_root] = synthetic_node()
    if boundary_violations(parse_graph(emit_query_jsonproto(valid))):
        raise AssertionError("guard rejected valid synthetic graph")

    for root in ROOTS:
        for forbidden in FORBIDDEN_LABELS:
            mutated = dict(valid)
            mutated[root] = synthetic_node((CRATE_ROOTS[root], KNOWN_DEP, forbidden))
            if not boundary_violations(parse_graph(emit_query_jsonproto(mutated))):
                raise AssertionError(f"guard missed forbidden dep {forbidden} from {root}")

    # A dependency reached only through a first-party crate must also trip it.
    via_crate = dict(valid)
    via_crate[KNOWN_DEP] = synthetic_node((FORBIDDEN_LABELS[0],))
    if not boundary_violations(parse_graph(emit_query_jsonproto(via_crate))):
        raise AssertionError("guard missed a transitive forbidden dependency")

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
    print("OK: the boss library and binary do not depend on the engine core, app, or work database crates.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
