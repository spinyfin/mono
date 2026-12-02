#!/usr/bin/env python3
"""Fail before Linux remote builds if any worker's entrypoint differs.

When CI_LINUX_SANDBOX_STATUS_URLS is unset or empty the check is skipped with a
loud warning; once set it is fully strict."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import urllib.parse
import urllib.request

SANDBOX_RELPATH = "tools/test-sandbox/linux_remote_action_sandbox.sh"


UNSET_WARNING = (
    "WARNING: sandbox drift check SKIPPED: CI_LINUX_SANDBOX_STATUS_URLS is unset or empty on this agent, "
    "so Linux worker sandbox drift is NOT being verified. The gate is enforcing only once the CI agent "
    "environment hook exports it (see 'Automatic Linux sandbox sync and drift reporting' in "
    ".buildkite/linux-agents-runbook.md). Once set its keys define the active worker fleet and any mismatch fails the step."
)


def check_host(host, url, expected):
    installed = "unavailable"
    try:
        # Status endpoints are direct private-network connections, never a
        # proxy/cache. This observes host state outside Bazel's action cache.
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        with opener.open(url, timeout=5) as response:
            report = json.loads(response.read(4096))
        installed = report.get("sha256", "missing")
        if report.get("host") != host:
            raise ValueError(f"endpoint reported host={report.get('host')!r}")
        if installed != expected or report.get("executable") is not True:
            raise ValueError("installed entrypoint differs or is not executable")
        return True, f"sandbox drift: host={host} repo={expected} installed={installed} OK"
    except Exception as error:
        return False, (f"sandbox drift: host={host} repo={expected} installed={installed} FAILED: {error}. "
                       "Check nativelink-sandbox-sync.service and the Linux agents runbook; "
                       "do not repair downstream build inputs or disable the sandbox.")


def resolve_expected(repo_root, script):
    """Fetch main before reading its sandbox; never trust a cached tracking ref."""
    git = ["git", "-C", str(repo_root)]
    for attempt in range(2):
        try:
            subprocess.run(
                git + ["fetch", "--no-tags", "--quiet", "origin",
                       "+refs/heads/main:refs/remotes/origin/main"],
                capture_output=True, check=True, timeout=30,
                env={**os.environ, "GIT_TERMINAL_PROMPT": "0"},
            )
            break
        except (OSError, subprocess.SubprocessError) as error:
            detail = getattr(error, "stderr", b"") or b""
            message = f"fetch origin main failed (attempt {attempt + 1}/2): {error}: {detail!r}"
            print(f"sandbox drift: {message}", file=sys.stderr, flush=True)
            if attempt == 1:
                raise RuntimeError(message) from error
    # Pin the read to the fetched commit even if another process moves the ref.
    commit = subprocess.run(
        git + ["rev-parse", "refs/remotes/origin/main"],
        capture_output=True, check=True, timeout=10,
    ).stdout.decode().strip()
    result = subprocess.run(
        git + ["show", f"{commit}:{SANDBOX_RELPATH}"],
        capture_output=True, check=True, timeout=10,
    )
    main_hash = hashlib.sha256(result.stdout).hexdigest()
    print(f"sandbox drift: expected origin/main commit={commit} sha256={main_hash}", flush=True)
    checkout_hash = hashlib.sha256(script.read_bytes()).hexdigest()
    if main_hash != checkout_hash:
        print(
            f"sandbox drift: notice: checkout copy (sha256={checkout_hash}) differs from "
            f"origin/main (sha256={main_hash}); checking workers against origin/main "
            "because workers sync main only.", flush=True,
        )
    return main_hash


def check_all(urls, script, repo_root=None):
    if not isinstance(urls, dict) or not urls:
        raise ValueError("CI_LINUX_SANDBOX_STATUS_URLS must map active hosts to /sandbox URLs")
    for host, url in urls.items():
        parsed = urllib.parse.urlsplit(url) if isinstance(url, str) else None
        if (not host or not parsed or parsed.scheme not in ("http", "https")
                or not parsed.hostname or parsed.path != "/sandbox"):
            raise ValueError("CI_LINUX_SANDBOX_STATUS_URLS must map active hosts to /sandbox URLs")
    print(f"sandbox drift: configured active hosts: {', '.join(sorted(urls))}", flush=True)
    if repo_root is None:
        expected = hashlib.sha256(script.read_bytes()).hexdigest()
    else:
        expected = resolve_expected(repo_root, script)
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda host: check_host(host, urls[host], expected), urls))
    for _, message in results:
        print(message, flush=True)
    return all(ok for ok, _ in results)


def main():
    repo_root = Path(os.path.abspath(__file__)).parents[2]
    script = repo_root / SANDBOX_RELPATH
    raw = os.environ.get("CI_LINUX_SANDBOX_STATUS_URLS", "")
    if not raw.strip():
        print(UNSET_WARNING, file=sys.stderr, flush=True)
        return 0
    try:
        return 0 if check_all(json.loads(raw), script, repo_root=repo_root) else 1
    except Exception as error:
        print(f"sandbox drift: FAILED: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
