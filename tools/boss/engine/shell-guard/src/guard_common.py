"""Shared fail-closed shell-command parsing helpers for PreToolUse guards."""
from __future__ import annotations

from collections.abc import Callable
import shlex

FORBIDDEN_ALWAYS = "`\n\r\\"
FORBIDDEN_UNQUOTED = ";&|<>*?[]{}~"


def split_simple_command(command: str, *, forbid_dollar: bool = True) -> list[str] | None:
    """Split one simple shell command or return None if it uses forbidden syntax.

    Rejects command substitution, newlines, backslashes, unclosed quotes,
    unquoted shell metacharacters, and unquoted `#` comments.
    """
    if not isinstance(command, str):
        return None
    forbidden = FORBIDDEN_ALWAYS + ("$" if forbid_dollar else "")
    if any(char in command for char in forbidden):
        return None
    quote = None
    for index, char in enumerate(command):
        if quote:
            if char == quote:
                quote = None
        elif char in "\"'":
            quote = char
        elif char in FORBIDDEN_UNQUOTED or (
            char == "#" and (index == 0 or command[index - 1].isspace())
        ):
            return None
    if quote is not None:
        return None
    try:
        argv = shlex.split(command)
    except ValueError:
        return None
    return argv if argv else None


def check_file_flag_args(
    args: list[str],
    is_allowed: Callable[[str], bool],
) -> bool:
    """Verify every `--*-file` (including `--file`) argument passes `is_allowed`."""
    for index, arg in enumerate(args):
        flag, eq, inline_val = arg.partition("=")
        if flag.endswith("-file"):
            value = inline_val if eq else (args[index + 1] if index + 1 < len(args) else "")
            if not is_allowed(value):
                return False
    return True
