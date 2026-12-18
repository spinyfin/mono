"""Fail-closed tool policy for the engine-owned background session."""
import json
import os
from pathlib import Path
import shlex
import shutil
import sys


def contains(root, value):
    path = Path(value)
    return path.is_absolute() and path.resolve().is_relative_to(root.resolve())


def permitted(payload, root):
    if not isinstance(payload, dict):
        return False
    tool = payload.get("tool_name")
    args = payload.get("tool_input", {})
    if not isinstance(args, dict):
        return False
    readable = lambda value: isinstance(value, str) and (
        contains(root, value) or (Path(value).is_absolute() and Path(value).resolve() in {
            root.parent / "engine.log", root.parent / "engine-audit.log"
        })
    )
    if tool == "Read":
        return readable(args.get("file_path"))
    if tool in ("Write", "Edit"):
        path = args.get("file_path")
        return isinstance(path, str) and contains(root / "scratch", path)
    # Search tools can follow links below an allowed directory; require a
    # regular file and disable arbitrary recursive/glob expansion.
    if tool == "Grep":
        path = args.get("path")
        return readable(path) and Path(path).is_file()
    if tool != "Bash":
        return False
    if args.get("run_in_background"):
        return False
    command = args.get("command", "")
    if not isinstance(command, str) or any(c in command for c in "$`\n\r\\"):
        return False
    quote = None
    for index, char in enumerate(command):
        if quote:
            if char == quote:
                quote = None
        elif char in "\"'":
            quote = char
        elif char in ";&|<>*?[]{}~" or (char == "#" and (index == 0 or command[index - 1].isspace())):
            return False
    argv = shlex.split(command)
    if not argv:
        return False
    program, rest = argv[0], argv[1:]
    name = os.path.basename(program)
    # A scratch executable named boss must never inherit the CLI allowlist.
    resolved = shutil.which(name)
    if program != name and (resolved is None or Path(program).resolve() != Path(resolved).resolve()):
        return False
    if name == "boss":
        # RPC confinement enforces active-event causality and scope. Deny local
        # shell/file helpers and connection overrides before reaching the CLI.
        for index, arg in enumerate(rest):
            if arg.split("=", 1)[0].endswith("-file"):
                value = arg.split("=", 1)[1] if "=" in arg else (rest[index + 1] if index + 1 < len(rest) else "")
                if not readable(value):
                    return False
        if rest[:3] == ["gatekeeper", "notes", "write"] and (len(rest) < 4 or not readable(rest[3])):
            return False
        if rest[:2] == ["gatekeeper", "request-escalation"]:
            value_flags = {"--note", "--note-file"}
            bool_flags = {"--json", "--no-retry", "--help"}
            tail = rest[2:]
            seen_flags = set()
            positionals = []
            index = 0
            while index < len(tail):
                arg = tail[index]
                if arg == "--":
                    return False
                if arg.startswith("-"):
                    flag, has_eq, value = arg.partition("=")
                    if flag in bool_flags:
                        if has_eq:
                            return False
                        seen_flags.add(flag)
                        index += 1
                    elif flag in value_flags:
                        if flag in seen_flags:
                            return False
                        if has_eq:
                            if not value:
                                return False
                            index += 1
                        else:
                            if index + 1 >= len(tail):
                                return False
                            index += 2
                        seen_flags.add(flag)
                    else:
                        return False
                else:
                    positionals.append(arg)
                    index += 1
            if "--help" in seen_flags:
                return True
            has_note = "--note" in seen_flags
            has_note_file = "--note-file" in seen_flags
            return len(positionals) == 1 and (has_note != has_note_file)
        verbs = {
            "task": {"show", "list", "by-pr", "by-exec", "executions", "create", "update",
                     "create-revision", "depend", "move", "park", "unpark", "comment", "bind-pr"},
            "chore": {"show", "list", "create", "update", "depend", "move", "park", "unpark", "comment",
                      "bind-pr"},
            "project": {"show", "list", "deps", "plan-runs"},
            "product": {"show", "list"},
            "gatekeeper": {"show", "resolve", "digest", "notes", "followup", "bug", "pr-content"},
            "coordinator": {"conversation"},
            "guidance": {"show"}, "handoff": {"show"},
            "pr": {"status", "body"}, "report": {"stuck", "findings"},
            "cost": {"rows", "show", "top"},
        }
        return (len(rest) >= 2 and rest[1] in verbs.get(rest[0], set())
                and not any(arg.startswith(("--socket", "--output", "--redeliver")) for arg in rest))
    if name == "bossctl":
        if any(arg.startswith(("--socket", "--force", "--state-root")) for arg in rest):
            return False
        if rest in (["health"], ["status"], ["health", "--json"], ["status", "--json"]):
            return True
        positional = [arg for arg in rest if not arg.startswith("-")]
        if positional[:1] == ["conditions"]:
            allowed_flags = {"--json", "--no-retry", "--help"}
            flags = [arg for arg in rest if arg.startswith("-")]
            positional = [arg for arg in rest if not arg.startswith("-")]
            return positional == ["conditions"] and all(flag in allowed_flags for flag in flags)
        if rest and rest[0] == "probe":
            allowed_flags = {"--urgent", "--no-interrupt", "--json", "--no-retry", "--help"}
            flags = [arg for arg in rest[1:] if arg.startswith("-")]
            positional = [arg for arg in rest[1:] if not arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and (len(positional) == 2 or "--help" in flags)
        if rest[:2] == ["agents", "stop"]:
            allowed_flags = {"--json", "--no-retry", "--help"}
            flags = [arg for arg in rest[2:] if arg.startswith("-")]
            positional = [arg for arg in rest[2:] if not arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and (len(positional) == 1 or "--help" in flags)
        if rest[:2] == ["work", "start"]:
            allowed_flags = {"--priority", "--preferred-workspace-id", "--host", "--json", "--no-retry", "--help"}
            flags = [arg.split("=", 1)[0] for arg in rest[2:] if arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and len(rest) >= 3
        if rest[:2] == ["work", "cancel"]:
            allowed_flags = {"--json", "--no-retry", "--help"}
            flags = [arg for arg in rest[2:] if arg.startswith("-")]
            positional = [arg for arg in rest[2:] if not arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and (len(positional) == 1 or "--help" in flags)
        if rest[:2] == ["executions", "cancel"]:
            allowed_flags = {"--work-item", "--reason", "--json", "--no-retry", "--help"}
            flags = [arg.split("=", 1)[0] for arg in rest[2:] if arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and len(rest) >= 3
        if rest[:2] == ["ci", "log"]:
            allowed_flags = {"--pr", "--job", "--json", "--no-retry", "--help"}
            flags = [arg.split("=", 1)[0] for arg in rest[2:] if arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and ("--help" in flags or "--pr" in flags)
        if rest[:2] == ["ci", "retry"]:
            allowed_flags = {"--pr", "--job", "--reason", "--json", "--no-retry", "--help"}
            flags = [arg.split("=", 1)[0] for arg in rest[2:] if arg.startswith("-")]
            return all(flag in allowed_flags for flag in flags) and (
                "--help" in flags or {"--pr", "--reason"}.issubset(flags)
            )
        return False
    if name == "cube":
        return rest in (["workspace", "summary"], ["workspace", "summary", "--json"])
    if name == "gh":
        if len(rest) < 2:
            return False
        if rest[0] == "api":
            # Explicit GET only; fields imply POST, input/template flags can
            # read files or execute helpers, and alternate hosts leak tokens.
            return len(rest) == 2 and rest[1].startswith(("repos/", "/repos/"))
        allowed = {"pr": {"view", "list", "checks", "diff"}, "issue": {"view", "list"}}
        if rest[1] not in allowed.get(rest[0], set()):
            return False
        return not any(arg.startswith(("--web", "-w", "--template", "-t", "--hostname")) for arg in rest[2:])
    if name in ("cat", "head", "tail", "wc", "ls"):
        # No flags: avoid follow loops, output targets, or option confusion.
        return bool(rest) and all(readable(path) for path in rest)
    if name == "sqlite3" and len(rest) == 3 and rest[0] == "-readonly":
        source = Path(rest[1])
        backup = shlex.split(rest[2])
        return (source.is_absolute() and source.resolve() == (root.parent / "state.db").resolve()
                and len(backup) == 2 and backup[0] == ".backup"
                and contains(root / "scratch", backup[1]))
    return False


def main():
    try:
        allowed = permitted(json.load(sys.stdin), Path(__file__).resolve().parent)
    except (ValueError, TypeError, OSError):
        allowed = False
    print(json.dumps({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow" if allowed else "deny",
        "permissionDecisionReason": "Background coordinator command/path policy",
    }}))


if __name__ == "__main__":
    main()
