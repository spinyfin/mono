"""A private, direct-exec terminal: no shell, tmux server, or input from stdin."""

import errno
import fcntl
import json
import os
import pty
import re
import select
import signal
import struct
import subprocess
import termios
import time


class Terminal:
    def __init__(self, argv, cwd, env, output):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 42, 140, 0, 0))
        self.process = subprocess.Popen(
            argv, cwd=cwd, env=env, stdin=slave, stdout=slave, stderr=slave,
            start_new_session=True,
        )
        os.close(slave)
        self.output = output
        self.started = time.monotonic()
        self.stream = bytearray()
        self.events = []

    def event(self, action, **fields):
        self.events.append({"seconds": round(time.monotonic() - self.started, 3),
                            "action": action, **fields})
        (self.output / "controller.json").write_text(json.dumps(self.events, indent=2) + "\n")

    def pump(self, seconds=0.1):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            ready, _, _ = select.select([self.master], [], [], 0.05)
            if not ready:
                continue
            try:
                data = os.read(self.master, 65536)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not data:
                break
            self.stream.extend(data)
            (self.output / "terminal.raw").write_bytes(self.stream)
            (self.output / "terminal.txt").write_text(self.text())
            # Respond only to terminal status queries, never to approval prompts.
            if b"\x1b[6n" in data:
                self.send(b"\x1b[1;1R", "cursor report")
            if b"\x1b[c" in data:
                self.send(b"\x1b[?1;2c", "device attributes")

    def send(self, data, label):
        self.event("key", label=label, bytes_hex=data.hex())
        os.write(self.master, data)

    def prompt(self, text, submit=b"\r", label="Enter"):
        self.event("prompt", text=text)
        self.send(b"\x1b[200~" + text.encode() + b"\x1b[201~", "bracketed paste")
        self.pump(0.5)
        self.send(submit, label)

    def wait(self, predicate, label, seconds=120):
        until = time.monotonic() + seconds
        while time.monotonic() < until:
            self.pump()
            if predicate():
                self.event("observed", label=label)
                return
            if self.process.poll() is not None:
                if predicate():
                    self.event("observed", label=label)
                    return
                raise RuntimeError(f"CLI exited {self.process.returncode} before {label}")
        raise RuntimeError(f"No {label} within {seconds}s; inspect this trial's capture")

    def text(self):
        text = self.stream.decode(errors="replace")
        text = re.sub(r"\x1b\][^\x07]*(?:\x07|\x1b\\)", "", text)
        return re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", text)

    def exit(self):
        self.send(b"\x03", "Ctrl-C exit")
        self.pump(1)
        if self.process.poll() is None and "again to exit" in self.text():
            self.send(b"\x03", "Ctrl-C confirm exit")
        self.wait(lambda: self.process.poll() is not None, "process exit", 20)
        self.event("exit", code=self.process.returncode)

    def close(self):
        if self.process.poll() is None:
            self.event("cleanup", signal="SIGTERM")
            os.killpg(self.process.pid, signal.SIGTERM)
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(self.process.pid, signal.SIGKILL)
                self.process.wait()
        self.pump(0.2)
        (self.output / "terminal.raw").write_bytes(self.stream)
        (self.output / "terminal.txt").write_text(self.text())
        (self.output / "controller.json").write_text(json.dumps(self.events, indent=2) + "\n")
        os.close(self.master)
