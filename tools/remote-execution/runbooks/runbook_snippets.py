"""Test helpers that extract runnable snippets from a runbook."""

from __future__ import annotations

from collections.abc import Iterable
import re

import serve

# Inside a single-quoted `ssh host '...'` argument the delimiter is written
# <<'\''PY'\''; every '\'' in such a body reaches the host as a plain quote.
_HEREDOC_PY_RE = re.compile(
    r"<<(?P<quote>'(?:\\'')?)PY(?P=quote)\n(?P<body>.*?)\n[ \t]*PY(?:\"|'|\s|$)",
    re.DOTALL,
)


def step_code_texts(step: serve.Step) -> list[str]:
    return [block.text for block in step.body if isinstance(block, serve.Code)]


def extract_python_heredocs(step: serve.Step) -> list[str]:
    return python_heredocs(step_code_texts(step))


def python_heredocs(codes: Iterable[str]) -> list[str]:
    """Return each ``<<'PY'`` body in ``codes``, without its Markdown indentation."""
    snippets: list[str] = []
    for code in codes:
        for match in _HEREDOC_PY_RE.finditer(code):
            body = match.group("body")
            if match.group("quote") != "'":
                body = body.replace("'\\''", "'")
            lines = body.splitlines()
            non_empty = [line for line in lines if line.strip()]
            indent = min((len(line) - len(line.lstrip(" "))) for line in non_empty) if non_empty else 0
            snippets.append("\n".join(line[indent:] if line.strip() else "" for line in lines) + "\n")
    return snippets
