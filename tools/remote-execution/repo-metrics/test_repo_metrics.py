"""Offline collector, counting, backfill and install tests; never contact GitHub."""

from __future__ import annotations

import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch
from urllib.request import urlopen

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
        "src/app.py": "# comment\nx = 1\ny = 2\n",
        "src/app_test.py": "def test_ok():\n    assert True\n",
        "src/lib.rs": "// comment\nfn main() {}\n",
        "script.sh": "#!/bin/sh\necho hi\n",
        "query.sql": "-- comment\nSELECT 1;\n",
        "BUILD.bazel": "# comment\nexports_files([\"x\"])\n",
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
    }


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

    def test_language_filter_drops_data_and_keeps_code(self):
        payload = json.dumps([
            {"Name": "Python", "Code": 4, "Comment": 1, "Blank": 1},
            {"Name": "JSON", "Code": 9, "Comment": 0, "Blank": 0},
            {"Name": "Markdown", "Code": 3, "Comment": 0, "Blank": 1},
            {"Name": "YAML", "Code": 2, "Comment": 0, "Blank": 0},
            {"Name": "HTML", "Code": 1, "Comment": 0, "Blank": 0},
            {"Name": "SUM", "Code": 19, "Comment": 1, "Blank": 2},
        ])
        self.assertEqual(count_lib.parse_scc(payload), {"Python": 4, "HTML": 1})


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
        # Tests count; comments, blanks, data, lock files, linguist and testdata do not.
        self.assertEqual(counts.get("JSON", 0), 0)
        self.assertEqual(counts.get("Markdown", 0), 0)
        self.assertEqual(counts.get("YAML", 0), 0)
        self.assertGreater(counts.get("Python", 0), 0)
        self.assertGreater(counts.get("Rust", 0), 0)
        self.assertGreater(counts.get("Shell", 0) + counts.get("BASH", 0) + counts.get("sh", 0), 0)
        self.assertGreater(counts.get("SQL", 0), 0)
        self.assertGreater(counts.get("HTML", 0), 0)
        self.assertGreater(counts.get("CSS", 0), 0)
        bazel = counts.get("Bazel", 0) + counts.get("Starlark", 0) + counts.get("Bazel/Starlark", 0)
        self.assertGreater(bazel, 0)
        python = counts["Python"]
        # app.py (2), app_test.py (2); vendor, generated and testdata dropped.
        self.assertEqual(python, 4)
        self.assertEqual(counts["Rust"], 1)
        self.assertEqual(counts["HTML"], 1)
        self.assertEqual(counts["CSS"], 1)
        self.assertEqual(counts["SQL"], 1)

    def test_config_exclude_drops_extra_paths(self):
        counts = count_lib.count_commit(self.git_dir, self.sha, SCC, extra_excludes=["src/lib.rs"])
        self.assertEqual(counts.get("Rust", 0), 0)
        self.assertEqual(counts["Python"], 4)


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


@unittest.skipUnless(SCC and PROMTOOL, "scc or promtool missing")
class BackfillTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name)
        self.src = self.home / "src"
        self.src.mkdir()
        init_repo(self.src, {"src/app.py": "x = 1\n"}, when="2024-06-01T12:00:00+00:00")
        write(self.src / "src" / "app.py", "x = 1\ny = 2\n")
        git(self.src, "add", "-A")
        git(self.src, "commit", "-m", "day two", dates="2024-06-02T15:00:00+00:00")
        self.state_dir = self.home / "state"
        self.state_dir.mkdir()
        write(self.home / "repos.json", json.dumps({
            "state_dir": str(self.state_dir),
            "scc": SCC,
            "promtool": PROMTOOL,
            "prometheus_data": str(self.state_dir / "prometheus-data"),
            "repositories": [{"name": "alpha", "url": str(self.src), "branch": "main"}],
        }))
        self.config = repo_metrics.load_config(self.home / "repos.json")

    def test_resume_repeat_and_unbroken_query(self):
        days = repo_metrics.last_commit_each_utc_day(
            repo_metrics.first_parent_commits(self.src / ".git", "main")
        )
        self.assertGreaterEqual(len(days), 2)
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
        cached = repo_metrics.load_counts(self.config)["repos"]["alpha"]
        self.assertEqual(len(cached), 1)
        repo_metrics.backfill(self.config, load_blocks=True)
        cached = repo_metrics.load_counts(self.config)["repos"]["alpha"]
        self.assertEqual(len(cached), len(days))
        imported = repo_metrics.load_imported(self.config)["repos"]["alpha"]
        self.assertEqual(len(imported), len(days))
        # Repeat is a no-op: no extra counts, no extra blocks.
        before = {p.name for p in (self.state_dir / "prometheus-data").iterdir() if p.is_dir()}
        with patch.object(count_lib, "count_commit", side_effect=AssertionError("recounted")):
            repo_metrics.backfill(self.config, load_blocks=True)
        after = {p.name for p in (self.state_dir / "prometheus-data").iterdir() if p.is_dir()}
        self.assertEqual(before, after)

        # Live collect adds a now-timestamped sample; query sees one series.
        repo_metrics.collect(self.config)
        live = repo_metrics.metrics_text(repo_metrics.load_state(self.config))
        samples = []
        for line in live.splitlines():
            if line.startswith("repo_code_lines{"):
                name, value = line.rsplit(" ", 1)
                samples.append(f"{name} {value} {int(time.time())}")
        repo_metrics.load_openmetrics(self.config, samples)
        if not PROMETHEUS:
            return
        port = self._free_port()
        config = self.state_dir / "prom.yml"
        config.write_text("global: {}\n")
        log = self.state_dir / "prom.log"
        with log.open("wb") as handle:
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
        try:
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline:
                try:
                    urlopen(f"http://127.0.0.1:{port}/-/ready", timeout=1).read()
                    break
                except OSError:
                    if proc.poll() is not None:
                        self.fail(log.read_text(errors="replace")[-2000:])
                    time.sleep(0.2)
            else:
                self.fail("prometheus did not become ready")
            now = int(time.time())
            start = days[0][2] - 86400
            url = (
                f"http://127.0.0.1:{port}/api/v1/query_range"
                f"?query=sum(last_over_time(repo_code_lines{{repo=%22alpha%22}}[2d]))"
                f"&start={start}&end={now}&step=86400"
            )
            payload = json.loads(urlopen(url, timeout=10).read())
            series = payload["data"]["result"]
            self.assertEqual(len(series), 1)
            points = [(int(t), float(v)) for t, v in series[0]["values"] if float(v) > 0]
            self.assertGreaterEqual(len(points), 2)
            self.assertEqual(points, sorted(points))
        finally:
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
        unit = (self.home / ".config/systemd/user/repo-metrics.service").read_text()
        self.assertIn("%h/repo-metrics/repo_metrics.py", unit)
        self.assertIn("%h/repo-metrics/repos.json", unit)
        prometheus = (self.home / ".config/systemd/user/repo-metrics-prometheus.service").read_text()
        self.assertIn("127.0.0.1:9091", prometheus)
        self.assertIn("retention.time=10y", prometheus)
        self.assertIn("query.lookback-delta=48h", prometheus)
        timer = (self.home / ".config/systemd/user/repo-metrics-collect.timer").read_text()
        self.assertIn("OnCalendar=", timer)


if __name__ == "__main__":
    unittest.main()
