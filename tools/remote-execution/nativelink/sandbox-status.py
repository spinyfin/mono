#!/usr/bin/env python3
"""Report live worker state on every request, without stored answers.

/sandbox  the installed action entrypoint's hash
/runtime  this host's tool digests, packages and kernel
/workers  on the hub host only: the Linux workers the scheduler can use now
"""

import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import urllib.request

from linux_worker_runtime import SPEC, snapshot as runtime_snapshot
from worker_identity import extract_host_label


def snapshot(script):
    content = script.read_bytes()
    return {
        "host": socket.gethostname().split(".")[0],
        "sha256": hashlib.sha256(content).hexdigest(),
        "executable": os.access(script, os.X_OK),
    }


def schedulable_linux_workers(rows):
    """Name the Linux workers that can be given work now.

    Paused, draining and quarantined workers cannot; a dead worker drops out
    of the list when the scheduler evicts it.
    """
    hosts = set()
    for row in rows:
        props = row["platform_properties"]
        if props.get("OSFamily") != "linux":
            continue
        if any(row.get(state) for state in ("is_paused", "is_draining", "is_quarantined")):
            continue
        host, _, _ = extract_host_label(props, row["id"])
        if host == "unknown":
            raise ValueError("the scheduler lists a Linux worker with no usable host name")
        hosts.add(host)
    return sorted(hosts)


def scheduler_workers(admin):
    """Read the hub's admin API and keep only worker names.

    That API listens on loopback because it can also drain workers, so CI
    agents get this read-only answer instead of access to it.
    """
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(f"http://{admin}/admin/scheduler/MAIN_SCHEDULER/workers", timeout=5) as response:
        rows = json.load(response)
    try:
        return {"schema": 1, "workers": schedulable_linux_workers(rows)}
    except (AttributeError, KeyError, TypeError) as error:
        raise ValueError("the scheduler's worker list has an unexpected format") from error


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        admin = os.environ.get("NL_HUB_ADMIN_LISTEN")
        if self.path not in ("/sandbox", "/runtime") and not (self.path == "/workers" and admin):
            self.send_error(404)
            return
        try:
            if self.path == "/runtime":
                result = runtime_snapshot(json.loads(SPEC.read_text()))
                result["host"] = socket.gethostname().split(".")[0]
            elif self.path == "/workers":
                result = scheduler_workers(admin)
            else:
                result = snapshot(self.server.script)
            status = 200
        except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
            result = {"error": str(error)}
            status = 503
        body = json.dumps(result).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    # Bind to the private interface named in the unit's environment file.
    server = ThreadingHTTPServer((os.environ["NL_SANDBOX_STATUS_BIND"], 9787), Handler)
    server.script = Path.home() / "nativelink/action-sandbox.sh"
    server.serve_forever()
