#!/usr/bin/env python3
"""Measure Linux workers and collect a deterministic, live pool identity.

Installed beside sandbox-status.py and linux_runtime_tools.json on workers.
CI calls collect before a step's first Bazel call. If it fails, the step uses
the submitting host's own fingerprint. If it succeeds, CI calls check before
each Bazel invocation, which stops on drift and derives a new identity when a
worker it had not recorded joins. Neither operation is a Bazel action, so cached
tests cannot skip them.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import http.client
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request

SPEC = Path(__file__).with_name("linux_runtime_tools.json")
MAX_REPORT_BYTES = 256 * 1024
HOST_NAME = re.compile(r"[a-z][a-z0-9-]*")


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def tool_paths(spec):
    return {**spec["common"], **spec["extra"]}


def digest_file(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def snapshot(spec, root=Path("/"), kernel=None, packages=None):
    """Hash tools afresh, following the executing worker's alternatives.

    Package versions cover installed interpreter libraries and data as well as
    executables. Tool bytes also detect a replacement without a package update.
    Workers must be drained for package maintenance, including in-place changes.
    """
    if kernel is None:
        kernel = platform.release()
    if packages is None:
        packages = subprocess.run(
            ["/usr/bin/dpkg-query", "--show", "--showformat=${binary:Package}=${Version}\n"],
            check=True, capture_output=True, text=True, timeout=15,
        ).stdout
    tools = {}
    for name, target in sorted(tool_paths(spec).items()):
        path = root / target.lstrip("/")
        if not path.exists():
            tools[name] = {"path": target, "absent": True}
            continue
        if not path.is_file() or not os.access(path, os.X_OK):
            raise ValueError(f"worker runtime tool is not executable: {target}")
        tools[name] = {"path": target, "sha256": digest_file(path)}
    return {
        "schema": 1,
        "kernel": kernel,
        "packages": hashlib.sha256("\n".join(sorted(packages.splitlines())).encode()).hexdigest(),
        "tools": tools,
    }


def validate(report, spec):
    if report.get("schema") != 1 or not isinstance(report.get("kernel"), str) or not report["kernel"]:
        raise ValueError("its report has a missing or unsupported schema or kernel")
    if set(report) != {"schema", "kernel", "packages", "tools"} or not is_digest(report["packages"]):
        raise ValueError("its report has no valid package digest")
    paths = tool_paths(spec)
    if not isinstance(report["tools"], dict) or set(report["tools"]) != set(paths):
        raise ValueError("its tool inventory differs from this checkout; update the reporter files")
    for name, path in paths.items():
        tool = report["tools"][name]
        if tool == {"path": path, "absent": True}:
            continue
        if (not isinstance(tool, dict) or set(tool) != {"path", "sha256"}
                or tool["path"] != path or not is_digest(tool["sha256"])):
            raise ValueError(f"its report for {name} has an unexpected path or digest")


def is_digest(value):
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value) is not None


# `check` answers this when the rest of the step must use the per-host key.
PER_HOST = "per-host"


class NoAnswer(Exception):
    """Nothing answered: the host is off, rebooting, or has no reporter."""


def get_json(url, path):
    """GET one reporter URL. Error text reaches public CI logs: never name the URL."""
    parsed = urllib.parse.urlsplit(url)
    if (parsed.scheme not in ("http", "https") or not parsed.hostname
            or parsed.path != path or parsed.query or parsed.fragment or parsed.username):
        raise ValueError(f"its configured address is not a plain {path} URL")
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, timeout=10) as response:
            if response.url != url:
                raise ValueError("its answer was a redirect")
            raw = response.read(MAX_REPORT_BYTES + 1)
            if len(raw) > MAX_REPORT_BYTES:
                raise ValueError("its answer is oversized")
            if response.length:
                raise NoAnswer("the connection closed during its answer")
    except urllib.error.HTTPError as error:
        raise ValueError(f"it answered HTTP {error.code}") from error
    except (OSError, http.client.HTTPException) as error:
        raise NoAnswer("no reporter answered") from error
    try:
        value = json.loads(raw)
    except ValueError as error:
        raise ValueError("its answer is not JSON") from error
    if not isinstance(value, dict):
        raise ValueError("its answer is not a JSON object")
    return value


def fetch_runtime(host, url, spec):
    report = get_json(url, "/runtime")
    if report.pop("host", None) != host:
        raise ValueError("the reporter's hostname differs from its configured name")
    validate(report, spec)
    return report


def fetch_workers(url):
    """The Linux workers the scheduler can send work to right now."""
    answer = get_json(url, "/workers")
    workers = answer.get("workers")
    if (answer.get("schema") != 1 or not isinstance(workers, list) or not workers
            or any(not isinstance(host, str) or not HOST_NAME.fullmatch(host) for host in workers)):
        raise ValueError("its answer does not list any Linux workers")
    return sorted(set(workers))


def configuration(environ):
    """Return (scheduler workers URL, {worker: runtime URL})."""
    workers_url = environ.get("CI_LINUX_WORKERS_URL", "").strip()
    raw = environ.get("CI_LINUX_RUNTIME_URLS", "").strip()
    if not workers_url or not raw:
        raise ValueError("CI_LINUX_WORKERS_URL and CI_LINUX_RUNTIME_URLS are not both set on this agent")
    try:
        urls = json.loads(raw)
    except ValueError as error:
        raise ValueError("CI_LINUX_RUNTIME_URLS is not JSON") from error
    if not isinstance(urls, dict) or not urls or any(not isinstance(url, str) for url in urls.values()):
        raise ValueError("CI_LINUX_RUNTIME_URLS is not a map of worker names to URLs")
    return workers_url, urls


class Unconfigured(ValueError):
    """The scheduler can use a worker that CI has no reporter URL for."""


def observe(hosts, urls, spec):
    """Read each host once. Values are a report, or the exception that replaced it."""
    def read_one(host):
        if host not in urls:
            return host, Unconfigured("it can take work but is missing from CI_LINUX_RUNTIME_URLS")
        try:
            return host, fetch_runtime(host, urls[host], spec)
        except (NoAnswer, ValueError) as error:
            return host, error
    with ThreadPoolExecutor(max_workers=8) as executor:
        return dict(executor.map(read_one, sorted(hosts)))


def pool_identity(reports, spec):
    """Describe the distinct runtimes a test can meet, not which hosts have them.

    Leaving host names out means a worker that goes offline, or returns
    unchanged, only affects the key if it was the sole host of its runtime.
    """
    if not reports:
        raise ValueError("cannot identify an empty Linux worker pool")
    # Fixed paths, independent of the submitting host's PATH and filesystem.
    # A tool missing on only some workers is refused, so that a test's result
    # never depends on scheduler placement. Missing on every worker is stable.
    paths, absent = tool_paths(spec), {}
    for name in tool_paths(spec):
        missing = [host for host, report in reports.items() if report["tools"][name].get("absent")]
        if missing and len(missing) != len(reports):
            raise ValueError(f"{name} is absent only on {', '.join(sorted(missing))}")
        if missing:
            absent[name] = paths.pop(name)
    runtimes = {canonical(report): report for report in reports.values()}
    return {"schema": 1, "tools": paths, "absent": absent,
            "runtimes": [runtimes[key] for key in sorted(runtimes)]}


def collect(environ, spec):
    """Return (observed hosts, pool identity), or raise with the reason it cannot be shared."""
    workers_url, urls = configuration(environ)
    try:
        hosts = fetch_workers(workers_url)
    except (NoAnswer, ValueError) as error:
        raise ValueError(f"the scheduler's worker list could not be read: {error}") from error
    observed = observe(hosts, urls, spec)
    failed = [f"{host}: {result}" for host, result in observed.items() if isinstance(result, Exception)]
    if failed:
        raise ValueError("cannot identify every Linux worker that can take work: " + "; ".join(failed))
    identity = pool_identity(observed, spec)
    describe(identity, observed)
    return sorted(observed), identity


def check(recorded, seen, environ, spec):
    """Compare the workers with this step's shared key, before a Bazel call.

    `seen` names the hosts that reported when the key was derived. Returns
    (warnings, change): change is None to keep the key, (hosts, identity) for a
    newly derived one, or PER_HOST when the pool can no longer be identified.

    Raises only for drift: a host in `seen` now reports a runtime outside the
    key, or a worker that can take work has no configured reporter. A host that
    was not there to be recorded has not changed, so it never fails the step.
    """
    workers_url, urls = configuration(environ)
    warnings = []
    try:
        hosts, listed = fetch_workers(workers_url), True
    except (NoAnswer, ValueError) as error:
        warnings.append(f"the scheduler's worker list could not be read: {error}; checking every configured worker")
        hosts, listed = sorted(urls), False
    known = {canonical(report) for report in recorded["runtimes"]}
    observed = observe(hosts, urls, spec)
    drifted, joined, unverified = [], [], []
    for host, result in observed.items():
        if isinstance(result, Unconfigured):
            drifted.append(f"{host} ({result})")
        elif isinstance(result, Exception):
            warnings.append(f"{host}: could not be verified: {result}")
            if host not in seen:
                unverified.append(host)
        elif canonical(result) not in known:
            if host in seen:
                drifted.append(f"{host} (its tools, packages or kernel differ)")
            else:
                joined.append(host)
    if drifted:
        raise ValueError("Linux worker runtime drift since this step started: " + ", ".join(drifted)
                         + ". Restart the CI step to derive a new key.")
    # Without the scheduler's list, a silent configured host may simply be off.
    if not joined and not (listed and unverified):
        return warnings, None
    newcomers = ", ".join(joined or unverified)
    try:
        if not listed or any(isinstance(result, Exception) for result in observed.values()):
            raise ValueError("not every worker that can take work could be read")
        identity = pool_identity(observed, spec)
    except ValueError as error:
        warnings.append(f"{newcomers}: not in this step's shared key, and no new one can be derived ({error}); "
                        "using this agent's own fingerprint")
        return warnings, PER_HOST
    warnings.append(f"{newcomers}: joined with a runtime not in this step's shared key; derived a new key")
    describe(identity, observed)
    return warnings, (sorted(observed), identity)


def recording(hosts, identity):
    """The two lines the CI shell records: who was observed, then the key."""
    return json.dumps(hosts) + "\n" + canonical(identity)


def describe(identity, reports):
    for name in sorted(identity["tools"]):
        variants = {}
        for host, report in reports.items():
            variant = report["tools"][name].get("sha256", "absent")
            variants.setdefault(variant, []).append(host)
        if len(variants) > 1 or "absent" in variants:
            print(f"Linux worker runtime {name}: " + "; ".join(
                f"{variant} on {','.join(sorted(hosts))}" for variant, hosts in sorted(variants.items())), file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("collect", "check"))
    parser.add_argument("--with-hosts", action="store_true",
                        help="collect: print the observed host names on a line before the identity")
    args = parser.parse_args()
    if args.command == "collect":
        # Stdout carries the identity on success and the reason on failure,
        # so the caller can report why keys are not shared.
        try:
            hosts, identity = collect(os.environ, json.loads(SPEC.read_text()))
        except Exception as error:
            print(" ".join(str(error).split()))
            return 1
        print(recording(hosts, identity) if args.with_hosts else canonical(identity))
        return 0
    # Stdout is empty to keep the key, else what the shell must record instead.
    try:
        recorded = json.loads(os.environ["MONO_LINUX_WORKER_RUNTIME"])
        seen = json.loads(os.environ["CI_LINUX_RUNTIME_HOSTS"])
        warnings, change = check(recorded, seen, os.environ, json.loads(SPEC.read_text()))
        for warning in warnings:
            print(f"Linux worker runtime warning: {warning}", file=sys.stderr)
        if change is not None:
            print(change if change == PER_HOST else recording(*change))
    except Exception as error:
        print(f"Linux worker runtime check FAILED: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
