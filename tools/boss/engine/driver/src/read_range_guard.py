#!/usr/bin/env python3
"""Ranged-read gate (Claude Code PreToolUse hook on the Read tool).

Armed only for workers treated by the `ranged_reads` token experiment. A
whole-file `Read` of a long text file puts every line in the transcript, and
the transcript is re-read on every later turn. This hook refuses a `Read` of
a file longer than MAX_UNRANGED_LINES lines unless the call carries BOTH an
`offset` and a `limit`, and tells the worker to locate the lines it needs with
a line-numbered search first.

The PreToolUse payload arrives as JSON on stdin; a decision JSON is written to
stdout. Unlike the Boss safety guards this one fails OPEN: an unparseable
payload, an unexpected tool, a missing or unreadable file, or a binary file is
approved. It is an efficiency nudge, not a boundary.
"""
import json
import os
import sys

# A file this long or shorter is read whole without complaint.
MAX_UNRANGED_LINES = 350

# Bytes sniffed for a NUL to tell binary files (images, PDFs, archives) from
# text. The Read tool renders those specially; line counts mean nothing there.
BINARY_SNIFF_BYTES = 8192

CHUNK_BYTES = 1 << 20


def emit(decision, reason=None):
    out = {"decision": decision}
    if reason is not None:
        out["reason"] = reason
    sys.stdout.write(json.dumps(out))
    sys.exit(0)


def count_lines(path):
    """Number of lines in the text file at `path`, or None when it is binary
    or cannot be read.

    Stops once the count is already over MAX_UNRANGED_LINES: only 'more than
    the cap' matters, so a multi-GB log is not scanned in full.
    """
    lines = 0
    last = b"\n"
    try:
        with open(path, "rb") as handle:
            first = True
            while True:
                chunk = handle.read(CHUNK_BYTES)
                if not chunk:
                    break
                if first and b"\0" in chunk[:BINARY_SNIFF_BYTES]:
                    return None
                first = False
                lines += chunk.count(b"\n")
                last = chunk[-1:]
                if lines > MAX_UNRANGED_LINES:
                    return lines
    except OSError:
        return None
    if last != b"\n":
        lines += 1
    return lines


def has_value(value):
    return value is not None and value != ""


def main():
    try:
        payload = json.load(sys.stdin)
    except Exception:
        emit("approve")
    if not isinstance(payload, dict):
        emit("approve")
    if (payload.get("tool_name") or "") != "Read":
        emit("approve")
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        emit("approve")
    path = tool_input.get("file_path")
    if not isinstance(path, str) or not path:
        emit("approve")
    if has_value(tool_input.get("offset")) and has_value(tool_input.get("limit")):
        emit("approve")
    if has_value(tool_input.get("pages")):
        emit("approve")

    if not os.path.isabs(path):
        cwd = payload.get("cwd")
        base = cwd if isinstance(cwd, str) and cwd else os.getcwd()
        path = os.path.join(base, path)
    if not os.path.isfile(path):
        emit("approve")
    ext = os.path.splitext(path)[1].lower()
    if ext in (".pdf", ".ipynb"):
        emit("approve")
    lines = count_lines(path)
    if lines is None or lines <= MAX_UNRANGED_LINES:
        emit("approve")

    emit(
        "block",
        "Read refused: {path} has {lines} lines (more than {max}) and this Read has no "
        "`offset` and `limit`. Reading a long file whole puts every line in the transcript "
        "and it is re-read on every later turn. Locate the lines you need with a "
        "line-numbered search first (for example `rg -n '<pattern>' {path}`), then Read "
        "again with both `offset` (first line) and `limit` (number of lines), for example "
        "offset=120 limit=80.".format(path=path, lines=lines, max=MAX_UNRANGED_LINES),
    )


if __name__ == "__main__":
    main()
