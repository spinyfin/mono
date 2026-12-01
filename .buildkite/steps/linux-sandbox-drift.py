#!/usr/bin/env python3
"""Fail before Linux remote builds if any worker's entrypoint differs."""

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import sys
import urllib.request

HOSTS = ("empiricist", "zoologist", "headcrash", "diziet")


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


def check_all(urls, script):
    expected = hashlib.sha256(script.read_bytes()).hexdigest()
    if not isinstance(urls, dict) or set(urls) != set(HOSTS):
        raise ValueError(f"CI_LINUX_SANDBOX_STATUS_URLS must map all four hosts {HOSTS} to /sandbox URLs")
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(lambda host: check_host(host, urls[host], expected), HOSTS))
    for _, message in results:
        print(message, flush=True)
    return all(ok for ok, _ in results)


def main():
    script = Path(__file__).resolve().parents[2] / "tools/test-sandbox/linux_remote_action_sandbox.sh"
    try:
        return 0 if check_all(json.loads(os.environ.get("CI_LINUX_SANDBOX_STATUS_URLS", "{}")), script) else 1
    except Exception as error:
        print(f"sandbox drift: FAILED: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
