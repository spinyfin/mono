"""Port the real patch stack offline, onto the pinned NativeLink archive."""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

import port_patches_to_fork as porter

SOURCE = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"] / "tools/remote-execution/nativelink"
ARCHIVE = Path(sys.argv.pop(1)).resolve()
# `git rev-parse v1.8.6^{tree}` upstream. Matching it means the archive fixture
# is the release itself, so the trees compared here are the ones a clone gives.
RELEASE_TREE = "27f18c21c90dbb5bf2140f39fb68dd28a21eba99"
# What build-worker.sh reads besides the patches when it only prepares sources.
RECIPE_HELPERS = ("hub.json5", "macos-worker-info.plist", "release/macho_uuid.py", "release/macos_metadata.py")
GIT_ENV = dict(
    os.environ, GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull,
    GIT_AUTHOR_NAME="Fixture", GIT_AUTHOR_EMAIL="fixture@example.invalid",
    GIT_COMMITTER_NAME="Fixture", GIT_COMMITTER_EMAIL="fixture@example.invalid",
)


def git(repo, *args, env=None):
    return subprocess.check_output(["git", "-C", str(repo), *args], env=env or GIT_ENV, text=True).strip()


def files(repo, tree):
    """path -> mode and blob id, comparable between repositories."""
    listing = git(repo, "ls-tree", "-r", "-z", "--full-tree", tree)
    return {path: entry for entry, path in (line.split("\t", 1) for line in listing.split("\0") if line)}


def differing(left, right):
    return sorted(path for path in left.keys() | right.keys() if left.get(path) != right.get(path))


def make_release_repo(repo):
    repo.mkdir()
    with tarfile.open(ARCHIVE) as archive:
        for member in archive.getmembers():
            parts = Path(member.name).parts[1:]
            if not parts:
                continue
            destination = repo.joinpath(*parts)
            if ".." in parts or not str(destination.parent.resolve()).startswith(str(repo.resolve())):
                raise AssertionError(f"unsafe archive member: {member.name}")
            destination.parent.mkdir(parents=True, exist_ok=True)
            if member.isdir():
                destination.mkdir(exist_ok=True)
            elif member.isfile():
                with archive.extractfile(member) as src, destination.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                destination.chmod(member.mode & 0o777)
            elif member.issym():
                destination.symlink_to(member.linkname)
            else:
                raise AssertionError(f"unexpected archive member: {member.name}")
    git(repo, "init", "--quiet")
    git(repo, "symbolic-ref", "HEAD", "refs/heads/fixture")
    git(repo, "add", "--force", "--all")
    git(repo, "commit", "--quiet", "-m", "NativeLink release fixture")
    return git(repo, "rev-parse", "HEAD")


def copy_recipe(destination, reprobe=True):
    """build-worker.sh and patches/, with the capability re-probe marked in or out."""
    shutil.copytree(SOURCE / "patches", destination / "patches")
    text = (SOURCE / "build-worker.sh").read_text()
    marker = porter.REPROBE_MARKER if reprobe else "grpc-wire"
    text, count = re.subn(rf'("{re.escape(porter.REPROBE_PATCH)}) \S+', rf"\1 {marker}", text)
    if count != 1:
        raise AssertionError(f"build-worker.sh lists {porter.REPROBE_PATCH} {count} times")
    (destination / "build-worker.sh").write_text(text)
    return destination


class PortPatchesTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        temp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(temp.cleanup)
        cls.root = Path(temp.name)
        cls.repo = cls.root / "nativelink"
        cls.base = make_release_repo(cls.repo)
        cls.source = copy_recipe(cls.root / "recipe")
        cls.recipe = porter.load_recipe(cls.source)
        cls.inventory = cls.root / "SPINYFIN_PATCHES.md"
        cls.commits = porter.port(cls.repo, cls.source, cls.inventory, base=cls.base)
        cls.branch = f"v{cls.recipe.version}-spinyfin"

    def test_fixture_is_the_pinned_release(self):
        self.assertEqual(git(self.repo, "rev-parse", f"{self.base}^{{tree}}"), RELEASE_TREE)

    def test_branch_and_annotated_tag_hold_one_commit_per_patch(self):
        tag = f"{self.branch}-port"
        self.assertEqual(git(self.repo, "rev-parse", self.branch), self.commits[-1])
        self.assertEqual(git(self.repo, "cat-file", "-t", tag), "tag")
        self.assertEqual(git(self.repo, "rev-parse", f"{tag}^{{commit}}"), self.commits[-1])
        history = git(self.repo, "rev-list", "--reverse", f"{self.base}..{self.branch}").split()
        self.assertEqual(history, self.commits)
        self.assertEqual(len(history), len(self.recipe.patches()))
        # The fixture's own work tree and index are left alone.
        self.assertEqual(git(self.repo, "status", "--porcelain"), "")

    def test_commit_messages_and_inventory_carry_the_rationale(self):
        inventory = self.inventory.read_text()
        for patch, commit in zip(self.recipe.patches(), self.commits):
            with self.subTest(patch=patch):
                message = git(self.repo, "show", "-s", "--format=%B", commit)
                header = porter.patch_header(self.source, patch)
                self.assertIn(header.split("\n", 1)[1].strip(), message)
                for rationale in porter.rationale_files(self.source, patch):
                    self.assertIn(rationale.read_text().strip(), message)
                self.assertIn(f"`{commit[:12]}`", inventory)
        self.assertNotIn(porter.UNRECORDED, inventory)
        self.assertNotIn("SPINYFIN_PATCHES.md", files(self.repo, self.commits[-1]))

    def test_running_again_gives_the_same_commits(self):
        again = porter.port(self.repo, self.source, self.root / "again.md", base=self.base)
        self.assertEqual(again, self.commits)

    def test_trees_are_what_build_worker_prepares(self):
        """The tool reimplements the recipe's patching; compare with the recipe itself."""
        script = (self.source / "build-worker.sh").read_text()
        script = re.sub(r"^NATIVELINK_REPOSITORY=.*$", f'NATIVELINK_REPOSITORY="{self.repo.as_uri()}"',
                        script, flags=re.M)
        script = re.sub(r"^NATIVELINK_COMMIT=.*$", f'NATIVELINK_COMMIT="{self.base}"', script, flags=re.M)

        def prepare(role, platform):
            root = self.root / f"{role}-{platform}"
            recipe = root / "recipe"
            shutil.copytree(self.source, recipe)
            (recipe / "build-worker.sh").write_text(script)
            (recipe / "release").mkdir()
            for name in RECIPE_HELPERS:
                shutil.copyfile(SOURCE / name, recipe / name)
            uname = root / "bin/uname"
            uname.parent.mkdir()
            uname.write_text(f"#!/bin/sh\necho {platform}\n")
            uname.chmod(0o755)
            env = dict(GIT_ENV, TMPDIR=str(root), PATH=f"{uname.parent}{os.pathsep}{os.environ['PATH']}")
            # The py_test launcher sets this, and it would stop the recipe's
            # Python helpers importing their siblings. Operators run without it.
            env.pop("PYTHONSAFEPATH", None)
            checkout = root / "checkout"
            result = subprocess.run(
                ["bash", str(recipe / "build-worker.sh"), "--role", role, "--src", str(checkout),
                 "--prepare-only"],
                env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            self.assertEqual(result.returncode, 0, result.stdout)
            git(checkout, "add", "--force", "--all")
            return files(checkout, git(checkout, "write-tree"))

        darwin = self.recipe.patches("worker", "Darwin")
        worker = prepare("worker", "Darwin")
        checkpoint = files(self.repo, self.commits[len(darwin) - 1])
        # BUILD.bazel holds the version stamp the recipe adds after patching.
        self.assertEqual(differing(worker, checkpoint), ["BUILD.bazel"])

        hub = prepare("hub", "Linux")
        worker_only = set()
        for patch in self.recipe.patches("worker"):
            if patch not in self.recipe.patches("hub"):
                commit = self.commits[self.recipe.patches().index(patch)]
                worker_only.update(git(self.repo, "diff-tree", "-r", "--no-commit-id", "--name-only",
                                       commit).splitlines())
        # The hub recipe also stamps the version and adds its configuration fixture.
        stamped = {"BUILD.bazel", "nativelink-service/tests/data/mono-hub.json5"}
        self.assertEqual(differing(hub, files(self.repo, self.commits[-1])), sorted(worker_only | stamped))

    def test_comparisons_reject_a_wrong_stack(self):
        scratch = Path(tempfile.mkdtemp(dir=self.root))
        tool = porter.Git(self.repo, scratch)
        porter.verify(tool, self.source, self.recipe, self.base, self.commits)
        with self.assertRaisesRegex(porter.PortError, "not the tree of all patches"):
            porter.verify(tool, self.source, self.recipe, self.base, self.commits[:-1])
        checkpoint = len(self.recipe.patches("worker", "Darwin")) - 1
        short = list(self.commits)
        short[checkpoint] = short[checkpoint - 1]
        with self.assertRaisesRegex(porter.PortError, "not the macOS worker's tree"):
            porter.verify(tool, self.source, self.recipe, self.base, short)

    def test_no_branch_without_the_capability_reprobe(self):
        repo = self.root / "no-reprobe"
        git(self.root, "clone", "--quiet", "--no-tags", "--single-branch", "--branch", "fixture",
            str(self.repo), str(repo))
        source = copy_recipe(self.root / "old-recipe", reprobe=False)
        with self.assertRaisesRegex(porter.PortError, "pull/4932"):
            porter.port(repo, source, self.root / "refused.md", base=self.base)
        self.assertEqual(git(repo, "tag"), "")
        self.assertEqual(git(repo, "branch", "--list", self.branch), "")
        porter.port(repo, source, self.root / "checked.md", base=self.base, verify_only=True)
        self.assertEqual(git(repo, "tag"), "")

    def test_a_branch_with_other_work_is_not_moved(self):
        repo = self.root / "diverged"
        git(self.root, "clone", "--quiet", "--no-tags", "--single-branch", "--branch", "fixture",
            str(self.repo), str(repo))
        other = git(repo, "commit-tree", f"{self.base}^{{tree}}", "-p", self.base, "-m", "other work")
        git(repo, "update-ref", f"refs/heads/{self.branch}", other)
        with self.assertRaisesRegex(porter.PortError, "neither the release nor this stack"):
            porter.port(repo, self.source, self.root / "diverged.md", base=self.base)
        self.assertEqual(git(repo, "rev-parse", self.branch), other)
        self.assertEqual(git(repo, "tag"), "")


if __name__ == "__main__":
    unittest.main()
