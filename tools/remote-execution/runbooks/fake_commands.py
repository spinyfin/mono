"""Test helper that installs fake command-line tools written in Python."""

from __future__ import annotations

from pathlib import Path
import shlex
import sys


def write_fake_command(directory: Path, name: str, body: str, interpreter: str = sys.executable) -> None:
    """Install an executable ``directory/name`` that runs ``body`` as a Python program.

    ``json``, ``os`` and ``sys`` are already imported for ``body``.

    The interpreter is started by a shell launcher, never named in the ``#!`` line.
    Linux keeps only the first 255 bytes of that line, and Bazel's interpreter path
    can be that long. ``#!<251 bytes> -IS`` is cut to ``#!<251 bytes> -``, which
    runs an empty program from stdin and exits 0 with no output.
    """
    program = directory / f"{name}.fake.py"
    program.write_text(f"import json, os, sys\n{body}")
    launcher = directory / name
    launcher.write_text(f'#!/bin/sh\nexec {shlex.quote(interpreter)} -IS {shlex.quote(str(program))} "$@"\n')
    launcher.chmod(0o755)
