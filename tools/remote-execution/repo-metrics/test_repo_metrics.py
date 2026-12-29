"""Offline collector, counting, backfill and install tests; never contact GitHub."""

from __future__ import annotations

from datetime import datetime, timedelta, timezone
from urllib.parse import quote
from urllib.request import urlopen
import json
import os
from pathlib import Path
import re
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))

import count as count_lib
import install
import repo_metrics


def _runfile(value):
    if not value:
        return None
    path = Path(value)
    if path.is_file():
        return path.resolve()
    src = os.environ.get("TEST_SRCDIR")
    workspace = os.environ.get("TEST_WORKSPACE", "_main")
    for candidate in (
        Path.cwd() / value,
        Path(src, value) if src else None,
        Path(src, workspace, value) if src else None,
    ):
        if candidate is not None and candidate.is_file():
            return candidate.resolve()
    return path


def _tool(name):
    path = _runfile(os.environ.get(name))
    return str(path) if path is not None else None


SCC = _tool("SCC")
PROMTOOL = _tool("PROMTOOL")
PROMETHEUS = _tool("PROMETHEUS")
GIT_IDENTITY = ["-c", "user.name=Test", "-c", "user.email=test@example.com"]

# Exact scc v4.1.0 Code totals for fixture_files() after exclusions.
EXPECTED_FIXTURE_COUNTS = {
    "Bazel": 1,
    "CSS": 1,
    "HTML": 1,
    "Python": 4,
    "Rust": 1,
    "SQL": 1,
    "Shell": 1,
}


def git(cwd, *args, env=None, dates=None):
    command = ["git", *GIT_IDENTITY, *args]
    merged = os.environ.copy()
    merged.update(env or {})
    merged.setdefault("GIT_CONFIG_NOSYSTEM", "1")
    merged.setdefault("HOME", str(cwd))
    if dates:
        merged["GIT_AUTHOR_DATE"] = dates
        merged["GIT_COMMITTER_DATE"] = dates
    subprocess.run(command, cwd=cwd, check=True, env=merged, stdout=subprocess.PIPE, stderr=subprocess.PIPE)


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


def init_repo(root, files, when="2024-06-01T12:00:00+00:00"):
    git(root, "init")
    git(root, "symbolic-ref", "HEAD", "refs/heads/main")
    git(root, "commit", "--allow-empty", "-m", "root", dates=when)
    for rel, content in files.items():
        write(root / rel, content)
    git(root, "add", "-A")
    git(root, "commit", "-m", "files", dates=when)
    sha = subprocess.run(
        ["git", "rev-parse", "HEAD"], cwd=root, check=True, stdout=subprocess.PIPE, text=True,
    ).stdout.strip()
    return sha


def fixture_files():
    return {
        "src/app.py": "# comment\n\nx = 1\ny = 2\n",
        "src/app_test.py": "def test_ok():\n\n    assert True\n",
        "src/lib.rs": "// comment\n\nfn main() {}\n",
        "script.sh": "#!/bin/sh\n\necho hi\n",
        "query.sql": "-- comment\n\nSELECT 1;\n",
        "BUILD.bazel": "# comment\n\nexports_files([\"x\"])\n",
        "page.html": "<html><body>Hi</body></html>\n",
        "style.css": "body { color: red; }\n",
        "data.json": '{"a": 1}\n',
        "notes.md": "# Title\n",
        "config.yaml": "a: 1\n",
        "Cargo.lock": "# generated lockfile\nversion = 3\n",
        "vendor/lib.py": "vendored = 1\n",
        "generated/out.py": "generated = 1\n",
        "testdata/sample.py": "fixture = 1\n",
        ".gitattributes": "vendor/** linguist-vendored\ngenerated/** linguist-generated\n",
        ".gitignore": "*.pyc\n",
        "notebook.ipynb": json.dumps({
            "cells": [{
                "cell_type": "code",
                "execution_count": None,
                "metadata": {},
                "outputs": [],
                "source": ["print(1)\n"],
            }],
            "metadata": {"kernelspec": {"display_name": "Python", "language": "python", "name": "python3"}},
            "nbformat": 4,
            "nbformat_minor": 5,
        }),
        "app.properties": "k=v\n",
        "fix.patch": "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n",
        "doc.mdx": "hello\n",
        "foo.service": "[Unit]\nDescription=x\n",
        ".dockerignore": "*.log\n",
    }


def cached_days(counts, name):
    return counts["repos"][name]["days"]


def utc_iso(days_ago, hour=12):
    moment = datetime.now(timezone.utc).replace(
        hour=hour, minute=0, second=0, microsecond=0,
    ) - timedelta(days=days_ago)
    return moment.strftime("%Y-%m-%dT%H:%M:%S+00:00")


class PathExcludeTest(unittest.TestCase):
    def test_lock_files_fixtures_and_transcripts(self):
        self.assertTrue(count_lib.path_excluded("Cargo.lock", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertTrue(count_lib.path_excluded("pkg/MODULE.bazel.lock", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertTrue(count_lib.path_excluded("testdata/sample.py", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertTrue(count_lib.path_excluded("foo/fixtures/a.py", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertTrue(count_lib.path_excluded("ui/__snapshots__/a.snap", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertTrue(count_lib.path_excluded("logs/session.transcript", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertFalse(count_lib.path_excluded("src/app_test.py", count_lib.DEFAULT_PATH_EXCLUDES))
        self.assertFalse(count_lib.path_excluded("src/app.py", count_lib.DEFAULT_PATH_EXCLUDES))

    def test_dot_directory_trailing_slash_and_nested_prefix(self):
        self.assertTrue(count_lib.path_excluded(".github/workflows/ci.py", [".github"]))
        self.assertTrue(count_lib.path_excluded(".github/workflows/ci.py", [".github/"]))
        self.assertFalse(count_lib.path_excluded("github/workflows/ci.py", [".github"]))
        self.assertTrue(count_lib.path_excluded("vendor/lib.py", ["vendor/"]))
        self.assertTrue(count_lib.path_excluded("vendor/pkg/lib.py", ["vendor/"]))
        self.assertTrue(count_lib.path_excluded("tools/generated/out.py", ["tools/generated"]))
        self.assertTrue(count_lib.path_excluded("tools/generated/nested/out.py", ["tools/generated"]))
        self.assertFalse(count_lib.path_excluded("tools/other/out.py", ["tools/generated"]))
        self.assertFalse(count_lib.path_excluded("src/app.py", ["vendor/"]))

    def test_language_filter_drops_data_and_keeps_code(self):
        payload = json.dumps([
            {"Name": "Python", "Code": 4, "Comment": 1, "Blank": 1},
            {"Name": "JSON", "Code": 9, "Comment": 0, "Blank": 0},
            {"Name": "Markdown", "Code": 3, "Comment": 0, "Blank": 1},
            {"Name": "YAML", "Code": 2, "Comment": 0, "Blank": 0},
            {"Name": "HTML", "Code": 1, "Comment": 0, "Blank": 0},
            {"Name": "gitignore", "Code": 2, "Comment": 0, "Blank": 0},
            {"Name": "Properties File", "Code": 1, "Comment": 0, "Blank": 0},
            {"Name": "Jupyter", "Code": 8, "Comment": 0, "Blank": 0},
            {"Name": "Patch", "Code": 5, "Comment": 0, "Blank": 0},
            {"Name": "MDX", "Code": 1, "Comment": 0, "Blank": 0},
            {"Name": "Systemd", "Code": 2, "Comment": 0, "Blank": 0},
            {"Name": "Docker ignore", "Code": 1, "Comment": 0, "Blank": 0},
            {"Name": "SUM", "Code": 39, "Comment": 1, "Blank": 2},
        ])
        self.assertEqual(count_lib.parse_scc(payload), {"Python": 4, "HTML": 1})

    def test_with_zero_languages_keeps_dropped_names(self):
        self.assertEqual(
            count_lib.with_zero_languages({"Python": 2}, {"Python": 4, "Rust": 1}),
            {"Python": 2, "Rust": 0},
        )


@unittest.skipUnless(SCC, "SCC runfile missing")
class CountFixtureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / "src"
        self.root.mkdir()
        self.sha = init_repo(self.root, fixture_files())
        self.git_dir = self.root / ".git"

    def test_counts_code_only_and_honours_exclusions(self):
        counts = count_lib.count_commit(self.git_dir, self.sha, SCC)
        self.assertEqual(counts, EXPECTED_FIXTURE_COUNTS)
        for name in (
            "JSON", "Markdown", "YAML", "Jupyter", "Properties File", "Patch",
            "MDX", "Systemd", "Docker ignore", "gitignore", "ignore",
        ):
            self.assertNotIn(name, counts)

    def test_config_exclude_drops_extra_paths(self):
        counts = count_lib.count_commit(self.git_dir, self.sha, SCC, extra_excludes=["src/lib.rs"])
        expected = dict(EXPECTED_FIXTURE_COUNTS)
        del expected["Rust"]
        self.assertEqual(counts, expected)

    def test_today_gitattributes_apply_to_earlier_commits(self):
        early = utc_iso(10)
        later = utc_iso(1)
        root = Path(self.tmp.name) / "history"
        root.mkdir()
        git(root, "init")
        git(root, "symbolic-ref", "HEAD", "refs/heads/main")
        write(root / "src" / "old.py", "value = 1\n")
        git(root, "add", "-A")
        git(root, "commit", "-m", "code", dates=early)
        sha1 = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=root, check=True, stdout=subprocess.PIPE, text=True,
        ).stdout.strip()
        write(root / ".gitattributes", "src/old.py linguist-generated\n")
        git(root, "add", "-A")
        git(root, "commit", "-m", "mark generated", dates=later)
        sha2 = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=root, check=True, stdout=subprocess.PIPE, text=True,
        ).stdout.strip()
        git_dir = root / ".git"
        with_old = count_lib.count_commit(git_dir, sha1, SCC, policy_commit=sha1)
        with_today = count_lib.count_commit(git_dir, sha1, SCC, policy_commit=sha2)
        self.assertEqual(with_old.get("Python"), 1)
        self.assertEqual(with_today.get("Python", 0), 0)

    def test_nested_gitattributes_changes_counting_policy(self):
        root = Path(self.tmp.name) / "nested-attrs"
        root.mkdir()
        git(root, "init")
        git(root, "symbolic-ref", "HEAD", "refs/heads/main")
        write(root / "sub" / "mod.py", "value = 1\n")
        git(root, "add", "-A")
        git(root, "commit", "-m", "base")
        sha1 = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=root, check=True, stdout=subprocess.PIPE, text=True,
        ).stdout.strip()
        write(root / "sub" / ".gitattributes", "mod.py linguist-generated\n")
        git(root, "add", "-A")
        git(root, "commit", "-m", "add nested gitattributes")
        sha2 = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=root, check=True, stdout=subprocess.PIPE, text=True,
        ).stdout.strip()
        write(root / "sub" / ".gitattributes", "mod.py linguist-vendored\n")
        git(root, "add", "-A")
        git(root, "commit", "-m", "edit nested gitattributes")
        sha3 = subprocess.run(
            ["git", "rev-parse", "HEAD"], cwd=root, check=True, stdout=subprocess.PIPE, text=True,
        ).stdout.strip()
        git_dir = root / ".git"
        p1 = count_lib.counting_policy(git_dir, sha1, (), SCC)
        p2 = count_lib.counting_policy(git_dir, sha2, (), SCC)
        p3 = count_lib.counting_policy(git_dir, sha3, (), SCC)
        self.assertNotEqual(p1, p2)
        self.assertNotEqual(p2, p3)
        self.assertNotEqual(p1, p3)


class MetricsTextTest(unittest.TestCase):
    def test_keeps_last_values_and_shows_failure(self):
        state = {
            "repos": {
                "alpha": {
                    "ok": False,
                    "commit": "abc",
                    "counted_at": 1700000000,
                    "languages": {"Python": 4, "Rust": 1},
                }
            }
        }
        text = repo_metrics.metrics_text(state, now=1700000100)
        self.assertIn('repo_code_lines{repo="alpha",language="Python"} 4', text)
        self.assertIn('repo_code_counted_timestamp_seconds{repo="alpha"} 1700000000', text)
        self.assertIn('repo_code_commit_info{repo="alpha",commit="abc"} 1', text)
        self.assertIn('repo_code_up{repo="alpha"} 0', text)

    def test_backfill_samples_use_scrape_labels(self):
        lines = repo_metrics.openmetrics_samples("alpha", {"Python": 4}, 1700000000)
        self.assertEqual(len(lines), 1)
        self.assertIn(f'job="{repo_metrics.SCRAPE_JOB}"', lines[0])
        self.assertIn(f'instance="{repo_metrics.SCRAPE_INSTANCE}"', lines[0])
        shipped = (HERE / "prometheus.yml").read_text()
        self.assertIn(f"job_name: {repo_metrics.SCRAPE_JOB}", shipped)
        self.assertIn(repo_metrics.SCRAPE_INSTANCE, shipped)
        self.assertNotIn("job_name: prometheus", shipped)


@unittest.skipUnless(SCC, "SCC runfile missing")
class CollectTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name)
        self.src = self.home / "src"
        self.src.mkdir()
        init_repo(self.src, {"src/app.py": "x = 1\n"})
        self.state_dir = self.home / "state"
        self.state_dir.mkdir()
        write(self.state_dir / "scc", "")  # placeholder; config points at SCC
        self.config_path = self.home / "repos.json"

    def config_for(self, repositories):
        write(self.config_path, json.dumps({
            "listen": "127.0.0.1:0",
            "state_dir": str(self.state_dir),
            "scc": SCC,
            "repositories": repositories,
        }))
        return repo_metrics.load_config(self.config_path)

    def test_first_run_no_new_commits_and_one_failure(self):
        config = self.config_for([
            {"name": "alpha", "url": str(self.src), "branch": "main"},
            {"name": "beta", "url": str(self.home / "missing.git"), "branch": "main"},
        ])
        state = repo_metrics.collect(config)
        self.assertTrue(state["repos"]["alpha"]["ok"])
        self.assertFalse(state["repos"]["beta"]["ok"])
        self.assertGreater(state["repos"]["alpha"]["languages"].get("Python", 0), 0)
        self.assertEqual(state["repos"]["beta"].get("languages"), {})
        first_commit = state["repos"]["alpha"]["commit"]
        first_time = state["repos"]["alpha"]["counted_at"]
        time.sleep(1)
        state = repo_metrics.collect(config)
        self.assertEqual(first_commit, state["repos"]["alpha"]["commit"])
        self.assertGreaterEqual(state["repos"]["alpha"]["counted_at"], first_time)
        self.assertFalse(state["repos"]["beta"]["ok"])
        # A later failure keeps the last successful alpha counts.
        write(self.src / "src" / "app.py", "x = 1\ny = 2\n")
        git(self.src, "add", "-A")
        git(self.src, "commit", "-m", "more")
        state = repo_metrics.collect(config)
        grown = state["repos"]["alpha"]["languages"]["Python"]
        config["repositories"][0]["url"] = str(self.home / "gone.git")
        # Recreate the clone path so fetch fails: rename the bare clone away.
        bare = self.state_dir / "repos" / "alpha.git"
        shutil_move = bare.rename(self.home / "alpha.git.bak")
        state = repo_metrics.collect(config)
        self.assertFalse(state["repos"]["alpha"]["ok"])
        self.assertEqual(state["repos"]["alpha"]["languages"]["Python"], grown)
        self.assertTrue(shutil_move.exists())

    def test_missing_key_does_not_stop_others(self):
        key = self.state_dir / "keys" / "missing"
        config = self.config_for([
            {"name": "alpha", "url": str(self.src), "branch": "main"},
            {"name": "gamma", "url": str(self.src), "branch": "main", "deploy_key": str(key)},
        ])
        repo_metrics.save_state(config, {
            "repos": {
                "gamma": {
                    "ok": True,
                    "commit": "abc",
                    "counted_at": 1700000000,
                    "languages": {"Python": 9},
                }
            }
        })
        state = repo_metrics.collect(config)
        self.assertTrue(state["repos"]["alpha"]["ok"])
        self.assertGreater(state["repos"]["alpha"]["languages"].get("Python", 0), 0)
        self.assertFalse(state["repos"]["gamma"]["ok"])
        self.assertEqual(state["repos"]["gamma"]["languages"]["Python"], 9)
        self.assertIn('repo_code_up{repo="gamma"} 0', repo_metrics.metrics_text(state))
        self.assertIn('repo_code_up{repo="alpha"} 1', repo_metrics.metrics_text(state))

    def test_timeout_in_first_repo_still_counts_second(self):
        other = self.home / "other"
        other.mkdir()
        init_repo(other, {"src/app.py": "x = 1\ny = 2\n"})
        config = self.config_for([
            {"name": "alpha", "url": str(self.src), "branch": "main"},
            {"name": "beta", "url": str(other), "branch": "main"},
        ])
        real = repo_metrics.update_clone
        calls = {"n": 0}

        def once(repo, config):
            calls["n"] += 1
            if repo["name"] == "alpha":
                raise subprocess.TimeoutExpired("git", 1)
            return real(repo, config)

        with patch.object(repo_metrics, "update_clone", side_effect=once):
            state = repo_metrics.collect(config)
        self.assertFalse(state["repos"]["alpha"]["ok"])
        self.assertTrue(state["repos"]["beta"]["ok"])
        self.assertEqual(state["repos"]["beta"]["languages"]["Python"], 2)

    def test_tar_error_in_first_repo_still_counts_second(self):
        other = self.home / "other"
        other.mkdir()
        init_repo(other, {"src/app.py": "x = 1\ny = 2\n"})
        config = self.config_for([
            {"name": "alpha", "url": str(self.src), "branch": "main"},
            {"name": "beta", "url": str(other), "branch": "main"},
        ])
        real = count_lib.count_commit

        def boom(git_dir, commit, scc_bin, extra_excludes=(), policy_commit=None):
            if Path(git_dir).name == "alpha.git" or "alpha" in str(git_dir):
                raise tarfile.TarError("bad archive")
            return real(git_dir, commit, scc_bin, extra_excludes, policy_commit=policy_commit)

        with patch.object(count_lib, "count_commit", side_effect=boom):
            state = repo_metrics.collect(config)
        self.assertFalse(state["repos"]["alpha"]["ok"])
        self.assertTrue(state["repos"]["beta"]["ok"])

    def test_dropped_language_exported_as_zero(self):
        write(self.src / "src" / "lib.rs", "fn main() {}\n")
        git(self.src, "add", "-A")
        git(self.src, "commit", "-m", "rust")
        config = self.config_for([{"name": "alpha", "url": str(self.src), "branch": "main"}])
        state = repo_metrics.collect(config)
        self.assertGreater(state["repos"]["alpha"]["languages"].get("Rust", 0), 0)
        (self.src / "src" / "lib.rs").unlink()
        git(self.src, "add", "-A")
        git(self.src, "commit", "-m", "drop rust")
        state = repo_metrics.collect(config)
        self.assertEqual(state["repos"]["alpha"]["languages"].get("Rust"), 0)
        self.assertIn('repo_code_lines{repo="alpha",language="Rust"} 0', repo_metrics.metrics_text(state))

    def test_collect_prunes_removed_repositories(self):
        other = self.home / "other"
        other.mkdir()
        init_repo(other, {"src/lib.rs": "fn main() {}\n"})
        config = self.config_for([
            {"name": "alpha", "url": str(self.src), "branch": "main"},
            {"name": "beta", "url": str(other), "branch": "main"},
        ])
        state = repo_metrics.collect(config)
        self.assertEqual(set(state["repos"]), {"alpha", "beta"})
        config = self.config_for([{"name": "alpha", "url": str(self.src), "branch": "main"}])
        state = repo_metrics.collect(config)
        self.assertEqual(set(state["repos"]), {"alpha"})
        persisted = repo_metrics.load_state(config)
        self.assertEqual(set(persisted["repos"]), {"alpha"})

    def test_running_server_exports_added_and_renamed_repos_without_restart(self):
        other = self.home / "other"
        other.mkdir()
        init_repo(other, {"src/lib.rs": "fn main() {}\n"})
        config = self.config_for([
            {"name": "alpha", "url": str(self.src), "branch": "main"},
        ])
        repo_metrics.collect(config)
        server = repo_metrics.make_server(config)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        port = server.server_address[1]

        def scrape():
            return urlopen(f"http://127.0.0.1:{port}/metrics", timeout=10).read().decode()

        initial = scrape()
        self.assertIn('repo="alpha"', initial)

        updated = self.config_for([
            {"name": "alpha-renamed", "url": str(self.src), "branch": "main"},
            {"name": "beta", "url": str(other), "branch": "main"},
        ])
        repo_metrics.collect(updated)
        after = scrape()
        self.assertIn('repo="alpha-renamed"', after)
        self.assertIn('repo="beta"', after)
        self.assertNotIn('repo="alpha"', after)


@unittest.skipUnless(SCC and PROMTOOL, "scc or promtool missing")
class BackfillTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name)
        self.src = self.home / "src"
        self.src.mkdir()
        init_repo(self.src, {"src/app.py": "x = 1\n"}, when=utc_iso(8))
        write(self.src / "src" / "app.py", "x = 1\ny = 2\n")
        git(self.src, "add", "-A")
        git(self.src, "commit", "-m", "day two", dates=utc_iso(5))
        self.state_dir = self.home / "state"
        self.state_dir.mkdir()
        write(self.home / "repos.json", json.dumps({
            "listen": "127.0.0.1:0",
            "state_dir": str(self.state_dir),
            "scc": SCC,
            "promtool": PROMTOOL,
            "prometheus_data": str(self.state_dir / "prometheus-data"),
            "repositories": [{"name": "alpha", "url": str(self.src), "branch": "main"}],
        }))
        self.config = repo_metrics.load_config(self.home / "repos.json")

    def _series(self):
        return repo_metrics.daily_series(
            repo_metrics.first_parent_commits(self.src / ".git", "main"),
            repo_metrics.live_cutoff(self.config["repositories"][0], repo_metrics.load_state(self.config)),
        )

    def test_resume_repeat_and_carried_days(self):
        series = self._series()
        idle = [row for row in series if row[3]]
        self.assertGreaterEqual(len(idle), 3)
        unique = {row[1] for row in series}
        self.assertGreaterEqual(len(unique), 2)
        original = count_lib.count_commit
        calls = {"n": 0}

        def once(*args, **kwargs):
            calls["n"] += 1
            if calls["n"] > 1:
                raise KeyboardInterrupt("interrupted after first count")
            return original(*args, **kwargs)

        with patch.object(count_lib, "count_commit", side_effect=once):
            with self.assertRaises(KeyboardInterrupt):
                repo_metrics.backfill(self.config, load_blocks=False)
        cached = cached_days(repo_metrics.load_counts(self.config), "alpha")
        self.assertGreaterEqual(len(cached), 1)
        cached_shas = {record["sha"] for record in cached.values()}
        self.assertTrue(cached_shas)
        self.assertLess(len(cached_shas), len(unique))
        repo_metrics.backfill(self.config, load_blocks=True)
        series = self._series()
        cached = cached_days(repo_metrics.load_counts(self.config), "alpha")
        self.assertEqual(len(cached), len(series))
        imported = repo_metrics.load_imported(self.config)["repos"]["alpha"]
        self.assertEqual(len(imported), len(series))
        carried = [day for day, sha, ts, flag in series if flag]
        self.assertTrue(carried)
        self.assertEqual(imported[carried[0]], cached[carried[0]]["sha"])
        before = {p.name for p in (self.state_dir / "prometheus-data").iterdir() if p.is_dir()}
        with patch.object(count_lib, "count_commit", side_effect=AssertionError("recounted")):
            repo_metrics.backfill(self.config, load_blocks=True)
        after = {p.name for p in (self.state_dir / "prometheus-data").iterdir() if p.is_dir()}
        self.assertEqual(before, after)

    def test_progress_saved_inside_counting_loop(self):
        original = count_lib.count_commit
        seen = {"n": 0}
        unique = {row[1] for row in self._series()}

        def checking(*args, **kwargs):
            if seen["n"]:
                cached = cached_days(repo_metrics.load_counts(self.config), "alpha")
                self.assertGreaterEqual(len(cached), 1)
                raise RuntimeError("stop after confirming mid-loop save")
            seen["n"] += 1
            return original(*args, **kwargs)

        with patch.object(count_lib, "count_commit", side_effect=checking):
            with self.assertRaises(RuntimeError):
                repo_metrics.backfill(self.config, load_blocks=False)
        self.assertEqual(seen["n"], 1)
        cached = cached_days(repo_metrics.load_counts(self.config), "alpha")
        self.assertGreaterEqual(len(cached), 1)
        cached_shas = {record["sha"] for record in cached.values()}
        self.assertLess(len(cached_shas), len(unique))

    def test_exclude_change_recounts(self):
        repo_metrics.backfill(self.config, load_blocks=False)
        with patch.object(count_lib, "count_commit", side_effect=AssertionError("recounted")):
            repo_metrics.backfill(self.config, load_blocks=False)
        self.config["repositories"][0]["exclude"] = ["src/app.py"]
        calls = {"n": 0}
        original = count_lib.count_commit

        def counting(*args, **kwargs):
            calls["n"] += 1
            return original(*args, **kwargs)

        with patch.object(count_lib, "count_commit", side_effect=counting):
            repo_metrics.backfill(self.config, load_blocks=False)
        self.assertGreater(calls["n"], 0)

    def test_backfill_emits_zero_for_dropped_language(self):
        root = self.home / "drop"
        root.mkdir()
        init_repo(root, {"src/app.py": "x = 1\n", "src/lib.rs": "fn main() {}\n"}, when=utc_iso(4))
        (root / "src" / "lib.rs").unlink()
        git(root, "add", "-A")
        git(root, "commit", "-m", "drop rust", dates=utc_iso(1))
        write(self.home / "drop.json", json.dumps({
            "state_dir": str(self.home / "drop-state"),
            "scc": SCC,
            "promtool": PROMTOOL,
            "prometheus_data": str(self.home / "drop-state" / "prometheus-data"),
            "repositories": [{"name": "alpha", "url": str(root), "branch": "main"}],
        }))
        config = repo_metrics.load_config(self.home / "drop.json")
        captured = {}

        def capture(cfg, samples, imported=None, imported_days=None, import_meta=None):
            captured["samples"] = samples

        with patch.object(repo_metrics, "load_openmetrics", side_effect=capture):
            repo_metrics.backfill(config, load_blocks=True)
        rust = [line for line in captured["samples"] if 'language="Rust"' in line]
        self.assertGreaterEqual(len(rust), 2)
        values = [int(line.rsplit(" ", 2)[1]) for line in rust]
        self.assertIn(0, values)
        self.assertTrue(any(value > 0 for value in values))

    def test_first_backfill_loads_with_existing_wal_and_multiple_repos(self):
        other = self.home / "other"
        other.mkdir()
        init_repo(other, {"src/lib.rs": "fn main() {}\n"}, when=utc_iso(4))
        prom_data = self.state_dir / "prometheus-data"
        (prom_data / "wal").mkdir(parents=True)
        (prom_data / "chunks_head").mkdir(parents=True)
        write(self.home / "multi.json", json.dumps({
            "listen": "127.0.0.1:0",
            "state_dir": str(self.state_dir),
            "scc": SCC,
            "promtool": PROMTOOL,
            "prometheus_data": str(prom_data),
            "repositories": [
                {"name": "alpha", "url": str(self.src), "branch": "main"},
                {"name": "beta", "url": str(other), "branch": "main"},
            ],
        }))
        config = repo_metrics.load_config(self.home / "multi.json")
        repo_metrics.backfill(config, load_blocks=True)
        imported = repo_metrics.load_imported(config)
        self.assertTrue(imported["repos"]["alpha"])
        self.assertTrue(imported["repos"]["beta"])
        self.assertTrue(imported["meta"]["alpha"]["policy"])
        self.assertTrue(imported["meta"]["beta"]["policy"])
        self.assertIn("cutoff", imported["meta"]["alpha"])
        self.assertIn("cutoff", imported["meta"]["beta"])
        blocks = [
            p for p in prom_data.iterdir()
            if p.is_dir() and p.name not in {"wal", "chunks_head"}
        ]
        self.assertTrue(blocks)

    def test_rule_change_refuses_on_every_run_until_wiped(self):
        repo_metrics.backfill(self.config, load_blocks=True)
        original_imported = repo_metrics.load_imported(self.config)
        original_counts = repo_metrics.load_counts(self.config)
        self.assertTrue(original_imported["repos"]["alpha"])
        self.config["repositories"][0]["exclude"] = ["src/app.py"]
        for _ in range(2):
            with patch.object(repo_metrics, "load_openmetrics", side_effect=AssertionError("loaded")):
                with self.assertRaises(RuntimeError):
                    repo_metrics.backfill(self.config, load_blocks=True)
            self.assertEqual(repo_metrics.load_imported(self.config), original_imported)
            self.assertEqual(repo_metrics.load_counts(self.config), original_counts)

    def test_delayed_first_backfill_uses_first_counted_at(self):
        first_dt = datetime.now(timezone.utc).replace(
            hour=12, minute=0, second=0, microsecond=0,
        ) - timedelta(days=4)
        second_dt = first_dt + timedelta(days=2)
        first_ts = int(first_dt.timestamp())
        second_ts = int(second_dt.timestamp())
        with patch.object(repo_metrics.time, "time", return_value=first_ts):
            repo_metrics.collect(self.config)
        with patch.object(repo_metrics.time, "time", return_value=second_ts):
            repo_metrics.collect(self.config)
        state_entry = repo_metrics.load_state(self.config)["repos"]["alpha"]
        self.assertEqual(state_entry["first_counted_at"], first_ts)
        self.assertEqual(state_entry["counted_at"], second_ts)
        repo_metrics.backfill(self.config, load_blocks=True)
        imported = repo_metrics.load_imported(self.config)
        self.assertEqual(imported["meta"]["alpha"]["cutoff"], first_ts)
        first_day = first_dt.date().isoformat()
        imported_days = set(imported["repos"]["alpha"].keys())
        self.assertTrue(imported_days)
        self.assertTrue(all(day < first_day for day in imported_days))

    def test_collect_preserves_legacy_counted_at_as_first_counted_at(self):
        legacy_dt = datetime.now(timezone.utc).replace(
            hour=12, minute=0, second=0, microsecond=0,
        ) - timedelta(days=4)
        later_dt = legacy_dt + timedelta(days=2)
        legacy_ts = int(legacy_dt.timestamp())
        later_ts = int(later_dt.timestamp())
        repo_metrics.save_state(self.config, {
            "repos": {
                "alpha": {
                    "ok": True,
                    "commit": "initial",
                    "counted_at": legacy_ts,
                    "languages": {"Python": 1},
                }
            }
        })
        with patch.object(repo_metrics.time, "time", return_value=later_ts):
            repo_metrics.collect(self.config)
        state_entry = repo_metrics.load_state(self.config)["repos"]["alpha"]
        self.assertEqual(state_entry["first_counted_at"], legacy_ts)
        self.assertEqual(state_entry["counted_at"], later_ts)
        repo_metrics.backfill(self.config, load_blocks=True)
        imported = repo_metrics.load_imported(self.config)
        self.assertEqual(imported["meta"]["alpha"]["cutoff"], legacy_ts)
        legacy_day = legacy_dt.date().isoformat()
        imported_days = set(imported["repos"]["alpha"].keys())
        self.assertTrue(imported_days)
        self.assertTrue(all(day < legacy_day for day in imported_days))

    def test_failed_backfill_continues_exits_nonzero_and_logs_redacted_stderr(self):
        other = self.home / "other"
        other.mkdir()
        init_repo(other, {"src/lib.rs": "fn main() {}\n"}, when=utc_iso(4))
        key = self.state_dir / "keys" / "alpha-key"
        key.parent.mkdir(parents=True, exist_ok=True)
        key.write_text("dummy\n")
        key.chmod(0o600)
        write(self.home / "fail.json", json.dumps({
            "listen": "127.0.0.1:0",
            "state_dir": str(self.state_dir),
            "scc": SCC,
            "promtool": PROMTOOL,
            "prometheus_data": str(self.state_dir / "prometheus-data"),
            "repositories": [
                {"name": "alpha", "url": str(self.src), "branch": "main", "deploy_key": str(key)},
                {"name": "beta", "url": str(other), "branch": "main"},
            ],
        }))
        config = repo_metrics.load_config(self.home / "fail.json")
        real_load = repo_metrics.load_openmetrics
        stderr_lines = []

        def fail_alpha(cfg, samples, imported=None, imported_days=None, import_meta=None):
            if imported_days and "alpha" in imported_days:
                raise subprocess.CalledProcessError(
                    2, ["promtool"], stderr=f"bad block with {key}".encode(),
                )
            return real_load(cfg, samples, imported, imported_days, import_meta)

        with patch.object(repo_metrics, "load_openmetrics", side_effect=fail_alpha):
            with patch.object(repo_metrics, "eprint", side_effect=lambda *args: stderr_lines.append(" ".join(map(str, args)))):
                with self.assertRaises(RuntimeError):
                    repo_metrics.backfill(config, load_blocks=True)
        imported = repo_metrics.load_imported(config)
        self.assertTrue(imported["repos"].get("beta"))
        self.assertFalse(imported["repos"].get("alpha"))
        joined = "\n".join(stderr_lines)
        self.assertIn("bad block with <deploy-key>", joined)
        self.assertNotIn(str(key), joined)

    def test_cutoff_is_frozen_at_first_load_across_later_collects(self):
        cutoff_dt = datetime.now(timezone.utc).replace(
            hour=12, minute=0, second=0, microsecond=0,
        ) - timedelta(days=3)
        cutoff_ts = int(cutoff_dt.timestamp())
        repo_metrics.save_state(self.config, {
            "repos": {
                "alpha": {
                    "ok": True,
                    "commit": "initial",
                    "counted_at": cutoff_ts,
                    "languages": {"Python": 2},
                }
            }
        })
        repo_metrics.backfill(self.config, load_blocks=True)
        first_imported = repo_metrics.load_imported(self.config)
        self.assertEqual(first_imported["meta"]["alpha"]["cutoff"], cutoff_ts)
        first_days = set(first_imported["repos"]["alpha"].keys())
        self.assertTrue(all(day < cutoff_dt.date().isoformat() for day in first_days))
        # Add a commit after the original cutoff and run collect at a later timestamp.
        write(self.src / "src" / "app.py", "x = 1\ny = 2\nz = 3\n")
        git(self.src, "add", "-A")
        git(self.src, "commit", "-m", "after cutoff", dates=utc_iso(1))
        later_ts = int((datetime.now(timezone.utc)).timestamp())
        with patch.object(repo_metrics.time, "time", return_value=later_ts):
            repo_metrics.collect(self.config)
        self.assertEqual(
            repo_metrics.load_state(self.config)["repos"]["alpha"]["counted_at"],
            later_ts,
        )
        repo_metrics.backfill(self.config, load_blocks=True)
        second_imported = repo_metrics.load_imported(self.config)
        self.assertEqual(second_imported["meta"]["alpha"]["cutoff"], cutoff_ts)
        self.assertEqual(set(second_imported["repos"]["alpha"].keys()), first_days)

    def test_concurrent_backfills_import_once(self):
        import_calls = []
        real_load = repo_metrics.load_openmetrics
        started = threading.Event()
        release = threading.Event()

        def tracking_load(*args, **kwargs):
            import_calls.append(1)
            if len(import_calls) == 1:
                started.set()
                release.wait(timeout=10)
            return real_load(*args, **kwargs)

        errors = []

        def run_one():
            try:
                repo_metrics.backfill(self.config, load_blocks=True)
            except BaseException as exc:  # pragma: no cover - surfaced by assertion below
                errors.append(exc)

        with patch.object(repo_metrics, "load_openmetrics", side_effect=tracking_load):
            first = threading.Thread(target=run_one)
            second = threading.Thread(target=run_one)
            first.start()
            self.assertTrue(started.wait(timeout=30))
            second.start()
            time.sleep(0.3)
            release.set()
            first.join(timeout=60)
            second.join(timeout=60)
        self.assertEqual(errors, [])
        self.assertEqual(len(import_calls), 1)

    def test_interrupted_block_import_retries_once(self):
        orig = shutil.move
        moved = {"n": 0}

        def once(src, dst, *args, **kwargs):
            orig(src, dst)
            moved["n"] += 1
            if moved["n"] >= 1:
                raise OSError("interrupted after first block")

        with patch.object(repo_metrics.shutil, "move", side_effect=once):
            with self.assertRaises(RuntimeError):
                repo_metrics.backfill(self.config, load_blocks=True)
        self.assertGreaterEqual(moved["n"], 1)
        self.assertFalse(repo_metrics.load_imported(self.config)["repos"].get("alpha"))
        pending = repo_metrics.pending_path(self.config)
        data = self.config["prometheus_data"]
        self.assertTrue(
            pending.is_file()
            or (
                data.is_dir()
                and any(path.is_dir() and not path.name.startswith(".") for path in data.iterdir())
            )
        )
        repo_metrics.backfill(self.config, load_blocks=True)
        imported = repo_metrics.load_imported(self.config)["repos"]["alpha"]
        self.assertEqual(len(imported), len(self._series()))
        self.assertFalse(pending.exists())
        if not PROMETHEUS:
            return
        port, proc, log = self._start_prometheus()
        try:
            value = self._instant(port, int(time.time()), 'sum(last_over_time(repo_code_lines{repo="alpha"}[2d]))')
            self.assertEqual(value, 2.0)
        finally:
            self._stop(proc)

    def test_idle_days_and_scraped_live_sample_are_one_series(self):
        if not PROMETHEUS:
            self.skipTest("prometheus missing")
        series = self._series()
        self.assertGreaterEqual(sum(1 for row in series if row[3]), 3)
        repo_metrics.backfill(self.config, load_blocks=True)
        repo_metrics.collect(self.config)
        live_total = sum(repo_metrics.load_state(self.config)["repos"]["alpha"]["languages"].values())
        self.assertEqual(live_total, 2)
        server = repo_metrics.make_server(self.config)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        exporter_port = server.server_address[1]
        shipped = (HERE / "prometheus.yml").read_text()
        self.assertIn(f"job_name: {repo_metrics.SCRAPE_JOB}", shipped)
        self.assertIn(repo_metrics.SCRAPE_INSTANCE, shipped)
        self.assertNotIn("job_name: prometheus", shipped)
        scrape = (
            shipped.replace("127.0.0.1:9113", f"127.0.0.1:{exporter_port}")
            .replace("scrape_interval: 1m", "scrape_interval: 1s")
            .replace("scrape_timeout: 10s", "scrape_timeout: 1s")
        )
        scrape += (
            "    relabel_configs:\n"
            f"      - target_label: instance\n"
            f"        replacement: {repo_metrics.SCRAPE_INSTANCE}\n"
        )
        port, proc, log = self._start_prometheus(scrape)
        try:
            deadline = time.monotonic() + 20
            scraped = False
            while time.monotonic() < deadline:
                try:
                    value = self._instant(
                        port, int(time.time()),
                        'sum(last_over_time(repo_code_lines{repo="alpha"}[2d]))',
                    )
                    if value == 2.0:
                        scraped = True
                        break
                except (AssertionError, OSError, KeyError, IndexError):
                    time.sleep(0.2)
            else:
                self.fail(log.read_text(errors="replace")[-2000:])
            self.assertTrue(scraped)
            first_sha = series[0][1]
            for day, sha, ts, carried in series:
                expected = 1.0 if sha == first_sha else 2.0
                got = self._instant(
                    port, ts + 1,
                    'sum(last_over_time(repo_code_lines{repo="alpha"}[2d]))',
                )
                self.assertEqual(got, expected, f"{day} carried={carried}")
            join = self._instant(
                port, int(time.time()),
                'sum(last_over_time(repo_code_lines{repo="alpha"}[2d]))',
            )
            self.assertEqual(join, 2.0)
            match = quote('repo_code_lines{repo="alpha"}', safe="")
            series_url = f"http://127.0.0.1:{port}/api/v1/series?match[]={match}"
            listed = json.loads(urlopen(series_url, timeout=10).read())["data"]
            jobs = {row.get("job") for row in listed}
            instances = {row.get("instance") for row in listed}
            self.assertEqual(jobs, {repo_metrics.SCRAPE_JOB})
            self.assertEqual(instances, {repo_metrics.SCRAPE_INSTANCE})
        finally:
            self._stop(proc)

    def _start_prometheus(self, scrape_yaml=None):
        port = self._free_port()
        config = self.state_dir / "prom.yml"
        config.write_text(scrape_yaml or "global: {}\n")
        log = self.state_dir / f"prom-{port}.log"
        handle = log.open("wb")
        proc = subprocess.Popen(
            [
                PROMETHEUS,
                f"--config.file={config}",
                f"--storage.tsdb.path={self.state_dir / 'prometheus-data'}",
                "--storage.tsdb.retention.time=10y",
                "--query.lookback-delta=48h",
                f"--web.listen-address=127.0.0.1:{port}",
                "--log.level=warn",
            ],
            stdout=handle,
            stderr=handle,
        )
        handle.close()
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            try:
                urlopen(f"http://127.0.0.1:{port}/-/ready", timeout=1).read()
                return port, proc, log
            except OSError:
                if proc.poll() is not None:
                    self.fail(log.read_text(errors="replace")[-2000:])
                time.sleep(0.2)
        self._stop(proc)
        self.fail("prometheus did not become ready")

    def _instant(self, port, ts, query):
        url = (
            f"http://127.0.0.1:{port}/api/v1/query"
            f"?query={quote(query)}&time={ts}"
        )
        payload = json.loads(urlopen(url, timeout=10).read())
        result = payload["data"]["result"]
        self.assertEqual(len(result), 1, payload)
        return float(result[0]["value"][1])

    def _stop(self, proc):
        proc.terminate()
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

    def _free_port(self):
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            return sock.getsockname()[1]


class InstallerTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.directory = self.home / "repo-metrics"
        self.directory.mkdir()
        (self.directory / "keys").mkdir()
        self.scc = self.home / "bazel-bin/tools/remote-execution/repo-metrics/scc"
        self.scc.parent.mkdir(parents=True)
        self.scc.write_bytes(b"fixture scc\n")
        self.calls = []
        self.run = patch("install.subprocess.run", side_effect=self.bazel).start()
        patch("install.platform.system", return_value="Linux").start()
        patch("install.platform.machine", return_value="x86_64").start()
        self.addCleanup(patch.stopall)

    def bazel(self, args, **kwargs):
        self.calls.append(args)
        self.assertTrue(kwargs["check"])
        self.assertEqual(HERE.parents[2], kwargs["cwd"])
        if args == ["bazel", "info", "bazel-bin"]:
            return type("Result", (), {"stdout": str(self.home / "bazel-bin") + "\n"})()
        self.assertEqual(["bazel", "build", "--remote_download_outputs=toplevel", install.TARGET], args)
        return type("Result", (), {"stdout": ""})()

    def keys(self):
        for name in ("flunge", "appoint"):
            path = self.directory / "keys" / name
            path.write_bytes(b"fixture-key\n")
            path.chmod(0o600)

    def test_missing_or_open_key_refuses_without_mutation(self):
        write(self.directory / "repos.json", (HERE / "repos.example.json").read_text())
        with self.assertRaisesRegex(ValueError, "deploy key"):
            install.install(self.home)
        self.run.assert_not_called()
        self.keys()
        (self.directory / "keys" / "flunge").chmod(0o644)
        with self.assertRaisesRegex(ValueError, "0600"):
            install.install(self.home)
        self.run.assert_not_called()

    def test_install_preserves_state_and_matches_unit_paths(self):
        write(self.directory / "repos.json", (HERE / "repos.example.json").read_text())
        self.keys()
        state = self.directory / "state.json"
        state.write_text('{"repos":{"mono":{"ok":true}}}\n')
        install.install(self.home)
        self.assertEqual('{"repos":{"mono":{"ok":true}}}\n', state.read_text())
        self.assertTrue((self.directory / "repo_metrics.py").is_file())
        self.assertTrue((self.directory / "scc").is_file())
        unit_dir = self.home / ".config/systemd/user"
        config = repo_metrics.load_config(self.directory / "repos.json")
        tsdb_paths = set()
        found_refs = 0
        for unit_path in sorted(unit_dir.glob("repo-metrics*.service")):
            text = unit_path.read_text()
            for match in re.finditer(r"(--storage\.tsdb\.path=)?%h/(repo-metrics/[^\s\"']+)", text):
                found_refs += 1
                resolved = self.home / match.group(2)
                if match.group(1):
                    tsdb_paths.add(resolved.resolve())
                else:
                    self.assertTrue(resolved.is_file(), f"{unit_path.name}: missing {resolved}")
        self.assertGreater(found_refs, 0)
        self.assertEqual({config["prometheus_data"].resolve()}, tsdb_paths)
        self.assertTrue((unit_dir / "repo-metrics-collect.timer").is_file())
        shipped = (self.directory / "prometheus.yml").read_text()
        self.assertNotIn("job_name: prometheus", shipped)


if __name__ == "__main__":
    unittest.main()
