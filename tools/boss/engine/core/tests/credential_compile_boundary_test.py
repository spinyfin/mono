"""Guard the native credential compile-input boundary.

The Bazel graphs in ``argv[1:]`` are produced by the
``credential_compile_boundary_graph`` and ``credential_compile_boundary_srcs``
genqueries in ``core/BUILD.bazel``.  The queries emit streamed_jsonproto for
compile attributes (``deps``, ``proc_macro_deps``, ``srcs``, ``compile_data``,
``crate``, ``crate_root`` and alias ``actual``), never ``data``.

That distinction is load-bearing: app tests legitimately carry ``bossctl`` in
``data``, which reaches the native facade, without making native keychain
source an input of the app test's Rustc action.  Following ``data`` would
reject a valid graph; ignoring compile attributes would let a fixture alias,
test dependency, or source glob silently re-expose the native implementation.

Runtime, app, and credential policies compile against the storage contract
only. The thin facade must retain native construction, including its bootstrap
source outside runtime's source glob. Data/runfiles edges remain permitted.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path

from compile_query_graph import (
    COMPILE_LABEL_ATTRS,
    COMPILE_LIST_ATTRS,
    canonical_label,
    closure_contains,
    compile_closure,
    label_forms,
    parse_graph,
    parse_graphs,
    synthetic_node,
    verify_walker,
)

RUNTIME_ROOTS = (
    "//tools/boss/engine/core:runtime",
    "//tools/boss/engine/core:runtime_test_support",
    "//tools/boss/engine/core:engine_lib_test",
    "//tools/boss/engine/engine-test-support:engine-test-support",
    "//tools/boss/engine/core:coordinator_admission_test",
    "//tools/boss/engine/core:coordinator_recovery_test",
    "//tools/boss/engine/core:coordinator_launch_test",
    "//tools/boss/engine/core:completion_merge_test",
)
GITHUB_ROOTS = (
    "//tools/boss/github_tracker:github_tracker",
    "//tools/boss/github_tracker:github_tracker_test",
)
APP_ROOTS = (
    "//tools/boss/engine/app:app",
    "//tools/boss/engine/app:app_test",
    "//tools/boss/engine/app:app_test_support",
    "//tools/boss/engine/app:frontend_session_test",
    "//tools/boss/engine/app:review_service_rpc_test",
    "//tools/boss/engine/app:policy_rpc_test",
    "//tools/boss/engine/app:coordinator_conversation_test",
    "//tools/boss/engine/app:worker_pane_lifecycle_test",
    "//tools/boss/engine/app:probe_progress_test",
    "//tools/boss/engine/app-test-support:app-test-support",
)
TRUNK_ROOTS = (
    "//tools/boss/trunk_auth:trunk_auth",
    "//tools/boss/trunk_auth:trunk_auth_test",
)
FACADE_ROOT = "//tools/boss/engine/core:engine_lib"
BOOTSTRAP_SOURCE = "//tools/boss/engine/core:bootstrap.rs"
POLICY_ROOTS = RUNTIME_ROOTS + GITHUB_ROOTS + APP_ROOTS + TRUNK_ROOTS
ALL_ROOTS = POLICY_ROOTS + (FACADE_ROOT,)

NATIVE_PACKAGE = "//tools/boss/keychain"
CONTRACT_RULE = "//tools/boss/credential-store:credential-store"
CONTRACT_SOURCE = "//tools/boss/credential-store:src/lib.rs"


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


def boundary_violations(
    nodes: dict[str, dict[str, tuple[str, ...]]]
) -> list[str]:
    errors: list[str] = []
    for root in ALL_ROOTS:
        if not any(form in nodes for form in label_forms(root)):
            errors.append(f"graph is missing root {root}; the query/filter rotted")

    for root in POLICY_ROOTS:
        closure = compile_closure(nodes, (root,))
        for label in sorted(closure):
            if is_native(label) or label == BOOTSTRAP_SOURCE:
                errors.append(f"{root} compile closure contains native credential input {label}")
        for required in (CONTRACT_RULE, CONTRACT_SOURCE):
            if not closure_contains(closure, required):
                errors.append(f"{root} compile closure is missing {required}")

    facade = compile_closure(nodes, (FACADE_ROOT,))
    for required in (NATIVE_PACKAGE + ":keychain", BOOTSTRAP_SOURCE):
        if not closure_contains(facade, required):
            errors.append(f"facade is missing native composition input {required}")
    return errors


def verify_guard() -> None:
    """Negative controls: every forbidden shape must be rejected."""
    verify_walker()
    base = {root: synthetic_node((CONTRACT_RULE,)) for root in POLICY_ROOTS}
    base.update({
        FACADE_ROOT: synthetic_node((NATIVE_PACKAGE + ":keychain", BOOTSTRAP_SOURCE)),
        CONTRACT_RULE: synthetic_node((CONTRACT_SOURCE,)),
        CONTRACT_SOURCE: synthetic_node(),
    })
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
        "facade stopped constructing native store": (
            FACADE_ROOT,
            synthetic_node(),
        ),
    }
    for root in POLICY_ROOTS:
        for forbidden in (NATIVE_PACKAGE + ":keychain", BOOTSTRAP_SOURCE):
            mutations[f"{root} acquired {forbidden}"] = (
                root, synthetic_node((CONTRACT_RULE, forbidden))
            )
    for description, (path, replacement) in mutations.items():
        mutated = dict(base)
        mutated[path] = replacement
        if not boundary_violations(mutated):
            raise AssertionError(f"guard accepted regression: {description}")

    # A data-only edge is not a compile input and must not be flagged.
    data_only = dict(base)
    data_only[RUNTIME_ROOTS[2]] = synthetic_node(
        (CONTRACT_RULE,), data=(NATIVE_PACKAGE + ":keychain",)
    )
    if boundary_violations(data_only):
        raise AssertionError("guard treated a runfiles-only data edge as compile input")

    # Exercise query streamed_jsonproto parsing as well as traversal: aliases
    # can hide a native dependency behind a harmless name, including registry
    # hub aliases and select() branches.
    def build_alias_graph(attribute: str, target_dep: str, use_select: bool) -> str:
        lines: list[str] = []
        for name, node in base.items():
            attrs: list[dict[str, object]] = [
                {
                    "name": "deps",
                    "type": "LABEL_LIST",
                    "stringListValue": list(node["compile"]),
                }
            ]
            if name == RUNTIME_ROOTS[0]:
                if use_select:
                    entry = (
                        {"label": "//conditions:default", "stringValue": "//fixture:alias"}
                        if attribute in COMPILE_LABEL_ATTRS
                        else {"label": "//conditions:default", "stringListValue": ["//fixture:alias"]}
                    )
                    attrs.append(
                        {
                            "name": attribute,
                            "type": "SELECTOR_LIST",
                            "selectorList": {
                                "type": "LABEL" if attribute in COMPILE_LABEL_ATTRS else "LABEL_LIST",
                                "elements": [{"entries": [entry]}],
                            },
                        }
                    )
                elif attribute in COMPILE_LABEL_ATTRS:
                    attrs.append(
                        {
                            "name": attribute,
                            "type": "LABEL",
                            "stringValue": "//fixture:alias",
                        }
                    )
                else:
                    attrs.append(
                        {
                            "name": attribute,
                            "type": "LABEL_LIST",
                            "stringListValue": ["//fixture:alias"],
                        }
                    )
            lines.append(
                json.dumps({"type": "RULE", "rule": {"name": name, "attribute": attrs}})
            )
        lines.append(
            json.dumps(
                {
                    "type": "RULE",
                    "rule": {
                        "name": "//fixture:alias",
                        "ruleClass": "alias",
                        "attribute": [
                            {
                                "name": "actual",
                                "type": "LABEL",
                                "stringValue": "@hub//:credentials",
                            }
                        ],
                    },
                }
            )
        )
        lines.append(
            json.dumps(
                {
                    "type": "RULE",
                    "rule": {
                        "name": "@hub//:credentials",
                        "ruleClass": "alias",
                        "attribute": [
                            {
                                "name": "actual",
                                "type": "LABEL",
                                "stringValue": "@@//fixture:library",
                            }
                        ],
                    },
                }
            )
        )
        lines.append(
            json.dumps(
                {
                    "type": "RULE",
                    "rule": {
                        "name": "@@//fixture:library",
                        "attribute": [
                            {
                                "name": "deps",
                                "type": "LABEL_LIST",
                                "stringListValue": [target_dep],
                            }
                        ],
                    },
                }
            )
        )
        return "\n".join(lines)

    for attribute in (*COMPILE_LIST_ATTRS, *COMPILE_LABEL_ATTRS, "data"):
        for use_select in (False, True):
            # Certificate verification is permitted even through the same aliases.
            for certificate_label in (
                "@hub//:security-framework",
                "@@rules_rs++crate+mono_crates_rs//security-framework-3.7.0:security-framework-3.7.0",
                "@hub//:security_framework",
            ):
                certificate_errors = boundary_violations(
                    parse_graph(build_alias_graph(attribute, certificate_label, use_select))
                )
                if certificate_errors:
                    raise AssertionError(
                        f"guard rejected certificate verification (select={use_select}): "
                        f"{certificate_errors}"
                    )
            errors = boundary_violations(
                parse_graph(build_alias_graph(attribute, NATIVE_PACKAGE + ":keychain", use_select))
            )
            native_errors = [error for error in errors if "compile closure contains native" in error]
            if attribute == "data":
                if errors:
                    raise AssertionError(
                        f"guard rejected a data-only alias (select={use_select}): {errors}"
                    )
            elif not native_errors:
                raise AssertionError(
                    f"guard missed native alias through {attribute} (select={use_select}): {errors}"
                )


def main() -> int:
    if len(sys.argv) != 3:
        print(
            f"usage: {sys.argv[0]} <credential-boundary-graph> <credential-boundary-srcs>",
            file=sys.stderr,
        )
        return 2
    verify_guard()
    nodes = parse_graphs(Path(arg).read_text(encoding="utf-8") for arg in sys.argv[1:])
    errors = boundary_violations(nodes)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print("OK: runtime, fixture, unit tests, app and credential policies are native-free; "
          "the facade retains native composition.")
    return 0


if __name__ == "__main__":
    sys.exit(main())