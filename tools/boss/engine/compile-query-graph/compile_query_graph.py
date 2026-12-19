"""Walk Bazel query XML compile inputs for architecture-boundary tests.

Attributes that feed a Rustc action: ``deps``, ``proc_macro_deps``, ``srcs``,
``compile_data``, ``crate``, ``crate_root``, and alias ``actual``. ``data`` is
parsed so callers can prove runfiles edges are ignored, and never followed by
``compile_closure``.
"""

from __future__ import annotations

import xml.etree.ElementTree as ET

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


def graph_has_root(nodes: dict[str, dict[str, tuple[str, ...]]], root: str) -> bool:
    return any(form in nodes for form in label_forms(root))


def synthetic_node(
    compile_inputs: tuple[str, ...] = (), data: tuple[str, ...] = ()
) -> dict[str, tuple[str, ...]]:
    return {"compile": compile_inputs, "data": data}


def emit_query_xml(nodes: dict[str, dict[str, tuple[str, ...]]]) -> str:
    """Serialize a synthetic graph so policy tests exercise ``parse_graph``."""
    query = ET.Element("query")
    emitted: set[str] = set()
    for name, node in nodes.items():
        canonical = canonical_label(name)
        if canonical in emitted:
            continue
        emitted.update(label_forms(canonical))
        rule = ET.SubElement(query, "rule", name=canonical)
        compile_inputs = node.get("compile") or ()
        if compile_inputs:
            deps = ET.SubElement(rule, "list", name="deps")
            for dependency in compile_inputs:
                ET.SubElement(deps, "label", value=dependency)
        data_inputs = node.get("data") or ()
        if data_inputs:
            listing = ET.SubElement(rule, "list", name="data")
            for dependency in data_inputs:
                ET.SubElement(listing, "label", value=dependency)
    return ET.tostring(query, encoding="unicode")


def verify_walker() -> None:
    """Negative controls for XML parsing and alias traversal."""
    root = "//fixture:root"
    alias = "//fixture:alias"
    hidden = "//fixture:hidden"
    for attribute in (*COMPILE_LIST_ATTRS, *COMPILE_LABEL_ATTRS, "data"):
        query = ET.Element("query")
        rule = ET.SubElement(query, "rule", name=root)
        if attribute in COMPILE_LABEL_ATTRS:
            ET.SubElement(rule, "label", name=attribute, value=alias)
        else:
            listing = ET.SubElement(rule, "list", name=attribute)
            ET.SubElement(listing, "label", value=alias)
        alias_rule = ET.SubElement(query, "rule", name=alias, **{"class": "alias"})
        ET.SubElement(alias_rule, "label", name="actual", value="@@//fixture:hidden")
        ET.SubElement(query, "source-file", name=hidden)
        nodes = parse_graph(ET.tostring(query, encoding="unicode"))
        closure = compile_closure(nodes, (root,))
        if attribute == "data":
            if closure_contains(closure, hidden) or closure_contains(closure, alias):
                raise AssertionError(
                    f"walker followed a data-only alias through {attribute}: {sorted(closure)}"
                )
        elif not closure_contains(closure, hidden):
            raise AssertionError(
                f"walker missed alias through {attribute}: {sorted(closure)}"
            )
