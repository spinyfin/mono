#!/usr/bin/env python3
"""Measure Linux workers and collect a deterministic, live pool identity.

Installed beside sandbox-status.py and linux_runtime_tools.json on workers.
CI calls collect before Bazel, then check before subsequent Bazel invocations.
Neither operation is a Bazel action: cached tests cannot skip drift detection.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import sys
import urllib.parse
import urllib.request

SPEC = Path(__file__).with_name("linux_runtime_tools.json")
MAX_REPORT_BYTES = 256 * 1024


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
        raise ValueError("worker runtime reporter is missing or has an unsupported schema")
    if not re.fullmatch(r"[0-9a-f]{64}", report.get("packages", "")):
        raise ValueError("worker runtime package digest is missing")
    paths = tool_paths(spec)
    if set(report.get("tools", {})) != set(paths):
        raise ValueError("worker runtime tool inventory differs; update the reporter and its tool specification")
    for name, path in paths.items():
        tool = report["tools"][name]
        if tool.get("path") != path:
            raise ValueError(f"worker runtime path differs: {name}: expected {path}, got {tool.get('path')}")
        if tool == {"path": path, "absent": True}:
            continue
        if set(tool) != {"path", "sha256"} or not re.fullmatch(r"[0-9a-f]{64}", tool.get("sha256", "")):
            raise ValueError(f"invalid worker runtime digest: {name}")


def fetch(host, url, spec):
    parsed = urllib.parse.urlsplit(url)
    if (parsed.scheme not in ("http", "https") or not parsed.hostname
            or parsed.path != "/sandbox" or parsed.query or parsed.fragment or parsed.username):
        raise ValueError(f"{host}: expected a private worker /sandbox URL")
    runtime_url = urllib.parse.urlunsplit(parsed._replace(path="/runtime"))
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(runtime_url, timeout=20) as response:
        if response.url != runtime_url:
            raise ValueError(f"{host}: refusing a redirected runtime report")
        raw = response.read(MAX_REPORT_BYTES + 1)
    if len(raw) > MAX_REPORT_BYTES:
        raise ValueError(f"{host}: oversized runtime report")
    report = json.loads(raw)
    if report.pop("host", None) != host:
        raise ValueError(f"{host}: runtime reporter hostname differs")
    validate(report, spec)
    return report


def pool_identity(reports, spec):
    if not reports:
        raise ValueError("cannot identify an empty Linux worker pool")
    for report in reports.values():
        validate(report, spec)
    # Fixed paths, independent of the submitting host's PATH and filesystem.
    # Common tools missing on every worker stay absent; partial availability
    # fails instead of making a test's runtime depend on scheduler placement.
    paths = tool_paths(spec)
    for name in spec["common"]:
        missing = [host for host, report in reports.items() if report["tools"][name].get("absent")]
        if missing and len(missing) != len(reports):
            raise ValueError(f"worker tool drift: {name} is absent only on {', '.join(sorted(missing))}")
        if missing:
            del paths[name]
    # Include every worker variant, including missing opt-in tools. Kernels
    # and package versions describe the pool, never the submitting machine.
    return {"schema": 1, "tools": paths, "workers": reports}


def collect(urls, spec, read=fetch):
    if not isinstance(urls, dict) or not urls or any(not isinstance(url, str) for url in urls.values()):
        raise ValueError("CI_LINUX_SANDBOX_STATUS_URLS must map every eligible Linux worker to its /sandbox URL")
    def read_one(host):
        try:
            return host, read(host, urls[host], spec)
        except Exception as error:
            raise RuntimeError(f"Linux worker runtime {host}: {error}") from error
    with ThreadPoolExecutor(max_workers=4) as executor:
        reports = dict(executor.map(read_one, sorted(urls)))
    return pool_identity(reports, spec)


def check(recorded, current):
    if recorded == current:
        return
    previous = recorded.get("workers", {})
    actual = current.get("workers", {})
    changed = sorted(host for host in previous.keys() | actual.keys() if previous.get(host) != actual.get(host))
    raise ValueError("Linux worker runtime drift since this step started: " + ", ".join(changed)
                     + ". Drain workers before maintenance and restart the CI step to derive the new key.")


def describe(identity):
    for name in sorted(identity["tools"]):
        variants = {}
        for host, report in identity["workers"].items():
            variant = report["tools"][name].get("sha256", "absent")
            variants.setdefault(variant, []).append(host)
        if len(variants) > 1 or "absent" in variants:
            print(f"Linux worker runtime {name}: " + "; ".join(
                f"{variant} on {','.join(sorted(hosts))}" for variant, hosts in sorted(variants.items())), file=sys.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("collect", "check"))
    args = parser.parse_args()
    spec = json.loads(SPEC.read_text())
    current = collect(json.loads(os.environ.get("CI_LINUX_SANDBOX_STATUS_URLS", "{}")), spec)
    if args.command == "check":
        check(json.loads(os.environ["MONO_LINUX_WORKER_RUNTIME"]), current)
    else:
        describe(current)
        print(canonical(current))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"Linux worker runtime FAILED: {error}", file=sys.stderr)
        sys.exit(1)
