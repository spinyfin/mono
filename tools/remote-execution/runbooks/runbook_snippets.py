"""Test helpers that read a runbook and extract runnable snippets from it.

The runbook is parsed by the Rust `boss-runbook-format` crate, run as a command
that prints JSON. Nothing here reads Markdown.
"""

from __future__ import annotations

from collections.abc import Iterable
from dataclasses import dataclass
import json
from pathlib import Path
import re
import subprocess

from python.runfiles import runfiles

_PARSER = "_main/tools/boss/runbook-format/boss-runbook-json"

_HEREDOC_PY_RE = re.compile(
    r"<<'PY'\n(.*?)\n[ \t]*PY(?:\"|'|\s|$)",
    re.DOTALL,
)


@dataclass(frozen=True)
class Host:
    name: str
    cls: str
    os: str


@dataclass(frozen=True)
class Step:
    id: str
    hosts: tuple[str, ...]
    """Names of the hosts the step applies to."""
    codes: tuple[str, ...]


@dataclass(frozen=True)
class Runbook:
    hosts: dict[str, Host]
    """In the order the document declares them."""
    steps: tuple[Step, ...]
    codes_outside_steps: tuple[str, ...]

    def step(self, step_id: str) -> Step:
        return next(step for step in self.steps if step.id == step_id)

    def steps_for(self, host: Host) -> list[Step]:
        return [step for step in self.steps if host.name in step.hosts]


def load_runbook(path: Path) -> Runbook:
    parser = runfiles.Create().Rlocation(_PARSER)
    result = subprocess.run([parser, str(path)], capture_output=True, text=True, encoding="utf-8")
    if result.returncode:
        raise ValueError(result.stderr)
    parsed = json.loads(result.stdout)
    front = parsed["front_matter"]
    return Runbook(
        hosts={
            name: Host(name, front["hosts"][name]["class"], front["hosts"][name]["os"])
            for name in front["host_order"]
        },
        steps=tuple(
            Step(step["id"], tuple(step["hosts"]), _texts(step["commands"]))
            for step in parsed["steps"]
        ),
        codes_outside_steps=_texts(parsed["commands_outside_steps"]),
    )


def _texts(commands: list[dict]) -> tuple[str, ...]:
    """Block texts without the newline that ends a block's last line."""
    return tuple(command["text"].removesuffix("\n") for command in commands)


def step_code_texts(step: Step) -> list[str]:
    return list(step.codes)


def extract_python_heredocs(step: Step) -> list[str]:
    return python_heredocs(step_code_texts(step))


def python_heredocs(codes: Iterable[str]) -> list[str]:
    """Return each ``<<'PY'`` body in ``codes``, without its Markdown indentation."""
    snippets: list[str] = []
    for code in codes:
        for match in _HEREDOC_PY_RE.finditer(code):
            lines = match.group(1).splitlines()
            non_empty = [line for line in lines if line.strip()]
            indent = min((len(line) - len(line.lstrip(" "))) for line in non_empty) if non_empty else 0
            snippets.append("\n".join(line[indent:] if line.strip() else "" for line in lines) + "\n")
    return snippets
