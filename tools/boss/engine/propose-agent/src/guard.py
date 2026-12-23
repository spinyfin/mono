"""Fail-closed PreToolUse policy for workspace-less short propose-agent runs."""
from __future__ import annotations

import json
from pathlib import Path
import shlex
import sys


def contains(root: Path, candidate: Path) -> bool:
    return candidate.resolve().is_relative_to(root.resolve())


def resolve_in_root(root: Path, raw) -> Path | None:
    if not isinstance(raw, str) or not raw.strip():
        return None
    path = Path(raw)
    if not path.is_absolute():
        path = root / path
    return path if contains(root, path) else None


def normalize_leading_boss_bin(command: str, boss_bin: str) -> str:
    stripped = command.lstrip()
    for token in ('"$BOSS_BIN"', "$BOSS_BIN"):
        if stripped == token or (stripped.startswith(token) and stripped[len(token)].isspace()):
            return shlex.quote(boss_bin) + stripped[len(token):]
    return command


def permitted(payload, root: Path) -> bool:
    if not isinstance(payload, dict):
        return False
    config_path = root / "guard.json"
    try:
        config = json.loads(config_path.read_text(encoding="utf-8"))
    except (OSError, ValueError, TypeError):
        return False
    allowed_subcommand = config.get("allowed_subcommand")
    boss_bin = config.get("boss_bin")
    if not isinstance(allowed_subcommand, str) or not allowed_subcommand:
        return False
    if not isinstance(boss_bin, str) or not boss_bin:
        return False

    tool = payload.get("tool_name")
    args = payload.get("tool_input", {})
    if not isinstance(args, dict):
        return False

    scratch = root / "scratch"
    input_file = (root / "input.json").resolve()
    if tool == "Read":
        target = resolve_in_root(root, args.get("file_path"))
        return target is not None and (target.resolve() == input_file or contains(scratch, target))
    if tool in ("Write", "Edit"):
        target = resolve_in_root(root, args.get("file_path"))
        return target is not None and contains(scratch, target)
    if tool != "Bash":
        return False
    if args.get("run_in_background"):
        return False
    raw_command = args.get("command", "")
    if not isinstance(raw_command, str) or any(c in raw_command for c in "`\n\r\\"):
        return False
    command = normalize_leading_boss_bin(raw_command, boss_bin)
    if "$" in command:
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
    if quote is not None:
        return False

    try:
        argv = shlex.split(command)
    except ValueError:
        return False
    if len(argv) < 3:
        return False

    program, rest = argv[0], argv[1:]
    expected_bin = Path(boss_bin).resolve()
    prog_path = Path(program)
    if not prog_path.is_absolute() or prog_path.resolve() != expected_bin:
        return False

    if rest[:2] != ["propose", allowed_subcommand]:
        return False

    tail = rest[2:]
    if any(arg.startswith(("--socket", "--output", "--list", "--redeliver")) for arg in tail):
        return False

    for index, arg in enumerate(tail):
        flag, eq, inline_val = arg.partition("=")
        if flag == "--file" or flag.endswith("-file"):
            value = inline_val if eq else (tail[index + 1] if index + 1 < len(tail) else "")
            target = resolve_in_root(root, value)
            if target is None or not (target.resolve() == input_file or contains(scratch, target)):
                return False

    return True


def main() -> None:
    try:
        allowed = permitted(json.load(sys.stdin), Path(__file__).resolve().parent)
    except (ValueError, TypeError, OSError):
        allowed = False
    print(json.dumps({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "allow" if allowed else "deny",
        "permissionDecisionReason": (
            'Short propose-agent tool policy: use Read on input.json or scratch/*, '
            'Write/Edit on scratch/*, and one simple Bash command starting with "$BOSS_BIN" propose '
            '(never bare boss, &&, pipes, or redirects).'
        ),
    }}))


if __name__ == "__main__":
    main()
