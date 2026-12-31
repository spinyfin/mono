#!/usr/bin/env python3
"""Summarize a rustc `-Zself-profile` file (`*.mm_profdata`).

Reads the measureme container that rustc writes and reports self time: the
time spent in an activity or query itself, not in the ones it called. Self
times add up to the compile time, so the tables can be read as shares.

    summarize_self_profile.py <file.mm_profdata> [--top N] [--items LABEL ...]
        [--within TEXT] [--modules DEPTH] [--callers LABEL ...]

With `-Zself-profile-events=default,args` the profile also records what each
query ran on. `--items typeck` then lists the costliest functions for that
query, and `--modules` adds each query's self time up by module.

`--callers evaluate_obligation` answers "who asked for this": it splits that
query's self time by the query that called it, by the chain of queries around
it, and (with `args`) by the nearest function those queries were running on.

`--items evaluate_obligation --within some::function` then lists what was
proved for that one function: `--within` keeps only the work done inside a
query whose key contains the text.

The file is read in place and query keys are decoded only as far as they are
shown, so a multi-gigabyte `args` profile needs little memory.

Only format version 9 is read (rustc 1.61 and later). A file in another
version is refused: the layout of an event changed between versions.
"""

import argparse
import bisect
import collections
import itertools
import json
import mmap
import pathlib
import re
import struct
import sys

FORMAT_VERSION = 9
PAGE_EVENTS, PAGE_STRING_DATA, PAGE_STRING_INDEX = 0, 1, 2
STREAM_MAGIC = {
    PAGE_EVENTS: b"MMES",
    PAGE_STRING_DATA: b"MMSD",
    PAGE_STRING_INDEX: b"MMSI",
}
HEADER_SIZE = 8
# String ids at or below this one are looked up in the index. Larger ids are
# the string's address in the string data, offset by FIRST_REGULAR_STRING_ID.
METADATA_STRING_ID = 100_000_001
FIRST_REGULAR_STRING_ID = METADATA_STRING_ID + 2
STRING_TERMINATOR = 0xFF
STRING_REF_TAG = 0xFE
CONTROL_BYTE = re.compile(rb"[\xfe\xff]")
# Characters read of a label, of a query key, and the longest string cached.
LABEL_LIMIT = 300
TEXT_LIMIT = 2000
CACHED_TEXT = 200
ARG_SEPARATOR = "\x1e"
# An event holds two 48-bit values. An interval stores start and end; the
# other kinds store one value and put a marker where the end would be.
INSTANT_MARKER = 0xFFFF_FFFF_FFFF
INTEGER_MARKER = INSTANT_MARKER - 1
EVENT = struct.Struct("<QQIIII")


class ProfileError(Exception):
    pass


def check_header(data, magic, what):
    if len(data) < HEADER_SIZE or data[:4] != magic:
        raise ProfileError(f"{what}: not a measureme stream (expected {magic!r})")
    version = struct.unpack_from("<I", data, 4)[0]
    if version != FORMAT_VERSION:
        raise ProfileError(f"{what}: format version {version}, this tool reads {FORMAT_VERSION}")


def split_streams(data):
    """Return the three streams of a single-file profile, keyed by page tag.

    Each stream is a list of page views into `data`. The first page of a
    stream starts with the stream's own header.
    """
    check_header(data[:HEADER_SIZE], b"MMPD", "profile")
    view = memoryview(data)
    streams = {tag: [] for tag in STREAM_MAGIC}
    pos = HEADER_SIZE
    while pos < len(data):
        if pos + 5 > len(data):
            raise ProfileError("profile: truncated page header")
        tag = data[pos]
        size = struct.unpack_from("<I", data, pos + 1)[0]
        if tag not in streams or size == 0 or pos + 5 + size > len(data):
            raise ProfileError(f"profile: bad page at byte {pos}")
        streams[tag].append(view[pos + 5 : pos + 5 + size])
        pos += 5 + size
    for tag, magic in STREAM_MAGIC.items():
        if not streams[tag]:
            raise ProfileError(f"stream {tag}: missing")
        check_header(bytes(streams[tag][0][:HEADER_SIZE]), magic, f"stream {tag}")
    return streams


def event_pages(pages):
    """Return the event stream as pages that each hold whole events.

    rustc never splits an event across pages, so the pages are normally used
    as they are. If one does not hold a whole number of events, the stream is
    joined into a single page instead.
    """
    pages = [pages[0][HEADER_SIZE:]] + pages[1:]
    if any(len(page) % EVENT.size for page in pages):
        joined = b"".join(pages)
        if len(joined) % EVENT.size:
            raise ProfileError("event stream: size is not a whole number of events")
        return [joined]
    return pages


class StringTable:
    """The profile's strings, read in place and only as far as asked.

    A profile taken with `args` holds every query key in full, which for a
    large crate is gigabytes of text. Nothing here copies the string data: a
    string is found by its address in the stream's pages and decoded up to a
    character limit.
    """

    def __init__(self, string_pages, index_pages):
        self.pages = string_pages
        self.starts = list(itertools.accumulate((len(page) for page in string_pages), initial=0))
        body = b"".join(index_pages)[HEADER_SIZE:]
        if len(body) % 16:
            raise ProfileError("string index: size is not a whole number of entries")
        self.index = dict(struct.iter_unpack("<QQ", body))
        # Whole short strings by id. Labels are shared by many events.
        self.cache = {}

    def get(self, string_id, limit=TEXT_LIMIT):
        """Return the string, cut off once it reaches `limit` characters."""
        return self._read(string_id, limit, 0)[0]

    def _bytes(self, pos, size):
        out = bytearray()
        page = bisect.bisect_right(self.starts, pos) - 1
        while len(out) < size:
            if page >= len(self.pages):
                raise ProfileError("string table: reference runs off the end")
            offset = pos - self.starts[page]
            piece = self.pages[page][offset : offset + size - len(out)]
            out += piece
            pos += len(piece)
            page += 1
        return bytes(out)

    def _read(self, string_id, limit, depth):
        """Return (text, whole): `whole` is false when the limit cut it off."""
        cached = self.cache.get(string_id)
        if cached is not None:
            return cached, True
        if depth > 64:
            raise ProfileError("string table: reference chain too deep")
        if string_id <= METADATA_STRING_ID:
            pos = self.index.get(string_id)
            if pos is None:
                return "<unknown>", True
        elif string_id < FIRST_REGULAR_STRING_ID:
            return "<invalid>", True
        else:
            pos = string_id - FIRST_REGULAR_STRING_ID
        pages, starts = self.pages, self.starts
        page = bisect.bisect_right(starts, pos) - 1
        parts = []
        length = 0
        whole = True
        while True:
            if page >= len(pages):
                raise ProfileError("string table: unterminated string")
            data = pages[page]
            offset = pos - starts[page]
            if offset >= len(data):
                page += 1
                continue
            byte = data[offset]
            if byte == STRING_TERMINATOR:
                break
            if length >= limit:
                whole = False
                break
            if byte == STRING_REF_TAG:
                ref = struct.unpack("<Q", self._bytes(pos + 1, 8))[0]
                text, ref_whole = self._read(ref, limit - length, depth + 1)
                parts.append(text)
                length += len(text)
                if not ref_whole:
                    whole = False
                    break
                pos += 9
                continue
            # UTF-8 text never holds a control byte, so the next one ends the run.
            stop = min(len(data), offset + 4 * (limit - length))
            match = CONTROL_BYTE.search(data, offset, stop)
            end = match.start() if match else stop
            text = bytes(data[offset:end]).decode("utf-8", "replace")
            parts.append(text)
            length += len(text)
            pos += end - offset
        text = "".join(parts)
        if whole and len(text) <= CACHED_TEXT:
            self.cache[string_id] = text
        return text, whole


class Profile:
    """Self time, total time and count for each label in a profile.

    labels: {label: [self_ns, total_ns, count]}.
    ids: {event_id: [self_ns, count]}, kept only for `detail_labels` (or for
        every label when `all_ids` is set). With `args`, an event id is one
        query on one key. With `within`, only events inside a query whose key
        contains that text are kept.
    integers: {(kind_id, event_id): summed value}, such as artifact sizes.
    callers: {label: {(parent, chain, item): [self_ns, count]}} for each label
        in `callers_of`; see `_context`.
    """

    def __init__(self, path, detail_labels=(), all_ids=False, callers_of=(), within=""):
        with open(path, "rb") as file:
            try:
                self._map = mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ)
            except ValueError as error:
                raise ProfileError(f"profile: {error}") from error
        streams = split_streams(self._map)
        self.strings = StringTable(streams[PAGE_STRING_DATA], streams[PAGE_STRING_INDEX])
        self.detail_labels = frozenset(detail_labels)
        self.all_ids = all_ids
        self.callers = {label: {} for label in callers_of}
        self.within = within
        # Ids of the queries whose key contains `within`.
        self._within_ids = set()
        self._labels_by_id = {}
        self._items_by_id = {}
        self.labels = {}
        self.ids = {}
        self.integers = collections.defaultdict(int)
        self.events = 0
        self.first_start = None
        self.last_end = 0
        self._read_events(event_pages(streams[PAGE_EVENTS]))
        try:
            self.metadata = json.loads(self.strings.get(METADATA_STRING_ID, limit=1 << 20))
        except ValueError:
            self.metadata = {}

    def label(self, event_id):
        label = self._labels_by_id.get(event_id)
        if label is None:
            text = self.strings.get(event_id, limit=LABEL_LIMIT)
            label, _, key = text.partition(ARG_SEPARATOR)
            label = self._labels_by_id[event_id] = sys.intern(label)
            if self.within and self.within in key:
                self._within_ids.add(event_id)
        return label

    def argument(self, event_id, limit=TEXT_LIMIT):
        """Return what the query ran on, or "" in a profile without `args`."""
        text = self.strings.get(event_id, limit=limit)
        return text.partition(ARG_SEPARATOR)[2].replace(ARG_SEPARATOR, ", ")

    def _item(self, event_id):
        """Return `label(path)` if this query ran on a definition, else ""."""
        item = self._items_by_id.get(event_id)
        if item is None:
            arg = self.argument(event_id, limit=LABEL_LIMIT)
            item = f"{self.label(event_id)}({definition_path(arg)})" if names_definition(arg) else ""
            self._items_by_id[event_id] = item
        return item

    def _context(self, stack):
        """Describe the intervals enclosing an event: (parent, chain, item).

        parent: label of the interval directly around it.
        chain: the enclosing labels, innermost first, repeats collapsed.
        item: the innermost enclosing query that ran on a definition, as
            `label(path)`; empty when the profile has no arguments.
        """
        if not stack:
            return ("<top level>", "<top level>", "")
        chain = []
        item = ""
        for frame in reversed(stack):
            label = frame[1]
            if not chain or chain[-1] != label:
                chain.append(label)
            if not item:
                item = self._item(frame[5])
            if item and len(chain) >= CHAIN_DEPTH:
                break
        return (chain[0], " < ".join(chain[:CHAIN_DEPTH]), item)

    def _read_events(self, pages):
        # An event is recorded when it ends, so reading the stream backwards
        # meets an enclosing interval before the ones inside it. Each thread
        # keeps a stack of the intervals that are still open at that point.
        # Total time counts an interval only when no interval with the same
        # label encloses it, so recursion is not counted twice.
        #
        # A stack frame is (start, label, label row, id row, caller row, id,
        # inside), where `inside` says the frame is, or is within, a query
        # that `within` selects.
        # Self time starts as the whole duration and each interval found
        # inside takes its own duration back off the rows of the one around it.
        labels = self.labels
        ids = self.ids
        callers = self.callers
        detail_labels = self.detail_labels
        all_ids = self.all_ids
        label_of = self.label
        within = self.within
        within_ids = self._within_ids
        stacks = {}
        for page in reversed(pages):
            for kind, event_id, thread, low1, low2, upper in reversed(list(EVENT.iter_unpack(page))):
                start = low1 | ((upper & 0xFFFF_0000) << 16)
                end = low2 | ((upper & 0x0000_FFFF) << 32)
                if end >= INTEGER_MARKER:
                    if end == INTEGER_MARKER:
                        self.integers[(kind, event_id)] += start
                    continue
                if end < start:
                    raise ProfileError("event stream: interval ends before it starts")
                label = label_of(event_id)
                row = labels.get(label)
                if row is None:
                    row = labels[label] = [0, 0, 0]
                thread_state = stacks.get(thread)
                if thread_state is None:
                    thread_state = stacks[thread] = ([], collections.Counter())
                stack, open_labels = thread_state
                while stack and stack[-1][0] > start:
                    open_labels[stack.pop()[1]] -= 1
                duration = end - start
                row[0] += duration
                row[2] += 1
                if not open_labels[label]:
                    row[1] += duration
                id_row = None
                enclosed = bool(stack) and stack[-1][6]
                if (all_ids or label in detail_labels) and (enclosed or not within):
                    id_row = ids.get(event_id)
                    if id_row is None:
                        id_row = ids[event_id] = [0, 0]
                    id_row[0] += duration
                    id_row[1] += 1
                caller_row = None
                if callers:
                    watched = callers.get(label)
                    if watched is not None:
                        context = self._context(stack)
                        caller_row = watched.get(context)
                        if caller_row is None:
                            caller_row = watched[context] = [0, 0]
                        caller_row[0] += duration
                        caller_row[1] += 1
                if stack:
                    outer = stack[-1]
                    outer[2][0] -= duration
                    if outer[3] is not None:
                        outer[3][0] -= duration
                    if outer[4] is not None:
                        outer[4][0] -= duration
                else:
                    if end > self.last_end:
                        self.last_end = end
                    if self.first_start is None or start < self.first_start:
                        self.first_start = start
                stack.append((start, label, row, id_row, caller_row, event_id, enclosed or event_id in within_ids))
                open_labels[label] += 1
                self.events += 1

    @property
    def wall_ns(self):
        return self.last_end - self.first_start if self.events else 0


GENERIC_ARGS = re.compile(r"<[^<>]*>")
# How many enclosing labels a `--callers` chain keeps.
CHAIN_DEPTH = 6
# How many of a query's keys `--items` decodes and keeps.
ITEM_ROWS = 500


def definition_path(item):
    """Return the path a debug-printed id names, without the crate hash."""
    # A query key is often a debug-printed id: `DefId(0:12 ~ krate[hash]::a::b)`.
    match = re.search(r"~ ([^)]*)\)", item)
    path = match.group(1) if match else item
    return re.sub(r"\[[0-9a-f]{4}\]", "", path)


def names_definition(arg):
    """Say whether a query key is a single definition, not a type or a tuple.

    A key that is a definition is recorded as its path (`krate::a::b`), or
    debug-printed as `DefId(..)`. Any other key is a debug-printed value, which
    has spaces or brackets in it.
    """
    return bool(arg) and (arg.startswith("DefId(") or not re.search(r"[ (<]", arg))


def module_of(item, depth):
    """Reduce a query argument to the module path of the item it names."""
    path = definition_path(item)
    previous = None
    while previous != path:
        previous, path = path, GENERIC_ARGS.sub("", path)
    segments = [s for s in path.split("::") if s]
    named = []
    for segment in segments:
        if not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", segment):
            break
        named.append(segment)
    # The last named segment is the item itself, not a module.
    modules = named[:-1] if len(named) > 1 else named
    return "::".join(modules[:depth]) if modules else "<other>"


def group_callers(contexts):
    """Regroup one label's `Profile.callers` by parent, by chain and by item."""
    grouped = {"parents": {}, "chains": {}, "items": {}}
    for (parent, chain, item), (self_ns, count) in contexts.items():
        for name, key in (("parents", parent), ("chains", chain), ("items", item)):
            if not key:
                continue
            row = grouped[name].setdefault(key, {"self_seconds": 0.0, "count": 0})
            row["self_seconds"] += self_ns / 1e9
            row["count"] += count
    return grouped


OBLIGATION_KEY = re.compile(r"caller_bounds: \[(.*?)\] \}, value: Binder \{ value: (.*?), bound_vars: ", re.S)
OUTLIVES_CLAUSE = re.compile(r"Binder \{ value: OutlivesClause\((.*?)\), bound_vars: \[\] \}")


def describe_key(key):
    """Put the readable part of a query key first.

    The key of a trait obligation is a debug-printed canonical query that
    starts with the where-clauses in scope and reaches the predicate being
    proved hundreds of characters in. Show the predicate, then the clauses.
    Any other key is returned as it is.
    """
    match = OBLIGATION_KEY.search(key)
    if not match:
        return key
    clauses, predicate = match.groups()
    predicate = re.sub(r"^TraitPredicate\((.*), polarity:Positive\)$", r"\1", predicate)
    clauses = OUTLIVES_CLAUSE.sub(lambda m: m.group(1).replace(", ", ": "), clauses)
    return f"{predicate} where [{clauses}]"


def summarize(path, items_for=(), module_depth=0, callers_of=(), within=""):
    profile = Profile(
        path, detail_labels=items_for, all_ids=bool(module_depth), callers_of=callers_of, within=within
    )
    strings = profile.strings
    by_item = {label: {} for label in items_for}
    by_module = collections.defaultdict(lambda: collections.defaultdict(int))
    for event_id, (self_ns, count) in profile.ids.items():
        label = profile.label(event_id)
        if label in by_item:
            by_item[label][event_id] = (self_ns, count)
        if module_depth:
            arg = profile.argument(event_id, limit=LABEL_LIMIT)
            if arg:
                by_module[module_of(arg, module_depth)][label] += self_ns
    items = {}
    for label, rows in by_item.items():
        # Only the costliest keys are decoded: there can be millions.
        ranked = sorted(rows.items(), key=lambda kv: -kv[1][0])[:ITEM_ROWS]
        # Two keys can read the same once the unreadable part is left out.
        merged = collections.defaultdict(lambda: [0, 0])
        for event_id, (self_ns, count) in ranked:
            row = merged[describe_key(profile.argument(event_id))]
            row[0] += self_ns
            row[1] += count
        merged.pop("", None)
        items[label] = [
            {"item": item, "self_seconds": self_ns / 1e9, "count": count}
            for item, (self_ns, count) in sorted(merged.items(), key=lambda kv: -kv[1][0])
        ]
    artifacts = collections.defaultdict(int)
    for (kind, event_id), value in profile.integers.items():
        if strings.get(kind) == "ArtifactSize":
            artifacts[profile.label(event_id)] += value
    return {
        "file": str(path),
        "within": within,
        "metadata": profile.metadata,
        "wall_seconds": profile.wall_ns / 1e9,
        "self_seconds": sum(row[0] for row in profile.labels.values()) / 1e9,
        "events": profile.events,
        "labels": {
            label: {"self_seconds": s / 1e9, "total_seconds": t / 1e9, "count": c}
            for label, (s, t, c) in profile.labels.items()
        },
        "items": items,
        "modules": {
            module: {label: ns / 1e9 for label, ns in labels.items()} for module, labels in by_module.items()
        },
        "callers": {label: group_callers(contexts) for label, contexts in profile.callers.items()},
        "artifact_bytes": dict(artifacts),
    }


def shorten(text, width):
    return text if len(text) <= width else text[: width - 1] + "…"


def render(summary, top, width=150):
    out = []
    total = summary["self_seconds"] or 1e-9
    command = summary["metadata"].get("cmd", "")
    crate = re.search(r"--crate-name[= ](\S+)", command)
    out.append(f"profile: {summary['file']}")
    if crate:
        out.append(f"crate: {crate.group(1)}")
    out.append(
        f"wall {summary['wall_seconds']:.1f}s, summed self time {summary['self_seconds']:.1f}s, "
        f"{summary['events']} events"
    )
    out.append("")
    out.append(f"{'self s':>9} {'%':>6} {'total s':>9} {'count':>10}  activity or query")
    labels = sorted(summary["labels"].items(), key=lambda kv: -kv[1]["self_seconds"])
    for label, row in labels[:top]:
        out.append(
            f"{row['self_seconds']:9.2f} {100 * row['self_seconds'] / total:6.1f} "
            f"{row['total_seconds']:9.2f} {row['count']:10d}  {label}"
        )
    rest = sum(row["self_seconds"] for _, row in labels[top:])
    if rest:
        out.append(f"{rest:9.2f} {100 * rest / total:6.1f} {'':9} {'':10}  ({len(labels) - top} more)")
    for label, entries in summary["items"].items():
        out.append("")
        if not entries:
            out.append(f"{label}: nothing to list. Arguments need a profile taken with events `default,args`.")
            continue
        scope = f" inside queries on `{summary['within']}`" if summary["within"] else ""
        out.append(f"{label}: costliest items{scope}")
        out.append(f"{'self s':>9} {'count':>8}  item")
        for row in entries[:top]:
            out.append(f"{row['self_seconds']:9.3f} {row['count']:8d}  {shorten(row['item'], width)}")
    for label, grouped in summary["callers"].items():
        titles = (
            ("parents", "by the query that called it"),
            ("chains", "by the queries around it, innermost first"),
            ("items", "by the nearest definition those queries ran on"),
        )
        for name, title in titles:
            rows = grouped[name]
            if not rows:
                continue
            out.append("")
            out.append(f"{label} self time {title}")
            out.append(f"{'self s':>9} {'count':>8}  caller")
            ranked = sorted(rows.items(), key=lambda kv: -kv[1]["self_seconds"])
            for key, row in ranked[:top]:
                out.append(f"{row['self_seconds']:9.3f} {row['count']:8d}  {shorten(key, width)}")
    if summary["modules"]:
        out.append("")
        out.append("self time by module (queries that record what they ran on)")
        out.append(f"{'self s':>9}  module: largest queries")
        ranked = sorted(summary["modules"].items(), key=lambda kv: -sum(kv[1].values()))
        for module, queries in ranked[:top]:
            largest = sorted(queries.items(), key=lambda kv: -kv[1])[:4]
            detail = ", ".join(f"{label} {seconds:.1f}" for label, seconds in largest)
            out.append(f"{sum(queries.values()):9.2f}  {shorten(module, 70)}: {detail}")
    if summary["artifact_bytes"]:
        out.append("")
        out.append("artifact sizes")
        for name, size in sorted(summary["artifact_bytes"].items(), key=lambda kv: -kv[1]):
            out.append(f"{size / 1e6:9.1f} MB  {name}")
    return "\n".join(out)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("profile", type=pathlib.Path, help="a .mm_profdata file")
    parser.add_argument("--top", type=int, default=30, help="rows per table (default 30)")
    parser.add_argument(
        "--items", nargs="*", default=[], metavar="LABEL", help="list the costliest arguments of these queries"
    )
    parser.add_argument(
        "--within", default="", metavar="TEXT", help="for --items and --modules, count only work inside a query whose key has TEXT"
    )
    parser.add_argument(
        "--modules", type=int, default=0, metavar="DEPTH", help="add self time up by module path of this depth"
    )
    parser.add_argument(
        "--callers", nargs="*", default=[], metavar="LABEL", help="split these queries' self time by what called them"
    )
    parser.add_argument("--width", type=int, default=150, help="characters shown of an item (default 150)")
    parser.add_argument("--json", action="store_true", help="print the whole summary as JSON")
    args = parser.parse_args(argv)
    try:
        summary = summarize(args.profile, args.items, args.modules, args.callers, args.within)
    except (OSError, ProfileError) as error:
        print(f"summarize_self_profile: {error}", file=sys.stderr)
        return 1
    print(json.dumps(summary, indent=1, sort_keys=True) if args.json else render(summary, args.top, args.width))
    return 0


if __name__ == "__main__":
    sys.exit(main())
