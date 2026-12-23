"""Walk Bazel query streamed_jsonproto compile inputs for architecture-boundary tests.

Attributes that feed a Rustc action: ``deps``, ``proc_macro_deps``, ``srcs``,
``compile_data``, ``crate``, ``crate_root``, and alias ``actual``. ``data`` is
parsed so callers can prove runfiles edges are ignored, and never followed by
``compile_closure``.
"""

from __future__ import annotations

import json
from collections.abc import Iterable

COMPILE_LIST_ATTRS = ("deps", "proc_macro_deps", "srcs", "compile_data")
COMPILE_LABEL_ATTRS = ("crate", "crate_root", "actual")
COMPILE_ATTRS = frozenset((*COMPILE_LIST_ATTRS, *COMPILE_LABEL_ATTRS))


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


def _extract_attr_labels(attr: dict[str, object]) -> list[str]:
    """Extract all label strings from a query-proto attribute, including selects."""
    labels: list[str] = []
    single = attr.get("stringValue")
    if isinstance(single, str) and single:
        labels.append(single)
    listing = attr.get("stringListValue")
    if isinstance(listing, list):
        labels.extend(v for v in listing if isinstance(v, str) and v)
    selector_list = attr.get("selectorList")
    if isinstance(selector_list, dict):
        for element in selector_list.get("elements", ()):
            if not isinstance(element, dict):
                continue
            for entry in element.get("entries", ()):
                if not isinstance(entry, dict):
                    continue
                entry_single = entry.get("stringValue")
                if isinstance(entry_single, str) and entry_single:
                    labels.append(entry_single)
                entry_list = entry.get("stringListValue")
                if isinstance(entry_list, list):
                    labels.extend(
                        v for v in entry_list if isinstance(v, str) and v
                    )
    return labels


def parse_graphs(texts: Iterable[str]) -> dict[str, dict[str, tuple[str, ...]]]:
    """Normalize one or more streamed_jsonproto outputs to name -> {compile, data}."""
    nodes: dict[str, dict[str, tuple[str, ...]]] = {}
    for text in texts:
        for raw_line in text.splitlines():
            line = raw_line.strip()
            if not line:
                continue
            record = json.loads(line)
            if record.get("type") != "RULE":
                continue
            rule = record.get("rule")
            if not isinstance(rule, dict):
                continue
            name = rule.get("name")
            if not isinstance(name, str) or not name:
                continue
            compile_labels: list[str] = []
            data_labels: list[str] = []
            for attr in rule.get("attribute", ()):
                if not isinstance(attr, dict):
                    continue
                attr_name = attr.get("name")
                if attr_name in COMPILE_ATTRS:
                    compile_labels.extend(
                        canonical_label(label)
                        for label in _extract_attr_labels(attr)
                    )
                elif attr_name == "data":
                    # Retained only so self-tests can prove data edges are ignored.
                    data_labels.extend(
                        canonical_label(label)
                        for label in _extract_attr_labels(attr)
                    )
            forms = label_forms(name)
            existing = next((nodes[form] for form in forms if form in nodes), None)
            if existing is None:
                node = {
                    "compile": tuple(dict.fromkeys(compile_labels)),
                    "data": tuple(dict.fromkeys(data_labels)),
                }
            else:
                node = {
                    "compile": tuple(dict.fromkeys((*existing["compile"], *compile_labels))),
                    "data": tuple(dict.fromkeys((*existing["data"], *data_labels))),
                }
            for form in forms:
                nodes[form] = node
    return nodes


def parse_graph(text: str) -> dict[str, dict[str, tuple[str, ...]]]:
    """Normalize a single streamed_jsonproto query output to name -> {compile, data}."""
    return parse_graphs((text,))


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


def graph_has_root(nodes: dict[str, dict[str, tuple[str, ...]]], root: str) -> bool:
    return any(form in nodes for form in label_forms(root))


def synthetic_node(
    compile_inputs: tuple[str, ...] = (), data: tuple[str, ...] = ()
) -> dict[str, tuple[str, ...]]:
    return {"compile": compile_inputs, "data": data}


def emit_query_jsonproto(nodes: dict[str, dict[str, tuple[str, ...]]]) -> str:
    """Serialize a synthetic graph as streamed_jsonproto so tests exercise ``parse_graph``."""
    lines: list[str] = []
    emitted: set[str] = set()
    for name, node in nodes.items():
        canonical = canonical_label(name)
        if canonical in emitted:
            continue
        emitted.update(label_forms(canonical))
        attrs: list[dict[str, object]] = []
        compile_inputs = list(node.get("compile") or ())
        if compile_inputs:
            attrs.append(
                {
                    "name": "deps",
                    "type": "LABEL_LIST",
                    "stringListValue": compile_inputs,
                }
            )
        data_inputs = list(node.get("data") or ())
        if data_inputs:
            attrs.append(
                {
                    "name": "data",
                    "type": "LABEL_LIST",
                    "stringListValue": data_inputs,
                }
            )
        lines.append(
            json.dumps(
                {"type": "RULE", "rule": {"name": canonical, "attribute": attrs}},
                sort_keys=True,
            )
        )
    return "\n".join(lines) + ("\n" if lines else "")


def verify_walker() -> None:
    """Negative controls for streamed_jsonproto parsing, selects, and alias traversal."""
    root = "//fixture:root"
    alias = "//fixture:alias"
    hidden = "//fixture:hidden"
    for attribute in (*COMPILE_LIST_ATTRS, *COMPILE_LABEL_ATTRS, "data"):
        for use_select in (False, True):
            if use_select:
                entry = (
                    {"label": "//conditions:default", "stringValue": alias}
                    if attribute in COMPILE_LABEL_ATTRS
                    else {"label": "//conditions:default", "stringListValue": [alias]}
                )
                attr_obj: dict[str, object] = {
                    "name": attribute,
                    "type": "SELECTOR_LIST",
                    "selectorList": {
                        "type": "LABEL" if attribute in COMPILE_LABEL_ATTRS else "LABEL_LIST",
                        "elements": [{"entries": [entry]}],
                    },
                }
            elif attribute in COMPILE_LABEL_ATTRS:
                attr_obj = {
                    "name": attribute,
                    "type": "LABEL",
                    "stringValue": alias,
                }
            else:
                attr_obj = {
                    "name": attribute,
                    "type": "LABEL_LIST",
                    "stringListValue": [alias],
                }
            lines = [
                json.dumps(
                    {"type": "RULE", "rule": {"name": root, "attribute": [attr_obj]}}
                ),
                json.dumps(
                    {
                        "type": "RULE",
                        "rule": {
                            "name": alias,
                            "ruleClass": "alias",
                            "attribute": [
                                {
                                    "name": "actual",
                                    "type": "LABEL",
                                    "stringValue": "@@//fixture:hidden",
                                }
                            ],
                        },
                    }
                ),
                json.dumps({"type": "SOURCE_FILE", "sourceFile": {"name": hidden}}),
            ]
            nodes = parse_graph("\n".join(lines))
            closure = compile_closure(nodes, (root,))
            if attribute == "data":
                if closure_contains(closure, hidden) or closure_contains(closure, alias):
                    raise AssertionError(
                        f"walker followed a data-only alias through {attribute} "
                        f"(select={use_select}): {sorted(closure)}"
                    )
            elif not closure_contains(closure, hidden):
                raise AssertionError(
                    f"walker missed alias through {attribute} "
                    f"(select={use_select}): {sorted(closure)}"
                )

    # Merging separate rules and srcs files must preserve both sets of edges.
    merged = parse_graphs(
        (
            json.dumps(
                {
                    "type": "RULE",
                    "rule": {
                        "name": root,
                        "attribute": [
                            {"name": "deps", "type": "LABEL_LIST", "stringListValue": [alias]}
                        ],
                    },
                }
            ),
            json.dumps(
                {
                    "type": "RULE",
                    "rule": {
                        "name": root,
                        "attribute": [
                            {"name": "srcs", "type": "LABEL_LIST", "stringListValue": [hidden]}
                        ],
                    },
                }
            ),
        )
    )
    closure = compile_closure(merged, (root,))
    if not (closure_contains(closure, alias) and closure_contains(closure, hidden)):
        raise AssertionError(f"parse_graphs lost edges while merging: {sorted(closure)}")
