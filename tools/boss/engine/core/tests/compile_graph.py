"""Reading ``bazel query --output=xml`` graphs for the engine's compile guards.

Both the credential boundary and the compilation ownership checks reason about
rustc action inputs. ``data`` only stages runfiles, so it is parsed separately
and :func:`compile_closure` never follows it.
"""

from __future__ import annotations

import xml.etree.ElementTree as ET
from collections.abc import Iterator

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


def elements(xml_text: str) -> Iterator[tuple[str, ET.Element]]:
    """Every named target element of a query result."""
    for element in ET.fromstring(xml_text):
        if element.tag not in ("rule", "source-file", "generated-file", "package-group"):
            continue
        name = element.get("name")
        if name:
            yield canonical_label(name), element


def labels(element: ET.Element, attr: str) -> list[str]:
    """The canonical labels of a label or label-list attribute."""
    found = element.findall(f"./list[@name='{attr}']/label")
    found += element.findall(f"./label[@name='{attr}']")
    return [canonical_label(label.get("value", "")) for label in found if label.get("value")]


def parse_graph(xml_text: str) -> dict[str, dict[str, tuple[str, ...]]]:
    """Normalize the query XML to name -> {compile, data} label tuples."""
    nodes: dict[str, dict[str, tuple[str, ...]]] = {}
    for name, element in elements(xml_text):
        node = {
            "compile": tuple(
                label
                for attr in (*COMPILE_LIST_ATTRS, *COMPILE_LABEL_ATTRS)
                for label in labels(element, attr)
            ),
            # Retained only so the self-test can prove data edges are ignored.
            "data": tuple(labels(element, "data")),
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
