"""UUID scan traversal tests using isolated build trees."""

import contextlib
import errno
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import local_network
from local_network_test import write_macho


class LocalNetworkScanTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name).resolve()
        self.candidate = self.make_binary("release/nativelink")

    def make_binary(self, relative):
        path = self.home / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        write_macho(path)
        return path

    def scan(self, roots=None):
        local_network.verify_unique_identity(
            self.candidate, home=self.home, scan_roots=roots or [self.home])

    def identity(self, path, **_kwargs):
        return (local_network.IDENTIFIER if path == self.candidate else "unsigned", {"A"})

    def test_physical_build_cache_vcs_and_cube_copies_still_collide(self):
        for prefix in (".git/objects", ".jj/repo/index/operations", ".cache/bazel/disk",
                       ".cache/bazel/repository_cache", ".local/share/cube/workspaces/repo",
                       ".local/share/cube/repos/repo", "bazel_darwin_ci_output_base/hash/execroot",
                       "bazel-out/bin/test.runfiles/repo", "ordinary/bin"):
            with self.subTest(prefix=prefix):
                other = self.make_binary(prefix + "/nativelink")
                with patch.object(local_network, "binary_identity", side_effect=self.identity):
                    with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                        self.scan()
                other.unlink()

    def test_named_file_symlink_outside_root_still_collides(self):
        other = self.make_binary("external/renamed-executable")
        scanned = self.home / "test.runfiles"
        scanned.mkdir()
        (scanned / "nativelink").symlink_to(other)
        with patch.object(local_network, "binary_identity", side_effect=self.identity):
            with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                self.scan([scanned])

    def test_directory_links_are_not_followed_but_explicit_link_roots_are(self):
        other = self.make_binary("external/nativelink")
        scanned = self.home / "test.runfiles"
        scanned.mkdir()
        link = scanned / "directory-link"
        link.symlink_to(other.parent, target_is_directory=True)
        (scanned / "loop").symlink_to(scanned, target_is_directory=True)
        (scanned / "broken").symlink_to(self.home / "absent")
        with patch.object(local_network, "binary_identity", side_effect=self.identity) as identity:
            self.scan([scanned])
            identity.assert_called_once_with(self.candidate)
            with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                self.scan([link])

    def test_existing_home_exclusions_do_not_hide_explicit_candidate_roots(self):
        with patch.object(local_network, "binary_identity", side_effect=self.identity):
            for name in local_network.PRUNED_HOME_DIRS:
                with self.subTest(name=name):
                    other = self.make_binary(f"{name}/old/nativelink")
                    self.scan()
                    with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                        self.scan([other.parent, self.home])

    def test_overlapping_roots_enumerate_each_directory_once(self):
        scandir = os.scandir
        with patch.object(local_network.os, "scandir", wraps=scandir) as scans, \
                patch.object(local_network, "binary_identity", side_effect=self.identity):
            self.scan([self.candidate.parent, self.home, self.candidate.parent])
        self.assertEqual([call.args[0] for call in scans.call_args_list],
                         [str(self.candidate.parent), str(self.home)])

    def test_entry_classification_never_stats_symlink_targets(self):
        scanned = self.home / "test.runfiles"
        scanned.mkdir()
        (scanned / "directory-link").symlink_to(self.candidate.parent)
        (scanned / "file-link").symlink_to(self.candidate)
        scandir = os.scandir
        test = self

        class Entry:
            def __init__(self, entry):
                self.entry = entry
                self.name, self.path = entry.name, entry.path

            def is_dir(self, *, follow_symlinks=True):
                test.assertFalse(follow_symlinks)
                return self.entry.is_dir(follow_symlinks=follow_symlinks)

        @contextlib.contextmanager
        def entries(path):
            with scandir(path) as iterator:
                yield (Entry(entry) for entry in iterator)

        with patch.object(local_network.os, "scandir", side_effect=entries), \
                patch.object(local_network, "binary_identity", side_effect=self.identity):
            self.scan([scanned])

    def test_directory_enumeration_and_candidate_read_errors_fail_closed(self):
        other = self.make_binary("old/nativelink")
        scandir, path_open = os.scandir, Path.open

        def scan_error(path):
            if str(path) == str(other.parent):
                raise OSError(errno.EIO, "synthetic directory I/O failure", str(path))
            return scandir(path)

        def read_error(path, *args, **kwargs):
            if path == other:
                raise PermissionError(errno.EACCES, "synthetic read failure", str(path))
            return path_open(path, *args, **kwargs)

        with patch.object(local_network, "binary_identity", side_effect=self.identity):
            with patch.object(local_network.os, "scandir", side_effect=scan_error):
                with self.assertRaisesRegex(RuntimeError, "grant not attempted.*I/O failure"):
                    self.scan()
            with patch.object(Path, "open", read_error):
                with self.assertRaisesRegex(RuntimeError, "grant not attempted.*read failure"):
                    self.scan()

    def test_directory_metadata_and_entry_type_errors_fail_closed(self):
        directory = self.home / "unreadable"
        directory.mkdir()
        lstat = os.lstat
        error = OSError(errno.EIO, "synthetic metadata failure", str(directory))

        def stat_error(path, *args, **kwargs):
            if str(path) == str(directory):
                raise error
            return lstat(path, *args, **kwargs)

        class Entry:
            name, path = "unreadable", str(directory)

            def is_dir(self, *, follow_symlinks):
                raise error

        @contextlib.contextmanager
        def entries(_path):
            yield iter([Entry()])

        with patch.object(local_network, "binary_identity", side_effect=self.identity):
            for method, replacement in (("lstat", stat_error), ("scandir", entries)):
                with self.subTest(method=method), \
                        patch.object(local_network.os, method, side_effect=replacement):
                    with self.assertRaisesRegex(RuntimeError, "grant not attempted.*metadata failure"):
                        self.scan()

    def test_default_ci_output_base_link_is_resolved_and_scanned(self):
        other = self.make_binary("ssd/output-base/execroot/nativelink")
        temporary_root = self.home / "private/var/tmp"
        temporary_root.mkdir(parents=True)
        output_base = temporary_root / "bazel_darwin_ci_output_base"
        output_base.symlink_to(other.parent.parent, target_is_directory=True)

        def isolated_path(path):
            if path == "/private/var/tmp":
                return temporary_root
            if path == "/private/var/tmp/bazel_darwin_ci_output_base":
                return output_base
            return self.home / "absent"

        with patch.object(local_network, "Path", side_effect=isolated_path):
            roots = local_network.default_scan_roots(self.candidate, self.home)
        self.assertIn(other.parent.parent, roots)
        with patch.object(local_network, "binary_identity", side_effect=self.identity):
            with self.assertRaisesRegex(RuntimeError, "LC_UUID collision"):
                self.scan(roots)

    def test_synthetic_build_tree_scan(self):
        prefixes = (".local/share/cube/repos/repo/.jj/repo/index/operations",
                    ".cache/bazel/repository_cache", "output/execroot/bazel-out",
                    "output/test.runfiles")
        expected = {str(self.home), str(self.candidate.parent)}
        for prefix in prefixes:
            for index in range(2):
                leaf = self.home / prefix / str(index)
                leaf.mkdir(parents=True)
                (leaf / "data").touch()
                (leaf / "file-link").symlink_to(self.candidate)
                (leaf / "directory-link").symlink_to(self.candidate.parent)
                expected.add(str(leaf))
                expected.update(str(parent) for parent in leaf.parents
                                if self.home in parent.parents)
        scandir = os.scandir
        with patch.object(local_network.os, "scandir", wraps=scandir) as scans, \
                patch.object(local_network, "binary_identity", side_effect=self.identity) as identity:
            self.scan()
        self.assertCountEqual([call.args[0] for call in scans.call_args_list], expected)
        identity.assert_called_once_with(self.candidate)
