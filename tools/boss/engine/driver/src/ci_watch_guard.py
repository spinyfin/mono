#!/usr/bin/env python3
"""CI-watch gate (Claude Code PreToolUse hook on the Bash tool).

Armed only for workers treated by the `ci_watch_guard` token experiment. The
engine watches CI for a worker's PR and wakes the worker if a check fails, so
a worker that sits in `gh pr checks --watch` or `gh run watch` burns turns,
and holds its session open, for nothing. This hook refuses those two commands
and points at the rule.

CI-remediation workers are never armed with this hook: their brief instructs
`gh pr checks --watch`, so the engine leaves the hook out of their settings.

The PreToolUse payload arrives as JSON on stdin; a decision JSON is written to
stdout. Unlike the Boss safety guards this one fails OPEN: an unparseable
payload or an unexpected tool is approved. It is an efficiency nudge, not a
boundary.
"""
import json
import os
import re
import shlex
import sys

ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
DELIMS = {"&&", "||", ";", "|", "&", "(", ")", "{", "}", "!"}

# Words that run the next command; the watch command follows them.
WRAPPERS = {"env", "command", "builtin", "exec", "nohup", "time", "sudo", "nice", "stdbuf"}
SHELLS = {"sh", "bash", "zsh"}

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


def command_groups(command):
    try:
        lexer = shlex.shlex(command, posix=True, punctuation_chars=";&|(){}")
        lexer.whitespace_split = True
        tokens = list(lexer)
    except Exception:
        tokens = command.split()
    groups = []
    cur = []
    for tok in tokens:
        if tok in DELIMS or (tok and set(tok) <= set(";&|(){}")):
            if cur:
                groups.append(cur)
            cur = []
        else:
            cur.append(tok)
    if cur:
        groups.append(cur)
    return groups


def skip_wrappers(words):
    """Drop leading env assignments and wrapper commands (`env`, `timeout 60`)."""
    i = 0
    while i < len(words):
        word = words[i]
        base = os.path.basename(word)
        if ENV_ASSIGN_RE.match(word):
            i += 1
        elif base in WRAPPERS:
            i += 1
        elif base == "timeout":
            i += 1
            while i < len(words) and words[i].startswith("-"):
                i += 1
            if i < len(words):
                i += 1  # the duration
        else:
            break
    return words[i:]


def watch_command(group, depth=0):
    """The offending command text when `group` waits on CI, else None."""
    rest = skip_wrappers(group)
    if not rest:
        return None
    prog = os.path.basename(rest[0])
    if prog in SHELLS and depth < MAX_DEPTH:
        for j in range(1, len(rest) - 1):
            flag = rest[j]
            if flag.startswith("-") and not flag.startswith("--") and "c" in flag[1:]:
                for inner in command_groups(rest[j + 1]):
                    found = watch_command(inner, depth + 1)
                    if found:
                        return found
                break
        return None
    if prog != "gh":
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
    for group in command_groups(command):
        found = watch_command(group)
        if found:
            emit("block", REASON.format(cmd=found))
    emit("approve")


if __name__ == "__main__":
    main()
