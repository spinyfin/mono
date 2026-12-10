#!/usr/bin/env python3
"""CI-watch gate (Claude Code PreToolUse hook on the Bash tool).

Armed only for workers treated by the `ci_watch_guard` token experiment. The
engine watches CI for a worker's PR and wakes the worker if a check fails, so
a worker that sits in `gh pr checks --watch` or `gh run watch` burns turns,
and holds its session open, for nothing. This hook refuses those two commands
and points at the rule.

CI-remediation workers, and eligible CI-build runs and runs treated by `ci_as_checkleft`,
are never armed with this hook: their brief instructs `gh pr checks --watch`,
so the engine leaves the hook out of their settings.

The PreToolUse payload arrives as JSON on stdin; a decision JSON is written to
stdout. Unlike the Boss safety guards this one fails OPEN: an unparseable
payload, unsupported shell syntax, or an unexpected tool is approved. It is an
efficiency nudge, not a boundary.
"""
import json
import os
import re
import shlex
import sys

# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT

# `gh` global flags that take a value as a separate token.
GH_VALUE_FLAGS = {"-R", "--repo", "--hostname"}

MAX_DEPTH = 3

REASON = (
    "Refused: `{cmd}` waits on CI inside this session. The engine already watches CI "
    "for your PR and hands the result back to you (see the worker rules: do not "
    "babysit CI with `gh pr checks` or `gh run` loops). Finish your required post-push "
    "steps and complete the run; if a check fails, the engine starts a CI-fix run. "
    "For a one-shot look at the current state, run `gh pr checks` without `--watch`."
)


def emit(decision, reason=None):
    out = {"decision": decision}
    if reason is not None:
        out["reason"] = reason
    sys.stdout.write(json.dumps(out))
    sys.exit(0)


def watch_command(group, depth=0):
    """The offending command text when `group` waits on CI, else None."""
    rest = strip_prefixes(group)
    # flock/script/su -c consume the whole group as a wrapper prefix, so rest
    # is empty even though the -c body is a watch. Nested bodies still need a
    # look in that case.
    if rest:
        found = watch_gh(rest)
        if found:
            return found
    if depth >= MAX_DEPTH:
        return None
    bodies, _reason = shell_nested_bodies(group)
    for body in bodies:
        found = inspect_shell_body(body, depth)
        if found:
            return found
    return None


def watch_gh(rest):
    if os.path.basename(rest[0]) != "gh":
        return None
    args = rest[1:]
    positional = []
    i = 0
    while i < len(args):
        arg = args[i]
        if arg in GH_VALUE_FLAGS:
            i += 2
            continue
        if arg.startswith("-"):
            i += 1
            continue
        positional.append(arg)
        i += 1
        if len(positional) == 2:
            break
    if positional[:2] == ["run", "watch"]:
        return "gh run watch"
    if positional[:2] == ["pr", "checks"]:
        for arg in args:
            if arg == "--watch" or arg.startswith("--watch="):
                return "gh pr checks --watch"
    return None


def inspect_shell_body(body, depth):
    records = command_records(body)
    if any(group.error for group in records):
        return None
    for inner in records:
        if not inner:
            continue
        found = watch_command(inner, depth + 1)
        if found:
            return found
    return None


def main():
    try:
        payload = json.load(sys.stdin)
    except Exception:
        emit("approve")
    if not isinstance(payload, dict):
        emit("approve")
    if (payload.get("tool_name") or "") != "Bash":
        emit("approve")
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        emit("approve")
    command = tool_input.get("command")
    if not isinstance(command, str) or not command.strip():
        emit("approve")
    records = command_records(command)
    if any(group.error for group in records):
        emit("approve")
    for group in records:
        if not group:
            continue
        found = watch_command(group)
        if found:
            emit("block", REASON.format(cmd=found))
    emit("approve")


if __name__ == "__main__":
    main()
