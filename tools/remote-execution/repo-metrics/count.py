"""Count code lines in a git tree with a pinned scc binary.

Code lines are scc's `Code` field: comments and blanks are dropped. Languages
that are data, prose or config are dropped after counting. Path exclusions
cover lock files, fixtures, recorded transcripts, linguist generated/vendored
files, and per-repository patterns from the config.
"""

from __future__ import annotations

import fnmatch
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile

# scc language names. HTML and CSS are counted; XML/SVG are not.
EXCLUDED_LANGUAGES = frozenset({
    "JSON",
    "JSON5",
    "JSONC",
    "JSONL",
    "Jsonnet",
    "YAML",
    "TOML",
    "XML",
    "SVG",
    "Markdown",
    "ReStructuredText",
    "AsciiDoc",
    "Text",
    "Plain Text",
    "CSV",
    "TSV",
    "License",
    "Ignore",
    "Git Ignore",
    "INI",
    "Properties",
    "HCL",
    "Jupyter Notebooks",
    "GraphQL",
})

# Basename (any directory) or fnmatch against the posix path from the repo root.
DEFAULT_PATH_EXCLUDES = (
    "*.lock",
    "Cargo.lock",
    "MODULE.bazel.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "pnpm-lock.yml",
    "poetry.lock",
    "uv.lock",
    "Gemfile.lock",
    "composer.lock",
    "Pipfile.lock",
    "bun.lock",
    "bun.lockb",
    "flake.lock",
    "go.sum",
    "testdata",
    "fixtures",
    "__snapshots__",
    "*.snap",
    "transcripts",
    "*.transcript",
    "recorded",
)


def path_excluded(rel_posix, patterns):
    """True when rel_posix (from the repo root, posix slashes) matches a pattern."""
    rel = rel_posix.lstrip("./")
    name = rel.rsplit("/", 1)[-1]
    parts = rel.split("/")
    for pattern in patterns:
        if not pattern:
            continue
        if fnmatch.fnmatch(rel, pattern) or fnmatch.fnmatch(name, pattern):
            return True
        if "/" not in pattern.rstrip("*"):
            token = pattern.rstrip("/")
            if token in parts:
                return True
    return False


def linguist_excluded_paths(git_dir, commit):
    """Relative paths marked linguist-generated or linguist-vendored at commit."""
    listed = subprocess.run(
        ["git", "--git-dir", str(git_dir), "ls-tree", "-r", "--name-only", "-z", commit],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    paths = [p for p in listed.stdout.split(b"\0") if p]
    if not paths:
        return set()
    checked = subprocess.run(
        [
            "git",
            "--git-dir",
            str(git_dir),
            "check-attr",
            "--source",
            commit,
            "linguist-generated",
            "linguist-vendored",
            "-z",
            "--stdin",
        ],
        check=True,
        input=b"\0".join(paths) + b"\0",
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    excluded = set()
    # -z: path\\0attr\\0value\\0 ...
    parts = checked.stdout.split(b"\0")
    i = 0
    while i + 2 < len(parts):
        path, attr, value = parts[i].decode(), parts[i + 1].decode(), parts[i + 2].decode()
        i += 3
        if value in {"set", "true"}:
            excluded.add(path)
    return excluded


def export_commit(git_dir, commit, dest):
    """Export the commit's tree into dest (an empty directory)."""
    archive = subprocess.run(
        ["git", "--git-dir", str(git_dir), "archive", "--format=tar", commit],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    with tarfile.open(fileobj=io.BytesIO(archive.stdout), mode="r:") as tar:
        tar.extractall(dest)


def _iter_files(root):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in {".git"}]
        for name in filenames:
            yield Path(dirpath) / name


def apply_exclusions(tree, git_dir, commit, extra_patterns):
    """Remove excluded files from an exported tree. Returns removed relative paths."""
    patterns = tuple(DEFAULT_PATH_EXCLUDES) + tuple(extra_patterns or ())
    linguist = linguist_excluded_paths(git_dir, commit)
    removed = []
    for path in list(_iter_files(tree)):
        rel = path.relative_to(tree).as_posix()
        if rel in linguist or path_excluded(rel, patterns):
            path.unlink()
            removed.append(rel)
    return removed


def parse_scc(payload):
    """Map language name to code lines from scc --format json output."""
    data = json.loads(payload)
    if isinstance(data, dict):
        data = data.get("languages") or data.get("Languages") or []
    counts = {}
    for row in data:
        name = row.get("Name") or row.get("name")
        if not name or name == "SUM":
            continue
        if name in EXCLUDED_LANGUAGES:
            continue
        code = int(row.get("Code") or row.get("code") or 0)
        if code:
            counts[name] = counts.get(name, 0) + code
    return counts


def run_scc(scc_bin, tree):
    result = subprocess.run(
        [
            str(scc_bin),
            "--format",
            "json",
            "--ci",
            "--no-cocomo",
            "--no-complexity",
            "--no-gitignore",
            "--no-ignore",
            str(tree),
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return parse_scc(result.stdout.decode())


def count_commit(git_dir, commit, scc_bin, extra_excludes=()):
    """Export commit, apply exclusions, return {language: code_lines}."""
    with tempfile.TemporaryDirectory(prefix="repo-metrics-tree-") as tmp:
        tree = Path(tmp)
        export_commit(git_dir, commit, tree)
        apply_exclusions(tree, git_dir, commit, extra_excludes)
        return run_scc(scc_bin, tree)
