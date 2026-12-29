#!/usr/bin/env python3
"""Collect and serve per-repository code-line gauges for a long-term Prometheus."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlparse

import count as count_lib

REPO_NAME = re.compile(r"^[A-Za-z0-9_.-]+$")
STATE_NAME = "state.json"
COUNTS_NAME = "backfill-counts.json"
IMPORTED_NAME = "backfill-imported.json"
METRICS_CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8"


def eprint(*args):
    print(*args, file=sys.stderr)


def load_json(path, default):
    if not path.is_file():
        return default
    return json.loads(path.read_text())


def write_json_atomic(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, temporary = tempfile.mkstemp(prefix=".tmp-", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as handle:
            json.dump(value, handle, indent=2, sort_keys=True)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def resolve_path(value, base):
    path = Path(value).expanduser()
    return path if path.is_absolute() else (base / path)


def load_config(path):
    path = Path(path).expanduser().resolve()
    raw = json.loads(path.read_text())
    state_dir = resolve_path(raw.get("state_dir") or path.parent, path.parent)
    listen = raw.get("listen") or "127.0.0.1:9113"
    known_hosts = resolve_path(raw.get("known_hosts") or "github_known_hosts", state_dir)
    scc = resolve_path(raw.get("scc") or "scc", state_dir)
    promtool = resolve_path(raw.get("promtool") or "/usr/local/bin/promtool", state_dir)
    prometheus_data = resolve_path(raw.get("prometheus_data") or "prometheus-data", state_dir)
    repositories = []
    seen = set()
    for entry in raw.get("repositories") or []:
        name = entry.get("name") or ""
        if not REPO_NAME.fullmatch(name):
            raise ValueError(f"invalid repository name {name!r}")
        if name in seen:
            raise ValueError(f"duplicate repository name {name!r}")
        seen.add(name)
        key = entry.get("deploy_key")
        repositories.append({
            "name": name,
            "url": entry["url"],
            "branch": entry.get("branch") or "main",
            "deploy_key": resolve_path(key, state_dir) if key else None,
            "exclude": list(entry.get("exclude") or []),
        })
    if not repositories:
        raise ValueError("config has no repositories")
    return {
        "path": path,
        "state_dir": state_dir,
        "listen": listen,
        "known_hosts": known_hosts,
        "scc": scc,
        "promtool": promtool,
        "prometheus_data": prometheus_data,
        "repositories": repositories,
    }


def require_deploy_keys(config, *, for_install=False):
    """Refuse if a private-repo key is missing, empty, or not mode 0600.

    Does not read key bytes. Paths in errors are the configured locations.
    """
    missing = []
    for repo in config["repositories"]:
        key = repo["deploy_key"]
        if key is None:
            continue
        try:
            info = key.stat()
        except OSError:
            missing.append(f"{repo['name']}: missing deploy key at {key}")
            continue
        if not key.is_file() or info.st_size == 0:
            missing.append(f"{repo['name']}: missing deploy key at {key}")
            continue
        if stat.S_IMODE(info.st_mode) != 0o600:
            missing.append(f"{repo['name']}: deploy key at {key} must be mode 0600")
    if missing:
        prefix = "installer" if for_install else "collector"
        raise ValueError(prefix + " refused: " + "; ".join(missing) + "; see README.md")


def git_env(repo, known_hosts):
    env = os.environ.copy()
    key = repo["deploy_key"]
    if key is None:
        return env
    env["GIT_SSH_COMMAND"] = (
        "ssh -i {key} -o IdentitiesOnly=yes -o UserKnownHostsFile={hosts} "
        "-o StrictHostKeyChecking=yes -o GlobalKnownHostsFile=/dev/null"
    ).format(key=shlex.quote(str(key)), hosts=shlex.quote(str(known_hosts)))
    return env


def redact(text, repo):
    key = repo.get("deploy_key")
    if key is not None:
        text = text.replace(str(key), "<deploy-key>")
    return text


def git(repo, config, args, git_dir=None):
    command = ["git"]
    if git_dir is not None:
        command.extend(["--git-dir", str(git_dir)])
    command.extend(args)
    result = subprocess.run(
        command,
        env=git_env(repo, config["known_hosts"]),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )
    if result.returncode:
        err = redact(result.stderr.decode(errors="replace").strip() or f"exit {result.returncode}", repo)
        raise RuntimeError(f"{repo['name']}: git {' '.join(args[:2])} failed: {err}")
    return result.stdout


def update_clone(repo, config):
    bare = config["state_dir"] / "repos" / f"{repo['name']}.git"
    branch = repo["branch"]
    if not (bare / "HEAD").exists():
        bare.parent.mkdir(parents=True, exist_ok=True)
        git(repo, config, ["clone", "--bare", "--quiet", repo["url"], str(bare)])
    git(repo, config, ["fetch", "--quiet", "--force", "origin", f"+refs/heads/{branch}:refs/heads/{branch}"], git_dir=bare)
    return bare


def resolve_commit(git_dir, branch):
    result = subprocess.run(
        ["git", "--git-dir", str(git_dir), "rev-parse", "--verify", f"refs/heads/{branch}"],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    return result.stdout.decode().strip()


def load_state(config):
    return load_json(config["state_dir"] / STATE_NAME, {"repos": {}})


def save_state(config, state):
    write_json_atomic(config["state_dir"] / STATE_NAME, state)


def collect_one(repo, config, state):
    """Update one repository. On failure, keep the last successful counts."""
    now = int(time.time())
    entry = dict(state["repos"].get(repo["name"]) or {})
    try:
        git_dir = update_clone(repo, config)
        commit = resolve_commit(git_dir, repo["branch"])
        languages = count_lib.count_commit(git_dir, commit, config["scc"], repo["exclude"])
        entry.update({
            "ok": True,
            "error": None,
            "commit": commit,
            "counted_at": now,
            "languages": languages,
            "attempted_at": now,
        })
    except (OSError, RuntimeError, ValueError, json.JSONDecodeError, subprocess.CalledProcessError) as error:
        message = redact(str(error), repo)
        if not message.startswith(repo["name"] + ":"):
            message = f"{repo['name']}: {message}"
        eprint(message)
        entry.update({"ok": False, "error": message, "attempted_at": now})
        if "languages" not in entry:
            entry["languages"] = {}
    state["repos"][repo["name"]] = entry
    return entry


def collect(config):
    require_deploy_keys(config)
    if not config["scc"].is_file():
        raise ValueError(f"scc binary missing: {config['scc']}")
    state = load_state(config)
    for repo in config["repositories"]:
        collect_one(repo, config, state)
        save_state(config, state)
    return state


def escape_label(value):
    return value.replace("\\", "\\\\").replace("\n", "\\n").replace('"', '\\"')


def metrics_text(state, now=None):
    """Prometheus text for the last successful counts, including failed repos."""
    now = int(time.time() if now is None else now)
    lines = [
        "# HELP repo_code_lines Lines of code excluding comments and blanks.",
        "# TYPE repo_code_lines gauge",
    ]
    for name, entry in sorted(state.get("repos", {}).items()):
        for language, code in sorted((entry.get("languages") or {}).items()):
            lines.append(
                f'repo_code_lines{{repo="{escape_label(name)}",language="{escape_label(language)}"}} {int(code)}'
            )
    lines.extend([
        "# HELP repo_code_counted_timestamp_seconds Unix time of the last successful count.",
        "# TYPE repo_code_counted_timestamp_seconds gauge",
    ])
    for name, entry in sorted(state.get("repos", {}).items()):
        counted = entry.get("counted_at")
        if counted:
            lines.append(f'repo_code_counted_timestamp_seconds{{repo="{escape_label(name)}"}} {int(counted)}')
    lines.extend([
        "# HELP repo_code_commit_info Commit of the last successful count.",
        "# TYPE repo_code_commit_info gauge",
    ])
    for name, entry in sorted(state.get("repos", {}).items()):
        commit = entry.get("commit")
        if commit:
            lines.append(
                f'repo_code_commit_info{{repo="{escape_label(name)}",commit="{escape_label(commit)}"}} 1'
            )
    lines.extend([
        "# HELP repo_code_up 1 if the last collection for this repository succeeded.",
        "# TYPE repo_code_up gauge",
    ])
    for name, entry in sorted(state.get("repos", {}).items()):
        lines.append(f'repo_code_up{{repo="{escape_label(name)}"}} {1 if entry.get("ok") else 0}')
    lines.append(f"# collected_at {now}")
    lines.append("")
    return "\n".join(lines)


class MetricsHandler(BaseHTTPRequestHandler):
    def do_GET(self):
        if urlparse(self.path).path != "/metrics":
            self.send_error(404)
            return
        body = self.server.snapshot().encode()
        self.send_response(200)
        self.send_header("Content-Type", METRICS_CONTENT_TYPE)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, format, *args):
        return


def serve(config):
    host, port_text = config["listen"].rsplit(":", 1)
    port = int(port_text)
    lock = threading.Lock()

    class Server(ThreadingHTTPServer):
        allow_reuse_address = True

        def snapshot(self):
            with lock:
                return metrics_text(load_state(config))

    server = Server((host, port), MetricsHandler)
    eprint(f"serving repo metrics on {config['listen']}")
    try:
        server.serve_forever()
    finally:
        server.server_close()


def first_parent_commits(git_dir, branch):
    """Oldest-first (sha, unix_ts) along first-parent of branch."""
    output = subprocess.run(
        [
            "git",
            "--git-dir",
            str(git_dir),
            "log",
            "--first-parent",
            "--reverse",
            "--format=%H %ct",
            f"refs/heads/{branch}",
        ],
        check=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    rows = []
    for line in output.stdout.decode().splitlines():
        sha, ts = line.split()
        rows.append((sha, int(ts)))
    return rows


def last_commit_each_utc_day(commits):
    """The last first-parent commit on each UTC day, oldest day first."""
    by_day = {}
    for sha, ts in commits:
        day = datetime.fromtimestamp(ts, tz=timezone.utc).date().isoformat()
        by_day[day] = (sha, ts)
    return [(day, *by_day[day]) for day in sorted(by_day)]


def openmetrics_samples(repo_name, languages, timestamp):
    lines = []
    for language, code in sorted(languages.items()):
        lines.append(
            f'repo_code_lines{{repo="{escape_label(repo_name)}",language="{escape_label(language)}"}} '
            f"{int(code)} {int(timestamp)}"
        )
    return lines


def load_counts(config):
    return load_json(config["state_dir"] / COUNTS_NAME, {"repos": {}})


def save_counts(config, counts):
    write_json_atomic(config["state_dir"] / COUNTS_NAME, counts)


def load_imported(config):
    return load_json(config["state_dir"] / IMPORTED_NAME, {"repos": {}})


def save_imported(config, imported):
    write_json_atomic(config["state_dir"] / IMPORTED_NAME, imported)


def backfill_repo(repo, config, counts, imported, times, load_blocks):
    git_dir = update_clone(repo, config)
    days = last_commit_each_utc_day(first_parent_commits(git_dir, repo["branch"]))
    cached = counts["repos"].setdefault(repo["name"], {})
    already = imported["repos"].setdefault(repo["name"], {})
    to_count = []
    for day, sha, ts in days:
        if already.get(day) == sha:
            continue
        record = cached.get(day)
        if not record or record.get("sha") != sha:
            to_count.append((day, sha, ts))
    started = time.monotonic()
    counted = 0
    try:
        for day, sha, ts in to_count:
            languages = count_lib.count_commit(git_dir, sha, config["scc"], repo["exclude"])
            cached[day] = {"sha": sha, "ts": ts, "languages": languages}
            counted += 1
            if counted == 1 or counted % 25 == 0:
                elapsed = time.monotonic() - started
                eprint(f"{repo['name']}: counted {counted}/{len(to_count)} days, {elapsed / counted:.2f}s/commit")
    finally:
        save_counts(config, counts)
    samples = []
    pending_days = []
    for day, sha, ts in days:
        if already.get(day) == sha:
            continue
        record = cached.get(day)
        if not record or record.get("sha") != sha:
            continue
        samples.extend(openmetrics_samples(repo["name"], record["languages"], record["ts"]))
        pending_days.append(day)
    if counted:
        elapsed = time.monotonic() - started
        times.append(elapsed / counted)
        eprint(f"{repo['name']}: {counted} days in {elapsed:.1f}s ({elapsed / counted:.2f}s/commit)")
    if not pending_days:
        eprint(f"{repo['name']}: backfill already complete ({len(days)} days)")
        return counted
    if load_blocks:
        load_openmetrics(config, samples)
        for day in pending_days:
            already[day] = cached[day]["sha"]
        save_imported(config, imported)
    return counted


def load_openmetrics(config, samples):
    """Create TSDB blocks from OpenMetrics samples and move them into prometheus_data."""
    data = config["prometheus_data"]
    data.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="repo-metrics-om-", dir=config["state_dir"]) as tmp:
        tmp = Path(tmp)
        metrics = tmp / "samples.om"
        staging = tmp / "blocks"
        staging.mkdir()
        metrics.write_text(
            "# TYPE repo_code_lines gauge\n" + "\n".join(samples) + "\n# EOF\n"
        )
        subprocess.run(
            [
                str(config["promtool"]),
                "tsdb",
                "create-blocks-from",
                "openmetrics",
                "--max-block-duration=8760h",
                str(metrics),
                str(staging),
            ],
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        for block in staging.iterdir():
            if block.name.startswith(".") or not block.is_dir():
                continue
            dest = data / block.name
            if dest.exists():
                continue
            shutil.move(str(block), str(dest))


def backfill(config, load_blocks=True):
    try:
        os.nice(19)
    except OSError:
        pass
    require_deploy_keys(config)
    counts = load_counts(config)
    imported = load_imported(config)
    times = []
    for repo in config["repositories"]:
        try:
            backfill_repo(repo, config, counts, imported, times, load_blocks)
        except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as error:
            eprint(f"{repo['name']}: backfill stopped: {redact(str(error), repo)}")
    if times:
        eprint(f"measured time per commit: {sum(times) / len(times):.2f}s (mean of per-repo averages)")


def parse_args(argv):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--config", required=True, help="JSON config (see repos.example.json)")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("serve", help="Serve /metrics from the last successful counts")
    sub.add_parser("collect", help="Update clones, count HEAD of each branch, write state.json")
    backfill_p = sub.add_parser("backfill", help="Count one first-parent tip per UTC day and load Prometheus blocks")
    backfill_p.add_argument(
        "--metrics-only",
        action="store_true",
        help="Count and record progress without calling promtool",
    )
    return parser.parse_args(argv)


def main(argv=None):
    args = parse_args(argv if argv is not None else sys.argv[1:])
    config = load_config(args.config)
    if args.command == "serve":
        serve(config)
    elif args.command == "collect":
        collect(config)
    elif args.command == "backfill":
        backfill(config, load_blocks=not args.metrics_only)
    else:
        raise SystemExit(f"unknown command {args.command}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, json.JSONDecodeError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from error
