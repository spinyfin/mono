"""Count code lines in a git tree with a pinned scc binary.

Code lines are scc's `Code` field: comments and blanks are dropped. Languages
that are data, prose or config are dropped after counting. Path exclusions
cover lock files, fixtures, recorded transcripts, linguist generated/vendored
files, and per-repository patterns from the config.

`.gitattributes` policy is always today's (the current branch tip), applied to
every historical tree. Path matching does not strip leading dots, and a
pattern with a slash matches that path and everything below it.
"""

from __future__ import annotations

import fnmatch
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile

GIT_TIMEOUT_SEC = 600
SCC_TIMEOUT_SEC = 600

# scc v4.1.0 language names (`scc --languages`). HTML and CSS are counted;
# XML/SVG and other data, prose and config languages are not.
EXCLUDED_LANGUAGES = frozenset({
    "JSON",
    "JSON5",
    "JSONC",
    "JSONL",
    "Jsonnet",
    "YAML",
    "TOML",
    "XML",
    "XML Schema",
    "SVG",
    "Markdown",
    "MDX",
    "ReStructuredText",
    "AsciiDoc",
    "Textile",
    "Plain Text",
    "CSV",
    "License",
    "ignore",
    "gitignore",
    "Docker ignore",
    "INI",
    "Properties File",
    "HCL",
    "Terraform",
    "Jupyter",
    "GraphQL",
    "Patch",
    "Systemd",
    "Avro",
    "Document Type Definition",
    "Rich Text Format",
    "CloudFormation (JSON)",
    "CloudFormation (YAML)",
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


def _run(args, *, input=None, timeout=GIT_TIMEOUT_SEC):
    return subprocess.run(
        args,
        check=True,
        input=input,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )


def _normalize_rel(rel_posix):
    rel = rel_posix.replace("\\", "/")
    while rel.startswith("./"):
        rel = rel[2:]
    return rel


def path_excluded(rel_posix, patterns):
    """True when rel_posix (from the repo root, posix slashes) matches a pattern.

    A leading `./` prefix is stripped; leading dots on path components are kept
    so `.github/x.py` matches `.github`. A pattern that contains a slash matches
    that path and every file below it (`vendor/`, `tools/generated`).
    """
    rel = _normalize_rel(rel_posix)
    name = rel.rsplit("/", 1)[-1]
    parts = rel.split("/")
    for pattern in patterns:
        if not pattern:
            continue
        pattern = pattern.replace("\\", "/")
        if fnmatch.fnmatch(rel, pattern) or fnmatch.fnmatch(name, pattern):
            return True
        if pattern.endswith("/"):
            prefix = pattern.rstrip("/")
            if prefix and (rel == prefix or rel.startswith(prefix + "/")):
                return True
            continue
        if "/" in pattern:
            if rel == pattern or rel.startswith(pattern + "/"):
                return True
            continue
        token = pattern.rstrip("/")
        if token and token in parts:
            return True
    return False


def linguist_excluded_paths(git_dir, tree_commit, policy_commit):
    """Relative paths matching today's linguist-generated / linguist-vendored policy.

    `tree_commit` supplies the historical paths; `policy_commit` supplies the
    `.gitattributes` (and other attribute files) used to classify them.
    """
    listed = _run(
        ["git", "--git-dir", str(git_dir), "ls-tree", "-r", "--name-only", "-z", tree_commit],
    )
    paths = [p for p in listed.stdout.split(b"\0") if p]
    if not paths:
        return set()
    checked = _run(
        [
            "git",
            "--git-dir",
            str(git_dir),
            "check-attr",
            "--source",
            policy_commit,
            "linguist-generated",
            "linguist-vendored",
            "-z",
            "--stdin",
        ],
        input=b"\0".join(paths) + b"\0",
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
    archive = _run(
        ["git", "--git-dir", str(git_dir), "archive", "--format=tar", commit],
    )
    with tarfile.open(fileobj=io.BytesIO(archive.stdout), mode="r:") as tar:
        tar.extractall(dest)


def _iter_files(root):
    for dirpath, dirnames, filenames in os.walk(root):
        dirnames[:] = [d for d in dirnames if d not in {".git"}]
        for name in filenames:
            yield Path(dirpath) / name


def apply_exclusions(tree, git_dir, commit, extra_patterns, policy_commit=None):
    """Remove excluded files from an exported tree. Returns removed relative paths."""
    policy_commit = policy_commit or commit
    patterns = tuple(DEFAULT_PATH_EXCLUDES) + tuple(extra_patterns or ())
    linguist = linguist_excluded_paths(git_dir, commit, policy_commit)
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


def with_zero_languages(current, previous):
    """Keep previously observed languages at 0 when they have no code this snapshot."""
    merged = {name: 0 for name in (previous or {})}
    merged.update(current or {})
    return merged


def run_scc(scc_bin, tree):
    result = _run(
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
        timeout=SCC_TIMEOUT_SEC,
    )
    return parse_scc(result.stdout.decode())


def gitattributes_digest(git_dir, commit):
    """SHA-256 of the path and blob id of every .gitattributes file in commit."""
    listed = _run(
        ["git", "--git-dir", str(git_dir), "ls-tree", "-r", "-z", commit],
    )
    entries = []
    for raw in listed.stdout.split(b"\0"):
        if not raw:
            continue
        meta, _, path_bytes = raw.partition(b"\t")
        path = path_bytes.decode()
        if path == ".gitattributes" or path.endswith("/.gitattributes"):
            parts = meta.decode().split()
            oid = parts[2] if len(parts) >= 3 else ""
            entries.append((path, oid))
    entries.sort()
    payload = json.dumps(entries, separators=(",", ":")).encode()
    return hashlib.sha256(payload).hexdigest()


def scc_version(scc_bin):
    result = _run([str(scc_bin), "--version"], timeout=30)
    return result.stdout.decode().strip()


def counting_policy(git_dir, policy_commit, extra_excludes, scc_bin):
    """Stable id of the counting rules applied to every historical day."""
    payload = {
        "excluded_languages": sorted(EXCLUDED_LANGUAGES),
        "exclude": list(extra_excludes or ()),
        "gitattributes_sha256": gitattributes_digest(git_dir, policy_commit),
        "path_excludes": list(DEFAULT_PATH_EXCLUDES),
        "scc_version": scc_version(scc_bin),
    }
    blob = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(blob).hexdigest()


def count_commit(git_dir, commit, scc_bin, extra_excludes=(), policy_commit=None):
    """Export commit, apply today's exclusions, return {language: code_lines}."""
    policy_commit = policy_commit or commit
    with tempfile.TemporaryDirectory(prefix="repo-metrics-tree-") as tmp:
        tree = Path(tmp)
        export_commit(git_dir, commit, tree)
        apply_exclusions(tree, git_dir, commit, extra_excludes, policy_commit=policy_commit)
        return run_scc(scc_bin, tree)
