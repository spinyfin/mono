#!/usr/bin/env python3
"""Compare Codex TUI SQLite activity with default logging and RUST_LOG=warn.

Uses fresh temporary homes, no real credentials, and a loopback HTTP endpoint
returning the same error. Never launches Boss or changes an existing Codex home.
Retains all artifacts for inspection. Run manually, not as a credentialed test.
"""

import argparse
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import pty
import select
import signal
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time

sys.dont_write_bytecode = True
from sample import Sampler, positive_seconds


def failure_in_rollout(home):
    for path in (home / "sessions").rglob("rollout-*.jsonl"):
        for line in path.read_text().splitlines():
            record = json.loads(line)
            payload = record.get("payload", {})
            if record.get("type") == "event_msg" and payload.get("type") == "task_complete":
                error = payload.get("error") or {}
                if "codex-io-probe intentional failure" in error.get("message", ""):
                    return True
    return False


class Endpoint(BaseHTTPRequestHandler):
    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.server.requests += 1
        body = b'{"error":{"message":"codex-io-probe intentional failure","type":"invalid_request_error","code":"invalid_api_key"}}'
        self.send_response(401)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_args):
        pass


def run(binary, root, name, seconds, rust_log):
    home = root / name
    home.mkdir()
    workspace = home / "workspace"
    workspace.mkdir()
    server = ThreadingHTTPServer(("127.0.0.1", 0), Endpoint)
    server.requests = 0
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    (home / "auth.json").write_text('{"auth_mode":"apikey","OPENAI_API_KEY":"sk-not-a-real-key"}')
    (home / "config.toml").write_text(
        'model_provider = "probe"\nallow_login_shell = false\n'
        '[model_providers.probe]\nname = "Local IO probe"\n'
        f'base_url = "http://127.0.0.1:{server.server_port}/v1"\n'
        'wire_api = "responses"\nrequest_max_retries = 0\nstream_max_retries = 0\n'
        '[features]\nshell_snapshot = false\nexternal_agent_memory_import = false\n'
        f'[projects.{json.dumps(str(workspace))}]\ntrust_level = "trusted"\n'
        '[notice.external_config_migration_prompts]\nhome = true\n'
    )
    env = {key: os.environ[key] for key in ("PATH", "TMPDIR") if key in os.environ}
    env.update(HOME=str(home), CODEX_HOME=str(home), TERM="xterm-256color")
    if rust_log is not None:
        env["RUST_LOG"] = rust_log
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
    command = [binary, "--strict-config", "--no-alt-screen", "-a", "never",
               "-m", "gpt-6-astra", "Reply with OK."]
    process = subprocess.Popen(command, cwd=workspace, env=env, stdin=slave,
                               stdout=slave, stderr=slave, start_new_session=True)
    os.close(slave)
    sampler = Sampler(home)
    screen = bytearray()
    try:
        while time.monotonic() - sampler.started < seconds:
            ready, _, _ = select.select([master], [], [], 0.05)
            if ready:
                try:
                    chunk = os.read(master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                screen.extend(chunk)
                if b"\x1b[6n" in chunk:
                    os.write(master, b"\x1b[1;1R")
            sampler.tick()
            if process.poll() is not None:
                break
        sampler.tick()
        report = sampler.report()
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGTERM)
        process.wait()
        os.close(master)
        server.shutdown()
        server.server_close()
        thread.join()
    (home / "screen.txt").write_bytes(screen)
    report.update(name=name, rust_log=rust_log, requests=server.requests,
                  stopped_exit_code=process.returncode,
                  failure_in_terminal=b"codex-io-probe intentional failure" in screen)
    report["failure_in_rollout"] = failure_in_rollout(home)
    # Read only after our own process exits. Never query a live worker database.
    logs = home / "logs_2.sqlite"
    if logs.exists():
        with sqlite3.connect(f"file:{logs}?mode=ro", uri=True) as db:
            report["log_rows_by_level"] = dict(db.execute("SELECT level, count(*) FROM logs GROUP BY level"))
    (home / "measurement.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps({key: value for key, value in report.items() if key != "files"}), flush=True)
    if not server.requests or not report["failure_in_terminal"] or not report["failure_in_rollout"]:
        raise RuntimeError(f"probe did not reach the expected failure; inspect {home / 'screen.txt'}")
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--codex", required=True, type=Path)
    parser.add_argument("--seconds", type=positive_seconds, default=30)
    parser.add_argument("--pairs", type=int, default=3)
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    binary = str(args.codex.resolve(strict=True))
    root = Path(tempfile.mkdtemp(prefix="codex-io-probe-")).resolve()
    print(json.dumps({"artifacts": str(root), "version": subprocess.check_output([binary, "--version"], text=True).strip()}), flush=True)
    results = []
    for index in range(args.pairs):
        for name, value in [("default", None), ("warn", "warn")]:
            results.append(run(binary, root, f"{index}-{name}", args.seconds, value))
    (root / "results.json").write_text(json.dumps(results, indent=2) + "\n")


if __name__ == "__main__":
    main()
