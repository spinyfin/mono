#!/usr/bin/env python3
"""Report the installed entrypoint on every request, without a stored hash."""

import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket


def snapshot(script):
    content = script.read_bytes()
    return {
        "host": socket.gethostname().split(".")[0],
        "sha256": hashlib.sha256(content).hexdigest(),
        "executable": os.access(script, os.X_OK),
    }


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path != "/sandbox":
            self.send_error(404)
            return
        try:
            result = snapshot(self.server.script)
            status = 200
        except OSError as error:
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
