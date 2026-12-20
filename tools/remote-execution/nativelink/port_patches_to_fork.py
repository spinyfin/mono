#!/usr/bin/env python3
"""Turn the patch stack in patches/ into commits on the pinned NativeLink release.

    port_patches_to_fork.py --repo <nativelink clone> --inventory-out <file>
        [--verify-only]

The patches, their order and the pinned commit all come from build-worker.sh.
Each patch becomes one commit whose message is the patch's header followed by
the rationale files beside it. Author, committer and dates are fixed, so the
same inputs give the same commit ids on every host.

Before anything is written to a ref, three tree comparisons have to hold:

  1. the tip is the tree that `git apply`-ing every patch in turn produces;
  2. the commit that ends the macOS worker patches is that worker's tree;
  3. the tip differs from the hub's tree only by the worker patches' own lines.

Then the branch v<version>-spinyfin and the annotated tag
v<version>-spinyfin-port are created in --repo. Nothing is pushed, and the
work tree of --repo is not touched. --verify-only stops after the comparisons.

--inventory-out receives SPINYFIN_PATCHES.md, the table of carried changes. It
is not part of the commit stack, which holds exactly what the patches hold.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
from typing import NamedTuple

PATCH_URL_DIR = "tools/remote-execution/nativelink/patches"
UPSTREAM = "https://github.com/TraceMachina/nativelink"
IDENTITY_NAME = "NativeLink patch port"
IDENTITY_EMAIL = "patch-port@spinyfin.invalid"
# Without the retrying capability probe, a worker that starts while the hub is
# restarting sends uncompressed for as long as it runs. That matters once one
# binary serves both roles, so no branch is written until the fix is in.
REPROBE_PATCH = "grpc-wire.patch"
REPROBE_MARKER = "grpc-wire-retry"
UNRECORDED = "not recorded"
CARRIED = "a release carries the change and its tests"

# The ledger's judgement calls, which neither the patches nor build-worker.sh
# hold: why each change is carried, where it stands upstream, and when to drop
# it. A key covers the patch of that name and its numbered-off series
# (zstd-at-rest covers zstd-at-rest-wire). After the port, the fork's
# SPINYFIN_PATCHES.md is edited by hand and this table has no further use.
LEDGER = {
    "rules-rust-objcopy": (
        "Remote macOS builds fail without rust-objcopy among the declared toolchain inputs",
        "Not to be sent upstream: newer rules_rust already has the fix",
        "upstream moves to a rules_rust that has it"),
    "macos-clonefile-executables": (
        "A hardlinked macOS executable can fail to load its @loader_path libraries",
        "Candidate (medium): #3137 is open, with #3138 and #3191",
        "a release stages macOS executables on their own inode"),
    "stale-entry-recovery": (
        "A missing file behind a live store entry fails every action that needs it",
        "Candidate (high), not yet sent",
        "a release clears a stale entry on the variant-copy and relink paths"),
    "local-network-probe": (
        "The release preflight checks macOS local-network access as the signed binary",
        "Fork only",
        "the release preflight no longer needs it"),
    "compressed-upload-restart": (
        "An interrupted compressed upload is otherwise fatal to the client",
        "Open pull request #2891, carried unchanged",
        "a release carries #2891"),
    "duration-histogram-buckets": (
        "Resolve queue and action tails between one and five minutes",
        "Candidate (low), not yet sent", CARRIED),
    "zstd-at-rest": (
        "Store CAS blobs zstd-compressed",
        "Open pull request #2641, plus a local register_health forwarding fix",
        "a release carries #2641 and forwards register_health"),
    "size-partitioning-wire": (
        "Keep compressed frames across the size-partitioned store",
        "Candidate after #2641", CARRIED),
    "compressed-upload-flow-control": (
        "Bounded compressed uploads can starve an HTTP/2 connection",
        "Candidate (high); needs a generic store test first", CARRIED),
    "shard-wire": (
        "Keep compressed frames across shard routing",
        "Candidate after #2641", CARRIED),
    "grpc-wire": (
        "Relay compressed transfers to a remote CAS without recoding",
        "Candidate, in parts: read deadlines now, stream relay after #2641", CARRIED),
    "workload-metrics": (
        "Attribute load to workloads within the metric series limit",
        "Send the duplicate-counter fix upstream; the nl/v1 labels stay in the fork",
        "a release fixes the duplicate counter and the labels are no longer wanted"),
    "cache-events": (
        "Native eviction accounting for the hub dashboard",
        "Fork only for now",
        "a release reports the same events, or the dashboard stops using them"),
    "store-lookups": (
        "Per-store hit, miss and served-byte counts for the hub dashboard",
        "Fork only for now",
        "a release reports the same counts, or the dashboard stops using them"),
    "hub-cpu-default-test": (
        "Regression tests for hub.json5 default cpu_count=1 and OSFamily routing",
        "Fork only (tests mono's hub.json5)",
        "hub.json5 scheduler tests move elsewhere"),
    "fast-filesystem-startup": (
        "Persist EvictingMap index on clean shutdown and move cold directory scans off startup",
        "Candidate (high), not yet sent", CARRIED),
}


class PortError(Exception):
    pass


class Entry(NamedTuple):
    patch: str
    marker: str
    platforms: tuple[str, ...]
    role: str


class Recipe(NamedTuple):
    version: str
    base: str
    entries: tuple[Entry, ...]

    def patches(self, role: str | None = None, platform: str | None = None) -> list[str]:
        """The patch files for a role and platform, each once, in apply order."""
        return list(dict.fromkeys(
            entry.patch for entry in self.entries
            if (role is None or entry.role == role)
            and (platform is None or platform in entry.platforms)
        ))


def load_recipe(source: Path) -> Recipe:
    text = (source / "build-worker.sh").read_text()

    def assignment(name: str) -> str:
        match = re.search(rf'^{name}="([^"]+)"$', text, re.M)
        if not match:
            raise PortError(f"build-worker.sh does not set {name}")
        return match[1]

    block = re.search(r"^PATCHES=\(\n(.*?)^\)$", text, re.M | re.S)
    if not block:
        raise PortError("build-worker.sh has no PATCHES list")
    entries = []
    for line in block[1].splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        match = re.fullmatch(r'"(\S+) (\S+) (\S+) (\S+)"', line)
        if not match:
            raise PortError(f"unreadable PATCHES line: {line}")
        entries.append(Entry(match[1], match[2], tuple(match[3].split(",")), match[4]))
    recipe = Recipe(assignment("NATIVELINK_VERSION"), assignment("NATIVELINK_COMMIT"), tuple(entries))
    unlisted = sorted({path.name for path in (source / "patches").glob("*.patch")} - set(recipe.patches()))
    if unlisted:
        raise PortError(f"patches that build-worker.sh does not apply: {', '.join(unlisted)}")
    return recipe


def patch_header(source: Path, patch: str) -> str:
    text = (source / "patches" / patch).read_text()
    return re.split(r"^diff --git ", text, maxsplit=1, flags=re.M)[0].strip()


def rationale_files(source: Path, patch: str) -> list[Path]:
    """The .md files in patches/ that the header names, or that share its name."""
    directory = source / "patches"
    names = re.findall(r"[\w./-]+\.md\b", patch_header(source, patch))
    names.append(Path(patch).with_suffix(".md").name)
    # A name with a directory in it points outside patches/: a README or a
    # runbook, which stays in this repository.
    return [directory / name for name in dict.fromkeys(names)
            if "/" not in name and (directory / name).is_file()]


def subject_and_body(source: Path, patch: str) -> tuple[str, str]:
    header = patch_header(source, patch)
    first, _, rest = header.partition("\n")
    if first and not first.startswith("Applies to "):
        return first.strip(), rest.strip()
    for path in rationale_files(source, patch):
        title = re.search(r"^# (.+)$", path.read_text(), re.M)
        if title:
            return f"{Path(patch).stem}: {title[1].strip()}", header
    raise PortError(f"{patch} has no subject line and no titled rationale file")


def commit_message(source: Path, patch: str) -> str:
    subject, body = subject_and_body(source, patch)
    parts = [subject, body]
    parts += [f"Rationale ({path.name}):\n\n{path.read_text().strip()}"
              for path in rationale_files(source, patch)]
    parts.append(f"Ported-from: spinyfin/mono {PATCH_URL_DIR}/{patch}")
    return "\n\n".join(part for part in parts if part) + "\n"


class Git:
    """git on one repository, unaffected by the caller's configuration."""

    def __init__(self, repo: Path, scratch: Path):
        self.scratch = scratch
        self.env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
        self.env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
        self.git_dir = self._run(["git", "-C", str(repo), "rev-parse", "--absolute-git-dir"]).decode().strip()

    def _run(self, command: list[str], *, cwd: Path | None = None,
             env: dict[str, str] | None = None, data: bytes | None = None) -> bytes:
        result = subprocess.run(command, cwd=cwd, env=dict(self.env, **(env or {})), input=data,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        if result.returncode:
            raise PortError(f"{' '.join(command)}\n{result.stderr.decode(errors='replace').strip()}")
        return result.stdout

    def __call__(self, *args: str, work_tree: Path | None = None, index: Path | None = None,
                 env: dict[str, str] | None = None, data: bytes | None = None) -> bytes:
        command = ["git", f"--git-dir={self.git_dir}"]
        if work_tree:
            command.append(f"--work-tree={work_tree}")
        # Anything that rewrites bytes on the way in would break the comparisons.
        for setting in ("core.autocrlf=false", "core.safecrlf=false", "apply.whitespace=nowarn",
                        "apply.ignoreWhitespace=no", f"core.attributesFile={os.devnull}"):
            command += ["-c", setting]
        env = dict(env or {})
        if index:
            env["GIT_INDEX_FILE"] = str(index)
        return self._run(command + list(args), cwd=work_tree, env=env, data=data)

    def text(self, *args: str, **kwargs) -> str:
        return self(*args, **kwargs).decode().strip()

    def temp_dir(self) -> Path:
        return Path(tempfile.mkdtemp(dir=self.scratch))


def commit_env(git: Git, base: str) -> dict[str, str]:
    # The release commit's own date: stable, and never before the parent.
    date = git.text("show", "-s", "--format=%cd", "--date=raw", base)
    return {f"GIT_{who}_{field}": value
            for who in ("AUTHOR", "COMMITTER")
            for field, value in (("NAME", IDENTITY_NAME), ("EMAIL", IDENTITY_EMAIL), ("DATE", date))}


def build_stack(git: Git, source: Path, recipe: Recipe, base: str) -> list[str]:
    """One commit per patch on top of base, written to the object store only."""
    work_tree = git.temp_dir()
    index = git.temp_dir() / "index"
    env = commit_env(git, base)
    git("read-tree", base, index=index)
    parent = base
    commits = []
    for patch in recipe.patches():
        git("apply", "--cached", str(source / "patches" / patch), work_tree=work_tree, index=index)
        tree = git.text("write-tree", index=index)
        parent = git.text("commit-tree", tree, "-p", parent, env=env,
                          data=commit_message(source, patch).encode())
        commits.append(parent)
    return commits


def applied_tree(git: Git, source: Path, base: str, patches: list[str]) -> str:
    """The tree build-worker.sh gets: the release checked out, then `git apply`.

    This goes through real files, unlike build_stack, so the two can disagree.
    """
    work_tree = git.temp_dir()
    index = git.temp_dir() / "index"
    git("read-tree", base, index=index)
    git("checkout-index", "--all", "--quiet", "--index", work_tree=work_tree, index=index)
    for patch in patches:
        git("apply", "--index", str(source / "patches" / patch), work_tree=work_tree, index=index)
    return git.text("write-tree", index=index)


def changed_paths(git: Git, old: str, new: str) -> list[str]:
    listing = git("diff-tree", "-r", "--no-renames", "--name-only", "-z", old, new)
    return sorted(name.decode() for name in listing.split(b"\0") if name)


def changed_lines(git: Git, old: str, new: str, path: str) -> list[bytes]:
    """The removed and added lines of one file, without context or positions."""
    diff = git("diff-tree", "-r", "-p", "-U0", "--no-renames", "--no-ext-diff", "--no-textconv",
               old, new, "--", path)
    lines = diff.split(b"\n")
    hunks = next((i for i, line in enumerate(lines) if line.startswith(b"@@")), len(lines))
    return [line for line in lines[hunks:] if line.startswith((b"+", b"-"))]


def verify(git: Git, source: Path, recipe: Recipe, base: str, commits: list[str]) -> None:
    def tree(commit: str) -> str:
        return git.text("rev-parse", f"{commit}^{{tree}}")

    def fail(proof: str, old: str, new: str) -> None:
        paths = ", ".join(changed_paths(git, old, new)) or "none"
        raise PortError(f"{proof}; differing files: {paths}")

    full = applied_tree(git, source, base, recipe.patches())
    tip = tree(commits[-1])
    if tip != full:
        fail("the stack tip is not the tree of all patches", full, tip)

    darwin = recipe.patches("worker", "Darwin")
    worker = applied_tree(git, source, base, darwin)
    checkpoint = tree(commits[len(darwin) - 1])
    if checkpoint != worker:
        fail(f"commit {len(darwin)} is not the macOS worker's tree", worker, checkpoint)

    hub_patches = recipe.patches("hub")
    worker_patches = recipe.patches("worker")
    hub = applied_tree(git, source, base, hub_patches)
    shared = applied_tree(git, source, base, [p for p in worker_patches if p in hub_patches])
    workers = applied_tree(git, source, base, worker_patches)
    expected = changed_paths(git, shared, workers)
    actual = changed_paths(git, hub, tip)
    if actual != expected:
        raise PortError("the tip and the hub's tree differ in other files than the worker patches "
                        f"touch: {', '.join(sorted(set(actual) ^ set(expected)))}")
    for path in expected:
        if changed_lines(git, hub, tip, path) != changed_lines(git, shared, workers, path):
            raise PortError(f"{path} differs from the hub's tree by more than the worker patches' change")


def ledger_entry(patch: str) -> tuple[str, str, str] | None:
    stem = Path(patch).stem
    return next((row for key, row in LEDGER.items()
                 if stem == key or stem.startswith(f"{key}-")), None)


def inventory(git: Git, source: Path, recipe: Recipe, base: str, commits: list[str]) -> str:
    def cell(value: str) -> str:
        return value.replace("|", "\\|")

    def linked(value: str) -> str:
        # /issues/N redirects to the pull request when N is one.
        return re.sub(r"#(\d+)", rf"[#\1]({UPSTREAM}/issues/\1)", value)

    lines = [
        "# Changes carried above upstream NativeLink",
        "",
        f"Base: [v{recipe.version}]({UPSTREAM}/tree/{base}) (`{base}`). "
        f"`git log {base[:12]}..HEAD` shows each change with its full rationale.",
        "",
        "| Change | Area | Introducing commit | Why carried | Upstream issue / PR "
        "| Drop condition on upstream upgrade |",
        "| --- | --- | --- | --- | --- | --- |",
    ]
    for patch, commit in zip(recipe.patches(), commits):
        parent = git.text("rev-parse", f"{commit}^")
        areas = sorted({path.split("/", 1)[0] if "/" in path else "(root)"
                        for path in changed_paths(git, parent, commit)})
        why, upstream, drop = ledger_entry(patch) or (
            subject_and_body(source, patch)[0], UNRECORDED, UNRECORDED)
        row = (Path(patch).stem, ", ".join(areas), f"`{commit[:12]}`", why, linked(upstream), drop)
        lines.append("| " + " | ".join(cell(value) for value in row) + " |")
    return "\n".join(lines) + "\n"


def require_ready(recipe: Recipe) -> None:
    """What has to be true before a branch worth pushing is written."""
    unrecorded = [patch for patch in recipe.patches() if not ledger_entry(patch)]
    if unrecorded:
        raise PortError(f"add a LEDGER entry for: {', '.join(unrecorded)}")
    for entry in recipe.entries:
        if entry.patch == REPROBE_PATCH and not entry.marker.startswith(REPROBE_MARKER):
            raise PortError(
                f"{REPROBE_PATCH} is marked '{entry.marker}', so it does not retry the capability probe "
                "yet. Merge https://github.com/spinyfin/mono/pull/4932 and run this again, or use "
                "--verify-only.")


def ref_commit(git: Git, ref: str) -> str | None:
    found = git.text("for-each-ref", "--format=%(objectname) %(*objectname)", ref).split()
    return found[-1] if found else None


def publish(git: Git, version: str, base: str, tip: str) -> tuple[str, str]:
    """Create the branch and tag locally. Never moves a ref past other work."""
    branch = f"v{version}-spinyfin"
    tag = f"{branch}-port"
    current_branch = ref_commit(git, f"refs/heads/{branch}")
    current_tag = ref_commit(git, f"refs/tags/{tag}")
    # The branch may already exist at the release, as the fork's default branch.
    if current_branch not in (None, base, tip):
        raise PortError(f"branch {branch} is at {current_branch}, which is neither the release nor this stack")
    if current_tag not in (None, tip):
        raise PortError(f"tag {tag} already names {current_tag}, not this stack's tip {tip}")
    if current_branch != tip:
        worktrees = git.text("worktree", "list", "--porcelain").splitlines()
        if f"branch refs/heads/{branch}" in worktrees:
            raise PortError(f"{branch} is checked out; run `git checkout --detach` there first")
    if current_tag is None:
        stamp = git.text("show", "-s", "--format=%cd", "--date=raw", base)
        content = (f"object {tip}\ntype commit\ntag {tag}\n"
                   f"tagger {IDENTITY_NAME} <{IDENTITY_EMAIL}> {stamp}\n\n"
                   f"The patch stack on NativeLink {version}, verified tree for tree.\n")
        tag_object = git.text("mktag", data=content.encode())
        git("update-ref", f"refs/tags/{tag}", tag_object, "0" * len(tip))
    if current_branch != tip:
        git("update-ref", f"refs/heads/{branch}", tip, current_branch or "0" * len(tip))
    return branch, tag


def port(repo: Path, source: Path, inventory_out: Path, *,
         base: str | None = None, verify_only: bool = False) -> list[str]:
    recipe = load_recipe(source)
    if not verify_only:
        require_ready(recipe)
    with tempfile.TemporaryDirectory(prefix="nativelink-port.") as scratch:
        git = Git(repo, Path(scratch))
        base = git.text("rev-parse", "--verify", f"{base or recipe.base}^{{commit}}")
        commits = build_stack(git, source, recipe, base)
        verify(git, source, recipe, base, commits)
        inventory_out.write_text(inventory(git, source, recipe, base, commits))
        print(f"{len(commits)} commits on {base}; tip {commits[-1]}; all three tree comparisons hold")
        if not verify_only:
            branch, tag = publish(git, recipe.version, base, commits[-1])
            print(f"Created {branch} and {tag}. To publish them:\n"
                  f"  git -C {repo} push origin {branch} {tag}")
        return commits


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--repo", type=Path, required=True, help="NativeLink clone that has the pinned commit")
    parser.add_argument("--inventory-out", type=Path, required=True, help="where to write SPINYFIN_PATCHES.md")
    parser.add_argument("--source", type=Path, default=Path(__file__).resolve().parent,
                        help="directory holding build-worker.sh and patches/")
    parser.add_argument("--base", help="commit to build on, in place of NATIVELINK_COMMIT")
    parser.add_argument("--verify-only", action="store_true", help="compare trees and write no ref")
    args = parser.parse_args(argv)
    try:
        port(args.repo, args.source.absolute(), args.inventory_out, base=args.base,
             verify_only=args.verify_only)
    except PortError as error:
        print(f"port_patches_to_fork: error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
