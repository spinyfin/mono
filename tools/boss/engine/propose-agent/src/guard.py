"""Fail-closed PreToolUse policy for workspace-less short propose-agent runs."""
from __future__ import annotations

import json
from pathlib import Path
import shlex
import sys

if "__file__" in globals():
    _guard_dir = str(Path(__file__).resolve().parent)
    if _guard_dir not in sys.path:
        sys.path.insert(0, _guard_dir)
from guard_common import check_file_flag_args, split_simple_command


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
    if not isinstance(raw_command, str):
        return False
    command = normalize_leading_boss_bin(raw_command, boss_bin)
    argv = split_simple_command(command)
    if argv is None or len(argv) < 3:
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

    def allowed_file_arg(value: str) -> bool:
        target = resolve_in_root(root, value)
        return target is not None and (target.resolve() == input_file or contains(scratch, target))

    if not check_file_flag_args(tail, allowed_file_arg):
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
