#!/usr/bin/env python3
"""Install, update, or verify fseventsd monitoring and the root watchdog on this Mac.

Normal host rollout and upgrade path (needs sudo once per host):
  sudo /usr/bin/python3 <checkout>/tools/remote-execution/fseventsd/install-fseventsd-monitor.py

When run as root via sudo:
  1. Installs the root LaunchDaemon com.brianduff.fseventsd-watchdog
     (/usr/local/libexec/fseventsd-monitor/fseventsd_watchdog.py, its config,
     and /Library/LaunchDaemons/com.brianduff.fseventsd-watchdog.plist),
     kickstarts it, and waits for a completed state write.
  2. Drops privileges to SUDO_USER (or --user) to install/update the user
     LaunchAgent com.brianduff.fseventsd-monitor under ~/.local/lib/fseventsd-monitor/
     without creating root-owned files in $HOME, auto-discovering the host's
     Tailscale IPv4 from existing fseventsd-monitor.json or node_exporter.args
     when --listen-address is omitted.
  3. Verifies end-to-end that the root watchdog is installed, matches the
     repository script, has a fresh healthy state file, and that the exporter
     reports fseventsd_up=1 and fseventsd_watchdog_up=1 on /metrics.

When run without root (or with --check):
  Updates the user LaunchAgent (unless --check) and runs the same verification,
  failing loudly (exit 1) if com.brianduff.fseventsd-watchdog is missing,
  drifted from the repository script, stopped, or stale.

The optional root-only Mach port collector (fseventsd_clients.py) remains
separate; see ../README.md.
"""

import argparse
import importlib.util
import json
import os
import plistlib
import pwd
import re
import shutil
import subprocess
import sys
import time
import urllib.request
from pathlib import Path

LABEL = "com.brianduff.fseventsd-monitor"
PORT = 9112
DEFAULT_WATCHDOG_MAX_AGE = 900
NODE_EXPORTER_ARGS_PATHS = (
    Path("/opt/homebrew/etc/node_exporter.args"),
    Path("/usr/local/etc/node_exporter.args"),
)
_NODE_LISTEN_RE = re.compile(r"^--web\.listen-address=(.+):9100$")


def _load_watchdog_installer():
    here = Path(__file__).resolve().parent
    spec = importlib.util.spec_from_file_location(
        "_install_fseventsd_watchdog", here / "install-fseventsd-watchdog.py"
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def plan(home, listen_address, port=PORT, overrides=None):
    """Where everything goes, the config and the launchd job; touches nothing."""
    destination = home / ".local/lib/fseventsd-monitor"
    log_dir = home / "Library/Logs/fseventsd-monitor"
    config_path = destination / "fseventsd-monitor.json"
    config = dict(port=port, listen_address=listen_address)
    config.update(overrides or {})
    job = dict(
        Label=LABEL,
        ProgramArguments=["/usr/bin/python3", str(destination / "fseventsd_exporter.py"),
                          str(config_path)],
        WorkingDirectory="/",
        RunAtLoad=True,
        KeepAlive=True,
        ThrottleInterval=10,
        StandardOutPath=str(log_dir / "exporter.log"),
        StandardErrorPath=str(log_dir / "exporter.log"),
    )
    return dict(destination=destination, log_dir=log_dir, config_path=config_path,
                config=config, job=job,
                plist_path=home / "Library/LaunchAgents" / f"{LABEL}.plist")


def discover_listen_address(home, explicit=None, node_exporter_args_paths=NODE_EXPORTER_ARGS_PATHS):
    """Resolve the Tailscale IPv4 from CLI, existing exporter config, or node_exporter.args."""
    if explicit and explicit.strip():
        return explicit.strip()
    existing_config = Path(home) / ".local/lib/fseventsd-monitor/fseventsd-monitor.json"
    if existing_config.is_file():
        try:
            saved = json.loads(existing_config.read_text()).get("listen_address", "")
            if isinstance(saved, str) and saved.strip():
                return saved.strip()
        except (OSError, ValueError, TypeError):
            pass
    for args_path in node_exporter_args_paths:
        path = Path(args_path)
        if not path.is_file():
            continue
        try:
            for line in path.read_text().splitlines():
                match = _NODE_LISTEN_RE.match(line.strip())
                if match and match.group(1).strip():
                    return match.group(1).strip()
        except OSError:
            continue
    raise ValueError(
        "could not determine host listen address from existing fseventsd-monitor.json "
        "or node_exporter.args; pass --listen-address <tailscale-ipv4>"
    )


def resolve_target_user(explicit_user=None):
    """Return (username, uid, gid, home_path) for the unprivileged LaunchAgent owner."""
    if os.geteuid() != 0:
        entry = pwd.getpwuid(os.getuid())
        return entry.pw_name, entry.pw_uid, entry.pw_gid, Path(entry.pw_dir)
    username = (explicit_user or os.environ.get("SUDO_USER") or "").strip()
    if not username or username == "root":
        raise ValueError(
            "running as root requires SUDO_USER (invoke via `sudo`) or `--user <login-user>` "
            "so com.brianduff.fseventsd-monitor installs into the logged-in user's LaunchAgents"
        )
    entry = pwd.getpwnam(username)
    if entry.pw_uid == 0:
        raise ValueError(f"refusing root uid 0 for user LaunchAgent owner {username!r}")
    return entry.pw_name, entry.pw_uid, entry.pw_gid, Path(entry.pw_dir)


def _parse_metric_samples(metrics_text):
    parsed = {}
    for line in metrics_text.splitlines():
        if not line or line.startswith("#") or " " not in line:
            continue
        name, raw_value = line.rsplit(" ", 1)
        try:
            parsed[name] = float(raw_value)
        except ValueError:
            continue
    return parsed


def _default_fetch_metrics(port):
    last_error = None
    for _attempt in range(200):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{port}/metrics", timeout=5) as response:
                text = response.read().decode()
            if "fseventsd_pid " in text:
                return text
        except OSError as error:
            last_error = error
        time.sleep(0.1)
    raise RuntimeError(f"exporter did not answer with fseventsd_pid on 127.0.0.1:{port}: {last_error}")


def verify_host(port=PORT, watchdog_steps=None, repo_watchdog_script=None,
                max_age=DEFAULT_WATCHDOG_MAX_AGE, now=None, fetch_metrics=None,
                check_launchctl=None):
    """Fail loudly if the root watchdog or user exporter is missing, drifted, or unhealthy."""
    wd_mod = _load_watchdog_installer()
    wd_steps = watchdog_steps or wd_mod.plan()
    repair_cmd = f"sudo /usr/bin/python3 {Path(__file__).resolve()}"

    plist_path = Path(wd_steps["plist_path"])
    script_path = Path(wd_steps["script_path"])
    state_file = Path(wd_steps["state_file"])
    log_path = Path(wd_steps["log_path"])

    if not plist_path.is_file():
        raise RuntimeError(
            f"fseventsd watchdog is NOT installed (missing {plist_path}); run: {repair_cmd}"
        )
    if not script_path.is_file() or not os.access(script_path, os.X_OK):
        raise RuntimeError(
            f"fseventsd watchdog script is missing or not executable ({script_path}); "
            f"run: {repair_cmd}"
        )
    if repo_watchdog_script is not None:
        expected_bytes = Path(repo_watchdog_script).read_bytes()
        installed_bytes = script_path.read_bytes()
        if installed_bytes != expected_bytes:
            raise RuntimeError(
                f"installed {script_path} differs from repository copy {repo_watchdog_script}; "
                f"re-run with sudo to upgrade the root watchdog: {repair_cmd}"
            )

    if check_launchctl is not None:
        ok, detail = check_launchctl()
        if not ok:
            raise RuntimeError(
                f"launchd job system/{wd_mod.LABEL} is not loaded ({detail}); run: {repair_cmd}"
            )
    elif os.geteuid() == 0:
        proc = subprocess.run(
            ["/bin/launchctl", "print", f"system/{wd_mod.LABEL}"],
            capture_output=True, text=True,
        )
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip() or f"exit {proc.returncode}"
            raise RuntimeError(
                f"launchd job system/{wd_mod.LABEL} is not loaded ({detail}); run: {repair_cmd}"
            )

    if not state_file.is_file():
        raise RuntimeError(
            f"fseventsd watchdog state file {state_file} is missing (daemon has never run); "
            f"see {log_path} or run: {repair_cmd}"
        )
    try:
        state = json.loads(state_file.read_text())
        if not isinstance(state, dict):
            raise ValueError("state root is not a JSON object")
        ts = float(state["timestamp"])
        last_action = str(state.get("last_action", ""))
    except (OSError, ValueError, KeyError, TypeError) as error:
        raise RuntimeError(
            f"fseventsd watchdog state file {state_file} is unreadable ({error}); "
            f"see {log_path} or run: {repair_cmd}"
        ) from error

    current_time = float(now() if callable(now) else (time.time() if now is None else now))
    age = current_time - ts
    if ts <= 0 or last_action in ("", "init", "restart_pending"):
        raise RuntimeError(
            f"fseventsd watchdog state at {state_file} has not completed a check "
            f"(last_action={last_action!r}); see {log_path}"
        )
    if last_action == "restart_failed":
        raise RuntimeError(
            f"fseventsd watchdog recorded restart_failed in {state_file}; inspect {log_path}"
        )
    if age > max_age:
        raise RuntimeError(
            f"fseventsd watchdog state at {state_file} is stale ({age:.0f}s old > {max_age}s max); "
            f"daemon is stopped or wedged. Inspect {log_path} or run: {repair_cmd}"
        )

    metrics_text = (fetch_metrics or _default_fetch_metrics)(port)
    metric_values = _parse_metric_samples(metrics_text)
    if metric_values.get("fseventsd_up") != 1.0:
        raise RuntimeError(f"exporter on port {port} reported fseventsd_up != 1")
    if metric_values.get("fseventsd_watchdog_installed") != 1.0:
        raise RuntimeError(
            f"exporter on port {port} reported fseventsd_watchdog_installed != 1; "
            f"ensure exporter is updated and {plist_path} + {script_path} exist"
        )
    if metric_values.get("fseventsd_watchdog_up") != 1.0:
        raise RuntimeError(
            f"exporter on port {port} reported fseventsd_watchdog_up != 1; "
            f"inspect {state_file} and {log_path}"
        )
    return metrics_text


def install_exporter_as_current_user(listen_address, port=PORT, overrides=None, source_dir=None):
    """Install/update ~/.local/lib/fseventsd-monitor and kickstart gui/<uid> LaunchAgent."""
    steps = plan(Path.home(), listen_address, port, overrides)
    source = Path(source_dir) if source_dir is not None else Path(__file__).resolve().parent
    steps["destination"].mkdir(parents=True, exist_ok=True)
    steps["log_dir"].mkdir(parents=True, exist_ok=True)
    steps["plist_path"].parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source / "fseventsd_exporter.py",
                    steps["destination"] / "fseventsd_exporter.py")
    steps["config_path"].write_text(json.dumps(steps["config"], indent=2) + "\n")
    with steps["plist_path"].open("wb") as output:
        plistlib.dump(steps["job"], output)
    domain = f"gui/{os.getuid()}"
    subprocess.run(["/bin/launchctl", "bootout", f"{domain}/{LABEL}"], check=False,
                   capture_output=True)
    # bootout returns before launchd has finished removing a running job.
    for attempt in range(100):
        result = subprocess.run(["/bin/launchctl", "bootstrap", domain, str(steps["plist_path"])],
                                capture_output=True, text=True)
        if result.returncode == 0:
            break
        if attempt == 99:
            raise RuntimeError(result.stderr)
        time.sleep(0.1)
    # A RunAtLoad job may remain a pending speculative launch on an idle Mac.
    subprocess.run(["/bin/launchctl", "kickstart", f"{domain}/{LABEL}"], check=True)
    metrics = _default_fetch_metrics(port)
    return steps, metrics


def _run_exporter_install_for_user(username, uid, gid, home, listen_address, port, config_json):
    """Run --exporter-only in a child process after dropping root privileges to target user."""
    cmd = [
        sys.executable,
        str(Path(__file__).resolve()),
        "--exporter-only",
        "--listen-address",
        listen_address,
        "--port",
        str(port),
    ]
    if config_json:
        cmd.extend(["--config", config_json])

    env = dict(os.environ, HOME=str(home), USER=username, LOGNAME=username)
    env.pop("SUDO_USER", None)
    env.pop("SUDO_UID", None)
    env.pop("SUDO_GID", None)

    def drop_privileges():
        os.initgroups(username, gid)
        os.setgid(gid)
        os.setuid(uid)

    subprocess.run(cmd, env=env, preexec_fn=drop_privileges, check=True)


def _print_summary(metrics_text):
    prefixes = (
        "fseventsd_up ",
        "fseventsd_pid ",
        "fseventsd_phys_footprint_bytes ",
        "fseventsd_watchdog_installed ",
        "fseventsd_watchdog_up ",
        "fseventsd_watchdog_restarts_total ",
        "fseventsd_watchdog_threshold_bytes ",
    )
    selected = [line for line in metrics_text.splitlines() if line.startswith(prefixes)]
    if selected:
        print("\n".join(selected))


def install(args):
    source = Path(__file__).resolve().parent
    wd_mod = _load_watchdog_installer()
    exporter_overrides = json.loads(args.config) if args.config else {}
    wd_overrides = json.loads(args.watchdog_config) if args.watchdog_config else {}
    wd_steps = wd_mod.plan(
        threshold_mb=args.threshold_mb,
        clear_threshold_mb=args.clear_threshold_mb,
        min_restart_interval_minutes=args.min_restart_interval_minutes,
        check_interval_seconds=args.check_interval_seconds,
        overrides=wd_overrides,
    )

    if args.check:
        repo_wd = None if args.no_source_match else (source / "fseventsd_watchdog.py")
        metrics_text = verify_host(
            port=args.port,
            watchdog_steps=wd_steps,
            repo_watchdog_script=repo_wd,
        )
        _print_summary(metrics_text)
        return

    if args.print_plan:
        target_home = Path.home()
        if os.geteuid() == 0 and (args.user or os.environ.get("SUDO_USER")):
            _, _, _, target_home = resolve_target_user(args.user)
        listen_addr = args.listen_address or "<tailscale-ipv4>"
        exp_steps = plan(target_home, listen_addr, args.port, exporter_overrides)
        print(json.dumps(wd_steps["config"], indent=2, sort_keys=True))
        print(plistlib.dumps(wd_steps["job"]).decode(), end="")
        print(json.dumps(exp_steps["config"], indent=2, sort_keys=True))
        print(plistlib.dumps(exp_steps["job"]).decode(), end="")
        return

    if args.exporter_only:
        if os.geteuid() == 0:
            raise RuntimeError("--exporter-only must run as the target non-root user")
        listen_address = discover_listen_address(Path.home(), args.listen_address)
        exp_steps, _ = install_exporter_as_current_user(
            listen_address, port=args.port, overrides=exporter_overrides, source_dir=source
        )
        print(exp_steps["config_path"].read_text(), end="")
        return

    if os.geteuid() == 0:
        username, uid, gid, home = resolve_target_user(args.user)
        listen_address = discover_listen_address(home, args.listen_address)
        wd_mod.install_steps(wd_steps, source_dir=source)
        _run_exporter_install_for_user(
            username, uid, gid, home, listen_address, args.port, args.config
        )
        metrics_text = verify_host(
            port=args.port,
            watchdog_steps=wd_steps,
            repo_watchdog_script=source / "fseventsd_watchdog.py",
        )
        print(wd_steps["config_path"].read_text(), end="")
        _print_summary(metrics_text)
        return

    listen_address = discover_listen_address(Path.home(), args.listen_address)
    exp_steps, _ = install_exporter_as_current_user(
        listen_address, port=args.port, overrides=exporter_overrides, source_dir=source
    )
    print(exp_steps["config_path"].read_text(), end="")
    metrics_text = verify_host(
        port=args.port,
        watchdog_steps=wd_steps,
        repo_watchdog_script=source / "fseventsd_watchdog.py",
    )
    _print_summary(metrics_text)


def build_parser():
    wd_mod = _load_watchdog_installer()
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--listen-address", default=None,
                        help="this host's Tailscale IPv4 (auto-discovered from existing "
                             "fseventsd-monitor.json or node_exporter.args when omitted)")
    parser.add_argument("--port", type=int, default=PORT)
    parser.add_argument("--user", default=None,
                        help="unprivileged user owning com.brianduff.fseventsd-monitor when "
                             "run as root (defaults to SUDO_USER)")
    parser.add_argument("--config", help="JSON object of exporter settings to override")
    parser.add_argument("--threshold-mb", type=float, default=wd_mod.DEFAULT_THRESHOLD_MB,
                        help=f"watchdog footprint threshold in MiB (default {wd_mod.DEFAULT_THRESHOLD_MB})")
    parser.add_argument("--clear-threshold-mb", type=float, default=None,
                        help="watchdog hysteresis clear threshold in MiB "
                             "(default 75%% of --threshold-mb)")
    parser.add_argument("--min-restart-interval-minutes", type=float,
                        default=wd_mod.DEFAULT_MIN_RESTART_INTERVAL_MINUTES,
                        help="minimum minutes between watchdog restarts "
                             f"(default {wd_mod.DEFAULT_MIN_RESTART_INTERVAL_MINUTES})")
    parser.add_argument("--check-interval-seconds", type=int,
                        default=wd_mod.DEFAULT_CHECK_INTERVAL_SECONDS,
                        help="watchdog launchd StartInterval in seconds "
                             f"(default {wd_mod.DEFAULT_CHECK_INTERVAL_SECONDS})")
    parser.add_argument("--watchdog-config",
                        help="JSON object of watchdog settings to override")
    parser.add_argument("--check", action="store_true",
                        help="verify that both the root watchdog and user exporter are "
                             "installed and healthy without modifying anything")
    parser.add_argument("--no-source-match", action="store_true",
                        help="with --check, skip comparing installed watchdog script bytes "
                             "against this checkout")
    parser.add_argument("--print-plan", action="store_true",
                        help="print planned watchdog and exporter configs/plists without installing")
    parser.add_argument("--exporter-only", action="store_true",
                        help=argparse.SUPPRESS)
    return parser


if __name__ == "__main__":
    try:
        install(build_parser().parse_args())
    except Exception as error:
        print(f"ERROR: {error}", file=sys.stderr)
        sys.exit(1)
