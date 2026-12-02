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
import urllib.request

HOSTS = ("empiricist", "zoologist", "headcrash", "diziet")
SANDBOX_RELPATH = "tools/test-sandbox/linux_remote_action_sandbox.sh"


UNSET_WARNING = (
    "WARNING: sandbox drift check SKIPPED: CI_LINUX_SANDBOX_STATUS_URLS is unset or empty on this agent, "
    "so Linux worker sandbox drift is NOT being verified. The gate is enforcing only once the CI agent "
    "environment hook exports it (see 'Automatic Linux sandbox sync and drift reporting' in "
    ".buildkite/linux-agents-runbook.md). Once set it must map all four hosts and any mismatch fails the step."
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


def resolve_expected(repo_root, script, ref="origin/main"):
    """Return expected sandbox sha256 from main when available, else checkout.

    Workers sync main only, so comparing against origin/main lets sandbox-editing
    PRs and un-rebased branches pass CI while still strictly catching any worker
    drift from main. When the branch edits the sandbox, emit a non-failing notice.
    """
    checkout_hash = hashlib.sha256(script.read_bytes()).hexdigest()
    try:
        result = subprocess.run(
            ["git", "-C", str(repo_root), "show", f"{ref}:{SANDBOX_RELPATH}"],
            capture_output=True,
            check=False,
            timeout=10,
        )
    except (OSError, subprocess.SubprocessError):
        result = None
    if result is not None and result.returncode == 0 and result.stdout:
        main_hash = hashlib.sha256(result.stdout).hexdigest()
        if main_hash != checkout_hash:
            print(
                f"sandbox drift: notice: checkout copy (sha256={checkout_hash}) differs from "
                f"{ref} (sha256={main_hash}); checking workers against {ref} because workers "
                "sync main only.",
                flush=True,
            )
        return main_hash
    return checkout_hash


def check_all(urls, script, repo_root=None):
    if not isinstance(urls, dict) or set(urls) != set(HOSTS):
        raise ValueError(f"CI_LINUX_SANDBOX_STATUS_URLS must map all four hosts {HOSTS} to /sandbox URLs")
    if repo_root is None:
        expected = hashlib.sha256(script.read_bytes()).hexdigest()
    else:
        expected = resolve_expected(repo_root, script)
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda host: check_host(host, urls[host], expected), HOSTS))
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
