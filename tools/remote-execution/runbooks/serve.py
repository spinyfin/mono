#!/usr/bin/env python3
"""Local interactive server for the CI worker runbook.

Renders ``ci-worker-runbook.md`` as a per-host checklist so the repo owner and
an agent can work through a host onboarding together and tick steps off live.
Python standard library only; binds 127.0.0.1.

The runbook is the only source of steps. Tick state is *not* stored in git: it
lives in ``$XDG_STATE_HOME/ci-runbook/<host>.json`` (default
``~/.local/state/ci-runbook``), keyed by step id.

    bazel run //tools/remote-execution/runbooks:serve -- --port 8765

HTTP API (all JSON; see the "Interactive use" section of the runbook):

    GET  /api/hosts
    GET  /api/state/<host>
    POST /api/tick/<host>/<id>      optional body {"by": "agent"}
    POST /api/untick/<host>/<id>
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime
import hashlib
import html
import http.server
import json
import os
import re
import socketserver
import sys
import tempfile
import threading
import urllib.parse
from pathlib import Path
from typing import Any, Callable, Iterator, Optional

DEFAULT_PORT = 8765
BIND_ADDRESS = "127.0.0.1"
RUNBOOK_RELPATH = "tools/remote-execution/runbooks/ci-worker-runbook.md"

# Display order and colours follow this order. Unknown values still work.
WHO_ORDER = ("at-mac", "laptop", "browser", "screen-sharing", "claude")
WHO_HELP = {
    "at-mac": "keyboard and display on the machine itself",
    "laptop": "you, from your laptop (passwords, your credentials)",
    "browser": "you, in a web console",
    "screen-sharing": "you, on the Mac's own screen (locally or Screen Sharing)",
    "claude": "an agent can run it over SSH",
}
DEFAULT_TICKER = "human"
MAX_BY_LENGTH = 64
MAX_BODY_BYTES = 4096


class RunbookError(ValueError):
    """The runbook file cannot be parsed."""


class StateError(RuntimeError):
    """The tick-state file cannot be read or written."""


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


def default_runbook_path() -> Path:
    """The in-repo runbook: the live source tree under ``bazel run``, else the
    file beside this script (runfiles, or a plain checkout)."""
    workspace = os.environ.get("BUILD_WORKSPACE_DIRECTORY")
    if workspace:
        candidate = Path(workspace) / RUNBOOK_RELPATH
        if candidate.is_file():
            return candidate
    return Path(os.path.abspath(__file__)).with_name("ci-worker-runbook.md")


# ---------------------------------------------------------------------------
# Tick state, outside git.
# ---------------------------------------------------------------------------

_HOST_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")


def default_state_dir() -> Path:
    base = os.environ.get("XDG_STATE_HOME", "")
    if not base or not os.path.isabs(base):
        base = os.path.join(os.path.expanduser("~"), ".local", "state")
    return Path(base) / "ci-runbook"


def utc_now() -> str:
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


class StateStore:
    """``<root>/<host>.json``: ``{"host": ..., "steps": {id: {"by": ..., "at": ...}}}``.

    Ids the runbook no longer has stay in the file; callers simply never look
    them up.
    """

    def __init__(self, root: Path, clock: Callable[[], str] = utc_now) -> None:
        self.root = Path(root)
        self._clock = clock
        self._lock = threading.Lock()

    def path_for(self, host: str) -> Path:
        if not _HOST_NAME_RE.match(host):
            raise ValueError(f"invalid host name {host!r}")
        return self.root / f"{host}.json"

    def _read(self, host: str) -> dict[str, dict[str, str]]:
        path = self.path_for(host)
        try:
            raw = path.read_text(encoding="utf-8")
        except FileNotFoundError:
            return {}
        except OSError as error:
            raise StateError(f"cannot read {path}: {error}") from error
        try:
            data = json.loads(raw)
        except ValueError as error:
            raise StateError(
                f"{path} is not valid JSON ({error}); fix or delete it to start over"
            ) from error
        steps = data.get("steps") if isinstance(data, dict) else None
        if not isinstance(steps, dict):
            raise StateError(f"{path} has no 'steps' object; fix or delete it to start over")
        return {
            str(key): {"by": str(value.get("by", "")), "at": str(value.get("at", ""))}
            for key, value in steps.items()
            if isinstance(value, dict)
        }

    def _write(self, host: str, steps: dict[str, dict[str, str]]) -> None:
        path = self.path_for(host)
        try:
            self.root.mkdir(parents=True, exist_ok=True)
            descriptor, temp = tempfile.mkstemp(dir=self.root, prefix=f".{host}.", suffix=".tmp")
            try:
                with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
                    json.dump({"host": host, "steps": steps}, handle, indent=2, sort_keys=True)
                    handle.write("\n")
                os.replace(temp, path)
            except BaseException:
                try:
                    os.unlink(temp)
                except OSError:
                    pass
                raise
        except OSError as error:
            raise StateError(f"cannot write {path}: {error}") from error

    def load(self, host: str) -> dict[str, dict[str, str]]:
        with self._lock:
            return self._read(host)

    def tick(self, host: str, step_id: str, by: str = DEFAULT_TICKER) -> dict[str, str]:
        """Record a tick. Ticking an already-ticked step keeps the original record."""
        with self._lock:
            steps = self._read(host)
            if step_id not in steps:
                steps[step_id] = {"by": by, "at": self._clock()}
                self._write(host, steps)
            return dict(steps[step_id])

    def untick(self, host: str, step_id: str) -> bool:
        with self._lock:
            steps = self._read(host)
            if step_id not in steps:
                return False
            del steps[step_id]
            self._write(host, steps)
            return True


def state_view(rb: Runbook, host: Host, entries: dict[str, dict[str, str]]) -> dict[str, Any]:
    """The agent-facing view of a host: only current steps that apply to it."""
    steps = []
    for step in rb.steps_for(host):
        entry = entries.get(step.id)
        steps.append(
            {
                "id": step.id,
                "title": strip_inline(step.title, host.name),
                "who": step.who,
                "section": step.section,
                "done": entry is not None,
                "by": entry["by"] if entry else None,
                "at": entry["at"] if entry else None,
            }
        )
    done = sum(1 for step in steps if step["done"])
    return {
        "host": host.name,
        "class": host.cls,
        "os": host.os,
        "runbook_rev": rb.rev,
        "total": len(steps),
        "done": done,
        "steps": steps,
    }


# ---------------------------------------------------------------------------
# A purpose-built Markdown renderer for the constructs the runbook uses.
# ---------------------------------------------------------------------------

_CODE_SPAN_RE = re.compile(r"(`+)(.+?)(?<!`)\1(?!`)")
_LINK_RE = re.compile(r"\[([^\]]+)\]\(([^)\s]+)\)")
_BOLD_RE = re.compile(r"\*\*(?=\S)(.+?)(?<=\S)\*\*")
_ITALIC_RE = re.compile(r"(?<![\w*])\*(?=[^\s*])(.+?)(?<=[^\s*])\*(?![\w*])")
_PLACEHOLDER_RE = re.compile("\x00(\\d+)\x00")


def _code_text(text: str) -> str:
    if len(text) >= 2 and text[0] == " " and text[-1] == " " and text.strip():
        return text[1:-1]
    return text


def render_inline(text: str, host_name: Optional[str] = None) -> str:
    if host_name:
        text = text.replace("<host>", host_name)
    stash: list[str] = []

    def stash_code(match: "re.Match[str]") -> str:
        stash.append("<code>" + html.escape(_code_text(match.group(2)), quote=False) + "</code>")
        return f"\x00{len(stash) - 1}\x00"

    text = _CODE_SPAN_RE.sub(stash_code, text)
    text = html.escape(text, quote=True)

    def link(match: "re.Match[str]") -> str:
        label, url = match.group(1), match.group(2)
        if url.startswith(("http://", "https://")):
            return f'<a href="{url}" target="_blank" rel="noopener noreferrer">{label}</a>'
        # A repo-relative path: there is nothing for the browser to open.
        return f'<span class="relref" title="{url}">{label}</span>'

    text = _LINK_RE.sub(link, text)
    text = _BOLD_RE.sub(r"<strong>\1</strong>", text)
    text = _ITALIC_RE.sub(r"<em>\1</em>", text)
    return _PLACEHOLDER_RE.sub(lambda match: stash[int(match.group(1))], text)


def strip_inline(text: str, host_name: Optional[str] = None) -> str:
    """Plain text for a title: Markdown markers removed (used by the JSON API)."""
    if host_name:
        text = text.replace("<host>", host_name)
    text = _LINK_RE.sub(lambda match: match.group(1), text)
    text = _CODE_SPAN_RE.sub(lambda match: _code_text(match.group(2)), text)
    text = _BOLD_RE.sub(r"\1", text)
    return _ITALIC_RE.sub(r"\1", text)


def slugify(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-") or "section"


@dataclasses.dataclass
class RenderContext:
    host: Host
    entries: dict[str, dict[str, str]]


def _render_table(table: Table, ctx: RenderContext) -> str:
    def cell(tag: str, text: str, align: str) -> str:
        style = f' style="text-align:{align}"' if align else ""
        return f"<{tag}{style}>{render_inline(text, ctx.host.name)}</{tag}>"

    head = "".join(cell("th", text, _align(table, i)) for i, text in enumerate(table.header))
    body = []
    for row in table.rows:
        mine = row and row[0].strip("`") == ctx.host.name
        cells = "".join(cell("td", text, _align(table, i)) for i, text in enumerate(row))
        body.append(f'<tr class="me">{cells}</tr>' if mine else f"<tr>{cells}</tr>")
    return (
        '<div class="table-wrap"><table>'
        f"<thead><tr>{head}</tr></thead><tbody>{''.join(body)}</tbody></table></div>"
    )


def _align(table: Table, index: int) -> str:
    return table.aligns[index] if index < len(table.aligns) else ""


def _render_list(block: ListBlock, ctx: RenderContext) -> str:
    tag = "ol" if block.ordered else "ul"
    items = []
    for children in block.items:
        if children and isinstance(children[0], Para):
            inner = render_inline(children[0].text, ctx.host.name) + render_blocks(children[1:], ctx)
        else:
            inner = render_blocks(children, ctx)
        items.append(f"<li>{inner}</li>")
    return f"<{tag}>{''.join(items)}</{tag}>"


def _render_step(step: Step, ctx: RenderContext) -> str:
    if not applies_to_host(step.hosts, ctx.host):
        return ""
    entry = ctx.entries.get(step.id)
    done = entry is not None
    who = step.who or "unknown"
    who_class = who if who in WHO_ORDER else "other"
    body = render_blocks(step.body, ctx)
    classes = "step done" if done else "step"
    meta = ""
    if entry:
        meta = html.escape(f"ticked by {entry['by']} at {entry['at']}")
    toggle = (
        '<button type="button" class="toggle" aria-label="Show or hide details" title="Details">'
        "&#9656;</button>"
        if body
        else ""
    )
    return (
        f'<div class="{classes}" id="step-{html.escape(step.id)}" data-id="{html.escape(step.id)}"'
        f' data-who="{html.escape(who)}">'
        f'<div class="step-head" role="checkbox" tabindex="0" aria-checked="{str(done).lower()}">'
        '<span class="box" aria-hidden="true"></span>'
        f'<span class="sid">{html.escape(step.id.upper())}</span>'
        f'<span class="who who-{who_class}" title="{html.escape(WHO_HELP.get(who, who))}">'
        f"{html.escape(who)}</span>"
        f'<span class="title">{render_inline(step.title, ctx.host.name)}</span>'
        f'<span class="meta">{meta}</span>{toggle}</div>'
        f'<div class="step-body">{body}</div></div>'
    )


def render_block(block: Any, ctx: RenderContext) -> str:
    if isinstance(block, Heading):
        level = min(max(block.level, 1), 6)
        return (
            f'<h{level} id="{slugify(block.text)}">'
            f"{render_inline(block.text, ctx.host.name)}</h{level}>"
        )
    if isinstance(block, Para):
        return f"<p>{render_inline(block.text, ctx.host.name)}</p>"
    if isinstance(block, Code):
        text = block.text.replace("<host>", ctx.host.name)
        lang = re.sub(r"[^A-Za-z0-9_-]", "", block.info.split(" ")[0]) if block.info else ""
        label = f'<span class="lang">{html.escape(lang)}</span>' if lang else ""
        return (
            f'<div class="code">{label}<button type="button" class="copy">Copy</button>'
            f"<pre><code>{html.escape(text, quote=False)}</code></pre></div>"
        )
    if isinstance(block, Rule):
        return "<hr>"
    if isinstance(block, Quote):
        return f"<blockquote>{render_blocks(block.children, ctx)}</blockquote>"
    if isinstance(block, Table):
        return _render_table(block, ctx)
    if isinstance(block, ListBlock):
        return _render_list(block, ctx)
    if isinstance(block, Step):
        return _render_step(block, ctx)
    raise TypeError(f"cannot render {block!r}")


def render_blocks(blocks: list[Any], ctx: RenderContext) -> str:
    return "".join(render_block(block, ctx) for block in blocks)


@dataclasses.dataclass
class _Group:
    heading: Optional[Heading]
    blocks: list[Any]

    def counts(self, host: Host) -> tuple[int, int]:
        steps = list(iter_steps(self.blocks))
        return len(steps), sum(1 for step in steps if applies_to_host(step.hosts, host))


def _groups(blocks: list[Any]) -> list[_Group]:
    groups: list[_Group] = []
    current: Optional[_Group] = None
    for block in blocks:
        if isinstance(block, Heading) and block.level <= 3:
            current = _Group(block, [])
            groups.append(current)
        else:
            if current is None:
                current = _Group(None, [])
                groups.append(current)
            current.blocks.append(block)
    return groups


def render_content(rb: Runbook, ctx: RenderContext) -> tuple[str, list[tuple[str, str]]]:
    """The runbook for one host: (HTML, [(section id, heading text)])."""
    host = ctx.host
    groups = _groups(rb.blocks)
    out: list[str] = []
    sections: list[tuple[str, str]] = []
    i = 0
    while i < len(groups):
        group = groups[i]
        heading = group.heading
        if heading is None or heading.level == 1:
            out.append(render_blocks(group.blocks, ctx))
            i += 1
            continue
        # An h2 section owns the h3 groups that follow it.
        members = [group]
        i += 1
        if heading.level == 2:
            while i < len(groups) and groups[i].heading is not None and groups[i].heading.level == 3:  # type: ignore[union-attr]
                members.append(groups[i])
                i += 1
        total = sum(member.counts(host)[0] for member in members)
        applicable = sum(member.counts(host)[1] for member in members)
        if total and not applicable:
            continue
        section_id = slugify(heading.text)
        sections.append((section_id, heading.text))
        parts = [
            f'<section class="sec" id="{section_id}" data-sec="{section_id}">',
            f'<h{heading.level}>{render_inline(heading.text, host.name)}'
            f'<span class="count" data-count-for="{section_id}"></span></h{heading.level}>',
            render_blocks(group.blocks, ctx),
        ]
        for member in members[1:]:
            assert member.heading is not None
            sub_total, sub_applicable = member.counts(host)
            if sub_total and not sub_applicable:
                continue
            parts.append(
                f'<div class="sub"><h3 id="{slugify(member.heading.text)}">'
                f"{render_inline(member.heading.text, host.name)}</h3>"
                f"{render_blocks(member.blocks, ctx)}</div>"
            )
        parts.append("</section>")
        out.append("".join(parts))
    return "".join(out), sections


def _host_options(rb: Runbook, selected: Optional[str]) -> str:
    groups: list[str] = []
    for os_name in sorted({host.os for host in rb.hosts.values()}):
        for cls in rb.classes:
            members = [h for h in rb.hosts.values() if h.cls == cls and h.os == os_name]
            if not members:
                continue
            options = "".join(
                f'<option value="{html.escape(h.name)}"'
                f'{" selected" if h.name == selected else ""}>'
                f'{html.escape(h.name)}{" (" + html.escape(h.status) + ")" if h.status else ""}'
                "</option>"
                for h in members
            )
            groups.append(f'<optgroup label="{html.escape(os_name)} / {html.escape(cls)}">{options}</optgroup>')
    placeholder = '<option value="" disabled selected>choose a host…</option>' if not selected else ""
    return placeholder + "".join(groups)


def _json_for_script(value: Any) -> str:
    return json.dumps(value).replace("<", "\\u003c").replace(">", "\\u003e").replace("&", "\\u0026")


def render_page(rb: Runbook, host: Optional[Host], entries: dict[str, dict[str, str]]) -> str:
    if host is None:
        content = (
            '<p class="hint">Choose a host above to see the steps that apply to it. '
            "Tick state is kept per host outside git.</p>"
        )
        sections: list[tuple[str, str]] = []
        filters = ""
        host_info = ""
        who_counts: dict[str, int] = {}
    else:
        ctx = RenderContext(host, entries)
        content, sections = render_content(rb, ctx)
        applicable = rb.steps_for(host)
        who_counts = {}
        for step in applicable:
            who_counts[step.who] = who_counts.get(step.who, 0) + 1
        chips = []
        for who in [w for w in WHO_ORDER if w in who_counts] + sorted(set(who_counts) - set(WHO_ORDER)):
            css = who if who in WHO_ORDER else "other"
            chips.append(
                f'<label class="chip who-{css}" title="{html.escape(WHO_HELP.get(who, who))}">'
                f'<input type="checkbox" data-who="{html.escape(who)}" checked> '
                f"{html.escape(who or 'unknown')} <small>{who_counts[who]}</small></label>"
            )
        filters = (
            '<div class="filters"><span class="label">Show</span>'
            + "".join(chips)
            + '<label class="chip plain"><input type="checkbox" id="hide-done"> hide done</label></div>'
        )
        status = f'<span class="badge">{html.escape(host.status)}</span>' if host.status else ""
        host_info = (
            f'<div class="hostinfo"><strong>{html.escape(host.name)}</strong> {status} '
            f"{html.escape(host.cls)} · {html.escape(host.os)}"
            + (f" · {html.escape(host.notes)}" if host.notes else "")
            + "</div>"
        )
    nav = "".join(
        f'<a href="#{sid}">{html.escape(_nav_label(text))}<span class="navcount" data-count-for="{sid}"></span></a>'
        for sid, text in sections
    )
    boot = {
        "host": host.name if host else None,
        "rev": rb.rev,
        "knownHosts": sorted(rb.hosts),
    }
    return (
        _PAGE.replace("__TITLE__", html.escape(rb.title))
        .replace("__HOST_OPTIONS__", _host_options(rb, host.name if host else None))
        .replace("__HOST_INFO__", host_info)
        .replace("__FILTERS__", filters)
        .replace("__NAV__", f'<nav class="toc">{nav}</nav>' if nav else "")
        .replace("__PROGRESS__", '<div class="progress"><div class="bar"></div><span class="ptext"></span></div>' if host else "")
        .replace("__BOOT__", _json_for_script(boot))
        .replace("__CONTENT__", content)
    )


def _nav_label(text: str) -> str:
    match = re.match(r"^([A-Z])\.\s", text)
    return match.group(1) if match else text.split(" ")[0]


_PAGE = """<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>__TITLE__</title>
<style>
:root{--bg:#fafaf8;--fg:#1f2328;--muted:#656d76;--line:#d8dee4;--panel:#fff;--code:#f3f4f6;--accent:#2563eb;--ok:#1a7f37;--okbg:#e6f4ea;--warn:#9a6700;
--w-at-mac:#b45309;--w-laptop:#1d4ed8;--w-browser:#7e22ce;--w-screen-sharing:#0f766e;--w-claude:#15803d;--w-other:#64748b}
@media(prefers-color-scheme:dark){:root{--bg:#0f1115;--fg:#e6e8eb;--muted:#9aa4af;--line:#2d333b;--panel:#161b22;--code:#1c2128;--accent:#6ea8fe;--ok:#56d364;--okbg:#12261a;--warn:#e3b341;
--w-at-mac:#f59e0b;--w-laptop:#60a5fa;--w-browser:#c084fc;--w-screen-sharing:#2dd4bf;--w-claude:#4ade80;--w-other:#94a3b8}}
*{box-sizing:border-box}
body{margin:0;background:var(--bg);color:var(--fg);font:15px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,sans-serif}
header.top{position:sticky;top:0;z-index:5;background:var(--panel);border-bottom:1px solid var(--line);padding:10px 20px}
.row{display:flex;flex-wrap:wrap;gap:10px 16px;align-items:center}
h1.title{font-size:16px;margin:0;font-weight:600}
select{font:inherit;padding:4px 8px;border:1px solid var(--line);border-radius:6px;background:var(--bg);color:var(--fg)}
.hostinfo{color:var(--muted);font-size:13px}.hostinfo strong{color:var(--fg)}
.badge{background:var(--warn);color:#fff;border-radius:10px;padding:0 7px;font-size:11px}
.filters{display:flex;flex-wrap:wrap;gap:6px;align-items:center;margin-top:8px;font-size:13px}.filters .label{color:var(--muted)}
.chip{border:1px solid currentColor;border-radius:12px;padding:1px 9px;cursor:pointer;user-select:none;font-size:12px;white-space:nowrap}
.chip input{margin:0 3px 0 0;vertical-align:-2px}.chip small{opacity:.7}
.chip.plain{color:var(--muted)}
.toc{display:flex;flex-wrap:wrap;gap:4px 10px;margin-top:8px;font-size:12px}
.toc a{color:var(--accent);text-decoration:none}.navcount{color:var(--muted);margin-left:3px}
.progress{position:relative;height:18px;margin-top:8px;background:var(--line);border-radius:9px;overflow:hidden}
.progress .bar{height:100%;width:0;background:var(--ok);transition:width .3s}
.progress .ptext{position:absolute;inset:0;text-align:center;font-size:12px;line-height:18px;color:#fff;mix-blend-mode:difference}
main{max-width:1000px;margin:0 auto;padding:10px 20px 80px}
h2{font-size:20px;margin:34px 0 8px;padding-bottom:4px;border-bottom:1px solid var(--line);display:flex;gap:10px;align-items:baseline}
h3{font-size:16px;margin:22px 0 6px;color:var(--muted)}
.count,.navcount{font-size:12px;font-weight:400;font-variant-numeric:tabular-nums}.count{color:var(--muted)}
.count.complete,.navcount.complete{color:var(--ok)}
p{margin:8px 0}li>ul,li>ol{margin:4px 0}ul,ol{padding-left:22px;margin:6px 0}
code{background:var(--code);border-radius:4px;padding:1px 5px;font:12.5px ui-monospace,SFMono-Regular,Menlo,monospace}
.relref{border-bottom:1px dotted var(--muted);cursor:help}
a{color:var(--accent)}
.code{position:relative;margin:8px 0}
.code pre{margin:0;background:var(--code);border:1px solid var(--line);border-radius:6px;padding:10px 12px;overflow-x:auto}
.code pre code{background:none;padding:0;font-size:12.5px;white-space:pre}
.code .copy{position:absolute;top:6px;right:6px;font-size:11px;padding:1px 8px;border:1px solid var(--line);border-radius:5px;background:var(--panel);color:var(--fg);cursor:pointer;opacity:.7}
.code:hover .copy{opacity:1}
.code .lang{position:absolute;top:6px;right:62px;font-size:11px;color:var(--muted)}
.table-wrap{overflow-x:auto;margin:8px 0}
table{border-collapse:collapse;font-size:13px}
th,td{border:1px solid var(--line);padding:4px 8px;vertical-align:top;text-align:left}
th{background:var(--code)}tr.me td{background:var(--okbg)}
.step{margin:6px 0;border:1px solid var(--line);border-radius:8px;background:var(--panel)}
.step-head{display:flex;gap:8px;align-items:baseline;padding:7px 10px;cursor:pointer;user-select:none;border-radius:8px}
.step-head:hover{background:var(--code)}.step-head:focus-visible{outline:2px solid var(--accent)}
.box{flex:none;width:16px;height:16px;border:2px solid var(--muted);border-radius:4px;align-self:center;position:relative}
.step.done .box{background:var(--ok);border-color:var(--ok)}
.step.done .box::after{content:"";position:absolute;left:3px;top:0;width:4px;height:8px;border:solid #fff;border-width:0 2px 2px 0;transform:rotate(45deg)}
.sid{flex:none;font:600 12px ui-monospace,Menlo,monospace;color:var(--muted);min-width:28px}
.who{flex:none;font-size:11px;border-radius:9px;padding:0 7px;color:#fff;align-self:center}
.who-at-mac{background:var(--w-at-mac)}.who-laptop{background:var(--w-laptop)}.who-browser{background:var(--w-browser)}
.who-screen-sharing{background:var(--w-screen-sharing)}.who-claude{background:var(--w-claude)}.who-other{background:var(--w-other)}
.chip.who-at-mac{color:var(--w-at-mac);background:none}.chip.who-laptop{color:var(--w-laptop);background:none}.chip.who-browser{color:var(--w-browser);background:none}
.chip.who-screen-sharing{color:var(--w-screen-sharing);background:none}.chip.who-claude{color:var(--w-claude);background:none}.chip.who-other{color:var(--w-other);background:none}
.title{flex:1;font-weight:500}
.step.done .title{color:var(--muted);text-decoration:line-through}
.meta{flex:none;font-size:11px;color:var(--muted)}
.toggle{flex:none;border:0;background:none;color:var(--muted);cursor:pointer;font-size:14px;padding:0 4px;transition:transform .15s}
.step.open .toggle{transform:rotate(90deg)}
.step-body{padding:0 14px 8px 44px;border-top:1px solid var(--line)}
.step-body:empty{display:none}
.step.done:not(.open) .step-body{display:none}
.step.who-hidden,.sec.empty,.sub.empty,body.hide-done .step.done{display:none}
.hint{color:var(--muted)}
#banner{display:none;position:fixed;left:50%;bottom:16px;transform:translateX(-50%);background:var(--fg);color:var(--bg);padding:8px 16px;border-radius:8px;font-size:13px;z-index:9}
#banner button{margin-left:10px}
</style>
</head>
<body>
<header class="top">
<div class="row"><h1 class="title">__TITLE__</h1>
<label>Host <select id="host">__HOST_OPTIONS__</select></label>
__HOST_INFO__</div>
__FILTERS__
__PROGRESS__
__NAV__
</header>
<main>__CONTENT__</main>
<div id="banner"></div>
<script>
window.BOOT = __BOOT__;
(function () {
  var B = window.BOOT;
  var STORE = "ci-runbook.view";
  function $(s, r) { return (r || document).querySelector(s); }
  function $$(s, r) { return Array.prototype.slice.call((r || document).querySelectorAll(s)); }
  function view() { try { return JSON.parse(localStorage.getItem(STORE)) || {}; } catch (e) { return {}; } }
  function saveView(v) { try { localStorage.setItem(STORE, JSON.stringify(v)); } catch (e) {} }

  var hostSelect = $("#host");
  hostSelect.addEventListener("change", function () {
    var v = view(); v.host = hostSelect.value; saveView(v);
    location.href = "/?host=" + encodeURIComponent(hostSelect.value);
  });
  if (!B.host) {
    var last = view().host;
    if (last && B.knownHosts.indexOf(last) >= 0) { location.replace("/?host=" + encodeURIComponent(last)); }
    return;
  }
  var v0 = view(); v0.host = B.host; saveView(v0);

  var banner = $("#banner");
  function say(msg, reload) {
    banner.textContent = msg;
    if (reload) {
      var b = document.createElement("button"); b.textContent = "Reload";
      b.onclick = function () { location.reload(); }; banner.appendChild(b);
    }
    banner.style.display = "block";
  }
  function hideBanner() { banner.style.display = "none"; }

  // ---- filters ---------------------------------------------------------
  var hiddenWho = (view().hiddenWho || []);
  var hideDone = !!view().hideDone;
  $$(".filters input[data-who]").forEach(function (box) {
    box.checked = hiddenWho.indexOf(box.dataset.who) < 0;
    box.addEventListener("change", function () {
      hiddenWho = $$(".filters input[data-who]").filter(function (b) { return !b.checked; })
        .map(function (b) { return b.dataset.who; });
      var v = view(); v.hiddenWho = hiddenWho; saveView(v); applyFilters();
    });
  });
  var hd = $("#hide-done");
  hd.checked = hideDone;
  hd.addEventListener("change", function () {
    hideDone = hd.checked; var v = view(); v.hideDone = hideDone; saveView(v); applyFilters();
  });

  function applyFilters() {
    document.body.classList.toggle("hide-done", hideDone);
    $$(".step").forEach(function (el) {
      el.classList.toggle("who-hidden", hiddenWho.indexOf(el.dataset.who) >= 0);
    });
    recount();
  }

  // ---- counts ----------------------------------------------------------
  function tally(root) {
    var steps = $$(".step", root).filter(function (s) { return !s.classList.contains("who-hidden"); });
    return { total: steps.length, done: steps.filter(function (s) { return s.classList.contains("done"); }).length,
             all: $$(".step", root).length };
  }
  function recount() {
    $$(".sec").forEach(function (sec) {
      var t = tally(sec);
      sec.classList.toggle("empty", t.all > 0 && t.total === 0);
      $$(".sub", sec).forEach(function (sub) {
        var s = tally(sub); sub.classList.toggle("empty", s.all > 0 && s.total === 0);
      });
      var text = t.total ? t.done + "/" + t.total : "";
      $$("[data-count-for='" + sec.dataset.sec + "']").forEach(function (el) {
        el.textContent = text ? (el.classList.contains("navcount") ? " " + text : text) : "";
        el.classList.toggle("complete", t.total > 0 && t.done === t.total);
      });
    });
    var all = $$(".step"), done = all.filter(function (s) { return s.classList.contains("done"); }).length;
    var bar = $(".progress .bar"), pt = $(".progress .ptext");
    if (bar) { bar.style.width = (all.length ? 100 * done / all.length : 0) + "%"; }
    if (pt) { pt.textContent = done + " of " + all.length + " steps done"; }
  }

  // ---- state -----------------------------------------------------------
  function setDone(el, done, entry) {
    el.classList.toggle("done", done);
    $(".step-head", el).setAttribute("aria-checked", done ? "true" : "false");
    var meta = $(".meta", el);
    meta.textContent = done && entry && entry.by ? entry.by + " · " + when(entry.at) : "";
    meta.title = done && entry ? "ticked by " + entry.by + " at " + entry.at : "";
  }
  function when(at) { try { return new Date(at).toLocaleString([], {month: "short", day: "numeric", hour: "2-digit", minute: "2-digit"}); } catch (e) { return at; } }

  var inflight = 0;
  function apply(data) {
    if (data.runbook_rev && data.runbook_rev !== B.rev) { say("The runbook changed on disk.", true); }
    var map = {};
    data.steps.forEach(function (s) { map[s.id] = s; });
    $$(".step").forEach(function (el) {
      var s = map[el.dataset.id];
      setDone(el, !!(s && s.done), s);
    });
    recount();
  }
  function poll() {
    if (inflight || document.hidden) { return; }
    fetch("/api/state/" + encodeURIComponent(B.host), {cache: "no-store"})
      .then(function (r) { return r.json().then(function (d) { if (!r.ok) { throw new Error(d.error || r.status); } return d; }); })
      .then(function (d) { hideBanner(); apply(d); })
      .catch(function (e) { say("Cannot reach the server: " + e.message); });
  }
  setInterval(poll, 2000);
  document.addEventListener("visibilitychange", poll);

  function toggle(el) {
    var want = !el.classList.contains("done");
    setDone(el, want, want ? {by: "human", at: new Date().toISOString()} : null);
    recount();
    inflight++;
    fetch("/api/" + (want ? "tick" : "untick") + "/" + encodeURIComponent(B.host) + "/" + encodeURIComponent(el.dataset.id),
          {method: "POST", headers: {"Content-Type": "application/json"}, body: JSON.stringify({by: "human"})})
      .then(function (r) { return r.json().then(function (d) { if (!r.ok) { throw new Error(d.error || r.status); } return d; }); })
      .then(function (d) { hideBanner(); setDone(el, d.done, d); recount(); })
      .catch(function (e) { setDone(el, !want, null); recount(); say("Could not save: " + e.message); })
      .then(function () { inflight--; });
  }

  document.addEventListener("click", function (ev) {
    var t = ev.target;
    var copy = t.closest(".copy");
    if (copy) {
      var text = $("code", copy.closest(".code")).textContent;
      var done = function () { copy.textContent = "Copied"; setTimeout(function () { copy.textContent = "Copy"; }, 1200); };
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(done, function () { fallbackCopy(text); done(); });
      } else { fallbackCopy(text); done(); }
      return;
    }
    var tg = t.closest(".toggle");
    if (tg) { tg.closest(".step").classList.toggle("open"); return; }
    if (t.closest("a")) { return; }
    var head = t.closest(".step-head");
    if (head) { toggle(head.parentNode); }
  });
  document.addEventListener("keydown", function (ev) {
    if ((ev.key === "Enter" || ev.key === " ") && ev.target.classList && ev.target.classList.contains("step-head")) {
      ev.preventDefault(); toggle(ev.target.parentNode);
    }
  });
  function fallbackCopy(text) {
    var ta = document.createElement("textarea"); ta.value = text; document.body.appendChild(ta);
    ta.select(); try { document.execCommand("copy"); } catch (e) {} document.body.removeChild(ta);
  }

  applyFilters();
  poll();
})();
</script>
</body>
</html>
"""


# ---------------------------------------------------------------------------
# HTTP server.
# ---------------------------------------------------------------------------


class ApiError(Exception):
    def __init__(self, status: int, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.message = message


class App:
    """The runbook path and tick store. The runbook is re-read on every use."""

    def __init__(self, runbook_path: Path, store: StateStore) -> None:
        self.runbook_path = runbook_path
        self.store = store

    def runbook(self) -> Runbook:
        return load_runbook(self.runbook_path)

    def host(self, rb: Runbook, name: str) -> Host:
        host = rb.hosts.get(name)
        if host is None:
            raise ApiError(404, f"unknown host {name!r}; known hosts: {', '.join(sorted(rb.hosts))}")
        return host

    def step_for_host(self, rb: Runbook, host: Host, step_id: str) -> Step:
        step = rb.step(step_id)
        if step is None:
            raise ApiError(404, f"unknown step {step_id!r} in the runbook")
        if not applies_to_host(step.hosts, host):
            raise ApiError(
                404,
                f"step {step_id!r} does not apply to host {host.name!r} (it is for hosts={','.join(step.hosts)})",
            )
        return step

    def state(self, host_name: str) -> dict[str, Any]:
        rb = self.runbook()
        host = self.host(rb, host_name)
        return state_view(rb, host, self.store.load(host.name))

    def set_tick(self, host_name: str, step_id: str, want: bool, by: str) -> dict[str, Any]:
        rb = self.runbook()
        host = self.host(rb, host_name)
        self.step_for_host(rb, host, step_id)
        if want:
            entry = self.store.tick(host.name, step_id, by)
            result: dict[str, Any] = {"id": step_id, "host": host.name, "done": True, **entry}
        else:
            self.store.untick(host.name, step_id)
            result = {"id": step_id, "host": host.name, "done": False, "by": None, "at": None}
        view = state_view(rb, host, self.store.load(host.name))
        result["total"], result["steps_done"] = view["total"], view["done"]
        return result

    def page(self, host_name: Optional[str]) -> str:
        rb = self.runbook()
        if not host_name:
            return render_page(rb, None, {})
        host = self.host(rb, host_name)
        return render_page(rb, host, self.store.load(host.name))


def _host_json(host: Host) -> dict[str, str]:
    return {"name": host.name, "class": host.cls, "os": host.os, "status": host.status, "notes": host.notes}


class Handler(http.server.BaseHTTPRequestHandler):
    server_version = "CIRunbook/1"

    @property
    def app(self) -> App:
        return self.server.app  # type: ignore[attr-defined]

    def log_message(self, format: str, *args: Any) -> None:  # noqa: A002
        if "/api/state/" in self.path and self.command == "GET":
            return  # the page polls every couple of seconds
        sys.stderr.write("%s - %s\n" % (self.address_string(), format % args))

    # -- plumbing ----------------------------------------------------------

    def _send(self, status: int, body: bytes, content_type: str) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(body)

    def _json(self, status: int, payload: Any) -> None:
        self._send(status, (json.dumps(payload, indent=2) + "\n").encode("utf-8"), "application/json")

    def _check_local(self) -> None:
        """Refuse DNS-rebinding and cross-site requests: this server can tick
        steps, so only pages it served itself may talk to it."""
        host_header = self.headers.get("Host", "")
        name = host_header.rsplit(":", 1)[0] if not host_header.startswith("[") else host_header.split("]")[0] + "]"
        if name not in ("127.0.0.1", "localhost", "[::1]"):
            raise ApiError(403, f"refusing a request for host {host_header!r}; use http://127.0.0.1")
        origin = self.headers.get("Origin")
        if origin and urllib.parse.urlparse(origin).netloc != host_header:
            raise ApiError(403, f"refusing a cross-origin request from {origin!r}")

    def _segments(self) -> tuple[list[str], dict[str, list[str]]]:
        parsed = urllib.parse.urlparse(self.path)
        parts = [urllib.parse.unquote(part) for part in parsed.path.split("/")[1:]]
        return parts, urllib.parse.parse_qs(parsed.query)

    def _body(self) -> dict[str, Any]:
        try:
            length = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            raise ApiError(400, "invalid Content-Length") from None
        if length > MAX_BODY_BYTES:
            raise ApiError(413, "request body too large")
        raw = self.rfile.read(length) if length else b""
        if not raw.strip():
            return {}
        try:
            data = json.loads(raw)
        except ValueError:
            raise ApiError(400, "request body must be JSON, e.g. {\"by\": \"agent\"}") from None
        if not isinstance(data, dict):
            raise ApiError(400, "request body must be a JSON object, e.g. {\"by\": \"agent\"}")
        return data

    def _dispatch(self, handler: Callable[[], None], api: bool) -> None:
        try:
            self._check_local()
            handler()
        except ApiError as error:
            self._fail(error.status, error.message, api)
        except (RunbookError, StateError) as error:
            self._fail(500, str(error), api)
        except Exception as error:  # noqa: BLE001 - never kill the server thread
            self._fail(500, f"internal error: {error}", api)

    def _fail(self, status: int, message: str, api: bool) -> None:
        if api:
            self._json(status, {"error": message})
        else:
            page = f"<!DOCTYPE html><meta charset=utf-8><title>Error</title><h1>{status}</h1><pre>{html.escape(message)}</pre>"
            self._send(status, page.encode("utf-8"), "text/html; charset=utf-8")

    # -- routes --------------------------------------------------------------

    def do_GET(self) -> None:  # noqa: N802
        parts, query = self._segments()
        api = bool(parts) and parts[0] == "api"

        def handle() -> None:
            if parts == [""]:
                host = (query.get("host") or [""])[0]
                body = self.app.page(host or None).encode("utf-8")
                self._send(200, body, "text/html; charset=utf-8")
            elif parts == ["api", "hosts"]:
                rb = self.app.runbook()
                self._json(200, {"hosts": [_host_json(h) for h in rb.hosts.values()]})
            elif len(parts) == 3 and parts[:2] == ["api", "state"]:
                self._json(200, self.app.state(parts[2]))
            else:
                raise ApiError(404, f"no such path {self.path!r}")

        self._dispatch(handle, api)

    def do_POST(self) -> None:  # noqa: N802
        parts, _ = self._segments()

        def handle() -> None:
            if len(parts) == 4 and parts[0] == "api" and parts[1] in ("tick", "untick"):
                body = self._body()
                by = body.get("by", DEFAULT_TICKER)
                if not isinstance(by, str) or not by.strip() or len(by) > MAX_BY_LENGTH:
                    raise ApiError(400, f'"by" must be a non-empty string of at most {MAX_BY_LENGTH} characters')
                self._json(200, self.app.set_tick(parts[2], parts[3], parts[1] == "tick", by.strip()))
            else:
                raise ApiError(404, f"no such path {self.path!r}")

        self._dispatch(handle, True)


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self, address: tuple[str, int], app: App) -> None:
        self.app = app
        super().__init__(address, Handler)


def make_server(app: App, port: int) -> Server:
    return Server((BIND_ADDRESS, port), app)


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description="Serve the CI worker runbook as a live checklist.")
    parser.add_argument("--port", type=int, default=DEFAULT_PORT, help=f"port to listen on (default: {DEFAULT_PORT}); binds {BIND_ADDRESS} only")
    parser.add_argument("--runbook", type=Path, default=None, help="runbook markdown file (default: the in-repo runbook)")
    parser.add_argument("--state-dir", type=Path, default=None, help="tick state directory (default: $XDG_STATE_HOME/ci-runbook, else ~/.local/state/ci-runbook)")
    args = parser.parse_args(argv)

    runbook_path = (args.runbook or default_runbook_path()).expanduser()
    store = StateStore(args.state_dir.expanduser() if args.state_dir else default_state_dir())
    app = App(runbook_path, store)
    try:
        rb = app.runbook()  # fail fast on a broken runbook
    except RunbookError as error:
        print(f"error: {error}", file=sys.stderr)
        return 2
    try:
        server = make_server(app, args.port)
    except OSError as error:
        print(f"error: cannot listen on {BIND_ADDRESS}:{args.port}: {error}", file=sys.stderr)
        return 1
    port = server.server_address[1]
    print(f"Runbook: {runbook_path} ({len(rb.steps)} steps, {len(rb.hosts)} hosts)", flush=True)
    print(f"Tick state: {store.root}", flush=True)
    print(f"Serving http://{BIND_ADDRESS}:{port}/  (Ctrl-C to stop)", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        print()
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
