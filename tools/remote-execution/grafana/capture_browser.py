"""A minimal Chrome DevTools Protocol client for panel screenshots.

Talks to headless Chrome over `--remote-debugging-pipe` (NUL-delimited JSON on
file descriptors 3 and 4), so it needs no third-party packages.
"""

import base64
import fcntl
import json
import os
import select
import signal
import time

LOADING_BARS = "document.querySelectorAll('[aria-label=\"Panel loading bar\"]').length"
# Bottom edge of the lowest panel, wherever the page scrolls it.
CONTENT_BOTTOM = "Math.ceil(Math.max(0, ...[...document.querySelectorAll('.react-grid-item')].map(e => e.getBoundingClientRect().bottom + window.scrollY)))"
BOTTOM_MARGIN = 40
MAX_HEIGHT = 16000


def fitted_height(height, bottom):
    """The viewport height that shows content ending at `bottom`; never shrinks."""
    return max(height, min(MAX_HEIGHT, bottom + BOTTOM_MARGIN))


class Browser:
    def __init__(self, executable, profile_dir, log_path):
        chrome_reads, self._write = os.pipe()
        self._read, chrome_writes = os.pipe()
        # Move the child's ends above 3 and 4 so the dup2s cannot clobber them.
        high_in = fcntl.fcntl(chrome_reads, fcntl.F_DUPFD_CLOEXEC, 10)
        high_out = fcntl.fcntl(chrome_writes, fcntl.F_DUPFD_CLOEXEC, 10)
        os.close(chrome_reads)
        os.close(chrome_writes)
        log = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        arguments = [
            executable,
            "--remote-debugging-pipe",
            "--headless",
            "--disable-gpu",
            "--disable-background-networking",
            "--disable-component-update",
            "--hide-scrollbars",
            "--no-first-run",
            "--no-proxy-server",
            f"--user-data-dir={profile_dir}",
            "about:blank",
        ]
        actions = [
            (os.POSIX_SPAWN_DUP2, log, 1),
            (os.POSIX_SPAWN_DUP2, log, 2),
            (os.POSIX_SPAWN_DUP2, high_in, 3),
            (os.POSIX_SPAWN_DUP2, high_out, 4),
        ]
        self.pid = os.posix_spawn(executable, arguments, os.environ, file_actions=actions, setpgroup=0)
        for descriptor in (log, high_in, high_out):
            os.close(descriptor)
        self._buffer = b""
        self._next_id = 0
        self._replies = {}
        self._events = []
        target = self.call("Target.createTarget", {"url": "about:blank"})["targetId"]
        self.session = self.call("Target.attachToTarget", {"targetId": target, "flatten": True})["sessionId"]
        for domain in ("Page", "Runtime", "Network"):
            self.call(f"{domain}.enable", session=self.session)

    def close(self):
        try:
            os.killpg(self.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        os.waitpid(self.pid, 0)
        os.close(self._read)
        os.close(self._write)

    def _pump(self, timeout):
        """Read whatever Chrome has sent, waiting up to `timeout` seconds."""
        if not select.select([self._read], [], [], timeout)[0]:
            return
        chunk = os.read(self._read, 1 << 20)
        if not chunk:
            raise RuntimeError("headless Chrome exited unexpectedly")
        *messages, self._buffer = (self._buffer + chunk).split(b"\0")
        for raw in messages:
            message = json.loads(raw)
            if "id" in message:
                self._replies[message["id"]] = message
            else:
                self._events.append(message)

    def call(self, method, params=None, session=None, timeout=60):
        self._next_id += 1
        number = self._next_id
        message = {"id": number, "method": method, "params": params or {}}
        if session:
            message["sessionId"] = session
        data = json.dumps(message).encode() + b"\0"
        while data:
            data = data[os.write(self._write, data) :]
        deadline = time.monotonic() + timeout
        while number not in self._replies:
            if time.monotonic() > deadline:
                raise TimeoutError(f"no reply to {method}")
            self._pump(0.1)
        reply = self._replies.pop(number)
        if "error" in reply:
            raise RuntimeError(f"{method}: {reply['error'].get('message')}")
        return reply.get("result", {})

    def evaluate(self, expression):
        result = self.call("Runtime.evaluate", {"expression": expression, "returnByValue": True}, self.session)
        return result.get("result", {}).get("value")

    def capture(self, url, width, height, path, scale=1, timeout=90, fit=False):
        """Screenshot `url` once it settles; return its data source responses.

        With `fit`, the viewport grows until it holds every panel: repeated
        panels make a dashboard taller than its JSON says, and Grafana does not
        query a panel until it is in view.

        Each response is (panel id or None, decoded `/api/ds/query` body).
        """
        metrics = {"width": width, "height": height, "deviceScaleFactor": scale, "mobile": False}
        self.call("Emulation.setDeviceMetricsOverride", metrics, self.session)
        self.call("Page.navigate", {"url": "about:blank"}, self.session)
        self._pump(0.2)
        self._events.clear()
        self.call("Page.navigate", {"url": url}, self.session)
        pending, queries, responses = set(), {}, []
        started = quiet_since = time.monotonic()
        while True:
            self._pump(0.1)
            events, self._events = self._events, []
            for event in events:
                method, params = event.get("method"), event.get("params", {})
                request = params.get("requestId")
                if method == "Network.requestWillBeSent":
                    pending.add(request)
                    if "/api/ds/query" in params["request"]["url"]:
                        headers = {k.lower(): v for k, v in params["request"]["headers"].items()}
                        queries[request] = headers.get("x-panel-id")
                elif method in ("Network.loadingFinished", "Network.loadingFailed"):
                    pending.discard(request)
                    if request in queries and method == "Network.loadingFinished":
                        reply = self.call("Network.getResponseBody", {"requestId": request}, self.session)
                        body = reply.get("body", "")
                        if reply.get("base64Encoded"):
                            body = base64.b64decode(body)
                        responses.append((queries.pop(request), json.loads(body)))
                else:
                    continue
                quiet_since = time.monotonic()
            now = time.monotonic()
            if now - started > timeout:
                raise TimeoutError(f"page did not settle within {timeout}s: {url}")
            if now - quiet_since > 2 and now - started > 4 and not pending:
                if self.evaluate(LOADING_BARS) == 0:
                    taller = fitted_height(height, self.evaluate(CONTENT_BOTTOM) or 0) if fit else height
                    if taller == height:
                        break
                    height = taller
                    self.call("Emulation.setDeviceMetricsOverride", {**metrics, "height": height}, self.session)
                quiet_since = now
        image = self.call("Page.captureScreenshot", {"format": "png"}, self.session)["data"]
        with open(path, "wb") as out:
            out.write(base64.b64decode(image))
        return responses
