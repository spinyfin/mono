#!/usr/bin/env python3
"""Verify on macOS hardware whether a system LaunchDaemon with UserName bypasses Local Network privacy.

Runs a harmless, freshly compiled non-Apple Mach-O TCP probe (never the
production worker) against the NativeLink hub under three throwaway launchd
configurations and cleans up every service, plist, and temporary file on exit:

  1. agent_user  : gui/<uid>/com.brianduff.nativelink.lnp-probe-agent
                   (negative control: expected to fail with EHOSTUNREACH / errno 65)
  2. daemon_root : system/com.brianduff.nativelink.lnp-probe-daemon-root
                   (root system LaunchDaemon control)
  3. daemon_user : system/com.brianduff.nativelink.lnp-probe-daemon-user
                   (system LaunchDaemon with UserName=<login-user>, ProcessType=Interactive)

Run interactively on one Mac worker via SSH with TTY allocation:
  ssh -t anaplian 'sudo /usr/bin/python3 /path/to/verify-launchdaemon-network.py'
"""

import argparse
import errno
import json
import os
from pathlib import Path
import platform
import plistlib
import pwd
import shutil
import signal
import subprocess
import sys
import tempfile
import time

AGENT_LABEL = "com.brianduff.nativelink.lnp-probe-agent"
DAEMON_ROOT_LABEL = "com.brianduff.nativelink.lnp-probe-daemon-root"
DAEMON_USER_LABEL = "com.brianduff.nativelink.lnp-probe-daemon-user"
DEFAULT_HUB_HOST = "rbe.local"
DEFAULT_SPECS = ("50051:http", "50061:tcp")
POLL_SECONDS = 0.1
BOOTOUT_ATTEMPTS = 100
BOOTSTRAP_ATTEMPTS = 100
RESULT_WAIT_ATTEMPTS = 150

PROBE_C_SOURCE = r"""
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <stdio.h>
#include <string.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <unistd.h>

static void json_escape(FILE *out, const char *s) {
    fputc(34, out);
    for (; s && *s; ++s) {
        unsigned char c = (unsigned char)*s;
        if (c == 34 || c == 92) { fputc(92, out); fputc(c, out); }
        else if (c == 10) fputs("\\n", out);
        else if (c == 13) fputs("\\r", out);
        else if (c == 9) fputs("\\t", out);
        else if (c >= 0x20 && c < 0x7f) fputc(c, out);
    }
    fputc(34, out);
}

static int connect_with_timeout(int fd, const struct sockaddr *addr, socklen_t addrlen, int timeout_sec) {
    int flags = fcntl(fd, F_GETFL, 0);
    if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK) < 0) return errno ? errno : EIO;
    if (connect(fd, addr, addrlen) == 0) {
        (void)fcntl(fd, F_SETFL, flags);
        return 0;
    }
    if (errno != EINPROGRESS) return errno ? errno : EIO;
    fd_set wfds;
    FD_ZERO(&wfds);
    FD_SET(fd, &wfds);
    struct timeval tv = {timeout_sec, 0};
    int rc = select(fd + 1, NULL, &wfds, NULL, &tv);
    if (rc == 0) return ETIMEDOUT;
    if (rc < 0) return errno ? errno : EIO;
    int so_error = 0;
    socklen_t len = sizeof(so_error);
    if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_error, &len) < 0) return errno ? errno : EIO;
    (void)fcntl(fd, F_SETFL, flags);
    return so_error;
}

int main(int argc, char **argv) {
    if (argc < 4) return 2;
    const char *host = argv[1];
    const char *out_path = argv[2];
    char tmp_path[1024];
    snprintf(tmp_path, sizeof(tmp_path), "%s.tmp", out_path);
    FILE *out = fopen(tmp_path, "w");
    if (!out) return 1;

    fprintf(out, "{\"uid\":%u,\"euid\":%u,\"host\":", (unsigned)getuid(), (unsigned)geteuid());
    json_escape(out, host);
    fprintf(out, ",\"endpoints\":[");

    for (int i = 3; i < argc; ++i) {
        char spec[128];
        snprintf(spec, sizeof(spec), "%s", argv[i]);
        char *colon = strchr(spec, 58);
        int send_http = 0;
        if (colon) {
            *colon = 0;
            send_http = (strcmp(colon + 1, "http") == 0);
        }
        struct addrinfo hints, *res = NULL;
        memset(&hints, 0, sizeof(hints));
        hints.ai_family = AF_UNSPEC;
        hints.ai_socktype = SOCK_STREAM;
        int gai = getaddrinfo(host, spec, &hints, &res);

        fprintf(out, "{\"port\":");
        json_escape(out, spec);
        fprintf(out, ",\"mode\":");
        json_escape(out, send_http ? "http" : "tcp");
        if (gai != 0) {
            fprintf(out, ",\"ok\":false,\"errno\":0,\"error\":");
            json_escape(out, gai_strerror(gai));
            fprintf(out, ",\"http_status\":\"\",\"attempts\":[]}%s", (i + 1 < argc) ? "," : "");
            continue;
        }

        int ok = 0, chosen_err = 0, first = 1;
        char http_line[128];
        http_line[0] = 0;
        fprintf(out, ",\"attempts\":[");
        for (struct addrinfo *ai = res; ai != NULL; ai = ai->ai_next) {
            char addr_buf[NI_MAXHOST];
            if (getnameinfo(ai->ai_addr, ai->ai_addrlen, addr_buf, sizeof(addr_buf),
                            NULL, 0, NI_NUMERICHOST) != 0) {
                snprintf(addr_buf, sizeof(addr_buf), "unknown");
            }
            const char *family = (ai->ai_family == AF_INET) ? "ipv4" :
                                 (ai->ai_family == AF_INET6) ? "ipv6" : "other";
            int fd = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
            int err = (fd < 0) ? (errno ? errno : EIO) :
                      connect_with_timeout(fd, ai->ai_addr, ai->ai_addrlen, 5);
            if (err == 0 && send_http) {
                struct timeval io_tv = {5, 0};
                (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &io_tv, sizeof(io_tv));
                (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &io_tv, sizeof(io_tv));
                const char *req = "GET /status HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n";
                (void)send(fd, req, strlen(req), 0);
                ssize_t n = recv(fd, http_line, sizeof(http_line) - 1, 0);
                if (n > 0) {
                    http_line[n] = 0;
                    char *eol = strpbrk(http_line, "\r\n");
                    if (eol) *eol = 0;
                }
            }
            if (fd >= 0) close(fd);
            if (!first) fputc(44, out);
            first = 0;
            fprintf(out, "{\"family\":");
            json_escape(out, family);
            fprintf(out, ",\"address\":");
            json_escape(out, addr_buf);
            fprintf(out, ",\"errno\":%d,\"error\":", err);
            json_escape(out, err == 0 ? "" : strerror(err));
            fputc(125, out);
            if (err == 0) { ok = 1; chosen_err = 0; break; }
            if (chosen_err == 0 || err == EHOSTUNREACH || err == ENETUNREACH || err == EACCES || err == EPERM) {
                chosen_err = err;
            }
        }
        freeaddrinfo(res);
        fprintf(out, "],\"ok\":%s,\"errno\":%d,\"error\":", ok ? "true" : "false", chosen_err);
        json_escape(out, chosen_err == 0 ? "" : strerror(chosen_err));
        fprintf(out, ",\"http_status\":");
        json_escape(out, http_line);
        fprintf(out, "}%s", (i + 1 < argc) ? "," : "");
    }
    fprintf(out, "]}\n");
    fflush(out);
    fsync(fileno(out));
    fclose(out);
    return rename(tmp_path, out_path) == 0 ? 0 : 1;
}
"""


def resolve_target_user(explicit_user=None):
    """Return (username, uid, gid, home_path) for the unprivileged worker account."""
    if os.geteuid() != 0:
        entry = pwd.getpwuid(os.getuid())
        return entry.pw_name, entry.pw_uid, entry.pw_gid, Path(entry.pw_dir)
    username = (explicit_user or os.environ.get("SUDO_USER") or "").strip()
    if not username or username == "root":
        raise ValueError(
            "running as root requires SUDO_USER (invoke via `sudo`) or `--user <login-user>`"
        )
    entry = pwd.getpwnam(username)
    if entry.pw_uid == 0:
        raise ValueError(f"refusing root uid 0 for worker account {username!r}")
    return entry.pw_name, entry.pw_uid, entry.pw_gid, Path(entry.pw_dir)


def plan(stage_dir, username, uid, home, hub_host=DEFAULT_HUB_HOST,
         specs=DEFAULT_SPECS, root=Path("/")):
    """Build paths and throwaway launchd plists for the three test cases; touches nothing."""
    stage = Path(stage_dir)
    home = Path(home)
    root = Path(root)
    probe_binary = stage / "probe"
    user_out = stage / "user-out"
    root_out = stage / "root-out"
    worker_dir = home / "nativelink"
    daemon_user_cwd = str(worker_dir) if worker_dir.is_dir() else "/"

    def make_job(label, result_path, log_path, user_name=None, cwd="/"):
        job = {
            "Label": label,
            "ProgramArguments": [str(probe_binary), hub_host, str(result_path), *specs],
            "WorkingDirectory": cwd,
            "ProcessType": "Interactive",
            "RunAtLoad": True,
            "StandardOutPath": str(log_path),
            "StandardErrorPath": str(log_path),
        }
        if user_name is not None:
            job["UserName"] = user_name
        return job

    cases = [
        {
            "name": "agent_user",
            "domain": f"gui/{uid}",
            "label": AGENT_LABEL,
            "target": f"gui/{uid}/{AGENT_LABEL}",
            "plist_path": home / "Library/LaunchAgents" / f"{AGENT_LABEL}.plist",
            "plist_owner_uid": uid,
            "result_path": user_out / "agent_user.json",
            "log_path": user_out / "agent_user.log",
            "job": make_job(
                AGENT_LABEL, user_out / "agent_user.json", user_out / "agent_user.log"
            ),
        },
        {
            "name": "daemon_root",
            "domain": "system",
            "label": DAEMON_ROOT_LABEL,
            "target": f"system/{DAEMON_ROOT_LABEL}",
            "plist_path": root / "Library/LaunchDaemons" / f"{DAEMON_ROOT_LABEL}.plist",
            "plist_owner_uid": 0,
            "result_path": root_out / "daemon_root.json",
            "log_path": root_out / "daemon_root.log",
            "job": make_job(
                DAEMON_ROOT_LABEL, root_out / "daemon_root.json", root_out / "daemon_root.log"
            ),
        },
        {
            "name": "daemon_user",
            "domain": "system",
            "label": DAEMON_USER_LABEL,
            "target": f"system/{DAEMON_USER_LABEL}",
            "plist_path": root / "Library/LaunchDaemons" / f"{DAEMON_USER_LABEL}.plist",
            "plist_owner_uid": 0,
            "result_path": user_out / "daemon_user.json",
            "log_path": user_out / "daemon_user.log",
            "job": make_job(
                DAEMON_USER_LABEL,
                user_out / "daemon_user.json",
                user_out / "daemon_user.log",
                user_name=username,
                cwd=daemon_user_cwd,
            ),
        },
    ]
    return {
        "stage_dir": stage,
        "probe_source": stage / "probe.c",
        "probe_binary": probe_binary,
        "user_out": user_out,
        "root_out": root_out,
        "username": username,
        "uid": uid,
        "hub_host": hub_host,
        "specs": list(specs),
        "cases": cases,
    }


def _all_ok(case_result):
    endpoints = case_result.get("endpoints") or []
    return bool(endpoints) and all(ep.get("ok") is True for ep in endpoints)


def _has_local_network_denial(case_result):
    denial_errnos = {errno.EHOSTUNREACH, errno.ENETUNREACH, errno.EACCES, errno.EPERM}
    for ep in case_result.get("endpoints") or []:
        if not ep.get("ok") and ep.get("errno") in denial_errnos:
            return True
    return False


def classify_results(results, expected_uid):
    """Classify the three probe results into PREMISE_CONFIRMED, PREMISE_FALSE, or INCONCLUSIVE."""
    agent = results.get("agent_user") or {}
    daemon_root = results.get("daemon_root") or {}
    daemon_user = results.get("daemon_user") or {}

    agent_blocked = _has_local_network_denial(agent)
    root_ok = _all_ok(daemon_root) and daemon_root.get("euid") == 0
    user_ok = _all_ok(daemon_user) and daemon_user.get("euid") == expected_uid

    if agent_blocked and root_ok and user_ok:
        return {
            "verdict": "PREMISE_CONFIRMED",
            "detail": (
                f"User LaunchAgent in gui/{expected_uid} was blocked by Local Network privacy "
                f"(EHOSTUNREACH), while both system LaunchDaemons (root and UserName uid={expected_uid}) "
                f"connected cleanly without a Local Network grant."
            ),
        }
    if _has_local_network_denial(daemon_user):
        if root_ok:
            return {
                "verdict": "PREMISE_FALSE",
                "detail": (
                    f"System LaunchDaemon as root connected, but setting UserName (uid={expected_uid}) "
                    f"was still blocked by Local Network privacy."
                ),
            }
        return {
            "verdict": "PREMISE_FALSE",
            "detail": "System LaunchDaemon was also blocked by Local Network privacy.",
        }
    if _all_ok(agent) and root_ok and user_ok:
        return {
            "verdict": "CONTROL_NOT_BLOCKED",
            "detail": (
                f"All three launchd configurations connected, including the gui/{expected_uid} "
                f"user LaunchAgent negative control; Local Network denial was not triggered."
            ),
        }
    return {
        "verdict": "INCONCLUSIVE",
        "detail": (
            f"Unexpected probe combination (agent_blocked={agent_blocked}, "
            f"root_ok={root_ok}, user_ok={user_ok}); inspect endpoint details."
        ),
    }


def compile_probe(stage_dir, identifier, runner=subprocess.run):
    """Compile and ad-hoc sign the non-Apple Mach-O probe with hardened runtime."""
    stage = Path(stage_dir)
    source = stage / "probe.c"
    binary = stage / "probe"
    source.write_text(PROBE_C_SOURCE)
    runner(
        ["/usr/bin/cc", "-O2", "-Wall", "-Wextra", "-Werror", str(source), "-o", str(binary)],
        check=True, capture_output=True, text=True,
    )
    os.chmod(binary, 0o755)
    runner(
        [
            "/usr/bin/codesign", "--force", "--sign", "-", "--options", "runtime",
            "--identifier", identifier, str(binary),
        ],
        check=True, capture_output=True, text=True,
    )
    runner(
        ["/usr/bin/codesign", "--verify", "--strict", str(binary)],
        check=True, capture_output=True, text=True,
    )
    return binary


def _bootout_and_wait(target, runner=subprocess.run, sleep=time.sleep):
    if runner(["/bin/launchctl", "print", target], capture_output=True, text=True).returncode != 0:
        return
    runner(["/bin/launchctl", "bootout", target], check=False, capture_output=True, text=True)
    for _ in range(BOOTOUT_ATTEMPTS):
        if runner(["/bin/launchctl", "print", target], capture_output=True, text=True).returncode != 0:
            return
        sleep(POLL_SECONDS)


def _write_plist(path, job, owner_uid, owner_gid):
    path.parent.mkdir(parents=True, exist_ok=True)
    handle, temp_name = tempfile.mkstemp(dir=path.parent, suffix=".plist")
    try:
        with os.fdopen(handle, "wb") as stream:
            plistlib.dump(job, stream)
        if os.geteuid() == 0:
            os.chown(temp_name, owner_uid, owner_gid)
        os.chmod(temp_name, 0o644)
        os.replace(temp_name, path)
    except BaseException:
        try:
            os.unlink(temp_name)
        except OSError:
            pass
        raise


def _run_case(case, owner_gid, runner=subprocess.run, sleep=time.sleep):
    target = case["target"]
    domain = case["domain"]
    plist_path = Path(case["plist_path"])
    result_path = Path(case["result_path"])
    if result_path.exists():
        result_path.unlink()

    _bootout_and_wait(target, runner=runner, sleep=sleep)
    _write_plist(
        plist_path,
        case["job"],
        case["plist_owner_uid"],
        owner_gid if case["plist_owner_uid"] != 0 else 0,
    )
    runner(["/bin/launchctl", "enable", target], check=False, capture_output=True, text=True)
    last_err = ""
    for attempt in range(BOOTSTRAP_ATTEMPTS):
        proc = runner(
            ["/bin/launchctl", "bootstrap", domain, str(plist_path)],
            check=False, capture_output=True, text=True,
        )
        if proc.returncode == 0:
            last_err = ""
            break
        last_err = (proc.stderr or proc.stdout).strip() or f"exit {proc.returncode}"
        if attempt == BOOTSTRAP_ATTEMPTS - 1:
            raise RuntimeError(f"launchctl bootstrap {domain} {plist_path} failed: {last_err}")
        sleep(POLL_SECONDS)

    runner(["/bin/launchctl", "kickstart", target], check=False, capture_output=True, text=True)
    for _ in range(RESULT_WAIT_ATTEMPTS):
        if result_path.is_file():
            data = json.loads(result_path.read_text())
            _bootout_and_wait(target, runner=runner, sleep=sleep)
            plist_path.unlink(missing_ok=True)
            return data
        sleep(POLL_SECONDS)

    log_path = Path(case["log_path"])
    log_tail = log_path.read_text() if log_path.is_file() else ""
    raise RuntimeError(
        f"Timed out waiting for {case['name']} ({target}) to write {result_path}; log={log_tail!r}"
    )


def cleanup_plan(steps, runner=subprocess.run, sleep=time.sleep):
    """Unconditionally unload all throwaway launchd jobs and delete plists and stage_dir."""
    for case in steps["cases"]:
        try:
            _bootout_and_wait(case["target"], runner=runner, sleep=sleep)
        except Exception:
            pass
        try:
            Path(case["plist_path"]).unlink(missing_ok=True)
        except OSError:
            pass
    shutil.rmtree(steps["stage_dir"], ignore_errors=True)


def run_verification(hub_host=DEFAULT_HUB_HOST, specs=DEFAULT_SPECS, explicit_user=None,
                     runner=subprocess.run, sleep=time.sleep):
    if platform.system() != "Darwin":
        raise RuntimeError("verify-launchdaemon-network.py requires macOS")
    if os.geteuid() != 0:
        raise RuntimeError("run as root via `sudo` so system LaunchDaemons can be bootstrapped")

    username, uid, gid, home = resolve_target_user(explicit_user)
    stage_dir = Path(tempfile.mkdtemp(prefix="nl-lnp-probe.", dir="/private/tmp"))
    os.chown(stage_dir, 0, 0)
    os.chmod(stage_dir, 0o755)
    steps = plan(stage_dir, username, uid, home, hub_host=hub_host, specs=specs)

    def handle_signal(signum, _frame):
        raise RuntimeError(f"Interrupted by signal {signum}; cleaning up throwaway launchd probes")

    previous_handlers = {
        sig: signal.signal(sig, handle_signal)
        for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
    }
    try:
        steps["user_out"].mkdir(parents=True, exist_ok=True)
        os.chown(steps["user_out"], uid, gid)
        os.chmod(steps["user_out"], 0o755)
        steps["root_out"].mkdir(parents=True, exist_ok=True)
        os.chown(steps["root_out"], 0, 0)
        os.chmod(steps["root_out"], 0o755)

        identifier = f"com.brianduff.nativelink.lnp-probe.{os.getpid()}.{time.time_ns()}"
        binary = compile_probe(stage_dir, identifier, runner=runner)
        os.chown(binary, 0, 0)
        os.chmod(binary, 0o755)

        results = {}
        for case in steps["cases"]:
            results[case["name"]] = _run_case(case, gid, runner=runner, sleep=sleep)
        summary = classify_results(results, expected_uid=uid)
        return {
            "host": platform.node().split(".")[0],
            "macos_version": platform.mac_ver()[0],
            "target_user": username,
            "target_uid": uid,
            "hub_host": hub_host,
            "probe_identifier": identifier,
            "results": results,
            **summary,
        }
    finally:
        for sig, handler in previous_handlers.items():
            signal.signal(sig, handler)
        cleanup_plan(steps, runner=runner, sleep=sleep)


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--hub-host", default=DEFAULT_HUB_HOST,
                        help=f"LAN hub hostname to probe (default: {DEFAULT_HUB_HOST})")
    parser.add_argument("--endpoint", action="append", dest="endpoints",
                        help="port[:http|tcp] endpoint spec (repeatable; default 50051:http and 50061:tcp)")
    parser.add_argument("--user", default=None,
                        help="worker login user for gui/<uid> and UserName (defaults to SUDO_USER)")
    parser.add_argument("--print-plan", action="store_true",
                        help="print planned throwaway plists without compiling or touching launchd")
    parser.add_argument("--print-ssh-command", metavar="MAC", default=None,
                        help="print a self-contained `ssh -t <mac> 'sudo ...'` command block")
    parser.add_argument("--compile-only", type=Path, default=None,
                        help="compile and ad-hoc sign the C probe into this directory and exit")
    return parser


def emit_ssh_command(mac="anaplian", hub_host=DEFAULT_HUB_HOST):
    """Return a single self-contained `ssh -t <mac> 'sudo ...'` verification command block."""
    c_lines = PROBE_C_SOURCE.strip().splitlines()
    script_lines = [
        "import errno, json, os, pathlib, platform, plistlib, pwd, shutil, signal, subprocess, sys, tempfile, time",
        f'HUB_HOST = "{hub_host}"',
        "C_LINES = " + json.dumps(c_lines, indent=2),
        'if os.geteuid() != 0: raise SystemExit("run via sudo")',
        'user = os.environ.get("SUDO_USER") or "brianduff"',
        "pw = pwd.getpwnam(user)",
        "uid, gid, home = pw.pw_uid, pw.pw_gid, pathlib.Path(pw.pw_dir)",
        'stage = pathlib.Path(tempfile.mkdtemp(prefix="nl-lnp-probe.", dir="/private/tmp"))',
        "os.chown(stage, 0, 0); os.chmod(stage, 0o755)",
        'uout, rout = stage / "user-out", stage / "root-out"',
        "uout.mkdir(); os.chown(uout, uid, gid); os.chmod(uout, 0o755)",
        "rout.mkdir(); os.chown(rout, 0, 0); os.chmod(rout, 0o755)",
        'cwd = str(home / "nativelink") if (home / "nativelink").is_dir() else "/"',
        "cases = [",
        f'  ("agent_user", f"gui/{{uid}}", "{AGENT_LABEL}", home / "Library/LaunchAgents/{AGENT_LABEL}.plist", uid, gid, uout, None, "/"),',
        f'  ("daemon_root", "system", "{DAEMON_ROOT_LABEL}", pathlib.Path("/Library/LaunchDaemons/{DAEMON_ROOT_LABEL}.plist"), 0, 0, rout, None, "/"),',
        f'  ("daemon_user", "system", "{DAEMON_USER_LABEL}", pathlib.Path("/Library/LaunchDaemons/{DAEMON_USER_LABEL}.plist"), 0, 0, uout, user, cwd),',
        "]",
        "def bootout(target):",
        '    if subprocess.run(["/bin/launchctl", "print", target], capture_output=True).returncode != 0: return',
        '    subprocess.run(["/bin/launchctl", "bootout", target], capture_output=True)',
        "    for _ in range(100):",
        '        if subprocess.run(["/bin/launchctl", "print", target], capture_output=True).returncode != 0: return',
        "        time.sleep(0.1)",
        "def cleanup():",
        "    for _, dom, lbl, plist_path, *_ in cases:",
        '        try: bootout(f"{dom}/{lbl}")',
        "        except Exception: pass",
        "        try: plist_path.unlink(missing_ok=True)",
        "        except OSError: pass",
        "    shutil.rmtree(stage, ignore_errors=True)",
        "for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):",
        '    signal.signal(sig, lambda s, _f: (_ for _ in ()).throw(RuntimeError(f"signal {s}")))',
        "try:",
        '    src, probe = stage / "probe.c", stage / "probe"',
        '    src.write_text("\\n".join(C_LINES) + "\\n")',
        '    subprocess.run(["/usr/bin/cc", "-O2", "-Wall", "-Wextra", "-Werror", str(src), "-o", str(probe)], check=True)',
        "    os.chown(probe, 0, 0); os.chmod(probe, 0o755)",
        '    ident = f"com.brianduff.nativelink.lnp-probe.{os.getpid()}.{time.time_ns()}"',
        '    subprocess.run(["/usr/bin/codesign", "--force", "--sign", "-", "--options", "runtime", "--identifier", ident, str(probe)], check=True)',
        '    subprocess.run(["/usr/bin/codesign", "--verify", "--strict", str(probe)], check=True)',
        "    results = {}",
        "    for name, dom, lbl, plist_path, ouid, ogid, outdir, uname, wdir in cases:",
        '        target = f"{dom}/{lbl}"',
        '        res_file, log_file = outdir / f"{name}.json", outdir / f"{name}.log"',
        "        bootout(target)",
        "        job = {",
        '            "Label": lbl,',
        '            "ProgramArguments": [str(probe), HUB_HOST, str(res_file), "50051:http", "50061:tcp"],',
        '            "WorkingDirectory": wdir,',
        '            "ProcessType": "Interactive",',
        '            "RunAtLoad": True,',
        '            "StandardOutPath": str(log_file),',
        '            "StandardErrorPath": str(log_file),',
        "        }",
        '        if uname is not None: job["UserName"] = uname',
        "        plist_path.parent.mkdir(parents=True, exist_ok=True)",
        "        plist_path.write_bytes(plistlib.dumps(job))",
        "        os.chown(plist_path, ouid, ogid); os.chmod(plist_path, 0o644)",
        '        subprocess.run(["/bin/launchctl", "enable", target], capture_output=True)',
        "        for i in range(100):",
        '            r = subprocess.run(["/bin/launchctl", "bootstrap", dom, str(plist_path)], capture_output=True, text=True)',
        "            if r.returncode == 0: break",
        '            if i == 99: raise RuntimeError(f"bootstrap {target} failed: {r.stderr.strip()}")',
        "            time.sleep(0.1)",
        '        subprocess.run(["/bin/launchctl", "kickstart", target], capture_output=True)',
        "        for _ in range(150):",
        "            if res_file.is_file():",
        "                results[name] = json.loads(res_file.read_text())",
        "                break",
        "            time.sleep(0.1)",
        "        else:",
        '            raise RuntimeError(f"timeout waiting for {name}")',
        "        bootout(target); plist_path.unlink(missing_ok=True)",
        "    denial = {errno.EHOSTUNREACH, errno.ENETUNREACH, errno.EACCES, errno.EPERM}",
        '    all_ok = lambda r: bool(r.get("endpoints")) and all(e.get("ok") for e in r["endpoints"])',
        '    denied = lambda r: any((not e.get("ok")) and e.get("errno") in denial for e in r.get("endpoints", []))',
        '    ag, dr, du = results["agent_user"], results["daemon_root"], results["daemon_user"]',
        '    if denied(ag) and all_ok(dr) and dr.get("euid") == 0 and all_ok(du) and du.get("euid") == uid:',
        '        verdict = "PREMISE_CONFIRMED"',
        "    elif denied(du):",
        '        verdict = "PREMISE_FALSE"',
        '    elif all_ok(ag) and all_ok(dr) and all_ok(du):',
        '        verdict = "CONTROL_NOT_BLOCKED"',
        "    else:",
        '        verdict = "INCONCLUSIVE"',
        '    print(json.dumps({"host": platform.node().split(".")[0], "macos": platform.mac_ver()[0], "target_user": user, "target_uid": uid, "probe_identifier": ident, "verdict": verdict, "results": results}, indent=2))',
        '    sys.exit(0 if verdict == "PREMISE_CONFIRMED" else 1)',
        "finally:",
        "    cleanup()",
    ]
    body = "\n".join(script_lines)
    if "'" in body:
        raise AssertionError("Single quote inside SSH single-quoted command body")
    return f"ssh -t {mac} 'sudo /usr/bin/python3 -u - << \"PY\"\n{body}\nPY'"


def main(argv=None):
    args = build_parser().parse_args(argv)
    specs = tuple(args.endpoints) if args.endpoints else DEFAULT_SPECS
    if args.print_ssh_command is not None:
        print(emit_ssh_command(mac=args.print_ssh_command, hub_host=args.hub_host))
        return 0
    if args.compile_only is not None:
        args.compile_only.mkdir(parents=True, exist_ok=True)
        binary = compile_probe(
            args.compile_only, f"com.brianduff.nativelink.lnp-probe.{os.getpid()}"
        )
        print(binary)
        return 0
    if args.print_plan:
        username, uid, _gid, home = resolve_target_user(args.user)
        steps = plan("/private/tmp/nl-lnp-probe.plan", username, uid, home,
                     hub_host=args.hub_host, specs=specs)
        for case in steps["cases"]:
            print(f"# --- {case['name']} ({case['target']} -> {case['plist_path']})")
            print(plistlib.dumps(case["job"]).decode(), end="")
        return 0

    report = run_verification(hub_host=args.hub_host, specs=specs, explicit_user=args.user)
    print(json.dumps(report, indent=2))
    print(f"\nVERDICT: {report['verdict']} — {report['detail']}")
    return 0 if report["verdict"] == "PREMISE_CONFIRMED" else 1


if __name__ == "__main__":
    sys.exit(main())
