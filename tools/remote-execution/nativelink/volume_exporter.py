#!/usr/bin/env python3
"""Mac volume health, with all filesystem operations isolated in children."""

import argparse
import http.server
import json
import socket
import threading
import time
from pathlib import Path

from volume_probe import Probe, metric_labels, sweep


class Monitor:
    def __init__(self, config):
        self.host = socket.gethostname().split(".")[0]
        self.probes = [Probe(path) for path in config["paths"]]
        self.log_dir = Path(config["log_dir"])
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.condition = threading.Condition()
        self.wake = threading.Event()
        self.generation = 0
        self.rows = []
        self.last_check = time.time()
        self.capture = None
        self.tcc_log = ""
        self.was_stalled = False

    def capture_privacy(self):
        if self.capture is not None and self.capture.child is not None:
            if self.capture.child.poll() is None:
                return
        stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
        self.tcc_log = str(self.log_dir / f"tcc-{stamp}.log")
        # The shell opens only the internal log file; log show itself is
        # bounded by the same non-waiting supervisor as filesystem probes.
        self.capture = Probe(self.tcc_log, timeout=10, command=[
            "/bin/sh", "-c", 'exec /usr/bin/log show --last 10m --style compact '
            '--predicate \'subsystem == "com.apple.TCC"\' > "$1" 2>&1',
            "tcc-capture", self.tcc_log,
        ])
        self.capture.start()

    def run(self):
        while True:
            sweep(self.probes)
            stalled = any(not probe.up for probe in self.probes)
            if stalled and not self.was_stalled:
                self.capture_privacy()
                failed = [p.path for p in self.probes if not p.up]
                print(f"VOLUME STALL host={self.host} paths={failed} TCC={self.tcc_log}", flush=True)
            self.was_stalled = stalled
            with self.condition:
                self.rows = [probe.status() for probe in self.probes]
                self.last_check = time.time()
                self.generation += 1
                self.condition.notify_all()
            # Poll capture deadlines even between filesystem sweeps.
            until = time.monotonic() + 10
            while time.monotonic() < until:
                if self.capture:
                    self.capture.poll()
                if self.wake.wait(0.05):
                    self.wake.clear()
                    break

    def check(self):
        with self.condition:
            generation = self.generation
            self.wake.set()
            fresh = self.condition.wait_for(lambda: self.generation > generation, timeout=5)
            return dict(host=self.host, ok=fresh and bool(self.rows) and
                        all(row["up"] for row in self.rows), paths=self.rows,
                        tcc_log=self.tcc_log, fresh=fresh)

    def metrics(self):
        with self.condition:
            rows = list(self.rows)
            last_check = self.last_check
        lines = [f'nativelink_volume_last_check_timestamp_seconds{{{metric_labels(host=self.host)}}} {last_check}']
        for row in rows:
            labels = metric_labels(host=self.host, path=row["path"])
            values = {
                "up": int(row["up"]),
                "last_success_timestamp_seconds": row["last_success"],
                "seconds_since_success": max(0, time.time() -
                    (row["last_success"] or row["observed_since"])),
                "probe_duration_seconds": row["duration"],
            }
            for key, value in values.items():
                lines.append(f"nativelink_volume_{key}{{{labels}}} {value}")
        return "\n".join(lines) + "\n"


def serve(config, simulate_stall_path=None):
    monitor = Monitor(config)
    if simulate_stall_path:
        # Explicit fault-injection mode, only for a separate fixture instance.
        if config["port"] == 9111 or config["agent_labels"]:
            raise ValueError("Stall injection requires a fixture port and no real agent labels")
        monitor.probes.append(Probe(simulate_stall_path, command=["/bin/sleep", "120"]))

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != "/metrics":
                self.send_error(404)
                return
            self.reply(monitor.metrics(), "text/plain; version=0.0.4")

        def do_POST(self):
            if self.path != "/check" or self.client_address[0] != "127.0.0.1":
                self.send_error(403)
                return
            self.reply(json.dumps(monitor.check()), "application/json")

        def reply(self, data, content_type):
            self.send_response(200)
            self.send_header("Content-Type", content_type)
            self.end_headers()
            self.wfile.write(data.encode())

        def log_message(self, *_args):
            pass

    servers = [http.server.ThreadingHTTPServer((address, config["port"]), Handler)
               for address in ("127.0.0.1", config["listen_address"])]
    threading.Thread(target=monitor.run, daemon=True).start()
    for server in servers[:-1]:
        threading.Thread(target=server.serve_forever, daemon=True).start()
    servers[-1].serve_forever()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config")
    parser.add_argument("--simulate-stall-path")
    args = parser.parse_args()
    with open(args.config) as config_file:
        serve(json.load(config_file), args.simulate_stall_path)
