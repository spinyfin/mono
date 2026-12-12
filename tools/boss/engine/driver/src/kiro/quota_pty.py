#!/usr/bin/env python3
"""Render Kiro V3's local /usage panel in a private terminal and print it.

V3 headless `/usage` is an ordinary model prompt, so the only free V3 source
is the interactive TUI's local slash command. This helper owns a private PTY,
waits for the composer, submits `/usage`, waits for the rendered usage panel,
and writes the final screen text to stdout. It exits non-zero without printing
a report when the panel never appears. The caller still validates the text.
"""

import errno
import fcntl
import importlib.util
import json
import os
import pty
import select
import signal
import struct
import sys
import termios
import time
from pathlib import Path

# Wide enough that the usage panel does not wrap its Credits line.
ROWS = 42
COLS = 140
# Bound the whole interaction. The Rust caller's process deadline
# (PTY_PROBE_TIMEOUT) is slightly longer, so this graceful path can still
# report the last screen.
DEADLINE = 40.0
# Distinct from ordinary failures: the caller must disable future probes.
MODEL_TURN_EXIT = 3
# Mode transitions can span reads; keep enough history to compare the last
# enable with the last disable, as the worker launcher does.
MODE_TAIL_BYTES = 65536


def load_launcher():
    """Reuse the worker launcher's terminal emulator and PTY supervision."""
    path = Path(__file__).with_name("initial_prompt.py")
    spec = importlib.util.spec_from_file_location("boss_initial_prompt", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    config = json.loads(Path(sys.argv[1]).read_text())
    argv = sys.argv[2:]
    markers = {key: [s.encode() for s in config[key]] for key in
               ("ready", "starting", "blocking", "busy")}
    if not argv:
        return 2
    launcher = load_launcher()
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
    pid, lifeline = launcher.spawn_supervised(argv, master, slave)
    view = launcher.TerminalTail(height=ROWS, width=COLS)
    started = time.monotonic()
    deadline = started + config.get("deadline_seconds", DEADLINE)
    mode_tail = b""
    paste_mode = False
    ready_since = None
    query_buffer = b""
    pending = bytearray()
    stage = "ready"
    pasted_at = 0.0
    usage_seen_at = None
    succeeded = False
    try:
        while time.monotonic() < deadline:
            now = time.monotonic()
            screen = view.text().decode("utf-8", "replace")
            try:
                launcher.check_blocking_dialog(view, markers["blocking"])
            except launcher.BlockingDialogOnScreen:
                return 1
            # Also refuse incomplete dialogs before their menu/footer renders.
            if any(marker in view.text() for marker in markers["blocking"]):
                return 1
            if stage != "ready" and any(marker in view.text() for marker in markers["busy"]):
                return MODEL_TURN_EXIT
            if stage == "ready":
                try:
                    raw = not termios.tcgetattr(master)[3] & termios.ICANON
                except OSError:
                    raw = False
                composer_ready = launcher.ready_for_prompt(
                    view, raw, paste_mode, markers["ready"], markers["starting"])
                if composer_ready:
                    if ready_since is None:
                        ready_since = now
                    # Match the worker launcher: the composer must remain
                    # visible briefly, but an idle animation must not hold the
                    # probe open.
                    ready = now - ready_since >= 0.2
                else:
                    ready_since = None
                    ready = False
                if ready:
                    pending += b"\x1b[200~/usage\x1b[201~"
                    stage = "pasted"
                    pasted_at = now
            elif stage == "pasted" and now - pasted_at >= 0.5:
                pending += b"\r"
                stage = "submitted"
            if stage == "submitted" and "Estimated Usage" in screen and "Credits (" in screen and "%" in screen:
                if usage_seen_at is None:
                    usage_seen_at = now
                # The panel is local and static once rendered. Do not require
                # output silence: a blinking cursor or spinner can keep the
                # terminal busy after the data is on screen.
                if now - usage_seen_at >= 0.5:
                    sys.stdout.write(screen)
                    succeeded = True
                    return 0
            else:
                usage_seen_at = None
            if pending:
                try:
                    written = os.write(master, pending)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                del pending[:written]
            try:
                readable, _, _ = select.select([master], [], [], 0.05)
            except InterruptedError:
                continue
            if master in readable:
                try:
                    output = os.read(master, 65536)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    output = b""
                if not output:
                    break
                view.feed(output)
                mode_tail = (mode_tail + output)[-MODE_TAIL_BYTES:]
                enable = mode_tail.rfind(b"\x1b[?2004h")
                disable = mode_tail.rfind(b"\x1b[?2004l")
                paste_mode = enable > disable
                query_buffer += output
                consumed = 0
                for query in launcher.QUERIES.finditer(query_buffer):
                    pending += launcher.REPLIES[query[1]]
                    consumed = query.end()
                query_buffer = query_buffer[consumed:][-32:]
            try:
                ended, _ = os.waitpid(pid, os.WNOHANG)
            except ChildProcessError:
                break
            if ended:
                break
        return 1
    finally:
        if not succeeded:
            # Let the caller classify a login screen as NotAuthenticated rather
            # than as a generic failure. The text never reaches the UI.
            try:
                sys.stderr.write(view.text().decode("utf-8", "replace"))
            except Exception:
                pass
        try:
            os.killpg(pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
        try:
            os.close(lifeline)
        except OSError:
            pass
        try:
            os.close(master)
        except OSError:
            pass
        # Closing our master hangs up only this private child terminal.
        try:
            child, _ = os.waitpid(pid, os.WNOHANG)
            if child == 0:
                os.killpg(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
        except (ChildProcessError, ProcessLookupError, PermissionError):
            pass


if __name__ == "__main__":
    sys.exit(main())