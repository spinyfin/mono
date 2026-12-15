#!/usr/bin/env python3
"""Hub-side driver for the fleet capture feasibility probe.

Reads the ``darwin-arm64`` entries from
``tools/remote-execution/nativelink/release/hosts.json`` in the checkout, copies
``probe.py`` and a built ``Boss.zip`` bundle to each Mac over the pinned
deployment SSH channel, collects each host's JSON report, removes the remote
staging directory, and writes per-host JSON files plus ``summary.json`` and
``summary.md`` for Buildkite artifact upload.

Deliberately does not import or edit anything under
``tools/remote-execution/nativelink/``.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import shlex
import subprocess
import sys
import time
from typing import Optional

SUMMARY_SCHEMA_VERSION = 1
EXPECTED_REPORT_SCHEMA_VERSION = 1
DEFAULT_HOSTS_JSON = Path("tools/remote-execution/nativelink/release/hosts.json")
DEFAULT_PROBE_TIMEOUT_SECONDS = 240.0
DEFAULT_CAPTURE_TIMEOUT_SECONDS = 60.0

_HOST_NAME_RE = re.compile(r"^[a-z][a-z0-9-]*$")
_USER_NAME_RE = re.compile(r"^[a-z][a-z0-9_-]*$")

REQUIRED_REPORT_TOP_LEVEL_KEYS = frozenset({
    "schema_version",
    "collected_at_utc",
    "hostname",
    "current_user",
    "console_session",
    "power_and_lock",
    "displays",
    "versions",
    "render_profile",
    "boss_capture",
    "launch_services",
    "cleanup",
})


@dataclass(frozen=True)
class RemoteCommandResult:
    returncode: int
    stdout: str
    stderr: str


def ssh_options(identity: Path, known_hosts: Path) -> list[str]:
    """Return the exact pinned SSH/SCP options used by the NativeLink controller."""
    return [
        "-o", "BatchMode=yes",
        "-o", "ConnectTimeout=10",
        "-o", "StrictHostKeyChecking=yes",
        "-o", "IdentitiesOnly=yes",
        "-o", f"UserKnownHostsFile={known_hosts}",
        "-i", str(identity),
    ]


class SshTransport:
    """Pinned SSH/SCP transport to fleet hosts."""

    def __init__(self, identity: Path, known_hosts: Path):
        self.identity = Path(identity)
        self.known_hosts = Path(known_hosts)
        self.options = ssh_options(self.identity, self.known_hosts)

    @staticmethod
    def address(host: dict) -> str:
        return f"{host['user']}@{host['name']}"

    def run(
        self,
        host: dict,
        args: list[str],
        *,
        timeout: Optional[float] = DEFAULT_PROBE_TIMEOUT_SECONDS,
    ) -> RemoteCommandResult:
        cmd = ["ssh", *self.options, self.address(host), shlex.join(map(str, args))]
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return RemoteCommandResult(
            returncode=proc.returncode,
            stdout=proc.stdout,
            stderr=proc.stderr,
        )

    def copy(
        self,
        host: dict,
        source: Path,
        remote_destination: str,
        *,
        timeout: Optional[float] = 120.0,
    ) -> None:
        cmd = ["scp", *self.options, str(source), f"{self.address(host)}:{remote_destination}"]
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip()
            raise RuntimeError(
                f"scp to {host['name']}:{remote_destination} failed (exit {proc.returncode})"
                + (f": {detail}" if detail else "")
            )


def load_darwin_hosts(hosts_json_path: Path, selected_names: Optional[list[str]] = None) -> list[dict]:
    """Read and validate ``darwin-arm64`` host entries from ``hosts.json``."""
    raw = json.loads(Path(hosts_json_path).read_text(encoding="utf-8"))
    if not isinstance(raw, dict) or not isinstance(raw.get("hosts"), list):
        raise ValueError(f"Invalid hosts inventory structure in {hosts_json_path}")

    seen_names: set[str] = set()
    darwin_hosts: list[dict] = []
    for entry in raw["hosts"]:
        if not isinstance(entry, dict):
            raise ValueError("Host inventory entry must be an object")
        name = entry.get("name", "")
        if not isinstance(name, str) or not _HOST_NAME_RE.fullmatch(name) or name in seen_names:
            raise ValueError(f"Invalid or duplicate host name: {name!r}")
        seen_names.add(name)

        user = entry.get("user", "")
        if not isinstance(user, str) or not _USER_NAME_RE.fullmatch(user):
            raise ValueError(f"Invalid login user for {name}: {user!r}")

        platform = entry.get("platform", "")
        if platform not in ("darwin-arm64", "linux-x86_64"):
            raise ValueError(f"Unsupported platform for {name}: {platform!r}")

        home = entry.get("home", "")
        home_path = Path(home) if isinstance(home, str) and home else None
        if home_path is None or not home_path.is_absolute() or ".." in home_path.parts:
            raise ValueError(f"Invalid home path for {name}: {home!r}")

        if platform == "darwin-arm64":
            darwin_hosts.append({
                "name": name,
                "platform": platform,
                "user": user,
                "home": home,
            })

    if not darwin_hosts:
        raise ValueError(f"No darwin-arm64 hosts found in {hosts_json_path}")

    if selected_names:
        by_name = {h["name"]: h for h in darwin_hosts}
        unknown = [name for name in selected_names if name not in by_name]
        if unknown:
            raise ValueError("Unknown or non-darwin host(s): " + ", ".join(unknown))
        return [by_name[name] for name in selected_names]

    return darwin_hosts


def validate_report_schema(report: object) -> list[str]:
    """Return a list of schema violations for a host probe JSON report."""
    errors: list[str] = []
    if not isinstance(report, dict):
        return ["report root must be a JSON object"]
    missing = sorted(REQUIRED_REPORT_TOP_LEVEL_KEYS - set(report.keys()))
    if missing:
        errors.append("missing top-level keys: " + ", ".join(missing))
    if report.get("schema_version") != EXPECTED_REPORT_SCHEMA_VERSION:
        errors.append(
            f"unexpected schema_version {report.get('schema_version')!r}, "
            f"expected {EXPECTED_REPORT_SCHEMA_VERSION}"
        )
    for section in (
        "current_user",
        "console_session",
        "power_and_lock",
        "displays",
        "versions",
        "render_profile",
        "boss_capture",
        "launch_services",
        "cleanup",
    ):
        if section in report and not isinstance(report[section], dict):
            errors.append(f"section {section!r} must be an object")
    if isinstance(report.get("displays"), dict):
        if not isinstance(report["displays"].get("items"), list):
            errors.append("displays.items must be a list")
    if isinstance(report.get("console_session"), dict):
        if not isinstance(report["console_session"].get("aqua_session_active"), bool):
            errors.append("console_session.aqua_session_active must be a boolean")
    if isinstance(report.get("launch_services"), dict):
        if not isinstance(report["launch_services"].get("absent_after_unregister"), bool):
            errors.append("launch_services.absent_after_unregister must be a boolean")
    return errors


def probe_host(
    host: dict,
    *,
    transport,
    probe_script: Path,
    boss_zip: Path,
    capture_timeout: float = DEFAULT_CAPTURE_TIMEOUT_SECONDS,
    probe_timeout: float = DEFAULT_PROBE_TIMEOUT_SECONDS,
) -> dict:
    """Copy probe + Boss.zip to one host, run probe.py, and always clean up remote staging."""
    host_name = host["name"]
    started = time.monotonic()
    remote_dir: Optional[str] = None
    remote_cleanup_ok = False
    remote_cleanup_error: Optional[str] = None
    probe_stderr = ""

    envelope: Optional[dict] = None

    def _error_envelope(message: str) -> dict:
        return {
            "host": host_name,
            "platform": host["platform"],
            "user": host["user"],
            "driver_status": "error",
            "driver_duration_ms": int(round((time.monotonic() - started) * 1000)),
            "driver_error": message,
            "probe_stderr_tail": probe_stderr[-4000:],
            "remote_staging_cleaned": False,
            "remote_staging_cleanup_error": None,
            "report": None,
        }

    try:
        mktemp_res = transport.run(
            host,
            ["mktemp", "-d", "/tmp/capture-feasibility-probe.XXXXXX"],
            timeout=30.0,
        )
        if mktemp_res.returncode != 0:
            detail = (mktemp_res.stderr or mktemp_res.stdout).strip()
            envelope = _error_envelope(
                f"remote mktemp failed (exit {mktemp_res.returncode})"
                + (f": {detail}" if detail else "")
            )
        else:
            candidate_dir = mktemp_res.stdout.strip()
            if not candidate_dir.startswith("/tmp/capture-feasibility-probe.") or "\n" in candidate_dir:
                envelope = _error_envelope(f"unexpected remote temp directory: {candidate_dir!r}")
            else:
                remote_dir = candidate_dir
                remote_probe = f"{remote_dir}/probe.py"
                remote_boss_zip = f"{remote_dir}/Boss.zip"
                transport.copy(host, probe_script, remote_probe)
                transport.copy(host, boss_zip, remote_boss_zip)

                probe_res = transport.run(
                    host,
                    [
                        "python3",
                        "-B",
                        remote_probe,
                        "--boss-zip",
                        remote_boss_zip,
                        "--host-name",
                        host_name,
                        "--capture-timeout",
                        str(capture_timeout),
                    ],
                    timeout=probe_timeout,
                )
                probe_stderr = probe_res.stderr or ""
                if probe_res.returncode != 0:
                    detail = (probe_res.stderr or probe_res.stdout).strip()
                    envelope = _error_envelope(
                        f"remote probe.py failed (exit {probe_res.returncode})"
                        + (f": {detail}" if detail else "")
                    )
                else:
                    try:
                        report = json.loads(probe_res.stdout)
                    except json.JSONDecodeError as exc:
                        envelope = _error_envelope(f"remote probe.py emitted invalid JSON: {exc}")
                    else:
                        schema_errors = validate_report_schema(report)
                        if schema_errors:
                            envelope = _error_envelope(
                                "report schema validation failed: " + "; ".join(schema_errors)
                            )
                        else:
                            envelope = {
                                "host": host_name,
                                "platform": host["platform"],
                                "user": host["user"],
                                "driver_status": "ok",
                                "driver_duration_ms": int(round((time.monotonic() - started) * 1000)),
                                "driver_error": None,
                                "probe_stderr_tail": probe_stderr[-4000:],
                                "remote_staging_cleaned": False,
                                "remote_staging_cleanup_error": None,
                                "report": report,
                            }
    except subprocess.TimeoutExpired as exc:
        envelope = _error_envelope(f"SSH/SCP timed out: {exc}")
    except Exception as exc:
        envelope = _error_envelope(str(exc))
    finally:
        if remote_dir is not None:
            try:
                rm_res = transport.run(host, ["rm", "-rf", "--", remote_dir], timeout=30.0)
                if rm_res.returncode == 0:
                    remote_cleanup_ok = True
                else:
                    remote_cleanup_error = (rm_res.stderr or rm_res.stdout).strip() or (
                        f"rm exited {rm_res.returncode}"
                    )
            except Exception as exc:
                remote_cleanup_error = str(exc)

    assert envelope is not None
    envelope["remote_staging_cleaned"] = remote_cleanup_ok if remote_dir is not None else True
    envelope["remote_staging_cleanup_error"] = remote_cleanup_error
    return envelope


def _summarize_host(envelope: dict) -> dict:
    report = envelope.get("report")
    if envelope.get("driver_status") != "ok" or not isinstance(report, dict):
        return {
            "host": envelope["host"],
            "driver_status": envelope.get("driver_status", "error"),
            "driver_duration_ms": envelope.get("driver_duration_ms"),
            "console_user": None,
            "aqua_session_active": False,
            "screen_locked": None,
            "display_count": 0,
            "macos_version": None,
            "xcode_version": None,
            "capture_ok": False,
            "capture_ms": None,
            "png_bytes": None,
            "png_dimensions": None,
            "lsregister_ok": False,
            "lsregister_absent_after_unregister": False,
            "temp_dir_absent": None,
            "error": envelope.get("driver_error"),
        }

    cs = report.get("console_session") or {}
    displays = report.get("displays") or {}
    versions = report.get("versions") or {}
    capture = report.get("boss_capture") or {}
    ls = report.get("launch_services") or {}
    cleanup = report.get("cleanup") or {}

    png_w = capture.get("png_width")
    png_h = capture.get("png_height")
    png_dims = f"{png_w}x{png_h}" if png_w and png_h else None
    timings = capture.get("timings_ms") or {}
    first_error = (
        capture.get("error")
        or ls.get("error")
        or ls.get("cleanup_error")
        or cleanup.get("error")
        or cs.get("error")
        or displays.get("error")
    )

    return {
        "host": envelope["host"],
        "driver_status": "ok",
        "driver_duration_ms": envelope.get("driver_duration_ms"),
        "console_user": cs.get("console_user"),
        "aqua_session_active": bool(cs.get("aqua_session_active")),
        "screen_locked": cs.get("screen_locked"),
        "display_count": displays.get("count", 0),
        "macos_version": (versions.get("macos") or {}).get("product_version"),
        "xcode_version": (versions.get("xcode") or {}).get("version"),
        "capture_ok": bool(capture.get("ok")),
        "capture_ms": timings.get("capture_ms"),
        "png_bytes": capture.get("png_bytes"),
        "png_dimensions": png_dims,
        "lsregister_ok": bool(ls.get("ok")),
        "lsregister_absent_after_unregister": bool(ls.get("absent_after_unregister")),
        "temp_dir_absent": cleanup.get("temp_dir_absent"),
        "error": first_error,
    }


def render_summary_markdown(summary: dict) -> str:
    lines = [
        "# Fleet Capture Feasibility Probe Summary",
        "",
        f"- Generated (UTC): `{summary['generated_at_utc']}`",
        f"- Inventory: `{summary['hosts_json']}`",
        f"- Hosts probed: `{summary['counts']['total']}` "
        f"(driver ok: `{summary['counts']['driver_ok']}`, "
        f"driver errors: `{summary['counts']['driver_errors']}`, "
        f"Aqua active: `{summary['counts']['aqua_active']}`, "
        f"capture ok: `{summary['counts']['capture_ok']}`, "
        f"LaunchServices clean: `{summary['counts']['lsregister_ok']}`)",
        "",
        "| Host | Driver | Console | Aqua | Locked | Displays | macOS | Xcode | Capture | PNG | LS Clean | Error |",
        "| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |",
    ]
    for row in summary["hosts"]:
        png_cell = (
            f"{row['png_dimensions']} ({row['png_bytes']} B)"
            if row["png_dimensions"] and row["png_bytes"] is not None
            else "-"
        )
        capture_cell = (
            f"ok ({row['capture_ms']} ms)"
            if row["capture_ok"]
            else "fail"
        )
        err = (row["error"] or "").replace("|", "\\|").replace("\n", " ")
        lines.append(
            f"| {row['host']} | {row['driver_status']} | {row['console_user'] or '-'} | "
            f"{row['aqua_session_active']} | {row['screen_locked']} | {row['display_count']} | "
            f"{row['macos_version'] or '-'} | {row['xcode_version'] or '-'} | {capture_cell} | "
            f"{png_cell} | {row['lsregister_ok']} | {err or '-'} |"
        )
    lines.append("")
    return "\n".join(lines)


def run_fleet_probe(
    *,
    hosts_json: Path,
    boss_zip: Path,
    output_dir: Path,
    transport,
    probe_script: Optional[Path] = None,
    selected_hosts: Optional[list[str]] = None,
    capture_timeout: float = DEFAULT_CAPTURE_TIMEOUT_SECONDS,
    probe_timeout: float = DEFAULT_PROBE_TIMEOUT_SECONDS,
) -> tuple[dict, int]:
    """Probe every selected darwin-arm64 host and write per-host + summary artifacts."""
    script_path = probe_script or Path(__file__).with_name("probe.py")
    if not script_path.is_file():
        raise FileNotFoundError(f"Host probe script not found: {script_path}")
    if not Path(boss_zip).is_file():
        raise FileNotFoundError(f"Boss.zip bundle not found: {boss_zip}")

    hosts = load_darwin_hosts(hosts_json, selected_names=selected_hosts)
    hosts_dir = Path(output_dir) / "hosts"
    hosts_dir.mkdir(parents=True, exist_ok=True)

    envelopes: list[dict] = []
    for host in hosts:
        print(f"--- Probing {host['name']} ({host['user']}@{host['name']})", flush=True)
        envelope = probe_host(
            host,
            transport=transport,
            probe_script=script_path,
            boss_zip=Path(boss_zip),
            capture_timeout=capture_timeout,
            probe_timeout=probe_timeout,
        )
        envelopes.append(envelope)
        host_out = hosts_dir / f"{host['name']}.json"
        host_out.write_text(json.dumps(envelope, indent=2, sort_keys=True) + "\n", encoding="utf-8")

    rows = [_summarize_host(env) for env in envelopes]
    summary = {
        "schema_version": SUMMARY_SCHEMA_VERSION,
        "generated_at_utc": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "hosts_json": str(hosts_json),
        "counts": {
            "total": len(rows),
            "driver_ok": sum(1 for r in rows if r["driver_status"] == "ok"),
            "driver_errors": sum(1 for r in rows if r["driver_status"] != "ok"),
            "aqua_active": sum(1 for r in rows if r["aqua_session_active"]),
            "displays_attached": sum(1 for r in rows if (r["display_count"] or 0) > 0),
            "capture_ok": sum(1 for r in rows if r["capture_ok"]),
            "lsregister_ok": sum(1 for r in rows if r["lsregister_ok"]),
        },
        "hosts": rows,
    }
    summary_json_path = Path(output_dir) / "summary.json"
    summary_md_path = Path(output_dir) / "summary.md"
    summary_json_path.write_text(json.dumps(summary, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    summary_md_path.write_text(render_summary_markdown(summary), encoding="utf-8")

    exit_code = 0 if summary["counts"]["driver_errors"] == 0 else 1
    return summary, exit_code


def main(argv: Optional[list[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--hosts-json",
        type=Path,
        default=DEFAULT_HOSTS_JSON,
        help="Path to tools/remote-execution/nativelink/release/hosts.json",
    )
    parser.add_argument("--boss-zip", type=Path, required=True, help="Path to built Boss.zip archive")
    parser.add_argument("--identity", type=Path, required=True, help="SSH private key file")
    parser.add_argument("--known-hosts", type=Path, required=True, help="Pinned SSH known_hosts file")
    parser.add_argument("--output-dir", type=Path, required=True, help="Directory for JSON and summary artifacts")
    parser.add_argument(
        "--hosts",
        help="Optional comma-separated subset of darwin-arm64 host names from hosts.json",
    )
    parser.add_argument(
        "--capture-timeout",
        type=float,
        default=DEFAULT_CAPTURE_TIMEOUT_SECONDS,
        help="Per-host isolated Boss capture timeout in seconds",
    )
    parser.add_argument(
        "--probe-timeout",
        type=float,
        default=DEFAULT_PROBE_TIMEOUT_SECONDS,
        help="Per-host SSH probe timeout in seconds",
    )
    args = parser.parse_args(argv)

    selected = [h.strip() for h in args.hosts.split(",") if h.strip()] if args.hosts else None
    transport = SshTransport(args.identity, args.known_hosts)
    summary, exit_code = run_fleet_probe(
        hosts_json=args.hosts_json,
        boss_zip=args.boss_zip,
        output_dir=args.output_dir,
        transport=transport,
        selected_hosts=selected,
        capture_timeout=args.capture_timeout,
        probe_timeout=args.probe_timeout,
    )
    print(render_summary_markdown(summary), flush=True)
    return exit_code


if __name__ == "__main__":
    raise SystemExit(main())
