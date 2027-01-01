#!/usr/bin/env python3
"""Markdown parser for the CI worker runbook.

Parses the runbook's small YAML front matter and Markdown body into the
``Runbook`` / ``Step`` / ``Code`` / ``Host`` model the interactive server and
the check scripts consume. Python standard library only.

This module is a library: it has no ``main`` and performs no I/O beyond
``load_runbook``. ``serve.py`` re-exports these names so its HTTP server,
renderer, and existing tests keep working unchanged.
"""

from __future__ import annotations

import dataclasses
import hashlib
import json
import re
from pathlib import Path
from typing import Any, Iterator, Optional


class RunbookError(ValueError):
    """The runbook file cannot be parsed."""


# ---------------------------------------------------------------------------
# Front matter: the small YAML subset the runbook uses (block mappings, flow
# mappings that may span lines, quoted and plain scalars, # comments).
# ---------------------------------------------------------------------------


def split_front_matter(text: str) -> tuple[list[str], list[str]]:
    """Return (front matter lines, body lines)."""
    lines = text.replace("\r\n", "\n").split("\n")
    if not lines or lines[0].strip() != "---":
        raise RunbookError("the runbook must start with a '---' YAML front matter block")
    for index in range(1, len(lines)):
        if lines[index].strip() == "---":
            return lines[1:index], lines[index + 1 :]
    raise RunbookError("the front matter block is not closed by a second '---' line")


def _strip_comment(line: str) -> str:
    quote = None
    i = 0
    while i < len(line):
        ch = line[i]
        if quote:
            if ch == "\\" and quote == '"':
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch in "\"'":
            quote = ch
        elif ch == "#" and (i == 0 or line[i - 1].isspace()):
            return line[:i]
        i += 1
    return line


def _braces_balanced(text: str) -> bool:
    depth = 0
    quote = None
    i = 0
    while i < len(text):
        ch = text[i]
        if quote:
            if ch == "\\" and quote == '"':
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch in "\"'":
            quote = ch
        elif ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
        i += 1
    return depth == 0


def _decode_scalar(raw: str) -> str:
    raw = raw.strip()
    if len(raw) >= 2 and raw[0] == '"' and raw[-1] == '"':
        try:
            return json.loads(raw)
        except ValueError:
            return raw[1:-1]
    if len(raw) >= 2 and raw[0] == "'" and raw[-1] == "'":
        return raw[1:-1].replace("''", "'")
    return raw


class _FlowParser:
    """Parses one YAML flow mapping: ``{ a: b, c: "d, e", }``."""

    def __init__(self, text: str) -> None:
        self.text = text
        self.pos = 0

    def parse(self) -> dict[str, Any]:
        self._skip_ws()
        result = self._mapping()
        self._skip_ws()
        if self.pos != len(self.text):
            raise RunbookError(f"unexpected text after a flow mapping: {self.text[self.pos:]!r}")
        return result

    def _skip_ws(self) -> None:
        while self.pos < len(self.text) and self.text[self.pos].isspace():
            self.pos += 1

    def _quoted(self) -> str:
        quote = self.text[self.pos]
        start = self.pos
        self.pos += 1
        while self.pos < len(self.text):
            ch = self.text[self.pos]
            if ch == "\\" and quote == '"':
                self.pos += 2
                continue
            if ch == quote:
                self.pos += 1
                return _decode_scalar(self.text[start : self.pos])
            self.pos += 1
        raise RunbookError(f"unterminated quoted string in {self.text!r}")

    def _mapping(self) -> dict[str, Any]:
        if self.pos >= len(self.text) or self.text[self.pos] != "{":
            raise RunbookError(f"expected '{{' in {self.text!r}")
        self.pos += 1
        result: dict[str, Any] = {}
        while True:
            self._skip_ws()
            if self.pos >= len(self.text):
                raise RunbookError(f"unterminated flow mapping: {self.text!r}")
            if self.text[self.pos] == "}":
                self.pos += 1
                return result
            if self.text[self.pos] in "\"'":
                key = self._quoted()
            else:
                start = self.pos
                while self.pos < len(self.text) and self.text[self.pos] not in ":,}":
                    self.pos += 1
                key = self.text[start : self.pos].strip()
            self._skip_ws()
            if self.pos >= len(self.text) or self.text[self.pos] != ":":
                raise RunbookError(f"expected ':' after key {key!r} in {self.text!r}")
            self.pos += 1
            self._skip_ws()
            result[key] = self._value()
            self._skip_ws()
            if self.pos < len(self.text) and self.text[self.pos] == ",":
                self.pos += 1

    def _value(self) -> Any:
        if self.pos >= len(self.text):
            raise RunbookError(f"missing value in {self.text!r}")
        ch = self.text[self.pos]
        if ch == "{":
            return self._mapping()
        if ch in "\"'":
            return self._quoted()
        start = self.pos
        while self.pos < len(self.text) and self.text[self.pos] not in ",}":
            self.pos += 1
        return self.text[start : self.pos].strip()


_KEY_RE = re.compile(r"^([A-Za-z0-9_.-]+):(?:\s+(.*))?$")


def parse_front_matter(lines: list[str]) -> dict[str, Any]:
    cleaned = [_strip_comment(line).rstrip() for line in lines]
    cleaned = [line for line in cleaned if line.strip()]
    position = 0

    def indent_of(line: str) -> int:
        return len(line) - len(line.lstrip(" "))

    def parse_block(indent: int) -> dict[str, Any]:
        nonlocal position
        result: dict[str, Any] = {}
        while position < len(cleaned):
            line = cleaned[position]
            current = indent_of(line)
            if current < indent:
                break
            if current > indent:
                raise RunbookError(f"unexpected indentation in front matter: {line.strip()!r}")
            match = _KEY_RE.match(line.strip())
            if not match:
                raise RunbookError(f"cannot parse front matter line: {line.strip()!r}")
            key, rest = match.group(1), (match.group(2) or "").strip()
            position += 1
            if (
                not rest
                and position < len(cleaned)
                and indent_of(cleaned[position]) > indent
                and cleaned[position].strip().startswith("{")
            ):
                # The flow mapping starts on the next line.
                rest = cleaned[position].strip()
                position += 1
            if not rest:
                if position < len(cleaned) and indent_of(cleaned[position]) > indent:
                    result[key] = parse_block(indent_of(cleaned[position]))
                else:
                    result[key] = ""
            elif rest.startswith("{"):
                buffer = rest
                while not _braces_balanced(buffer):
                    if position >= len(cleaned):
                        raise RunbookError(f"unterminated flow mapping for {key!r}")
                    buffer += " " + cleaned[position].strip()
                    position += 1
                result[key] = _FlowParser(buffer).parse()
            else:
                result[key] = _decode_scalar(rest)
        return result

    return parse_block(0)


# ---------------------------------------------------------------------------
# Hosts, steps and the applies-to-host rule.
# ---------------------------------------------------------------------------


@dataclasses.dataclass(frozen=True)
class Host:
    name: str
    cls: str
    os: str
    status: str = ""
    notes: str = ""


def parse_hosts(front: dict[str, Any]) -> tuple[dict[str, dict[str, str]], dict[str, Host]]:
    classes_raw = front.get("classes") or {}
    hosts_raw = front.get("hosts") or {}
    if not isinstance(classes_raw, dict) or not isinstance(hosts_raw, dict) or not hosts_raw:
        raise RunbookError("front matter needs a 'classes' mapping and a non-empty 'hosts' mapping")
    classes: dict[str, dict[str, str]] = {}
    for name, value in classes_raw.items():
        if not isinstance(value, dict):
            raise RunbookError(f"class {name!r} must be a mapping")
        classes[name] = {"os": str(value.get("os", "")), "notes": str(value.get("notes", ""))}
    hosts: dict[str, Host] = {}
    for name, value in hosts_raw.items():
        if not isinstance(value, dict):
            raise RunbookError(f"host {name!r} must be a mapping")
        cls = str(value.get("class", ""))
        if cls not in classes:
            raise RunbookError(f"host {name!r} names unknown class {cls!r}")
        hosts[name] = Host(
            name=name,
            cls=cls,
            os=str(value.get("os") or classes[cls]["os"]),
            status=str(value.get("status", "")),
            notes=str(value.get("notes", "")),
        )
    return classes, hosts


def split_hosts_attr(value: str) -> tuple[str, ...]:
    return tuple(part.strip() for part in value.split(",") if part.strip())


def applies_to_host(step_hosts: tuple[str, ...], host: Host) -> bool:
    """A step with no ``hosts=`` applies everywhere; otherwise any token may be
    the host's name, its class, or its os."""
    if not step_hosts:
        return True
    return any(token in (host.name, host.cls, host.os) for token in step_hosts)


# --- block model ------------------------------------------------------------


@dataclasses.dataclass
class Heading:
    level: int
    text: str


@dataclasses.dataclass
class Para:
    text: str


@dataclasses.dataclass
class Code:
    info: str
    text: str


@dataclasses.dataclass
class Rule:
    pass


@dataclasses.dataclass
class Quote:
    children: list[Any]


@dataclasses.dataclass
class Table:
    header: list[str]
    aligns: list[str]
    rows: list[list[str]]


@dataclasses.dataclass
class ListBlock:
    ordered: bool
    items: list[list[Any]]  # each item is a list of child blocks


@dataclasses.dataclass
class Step:
    id: str
    title: str
    attrs: dict[str, str]
    body: list[Any]
    section: str = ""

    @property
    def who(self) -> str:
        return self.attrs.get("who", "")

    @property
    def hosts(self) -> tuple[str, ...]:
        return split_hosts_attr(self.attrs.get("hosts", ""))


_FENCE_RE = re.compile(r"^(\s*)(`{3,}|~{3,})\s*([^`]*)$")
_HEADING_RE = re.compile(r"^ {0,3}(#{1,6})\s+(.*?)\s*#*\s*$")
_HR_RE = re.compile(r"^ {0,3}([-*_])(?:\s*\1){2,}\s*$")
_LIST_RE = re.compile(r"^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$")
_QUOTE_RE = re.compile(r"^ {0,3}>\s?(.*)$")
_STEP_RE = re.compile(
    r"^(\s*)[-*+]\s+\[[ xX]\]\s+(.*?)\s*"
    r"\{#([A-Za-z0-9][A-Za-z0-9_-]*)((?:\s+[A-Za-z_][\w-]*=[^\s}]*)*)\s*\}\s*$"
)
_ATTR_RE = re.compile(r"([A-Za-z_][\w-]*)=([^\s}]*)")
_TABLE_SEP_RE = re.compile(r"^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$")


def _indent(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _dedent(line: str, amount: int) -> str:
    if not line.strip():
        return ""
    return line[min(amount, _indent(line)) :]


def _fence_closes(line: str, opener: tuple[str, int]) -> bool:
    stripped = line.strip()
    return (
        len(stripped) >= opener[1]
        and set(stripped) == {opener[0]}
    )


def split_table_row(line: str) -> list[str]:
    """Split a pipe-table row, ignoring pipes in code spans and ``\\|``."""
    text = line.strip()
    if text.startswith("|"):
        text = text[1:]
    cells: list[str] = []
    current: list[str] = []
    in_code = False
    i = 0
    while i < len(text):
        ch = text[i]
        if ch == "\\" and i + 1 < len(text) and text[i + 1] == "|":
            current.append("|")
            i += 2
            continue
        if ch == "`":
            in_code = not in_code
        if ch == "|" and not in_code:
            cells.append("".join(current).strip())
            current = []
        else:
            current.append(ch)
        i += 1
    tail = "".join(current).strip()
    if tail or not cells:
        cells.append(tail)
    return cells


def _table_aligns(separator: str) -> list[str]:
    aligns = []
    for cell in split_table_row(separator):
        left, right = cell.startswith(":"), cell.endswith(":")
        aligns.append("center" if left and right else "right" if right else "left" if left else "")
    return aligns


def _starts_block(lines: list[str], i: int) -> bool:
    line = lines[i]
    if not line.strip():
        return True
    if _FENCE_RE.match(line) or _HEADING_RE.match(line) or _HR_RE.match(line):
        return True
    if _LIST_RE.match(line) or _QUOTE_RE.match(line):
        return True
    return (
        line.lstrip().startswith("|")
        and i + 1 < len(lines)
        and bool(_TABLE_SEP_RE.match(lines[i + 1]))
        and "-" in lines[i + 1]
    )


def parse_blocks(lines: list[str]) -> list[Any]:
    blocks: list[Any] = []
    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        if not line.strip():
            i += 1
            continue

        fence = _FENCE_RE.match(line)
        if fence:
            indent = len(fence.group(1))
            opener = (fence.group(2)[0], len(fence.group(2)))
            content: list[str] = []
            i += 1
            while i < n and not _fence_closes(lines[i], opener):
                content.append(_dedent(lines[i], indent) if lines[i].strip() else "")
                i += 1
            i += 1  # closing fence (or end of input)
            blocks.append(Code(fence.group(3).strip(), "\n".join(content)))
            continue

        heading = _HEADING_RE.match(line)
        if heading:
            blocks.append(Heading(len(heading.group(1)), heading.group(2)))
            i += 1
            continue

        if _HR_RE.match(line):
            blocks.append(Rule())
            i += 1
            continue

        step = _STEP_RE.match(line)
        if step:
            base = len(step.group(1))
            offset = base + 2
            last = i
            j = i + 1
            while j < n:
                current = lines[j]
                if not current.strip():
                    j += 1
                    continue
                if _indent(current) < offset:
                    break
                last = j
                inner = _FENCE_RE.match(current)
                j += 1
                if inner:
                    opener = (inner.group(2)[0], len(inner.group(2)))
                    while j < n and not _fence_closes(lines[j], opener):
                        j += 1
                    if j < n:
                        last = j
                        j += 1
                    else:
                        last = n - 1
            body_lines = [_dedent(raw, offset) for raw in lines[i + 1 : last + 1]]
            attrs = dict(_ATTR_RE.findall(step.group(4) or ""))
            blocks.append(
                Step(id=step.group(3), title=step.group(2), attrs=attrs, body=parse_blocks(body_lines))
            )
            i = last + 1
            continue

        if _QUOTE_RE.match(line):
            quoted: list[str] = []
            while i < n and _QUOTE_RE.match(lines[i]):
                quoted.append(_QUOTE_RE.match(lines[i]).group(1))  # type: ignore[union-attr]
                i += 1
            blocks.append(Quote(parse_blocks(quoted)))
            continue

        if (
            line.lstrip().startswith("|")
            and i + 1 < n
            and _TABLE_SEP_RE.match(lines[i + 1])
            and "-" in lines[i + 1]
        ):
            header = split_table_row(line)
            aligns = _table_aligns(lines[i + 1])
            rows: list[list[str]] = []
            i += 2
            while i < n and lines[i].lstrip().startswith("|"):
                rows.append(split_table_row(lines[i]))
                i += 1
            blocks.append(Table(header, aligns, rows))
            continue

        item = _LIST_RE.match(line)
        if item:
            block, i = _parse_list(lines, i)
            blocks.append(block)
            continue

        paragraph = [line.strip()]
        i += 1
        while i < n and not _starts_block(lines, i):
            paragraph.append(lines[i].strip())
            i += 1
        blocks.append(Para(" ".join(paragraph)))
    return blocks


def _parse_list(lines: list[str], start: int) -> tuple[ListBlock, int]:
    n = len(lines)
    first = _LIST_RE.match(lines[start])
    assert first is not None
    base = len(first.group(1))
    ordered = first.group(2)[0].isdigit()
    items: list[list[Any]] = []
    i = start
    while i < n:
        match = _LIST_RE.match(lines[i])
        if not match or len(match.group(1)) != base or _STEP_RE.match(lines[i]):
            break
        offset = base + len(match.group(2)) + 1
        item_lines = [match.group(3)]
        i += 1
        while i < n:
            current = lines[i]
            if not current.strip():
                j = i
                while j < n and not lines[j].strip():
                    j += 1
                if j < n and _indent(lines[j]) >= offset:
                    item_lines.extend([""] * (j - i))
                    i = j
                    continue
                break
            if _indent(current) >= offset:
                item_lines.append(_dedent(current, offset))
                i += 1
            elif not lines[i - 1].strip() or _starts_block(lines, i):
                break
            else:  # lazy paragraph continuation
                item_lines.append(current.strip())
                i += 1
        items.append(parse_blocks(item_lines))
        # Blank lines between items keep the list going.
        j = i
        while j < n and not lines[j].strip():
            j += 1
        nxt = _LIST_RE.match(lines[j]) if j < n else None
        if nxt and len(nxt.group(1)) == base and not _STEP_RE.match(lines[j]):
            i = j
    return ListBlock(ordered, items), i


# ---------------------------------------------------------------------------
# The parsed runbook.
# ---------------------------------------------------------------------------


def iter_steps(blocks: list[Any]) -> Iterator[Step]:
    for block in blocks:
        if isinstance(block, Step):
            yield block
            yield from iter_steps(block.body)
        elif isinstance(block, ListBlock):
            for item in block.items:
                yield from iter_steps(item)
        elif isinstance(block, Quote):
            yield from iter_steps(block.children)


@dataclasses.dataclass
class Runbook:
    title: str
    classes: dict[str, dict[str, str]]
    hosts: dict[str, Host]
    blocks: list[Any]
    steps: list[Step]
    rev: str
    front: dict[str, Any]

    def step(self, step_id: str) -> Optional[Step]:
        for candidate in self.steps:
            if candidate.id == step_id:
                return candidate
        return None

    def steps_for(self, host: Host) -> list[Step]:
        return [step for step in self.steps if applies_to_host(step.hosts, host)]


def parse_runbook(text: str) -> Runbook:
    front_lines, body_lines = split_front_matter(text)
    front = parse_front_matter(front_lines)
    classes, hosts = parse_hosts(front)
    blocks = parse_blocks(body_lines)

    section = ""
    for block in blocks:
        if isinstance(block, Heading) and block.level == 2:
            section = block.text
        for step in iter_steps([block]):
            step.section = section

    steps = list(iter_steps(blocks))
    seen: set[str] = set()
    for step in steps:
        if step.id in seen:
            raise RunbookError(f"duplicate step id {step.id!r}")
        seen.add(step.id)

    title = str(front.get("title") or "")
    if not title:
        for block in blocks:
            if isinstance(block, Heading) and block.level == 1:
                title = block.text
                break
    rev = hashlib.sha1(text.encode("utf-8")).hexdigest()[:12]
    return Runbook(title or "CI worker runbook", classes, hosts, blocks, steps, rev, front)


def load_runbook(path: Path) -> Runbook:
    try:
        text = path.read_text(encoding="utf-8")
    except OSError as error:
        raise RunbookError(f"cannot read runbook {path}: {error}") from error
    return parse_runbook(text)


