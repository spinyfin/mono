#!/usr/bin/env python3
"""Collect and serve per-repository code-line gauges for a long-term Prometheus."""

from __future__ import annotations

import argparse
from contextlib import contextmanager
from datetime import date, datetime, timedelta, timezone
import fcntl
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
import tarfile
import tempfile
import threading
import time
from urllib.parse import urlparse

import count as count_lib

REPO_NAME = re.compile(r"^[A-Za-z0-9_.-]+$")
STATE_NAME = "state.json"
COUNTS_NAME = "backfill-counts.json"
IMPORTED_NAME = "backfill-imported.json"
PENDING_NAME = "backfill-import-pending.json"
LOCK_NAME = "backfill.lock"
METRICS_CONTENT_TYPE = "text/plain; version=0.0.4; charset=utf-8"
# Must match prometheus.yml's repo-metrics scrape job so backfilled and live
# samples are one series.
SCRAPE_JOB = "repo-metrics"
SCRAPE_INSTANCE = "127.0.0.1:9113"
GIT_TIMEOUT_SEC = 600
PROMTOOL_TIMEOUT_SEC = 120
SAVE_EVERY = 25
REPO_ERRORS = (
    OSError,
    RuntimeError,
    ValueError,
    json.JSONDecodeError,
    subprocess.CalledProcessError,
    subprocess.TimeoutExpired,
    tarfile.TarError,
)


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


def check_deploy_key(repo):
    """Raise if this repository's deploy key is missing, empty, or not mode 0600."""
    key = repo["deploy_key"]
    if key is None:
        return
    try:
        info = key.stat()
    except OSError as error:
        raise ValueError(f"{repo['name']}: missing deploy key at {key}") from error
    if not key.is_file() or info.st_size == 0:
        raise ValueError(f"{repo['name']}: missing deploy key at {key}")
    if stat.S_IMODE(info.st_mode) != 0o600:
        raise ValueError(f"{repo['name']}: deploy key at {key} must be mode 0600")


def require_deploy_keys(config, *, for_install=False):
    """Refuse if any private-repo key is missing, empty, or not mode 0600.

    Used by the installer only. Collect and backfill check each repository in
    their per-repository error path so one bad key cannot stop the others.
    Does not read key bytes. Paths in errors are the configured locations.
    """
    missing = []
    for repo in config["repositories"]:
        try:
            check_deploy_key(repo)
        except ValueError as error:
            missing.append(str(error))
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


def format_error(error, repo):
    message = str(error)
    if isinstance(error, subprocess.CalledProcessError) and error.stderr:
        stderr = error.stderr.decode(errors="replace") if isinstance(error.stderr, bytes) else error.stderr
        stderr = stderr.strip()
        if stderr:
            message = f"{message}: {stderr}"
    return redact(message, repo)


def git(repo, config, args, git_dir=None):
    command = ["git"]
    if git_dir is not None:
        command.extend(["--git-dir", str(git_dir)])
    command.extend(args)
    try:
        result = subprocess.run(
            command,
            env=git_env(repo, config["known_hosts"]),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
            timeout=GIT_TIMEOUT_SEC,
        )
    except subprocess.TimeoutExpired as error:
        raise RuntimeError(
            f"{repo['name']}: git {' '.join(args[:2])} timed out after {GIT_TIMEOUT_SEC}s"
        ) from error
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
        timeout=GIT_TIMEOUT_SEC,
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
        check_deploy_key(repo)
        git_dir = update_clone(repo, config)
        commit = resolve_commit(git_dir, repo["branch"])
        languages = count_lib.count_commit(
            git_dir, commit, config["scc"], repo["exclude"], policy_commit=commit,
        )
        languages = count_lib.with_zero_languages(languages, entry.get("languages"))
        entry.update({
            "ok": True,
            "error": None,
            "commit": commit,
            "counted_at": now,
            "languages": languages,
            "attempted_at": now,
        })
        entry.setdefault("first_counted_at", now)
    except REPO_ERRORS as error:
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
    if not config["scc"].is_file():
        raise ValueError(f"scc binary missing: {config['scc']}")
    state = load_state(config)
    configured = {repo["name"] for repo in config["repositories"]}
    state["repos"] = {
        name: entry for name, entry in state.get("repos", {}).items() if name in configured
    }
    for repo in config["repositories"]:
        collect_one(repo, config, state)
        save_state(config, state)
    return state


def escape_label(value):
    return value.replace("\\", "\\\\").replace("\n", "\\n").replace('"', '\\"')


def metrics_text(state, now=None, allowed_repos=None):
    """Prometheus text for the last successful counts, including failed repos."""
    now = int(time.time() if now is None else now)
    repos = sorted(
        (name, entry)
        for name, entry in state.get("repos", {}).items()
        if allowed_repos is None or name in allowed_repos
    )
    lines = [
        "# HELP repo_code_lines Lines of code excluding comments and blanks.",
        "# TYPE repo_code_lines gauge",
    ]
    for name, entry in repos:
        for language, code in sorted((entry.get("languages") or {}).items()):
            lines.append(
                f'repo_code_lines{{repo="{escape_label(name)}",language="{escape_label(language)}"}} {int(code)}'
            )
    lines.extend([
        "# HELP repo_code_counted_timestamp_seconds Unix time of the last successful count.",
        "# TYPE repo_code_counted_timestamp_seconds gauge",
    ])
    for name, entry in repos:
        counted = entry.get("counted_at")
        if counted:
            lines.append(f'repo_code_counted_timestamp_seconds{{repo="{escape_label(name)}"}} {int(counted)}')
    lines.extend([
        "# HELP repo_code_commit_info Commit of the last successful count.",
        "# TYPE repo_code_commit_info gauge",
    ])
    for name, entry in repos:
        commit = entry.get("commit")
        if commit:
            lines.append(
                f'repo_code_commit_info{{repo="{escape_label(name)}",commit="{escape_label(commit)}"}} 1'
            )
    lines.extend([
        "# HELP repo_code_up 1 if the last collection for this repository succeeded.",
        "# TYPE repo_code_up gauge",
    ])
    for name, entry in repos:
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


def make_server(config):
    host, port_text = config["listen"].rsplit(":", 1)
    port = int(port_text)
    lock = threading.Lock()

    class Server(ThreadingHTTPServer):
        allow_reuse_address = True

        def snapshot(self):
            with lock:
                allowed = {repo["name"] for repo in config["repositories"]}
                return metrics_text(load_state(config), allowed_repos=allowed)

    return Server((host, port), MetricsHandler)


def serve(config):
    server = make_server(config)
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
        timeout=GIT_TIMEOUT_SEC,
    )
    rows = []
    for line in output.stdout.decode().splitlines():
        sha, ts = line.split()
        rows.append((sha, int(ts)))
    return rows


def utc_day(ts):
    return datetime.fromtimestamp(ts, tz=timezone.utc).date()


def noon_utc(day):
    if isinstance(day, str):
        day = date.fromisoformat(day)
    return int(datetime(day.year, day.month, day.day, 12, 0, 0, tzinfo=timezone.utc).timestamp())


def daily_series(commits, until_ts):
    """One (day, sha, sample_ts, carried) per UTC day from the first commit through until_ts.

    Days without a commit reuse the previous day's commit. Samples with
    timestamp >= until_ts are omitted so later backfills do not overlap live
    collection.
    """
    by_day = {}
    for sha, ts in commits:
        by_day[utc_day(ts).isoformat()] = (sha, ts)
    if not by_day:
        return []
    first = date.fromisoformat(min(by_day))
    last_day = utc_day(until_ts)
    last_sha, last_commit_ts = by_day[first.isoformat()]
    rows = []
    cursor = first
    while cursor <= last_day:
        key = cursor.isoformat()
        if key in by_day:
            last_sha, last_commit_ts = by_day[key]
            sample_ts = last_commit_ts
            carried = False
        else:
            sample_ts = noon_utc(cursor)
            carried = True
        if sample_ts >= until_ts:
            break
        rows.append((key, last_sha, sample_ts, carried))
        cursor += timedelta(days=1)
    return rows


def live_cutoff(repo, state, imported=None):
    """Unix time bounding backfill strictly before live collection.

    Reuses the cutoff persisted in backfill-imported.json at the repository's
    first successful load. Before that load, uses the repository's first
    successful collection timestamp (falling back to counted_at for older
    state files), or the current time.
    """
    if imported is not None:
        persisted = ((imported.get("meta") or {}).get(repo["name"]) or {}).get("cutoff")
        if persisted is not None:
            return int(persisted)
    entry = (state.get("repos") or {}).get(repo["name"]) or {}
    first_counted = entry.get("first_counted_at") or entry.get("counted_at")
    return int(first_counted) if first_counted else int(time.time())


def openmetrics_samples(repo_name, languages, timestamp):
    """OpenMetrics lines with the same labels Prometheus adds on scrape."""
    lines = []
    for language, code in sorted(languages.items()):
        lines.append(
            f'repo_code_lines{{repo="{escape_label(repo_name)}",language="{escape_label(language)}",'
            f'job="{SCRAPE_JOB}",instance="{SCRAPE_INSTANCE}"}} {int(code)} {int(timestamp)}'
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


def repo_count_meta(counts, name):
    """Return {policy, days} for a repository, initializing missing entries."""
    raw = counts["repos"].get(name)
    if not isinstance(raw, dict):
        raw = {"policy": None, "days": {}}
        counts["repos"][name] = raw
    raw.setdefault("policy", None)
    raw.setdefault("days", {})
    return raw


_HELD_LOCKS = threading.local()


@contextmanager
def exclusive_lock(path):
    """Hold an exclusive flock on path; re-entrant within the same thread."""
    resolved = str(Path(path).resolve())
    held = getattr(_HELD_LOCKS, "counts", None)
    if held is None:
        held = {}
        _HELD_LOCKS.counts = held
    if held.get(resolved, 0) > 0:
        held[resolved] += 1
        try:
            yield
        finally:
            held[resolved] -= 1
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+") as handle:
        fcntl.flock(handle, fcntl.LOCK_EX)
        held[resolved] = 1
        try:
            yield
        finally:
            held.pop(resolved, None)
            fcntl.flock(handle, fcntl.LOCK_UN)


def apply_import_meta(imported, pending_meta):
    """Record imported policy and first-load cutoff per repository."""
    meta_root = imported.setdefault("meta", {})
    for repo_name, entry in (pending_meta or {}).items():
        target = meta_root.setdefault(repo_name, {})
        if "policy" in entry and entry["policy"] is not None:
            target["policy"] = entry["policy"]
        if "cutoff" in entry and entry["cutoff"] is not None and "cutoff" not in target:
            target["cutoff"] = int(entry["cutoff"])


def pending_path(config):
    return config["state_dir"] / PENDING_NAME


def reconcile_pending_import(config, imported):
    """Finish or discard a partially installed OpenMetrics import.

    Returns "complete" if pending days are now recorded, "incomplete" if partial
    blocks were removed so the caller can recreate them, or "none".
    """
    path = pending_path(config)
    pending = load_json(path, None)
    if not pending:
        return "none"
    data = config["prometheus_data"]
    data.mkdir(parents=True, exist_ok=True)
    blocks = pending.get("blocks") or []
    present = [ulid for ulid in blocks if (data / ulid).is_dir()]
    missing = [ulid for ulid in blocks if not (data / ulid).is_dir()]
    if not missing:
        for repo_name, days in (pending.get("imported") or {}).items():
            imported["repos"].setdefault(repo_name, {}).update(days)
        apply_import_meta(imported, pending.get("meta"))
        save_imported(config, imported)
        path.unlink()
        return "complete"
    for ulid in present:
        shutil.rmtree(data / ulid, ignore_errors=True)
    path.unlink()
    return "incomplete"


def backfill_repo(repo, config, counts, imported, times, load_blocks):
    check_deploy_key(repo)
    git_dir = update_clone(repo, config)
    policy_commit = resolve_commit(git_dir, repo["branch"])
    policy = count_lib.counting_policy(git_dir, policy_commit, repo["exclude"], config["scc"])
    meta = repo_count_meta(counts, repo["name"])
    already = imported["repos"].setdefault(repo["name"], {})
    import_meta = imported.setdefault("meta", {}).setdefault(repo["name"], {})
    blocks_stale = bool(already) and import_meta.get("policy") != policy
    if load_blocks and blocks_stale:
        eprint(
            f"{repo['name']}: counting policy changed while imported blocks exist. "
            "Stop repo-metrics-prometheus.service, delete prometheus-data, "
            "backfill-counts.json, backfill-imported.json and backfill-import-pending.json, "
            "restart Prometheus, then re-run backfill. See README.md (rebuild after a rule change)."
        )
        return 0, True
    policy_changed = meta.get("policy") != policy
    if policy_changed:
        eprint(f"{repo['name']}: counting policy changed; discarding cached days")
        meta["days"] = {}
        meta["policy"] = policy
        save_counts(config, counts)
    cached = meta["days"]
    cutoff = live_cutoff(repo, load_state(config), imported)
    series = daily_series(first_parent_commits(git_dir, repo["branch"]), cutoff)
    sha_languages = {}
    for record in cached.values():
        sha = record.get("sha")
        languages = record.get("languages")
        if sha and languages is not None and sha not in sha_languages:
            sha_languages[sha] = languages
    needed = []
    seen = set()
    for day, sha, ts, carried in series:
        if already.get(day) == sha:
            continue
        record = cached.get(day)
        if record and record.get("sha") == sha and "languages" in record:
            continue
        if sha in sha_languages:
            cached[day] = {
                "carried": carried,
                "languages": sha_languages[sha],
                "sha": sha,
                "ts": ts,
            }
            continue
        if sha in seen:
            continue
        seen.add(sha)
        needed.append(sha)
    started = time.monotonic()
    counted = 0
    try:
        for sha in needed:
            languages = count_lib.count_commit(
                git_dir, sha, config["scc"], repo["exclude"], policy_commit=policy_commit,
            )
            sha_languages[sha] = languages
            for day, sample_sha, ts, carried in series:
                if sample_sha == sha:
                    cached[day] = {
                        "carried": carried,
                        "languages": languages,
                        "sha": sha,
                        "ts": ts,
                    }
            counted += 1
            if counted == 1 or counted % SAVE_EVERY == 0:
                save_counts(config, counts)
                elapsed = time.monotonic() - started
                eprint(
                    f"{repo['name']}: counted {counted}/{len(needed)} commits, "
                    f"{elapsed / counted:.2f}s/commit"
                )
    finally:
        save_counts(config, counts)
    samples = []
    pending_days = {}
    previous = {}
    for day, sha, ts, carried in series:
        record = cached.get(day)
        if not record or record.get("sha") != sha or "languages" not in record:
            continue
        languages = count_lib.with_zero_languages(record["languages"], previous)
        previous = languages
        if already.get(day) == sha:
            continue
        samples.extend(openmetrics_samples(repo["name"], languages, record["ts"]))
        pending_days[day] = sha
    if counted:
        elapsed = time.monotonic() - started
        times.append(elapsed / counted)
        eprint(f"{repo['name']}: {counted} commits in {elapsed:.1f}s ({elapsed / counted:.2f}s/commit)")
    if not pending_days:
        eprint(f"{repo['name']}: backfill already complete ({len(series)} days)")
        return counted, False
    if load_blocks:
        pending_meta = {
            repo["name"]: {
                "policy": policy,
                "cutoff": import_meta.get("cutoff", cutoff),
            }
        }
        load_openmetrics(
            config,
            samples,
            imported,
            {repo["name"]: pending_days},
            import_meta=pending_meta,
        )
    return counted, False


def load_openmetrics(config, samples, imported=None, imported_days=None, import_meta=None):
    """Create TSDB blocks from OpenMetrics samples and move them into prometheus_data.

    An exclusive lock plus a pending manifest make retry after an interrupted
    block move leave one copy of the samples.
    """
    with exclusive_lock(config["state_dir"] / LOCK_NAME):
        if imported is not None:
            status = reconcile_pending_import(config, imported)
            if status == "complete" and imported_days:
                done = True
                for repo_name, days in imported_days.items():
                    have = imported["repos"].get(repo_name) or {}
                    if any(have.get(day) != sha for day, sha in days.items()):
                        done = False
                        break
                if done:
                    return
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
                timeout=PROMTOOL_TIMEOUT_SEC,
            )
            blocks = [
                path.name
                for path in sorted(staging.iterdir())
                if path.is_dir() and not path.name.startswith(".")
            ]
            write_json_atomic(
                pending_path(config),
                {"blocks": blocks, "imported": imported_days or {}, "meta": import_meta or {}},
            )
            for block in staging.iterdir():
                if block.name.startswith(".") or not block.is_dir():
                    continue
                dest = data / block.name
                if dest.exists():
                    continue
                shutil.move(str(block), str(dest))
            if imported is not None and imported_days:
                for repo_name, days in imported_days.items():
                    imported["repos"].setdefault(repo_name, {}).update(days)
                apply_import_meta(imported, import_meta)
                save_imported(config, imported)
            pending = pending_path(config)
            if pending.exists():
                pending.unlink()


def backfill(config, load_blocks=True):
    try:
        os.nice(19)
    except OSError:
        pass
    with exclusive_lock(config["state_dir"] / LOCK_NAME):
        counts = load_counts(config)
        imported = load_imported(config)
        if load_blocks:
            reconcile_pending_import(config, imported)
        times = []
        failed = []
        for repo in config["repositories"]:
            try:
                _, refused = backfill_repo(repo, config, counts, imported, times, load_blocks)
                if refused:
                    failed.append(repo["name"])
            except REPO_ERRORS as error:
                eprint(f"{repo['name']}: backfill stopped: {format_error(error, repo)}")
                save_counts(config, counts)
                failed.append(repo["name"])
        if times:
            eprint(f"measured time per commit: {sum(times) / len(times):.2f}s (mean of per-repo averages)")
        if failed:
            raise RuntimeError(f"backfill failed for: {', '.join(failed)}")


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
