"""Deliver a private brief to an interactive CLI without exposing it in argv.

Own the child terminal for the lifetime of the worker, independently of the
engine. Only the driver and its flags are arguments. Subsequent input, resize,
signals, output and exit status pass through to the same interactive session.
"""

import codecs
import errno
import fcntl
import json
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import termios
import time
import tty
import unicodedata


# Detached SSH workers write a log, not an outer terminal. Answer the startup
# queries ourselves in that topology; attached tmux workers use the real
# terminal's replies. No keyboard enhancements are advertised by the log sink.
QUERIES = re.compile(rb"\x1b\[(5n|6n|\?6n|0?c|>0?c|\?u|\?2026\$p)")
REPLIES = {
    b"5n": b"\x1b[0n",
    b"6n": b"\x1b[1;1R", b"?6n": b"\x1b[?1;1R",
    b"c": b"\x1b[?1;2c", b"0c": b"\x1b[?1;2c",
    b">c": b"\x1b[>0;0;0c", b">0c": b"\x1b[>0;0;0c",
    b"?u": b"\x1b[?0u", b"?2026$p": b"\x1b[?2026;2$y",
}
# Reply shapes for the queries above, plus focus-in/out reports (CSI I/O).
# Focus reporting can be enabled by the child before the brief gate completes.
# A real attached terminal reports the actual cursor position, not the
# synthesized 1;1 used when outer_tty is false.
REPLY = re.compile(
    rb"\x1b\[(?:[03]n|[IO]|\??\d+;\d+R|\??[\d;]*c|>[\d;]*c|\?\d+u|\?\d+;\d+\$y)"
    rb"|\x1b\](?:10|11|12);rgb:[\da-fA-F]{1,4}/[\da-fA-F]{1,4}/[\da-fA-F]{1,4}(?:\x07|\x1b\\)"
    rb"|\x1bP>\|[\x20-\x7e]{1,128}\x1b\\"
)
REPLY_BODY = {
    b"?": frozenset(b"0123456789;$"),
    b">": frozenset(b"0123456789;"),
    None: frozenset(b"0123456789;?$"),
}


_CSI = re.compile(r"\x1b\[([0-?]*)([ -/]*)([@-~])")
_OSC_END = re.compile(r"\x07|\x1b\\")
_ASCII_TEXT = re.compile(r"[ -~]+")


class TerminalTail:
    """Bounded current-screen text for startup detection, excluding scrollback."""

    def __init__(self, height=50, width=220):
        self.height, self.width = max(1, height), max(1, width)
        self.rows = [[] for _ in range(self.height)]
        self.x = self.y = 0
        self.pending = ""
        self.decoder = codecs.getincrementaldecoder("utf-8")("replace")

    MAX_PENDING = 4096

    def feed(self, output):
        text = self.pending + self.decoder.decode(output)
        pos = 0
        size = len(text)
        while pos < size:
            char = text[pos]
            consumed = 1
            if char == "\x1b":
                if size - pos < 2:
                    break
                nxt = text[pos + 1]
                if nxt == "[":
                    match = _CSI.match(text, pos)
                    if not match:
                        if size - pos > self.MAX_PENDING:
                            consumed = 2  # unterminated sequence: drop the introducer
                        else:
                            break
                    else:
                        self.control(match[1], match[3])
                        consumed = match.end() - pos
                elif nxt == "]":
                    match = _OSC_END.search(text, pos)
                    if not match:
                        if size - pos > self.MAX_PENDING:
                            consumed = 2  # unterminated OSC: drop it, bounded memory
                        else:
                            break
                    else:
                        consumed = match.end() - pos
                else:
                    consumed = 2
            elif char == "\r":
                self.x = 0
            elif char == "\n":
                self.y += 1
            elif char == "\b":
                self.x = max(0, self.x - 1)
            elif " " <= char <= "~":
                match = _ASCII_TEXT.match(text, pos)
                self.write_ascii(match[0])
                consumed = match.end() - pos
            elif char >= " ":
                if self.x >= self.width:
                    self.x = 0
                    self.y += 1
                self.scroll()
                row = self.rows[self.y]
                while len(row) <= self.x:
                    row.append(" ")
                row[self.x] = char
                self.x += 2 if unicodedata.east_asian_width(char) in ("W", "F") else 1
            self.scroll()
            pos += consumed
        self.pending = text[pos:]

    def write_ascii(self, text):
        # Terminal output (including an overlong, rejected escape sequence)
        # can contain megabytes of ordinary text. Copy a row at a time instead
        # of doing Unicode classification and two scroll checks per byte.
        pos = 0
        while pos < len(text):
            if self.x >= self.width:
                self.x = 0
                self.y += 1
            self.scroll()
            count = min(self.width - self.x, len(text) - pos)
            row = self.rows[self.y]
            row.extend(" " * max(0, self.x + count - len(row)))
            row[self.x:self.x + count] = text[pos:pos + count]
            self.x += count
            pos += count

    def scroll(self):
        while self.y >= self.height:
            self.rows.pop(0)
            self.rows.append([])
            self.y -= 1

    def control(self, parameters, command):
        if any(char not in "0123456789;" for char in parameters):
            return
        values = [int(value or "0") for value in parameters.split(";")]
        count = values[0] or 1
        if command in ("H", "f"):
            self.y = min(self.height - 1, max(0, count - 1))
            self.x = min(self.width - 1, max(0, (values[1] if len(values) > 1 else 1) - 1))
        elif command == "A":
            self.y = max(0, self.y - count)
        elif command == "B":
            self.y = min(self.height - 1, self.y + count)
        elif command == "C":
            self.x = min(self.width - 1, self.x + count)
        elif command == "D":
            self.x = max(0, self.x - count)
        elif command == "G":
            self.x = min(self.width - 1, count - 1)
        elif command == "J":
            if values[0] in (2, 3):
                self.rows = [[] for _ in range(self.height)]
            elif values[0] == 0:
                self.rows[self.y] = self.rows[self.y][:self.x]
                for row in range(self.y + 1, self.height):
                    self.rows[row] = []
        elif command == "K":
            if values[0] == 2:
                self.rows[self.y] = []
            elif values[0] == 0:
                self.rows[self.y] = self.rows[self.y][:self.x]

    def tail(self):
        lines = ["".join(row).rstrip() for row in self.rows]
        while lines and not lines[-1]:
            lines.pop()
        return "\n".join(lines[-12:]).encode()

    def text(self):
        return "\n".join("".join(row).rstrip() for row in self.rows).encode()

    def resize(self, height, width):
        self.height, self.width = max(1, height), max(1, width)
        self.rows = [row[:self.width] for row in self.rows[:self.height]]
        self.rows.extend([] for _ in range(self.height - len(self.rows)))
        self.x = min(self.x, self.width - 1)
        self.y = min(self.y, self.height - 1)


def ready_for_prompt(view, raw, paste_enabled, markers, starting_markers):
    visible = view.tail()
    return (raw and paste_enabled and any(marker in visible for marker in markers)
            and not any(marker in visible for marker in starting_markers))


def readiness_unmet(view, raw, paste_enabled, markers, starting_markers,
                    now, ready_since=None, settings_watch=None, pre_gate=None,
                    pending_empty=True):
    """Name every admission condition, without putting the private brief in logs."""
    unmet = []
    if not raw:
        unmet.append("terminal raw mode")
    if not paste_enabled:
        unmet.append("bracketed paste mode")
    if not pending_empty:
        unmet.append("unsent pending input")
    visible = view.tail()
    if not any(marker in visible for marker in markers):
        unmet.append("ready composer marker")
    held = [marker.decode("utf-8", "replace") for marker in starting_markers if marker in visible]
    if held:
        unmet.append(f"startup screens still visible: {held!r}")
    if settings_watch is not None and not settings_watch.ready:
        if not settings_watch.initialized:
            unmet.append("settings log initialization")
        if settings_watch.pending:
            unmet.append(f"settings log required evidence: {sorted(settings_watch.pending)!r}")
        if settings_watch.initialized_at is None or now - settings_watch.initialized_at < SETTINGS_SETTLE:
            unmet.append(f"settings log settle ({SETTINGS_SETTLE}s)")
    if pre_gate is not None and not pre_gate.done:
        unmet.append(f"pre-brief gate ({pre_gate.phase})")
    if ready_since is None or now - ready_since < 0.2:
        unmet.append("readiness stability (0.2s)")
    return "; unmet readiness conditions: " + ", ".join(unmet)


# How long the composer may take to show a pasted brief before Return is sent
# without that evidence. Measured against Claude Code 2.1.322 with 47 KB briefs,
# from the last paste byte written to the placeholder appearing: 6-22 ms for an
# ordinary brief and 0.08-3.3 s for one it defers as possible image paths, on a
# host at its normal load; 0.4-2.9 s and 1.5-46 s with 250 busy-loop processes on
# 12 cores. 180 s is 3.9 times that peak. Expiry is not a failure: Return is sent
# once anyway and the engine confirms the turn started.
LANDING_TIMEOUT = 180


def brief_head(prompt):
    """The brief's opening text as a composer shows a short paste, if distinctive."""
    for line in prompt.decode("utf-8", "replace").splitlines():
        head = line.strip()[:24].strip()
        if head:
            return head.encode() if len(head) >= 8 else None
    return None


def brief_landed(screen, echo, baseline, head, landed_markers):
    """How the composer shows it now holds the pasted brief, or None while it does not.

    A composer may commit a paste some time after reading it: Claude Code holds a
    paste with a line that looks like an image path while it asks the system
    clipboard for a file, which takes from a tenth of a second to most of a
    minute. Return sent before that commit reaches an empty composer and is
    dropped, leaving the brief pasted but never submitted, so Return waits for
    this evidence instead of for a fixed delay.
    """
    if head and head in screen and head not in baseline:
        return "literal"
    if any(marker not in baseline and (marker in screen or marker in echo) for marker in landed_markers):
        return "marker"
    # A driver that declares no marker handles input in order: its first output
    # after the whole paste was written is the composer taking it.
    if not landed_markers and (echo or screen != baseline):
        return "repaint"
    return None


def write_all(fd, data):
    while data:
        count = os.write(fd, data)
        data = data[count:]


def spawn_supervised(argv, master, slave):
    # The supervisor shares the driver session, but survives TERM/HUP. A
    # private pipe ties that session to the relay even when SIGKILL prevents
    # the relay from forwarding signals or running its finally block.
    reader, writer = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(writer)
        os.close(master)
        os.setsid()
        fcntl.ioctl(slave, termios.TIOCSCTTY, 0)
        for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(signum, signal.SIG_IGN)
        child = os.fork()
        if child == 0:
            os.close(reader)
            for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                signal.signal(signum, signal.SIG_DFL)
            for fd in (0, 1, 2):
                os.dup2(slave, fd)
            if slave > 2:
                os.close(slave)
            os.environ.setdefault("TERM", "xterm-256color")
            os.execvp(argv[0], argv)
        os.close(slave)
        for fd in (0, 1, 2):
            os.close(fd)
        while True:
            ended, status = os.waitpid(child, os.WNOHANG)
            if ended:
                os._exit(os.WEXITSTATUS(status) if os.WIFEXITED(status) else 128 + os.WTERMSIG(status))
            readable, _, _ = select.select([reader], [], [], 0.05)
            if readable and not os.read(reader, 1):
                os.killpg(os.getpid(), signal.SIGKILL)
    os.close(reader)
    os.close(slave)
    return pid, writer


class BlockingDialogOnScreen(RuntimeError):
    def __init__(self, marker):
        self.marker = marker.decode("utf-8", "replace")
        if self.marker == "Select login method:":
            detail = "; agy credentials missing or invalid in worker home: CLI requested sign-in"
        elif self.marker == "You are not logged in. Login now?":
            detail = "; kiro credentials missing or expired: run `kiro-cli login` on the local Mac"
        elif self.marker == "Kiro CLI 3.0 is here.":
            detail = "; kiro-cli is asking which agent version (V2 or V3) to run, and Boss never answers startup menus"
        else:
            detail = ""
        super().__init__(f"BlockingDialogOnScreen: pane input refused because a blocking dialog was on screen; matched marker {self.marker!r}" + detail)


class BriefDropped(RuntimeError):
    """The CLI reported, on screen, that it discarded the submitted brief."""

    def __init__(self, marker):
        self.marker = marker.decode("utf-8", "replace")
        super().__init__(f"submitted brief was dropped by the driver: screen shows {self.marker!r}")


class DriverCredentialsUnavailable(RuntimeError):
    """The driver CLI failed to confirm authentication in the worker home."""

    def __init__(self, driver, reason):
        self.driver = driver
        self.reason = reason
        super().__init__(f"{driver} credentials missing or invalid in worker home: {reason}")


# How long after the submit the screen is watched for a drop notice. A drop is
# reported within seconds; later output is the turn itself.
POST_SUBMIT_WATCH = 30


def queued_output_bytes(master):
    """Snapshot readable child output without chasing subsequent redraws."""
    if hasattr(select, "kqueue"):
        # macOS FIONREAD on a PTY master reports the slave's input queue,
        # whereas the read filter reports output available at the master.
        queue = select.kqueue()
        try:
            event = select.kevent(master, filter=select.KQ_FILTER_READ,
                                  flags=select.KQ_EV_ADD | select.KQ_EV_ONESHOT)
            ready = queue.control([event], 1, 0)
            return max(0, ready[0].data) if ready else 0
        finally:
            queue.close()
    return struct.unpack("I", fcntl.ioctl(master, termios.FIONREAD, struct.pack("I", 0)))[0]


def _squash(text):
    return b" ".join(text.split())


def _is_vendor_error(row, marker):
    # `<marker>: <reason>: <4xx/5xx status>`: the shape the CLI prints when it
    # discards a brief.
    return bool(re.match(re.escape(marker) + rb":\s.*\b[45][0-9][0-9]\b", row))

PROMPT_MARK = "❯".encode()
KIRO_PROMPT_MARK = "›".encode()
_BOX_PREFIXES = (b"|", "│".encode(), "┃".encode(), "║".encode())


def _strip_box_glyphs(row):
    while row.startswith(_BOX_PREFIXES):
        prefix = next(prefix for prefix in _BOX_PREFIXES if row.startswith(prefix))
        row = row[len(prefix):]
    while row.endswith(_BOX_PREFIXES):
        prefix = next(prefix for prefix in _BOX_PREFIXES if row.endswith(prefix))
        row = row[:-len(prefix)]
    return row.strip()


def _dialog_line(line):
    row = _strip_box_glyphs(line.strip())
    # `❯` marks the selected choice in Claude's, Codex's and Kiro's menus, `>`
    # in Antigravity's.
    while row.startswith((PROMPT_MARK, b">")):
        row = row[len(PROMPT_MARK) if row.startswith(PROMPT_MARK) else 1:]
    return row.strip()


def _is_later_composer(line):
    row = _strip_box_glyphs(line.strip())
    return bool(row) and (PROMPT_MARK in row or row.startswith(b">") or row.startswith(KIRO_PROMPT_MARK))


# Every row of Antigravity's and Kiro's footer-less menus: Antigravity's
# folder-trust dialog, `Settings Error` screen and sign-in menu (`>`-selected),
# plus Kiro's signed-out login prompt (`Yes` / `No`), tool-approval fallback
# (`Allow once` / `Deny once` / `Create deny rule`) and the kiro-cli 3.x agent
# version prompts (the 3.0 launch prompt for a V2 user who never pinned an
# engine, and the notice for one who pinned V2) (`❯`-selected). Return on the
# default row starts interactive login, approves an unmediated tool call, or
# makes the agent-version choice that belongs to the machine's owner.
# The cursor can rest on any row, so the guard holds for each selection.
SELECTION_MENUS = (
    (b"Yes, I trust this folder", b"No, exit"),
    (b"Exit and fix manually", b"Continue with defaults this session",
     b"Overwrite the file with defaults"),
    (b"1. Google OAuth", b"2. Use a Google Cloud project"),
    (b"Yes", b"No"),
    (b"Allow once", b"Deny once", b"Create deny rule"),
    (b"Continue with V3", b"Stay on V2, remind me later", b"Stay on V2, don't ask again"),
    (b"Switch to V3", b"Keep V2"),
)


def _selection_menu_marker(lines, markers):
    # Footer-less menus own the bottom of the screen: the selected row is the
    # last `>` or `❯` row, with no composer (`>`, `❯`, or Kiro's `›`) after it.
    # A transcript copy is followed by the real composer.
    lines = list(lines)
    while lines and not lines[-1].strip():
        lines.pop()
    selected = next((index for index in range(len(lines) - 1, -1, -1)
                     if _strip_box_glyphs(lines[index].strip()).startswith((b">", KIRO_PROMPT_MARK))
                     or PROMPT_MARK in _strip_box_glyphs(lines[index].strip())), None)
    if selected is None or not _strip_box_glyphs(lines[selected].strip()).startswith((b">", PROMPT_MARK)):
        return None
    selected_row = _dialog_line(lines[selected])
    menu = next((m for m in SELECTION_MENUS if selected_row in m), None)
    if menu is None:
        return None
    # The whole option set must be on screen near the selection, so one
    # quoted row in prose or a transcript cannot qualify.
    nearby = {_dialog_line(row) for row in lines[max(0, selected - len(menu)):selected + len(menu)]}
    if not all(choice in nearby for choice in menu):
        return None
    for marker in markers:
        for index in range(selected):
            question = _dialog_line(lines[index]).lstrip("⚠".encode()).strip()
            if (len(lines) - index <= 12 and marker
                    and (question.startswith(marker)
                         or (marker == b"requires approval" and question.endswith(b"requires approval")))):
                return marker
    return None


def check_blocking_dialog(view, markers, payload=b""):
    visible = view.text()
    if len(payload) <= len(visible) and b"\n" in payload:
        visible = visible.replace("❯ ".encode() + payload, b"", 1)
    lines = visible.splitlines()
    menu = _selection_menu_marker(lines, markers)
    if menu is not None:
        raise BlockingDialogOnScreen(menu)
    footer = next((index for index in range(len(lines) - 1, -1, -1)
                   if b"esc to cancel" in _dialog_line(lines[index]).lower()), None)
    if footer is None:
        return
    if any(_is_later_composer(row) for row in lines[footer + 1:]):
        return
    lines = lines[:footer + 1]
    for marker in markers:
        for index, line in enumerate(lines):
            question = _dialog_line(line)
            window = lines[max(0, index - 2):]
            tail = [_dialog_line(row) for row in window]
            numbered = any(row.startswith(b"1.") for row in tail) and any(row.startswith(b"2.") for row in tail)
            trust = (b"No, exit" in tail
                     and (b"Yes, I trust this folder" in tail or b"Yes, I accept" in tail)
                     and any(PROMPT_MARK in row for row in window))
            if len(lines) - index <= 12 and (numbered or trust):
                if marker and question.startswith(marker):
                    raise BlockingDialogOnScreen(marker)


def check_relay_input(view, markers, pending):
    """Refuse to forward relay input into a selection menu after delivery.

    A menu that appears mid-run (for example expired credentials showing the
    sign-in menu) must not receive Return or text. Pure terminal-query replies
    still pass so the CLI is not starved of them.
    """
    menu = _selection_menu_marker(view.text().splitlines(), markers)
    if menu is None:
        return
    _, rest, refused = take_terminal_replies(pending, b"")
    if refused or rest:
        raise BlockingDialogOnScreen(menu)


def has_user_bytes(pending):
    """True when pending holds anything other than recognised terminal replies."""
    _, rest, refused = take_terminal_replies(pending, b"")
    return bool(refused or rest)


def take_terminal_replies(data, buffer):
    """Split stdin into recognised terminal replies vs other input.

    Returns (forwarded, remaining_buffer, refused). An incomplete recognised
    reply stays in remaining_buffer, including a split OSC terminator.
    """
    buffer += data
    forwarded = bytearray()
    while buffer:
        match = REPLY.match(buffer)
        if match:
            forwarded += match.group(0)
            buffer = buffer[match.end():]
            continue
        if _reply_prefix(buffer):
            return bytes(forwarded), buffer, False
        return bytes(forwarded), buffer, True
    return bytes(forwarded), b"", False


def _reply_prefix(buffer):
    if buffer in (b"", b"\x1b", b"\x1b["):
        return True
    # Bubble Tea asks for foreground/background/cursor colors during agy
    # startup, before settings admission. These are terminal replies, not
    # keyboard input. Keep the grammar narrow: never admit arbitrary OSC
    # payloads (clipboard, hyperlinks, or a pasted command).
    for prefix in (b"\x1b]10;rgb:", b"\x1b]11;rgb:", b"\x1b]12;rgb:"):
        if prefix.startswith(buffer):
            return True
        if buffer.startswith(prefix):
            body = buffer[len(prefix):].removesuffix(b"\x1b")
            parts = body.split(b"/")
            return (len(parts) <= 3
                    and all(re.fullmatch(rb"[\da-fA-F]{1,4}", part) for part in parts[:-1])
                    and re.fullmatch(rb"[\da-fA-F]{0,4}", parts[-1]) is not None)
    # XTVERSION (CSI > q) is another agy startup query. Its DCS reply holds
    # printable terminal identity only; reject embedded controls and bound it.
    version_prefix = b"\x1bP>|"
    if version_prefix.startswith(buffer):
        return True
    if buffer.startswith(version_prefix):
        return re.fullmatch(rb"[\x20-\x7e]{0,128}", buffer[len(version_prefix):].removesuffix(b"\x1b")) is not None
    if not buffer.startswith(b"\x1b[") or len(buffer) >= 32:
        return False
    rest = buffer[2:]
    allowed = REPLY_BODY.get(rest[:1], REPLY_BODY[None])
    body = rest[1:] if rest[:1] in REPLY_BODY else rest
    return not body or all(byte in allowed for byte in body)


_INITIALIZED_TAIL = "}, toolPermission="


def parse_initialized(text):
    """Parse `permissions=&{Allow:[..] Deny:[..] Ask:[..] K:v...}, toolPermission=P`."""
    head = "permissions=&{Allow:["
    if not text.startswith(head) or _INITIALIZED_TAIL not in text:
        raise ValueError("unrecognised settings-initialized shape")
    rest = text[len(head):]
    allow, sep, rest = rest.partition("] Deny:[")
    deny, sep2, rest = rest.partition("] Ask:[")
    if not sep or not sep2:
        raise ValueError("unrecognised settings-initialized shape")
    body, _, tool = rest.rpartition(_INITIALIZED_TAIL)
    close = body.rfind("]")
    if close < 0:
        raise ValueError("unrecognised settings-initialized shape")
    extras = []
    for field in body[close + 1:].split():
        name, colon, value = field.partition(":")
        if not colon:
            raise ValueError("unrecognised settings-initialized shape")
        extras.append((name, value))
    return allow, deny, body[:close], extras, tool.rstrip()


def initialized_mismatch(expected_text, line, tolerated=()):
    """Return why `line` differs from the rendered posture, or None if it matches.

    Allow, Deny, Ask and the toolPermission preset must equal the rendered ones
    exactly; only `(name, value)` pairs in `tolerated` (supplied by Rust in
    `settings-log-check.json`) may appear beyond them.
    """
    marker = "CLI settings initialized: "
    _, found, text = line.partition(marker)
    if not found:
        return "no settings text after the marker"
    try:
        expected = parse_initialized(expected_text)
        allow, deny, ask, extras, tool = parse_initialized(text.strip())
    except ValueError as error:
        return str(error)
    for label, want, got in (("Allow", expected[0], allow), ("Deny", expected[1], deny),
                             ("Ask", expected[2], ask), ("toolPermission", expected[4], tool)):
        if want != got:
            return f"{label} differs: expected [{want}], observed [{got}]"
    tolerated_set = frozenset(tolerated)
    seen = set()
    for name, value in extras:
        if name in seen:
            return f"unexpected repeated permissions field {name}"
        seen.add(name)
        if (name, value) not in tolerated_set:
            return f"unexpected permissions field {name}:{value}"
    return None


SETTINGS_LOG_POLL = 0.25
SETTINGS_SETTLE = 2


class SettingsLogWatcher:
    """Incremental, throttled admission against a CLI settings log.

    Loads the check JSON once. Remembers initialization and only reads new
    log bytes. A truncated or missing log after initialization is fatal.
    """

    def __init__(self, check_path):
        check = json.loads(Path(check_path).read_text())
        self.log_path = Path(check["log_path"])
        self.expected = check["expected"]
        self.tolerated = frozenset(
            (name, value) for name, value in check.get("tolerated_permission_fields", ())
        )
        # Lines that must appear before admission, and lines that must never
        # appear. Optional: a check file without them gates on settings alone.
        self.authentication = check.get("authentication")
        self.required = frozenset(check.get("require", []))
        self.pending = set(self.required)
        self.forbid = list(check.get("forbid", []))
        self.offset = 0
        self.buf = b""
        self.initialized = False
        self.initialized_at = None
        self.last_poll = None
        self.ready = False

    def poll(self, now):
        if self.last_poll is not None and now - self.last_poll < SETTINGS_LOG_POLL:
            return self.ready
        self.last_poll = now
        try:
            size = self.log_path.stat().st_size
        except FileNotFoundError:
            self._disappeared()
            return False
        if size < self.offset:
            self._disappeared()
            return False
        with self.log_path.open("rb") as log:
            log.seek(self.offset)
            chunk = log.read()
        self.offset += len(chunk)
        self.buf += chunk
        while True:
            index = self.buf.find(b"\n")
            if index < 0:
                break
            line = self.buf[:index].decode("utf-8", "replace")
            self.buf = self.buf[index + 1:]
            self._consume(line, now, terminated=True)
        if self.buf:
            # A read can land mid-write: only the invalid-rule check is safe
            # on an unterminated tail; the initialization line is judged once
            # its newline arrives.
            self._consume(self.buf.decode("utf-8", "replace"), now, terminated=False)
        self.ready = bool(
            self.initialized and not self.pending and self.initialized_at is not None
            and now - self.initialized_at >= SETTINGS_SETTLE
        )
        return self.ready

    def _consume(self, line, now, terminated):
        if "ignoring invalid" in line:
            raise RuntimeError(f"agy dropped rendered permission rules: {line}")
        for text in self.forbid:
            if text in line:
                raise RuntimeError(f"agy reported a startup failure that disarms the guards: {line}")
        if terminated:
            self.pending = {text for text in self.pending if text not in line}
        if terminated and "CLI settings initialized" in line:
            mismatch = initialized_mismatch(self.expected, line, self.tolerated)
            if mismatch:
                raise RuntimeError(
                    f"agy initialized settings that differ from rendered posture ({mismatch}): {line}"
                )
            if not self.initialized:
                self.initialized = True
                self.initialized_at = now

    def _disappeared(self):
        if self.initialized:
            raise RuntimeError("agy settings initialization evidence disappeared")
        self.offset = 0
        self.buf = b""
        self.pending = set(self.required)
        self.ready = False


GATE_POLL = 0.2
EX_TEMPFAIL = 75


class PreBriefGateRunner:
    """In-session pre-brief setup commands, configuration-integrity check, and held handshake."""

    def __init__(self, gate_path, started, stage_timeout):
        spec = json.loads(Path(gate_path).read_text())
        self.setup_commands = list(spec.get("setup_commands", ()))
        self.pre_check_argv = list(spec.get("pre_check_argv", ()))
        self.handshake_prompt = spec.get("handshake_prompt")
        self.handshake_blocked = spec.get("handshake_blocked_screen", "")
        self.post_check_argv = list(spec.get("post_check_argv", ()))
        self.runtime_check_argv = list(spec.get("runtime_check_argv", ()))
        self.stage_timeout = stage_timeout
        self.started = started
        self.phase = "composer"
        self.deadline = started + stage_timeout
        self.ready_since = None
        self.setup_index = 0
        self.sent_at = None
        self.last_poll = None
        self.last_pending_detail = ""
        self.stream_tail = ""
        self.setup_baseline_len = 0
        self.handshake_baseline_len = 0
        self.done = False

    def observe_output(self, output):
        if self.done:
            return
        plain = re.sub(r"\x1b\][^\x07]*(?:\x07|\x1b\\)", "", output.decode("utf-8", "replace"))
        plain = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", plain)
        self.stream_tail = (self.stream_tail + plain)[-65536:]

    def _run_check(self, argv, label):
        result = subprocess.run(argv, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15)
        detail = (result.stderr or result.stdout).strip()
        if result.returncode == 0:
            return True
        if result.returncode == EX_TEMPFAIL:
            self.last_pending_detail = detail
            return False
        raise RuntimeError(f"{label}: {detail or f'check exited {result.returncode}'}")

    def step(self, now, view, raw, paste_enabled, markers, starting_markers, pending_empty, log):
        if self.done:
            return b"", True
        composer_ready = ready_for_prompt(view, raw, paste_enabled, markers, starting_markers)
        if self.phase == "composer":
            if composer_ready:
                if self.ready_since is None:
                    self.ready_since = now
                elif now - self.ready_since >= 0.2:
                    # The brief is pasted only after the whole gate, so this is
                    # the engine's first evidence that the CLI itself is up.
                    log("composer_ready", wait_ms=int((now - self.started) * 1000))
                    self.phase = "setup_paste" if self.setup_commands else "pre_check"
                    self.deadline = now + self.stage_timeout
            else:
                self.ready_since = None
                if now >= self.deadline:
                    raise TimeoutError(
                        f"driver did not become ready for pre-brief gate within {self.stage_timeout}s"
                        + readiness_unmet(view, raw, paste_enabled, markers, starting_markers,
                                          now, self.ready_since, pre_gate=self)
                    )
            return b"", False

        if self.phase == "setup_paste":
            if not pending_empty or not composer_ready:
                if now >= self.deadline:
                    raise TimeoutError(
                        f"driver composer not ready for setup command within {self.stage_timeout}s"
                        + readiness_unmet(view, raw, paste_enabled, markers, starting_markers,
                                          now, self.ready_since, pre_gate=self,
                                          pending_empty=pending_empty)
                    )
                return b"", False
            cmd = self.setup_commands[self.setup_index]
            self.setup_baseline_len = len(self.stream_tail)
            self.sent_at = now
            self.phase = "setup_submit"
            return b"\x1b[200~" + cmd["text"].encode() + b"\x1b[201~", False

        if self.phase == "setup_submit":
            if pending_empty and now - self.sent_at >= 0.25:
                self.phase = "setup_wait"
                self.deadline = now + self.stage_timeout
                return b"\r", False
            return b"", False

        if self.phase == "setup_wait":
            cmd = self.setup_commands[self.setup_index]
            expected = cmd.get("expect_screen", "")
            observed = (not expected
                        or expected in self.stream_tail[self.setup_baseline_len:]
                        or expected.encode() in view.text())
            if observed and composer_ready:
                log("pre_brief_setup", index=self.setup_index)
                self.setup_index += 1
                self.phase = "setup_paste" if self.setup_index < len(self.setup_commands) else "pre_check"
                self.deadline = now + self.stage_timeout
                return b"", False
            if now >= self.deadline:
                raise TimeoutError(
                    f"pre-brief setup command {self.setup_index} did not confirm {expected!r} within {self.stage_timeout}s"
                )
            return b"", False

        if self.phase == "pre_check":
            if not self.pre_check_argv:
                self.phase = "handshake_paste" if self.handshake_prompt else "clear_composer"
                self.deadline = now + self.stage_timeout
                return b"", False
            if self.last_poll is None or now - self.last_poll >= GATE_POLL:
                self.last_poll = now
                if self._run_check(self.pre_check_argv, "configuration integrity check failed before brief delivery"):
                    log("pre_handshake_verified")
                    self.last_poll = None
                    self.phase = "handshake_paste" if self.handshake_prompt else "clear_composer"
                    self.deadline = now + self.stage_timeout
                    return b"", False
            if now >= self.deadline:
                raise RuntimeError(
                    "configuration integrity check did not settle before brief delivery: "
                    + (self.last_pending_detail or f"timed out after {self.stage_timeout}s")
                )
            return b"", False

        if self.phase == "handshake_paste":
            if not pending_empty or not composer_ready:
                if now >= self.deadline:
                    raise TimeoutError(
                        f"driver composer not ready for check line within {self.stage_timeout}s"
                        + readiness_unmet(view, raw, paste_enabled, markers, starting_markers,
                                          now, self.ready_since, pre_gate=self,
                                          pending_empty=pending_empty)
                    )
                return b"", False
            self.handshake_baseline_len = len(self.stream_tail)
            self.sent_at = now
            self.phase = "handshake_submit"
            return b"\x1b[200~" + self.handshake_prompt.encode() + b"\x1b[201~", False

        if self.phase == "handshake_submit":
            if pending_empty and now - self.sent_at >= 0.25:
                log("handshake_sent")
                self.phase = "post_check"
                self.deadline = now + self.stage_timeout
                return b"\r", False
            return b"", False

        if self.phase == "post_check":
            blocked_ok = (not self.handshake_blocked
                          or self.handshake_blocked in self.stream_tail[self.handshake_baseline_len:]
                          or self.handshake_blocked.encode() in view.text())
            post_ok = not self.post_check_argv
            if not post_ok and (self.last_poll is None or now - self.last_poll >= GATE_POLL):
                self.last_poll = now
                post_ok = self._run_check(
                    self.post_check_argv,
                    "configuration integrity handshake failed before brief delivery",
                )
            if post_ok and blocked_ok and composer_ready:
                log("post_handshake_verified")
                self.sent_at = now
                self.phase = "clear_composer"
                return b"\x15", False
            if now >= self.deadline:
                raise RuntimeError(
                    "configuration integrity handshake did not complete before brief delivery: "
                    + (self.last_pending_detail or f"timed out after {self.stage_timeout}s")
                )
            return b"", False

        if self.phase == "clear_composer":
            if pending_empty and (self.sent_at is None or now - self.sent_at >= 0.1) and composer_ready:
                self.done = True
                return b"", True
            return b"", False

        return b"", False


def run(argv, prompt, markers, starting_markers, readiness_timeout=30, landed_markers=(),
        landing_timeout=LANDING_TIMEOUT, log=lambda step, **fields: None, blocking_dialog_markers=(),
        settings_check=None, post_submit_failure_markers=(), pre_brief_gate=None):
    if b"\x1b[201~" in prompt or b"\0" in prompt:
        raise ValueError("initial brief contains a terminal paste terminator or NUL")
    outer_tty = os.isatty(0)
    saved = termios.tcgetattr(0) if outer_tty else None
    master, slave = pty.openpty()
    view = TerminalTail()

    def resize(*_):
        size = (fcntl.ioctl(0, termios.TIOCGWINSZ, bytes(8)) if outer_tty
                else struct.pack("HHHH", 50, 220, 0, 0))
        height, width, _, _ = struct.unpack("HHHH", size)
        height, width = height or 50, width or 220
        fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        view.resize(height, width)

    resize()
    pid, lifeline = spawn_supervised(argv, master, slave)

    def forward(signum, _frame):
        try:
            os.killpg(pid, signum)
        except ProcessLookupError:
            pass

    for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        if signum == signal.SIGHUP and signal.getsignal(signum) == signal.SIG_IGN:
            # SSH's nohup deliberately detaches this process from hangups.
            continue
        signal.signal(signum, forward)
    signal.signal(signal.SIGWINCH, resize)
    pending = b""
    screen = b""
    query_buffer = b""
    stdin_reply_buf = b""
    settings_watch = None if settings_check is None else SettingsLogWatcher(settings_check)
    delivered = False
    paste_started = False
    user_input_before_brief = False
    submitting = False
    paste_enabled = False
    ready_since = None
    started = time.monotonic()
    pre_gate = None if pre_brief_gate is None else PreBriefGateRunner(pre_brief_gate, started, readiness_timeout)
    gate_ready = pre_gate is None
    runtime_verified = pre_gate is None or not pre_gate.runtime_check_argv
    runtime_deadline = None
    runtime_poll = None
    # Each stage is bounded on its own: a slow start must not eat the time the
    # composer needs to take the paste.
    stage, deadline = "ready", started + readiness_timeout
    head = brief_head(prompt)
    baseline = echo = b""
    paste_queued_at = paste_written_at = None

    def elapsed_ms(since):
        return int((time.monotonic() - since) * 1000)
    stdin_open = outer_tty
    exit_status = None
    drain_until = None
    watch_until = 0
    submit_rows = set()
    guard_enabled = True
    payload_squashed = _squash(prompt)
    post_delivery_bytes = None
    try:
        if outer_tty:
            tty.setraw(0, termios.TCSANOW)
        while True:
            now = time.monotonic()
            settings_ready = settings_watch is None or settings_watch.poll(now)
            if delivered and not runtime_verified:
                if runtime_poll is None or now - runtime_poll >= GATE_POLL:
                    runtime_poll = now
                    runtime_verified = pre_gate._run_check(pre_gate.runtime_check_argv, "first-turn driver verification failed")
                    if runtime_verified:
                        log("first_turn_verified")
                if not runtime_verified and now >= runtime_deadline:
                    raise RuntimeError("first-turn driver verification timed out: " + pre_gate.last_pending_detail)
            if paste_started and not settings_ready:
                raise RuntimeError("agy settings initialization evidence disappeared")
            if exit_status is None:
                # A descendant can hold the pty slave open after the driver
                # exits, so EOF alone never ends the relay. Once the
                # supervisor is gone, drain briefly, then let finally reap the group.
                ended, status = os.waitpid(pid, os.WNOHANG)
                if ended:
                    exit_status, drain_until = status, now + 0.5
            elif now >= drain_until:
                break
            if stage == "landing":
                evidence = brief_landed(view.text(), echo, baseline, head, landed_markers)
                if evidence or now >= deadline:
                    # Without evidence by the deadline Return is still sent, once:
                    # the engine confirms the turn started and fails the spawn if not.
                    log("paste_landed" if evidence else "paste_unverified",
                        evidence=evidence, wait_ms=elapsed_ms(paste_written_at))
                    pending += b"\r"
                    submitting = True
                    stage, deadline = "submit", now + readiness_timeout
            elif stage != "delivered" and gate_ready and now >= deadline:
                # Name the startup screen that held delivery back, so the failure
                # says what the driver was showing instead of only that it was slow.
                if stage == "ready" and settings_watch is not None and settings_watch.authentication in settings_watch.pending:
                    raise DriverCredentialsUnavailable(
                        "agy", "CLI did not confirm authentication before startup deadline"
                        + readiness_unmet(view, not termios.tcgetattr(master)[3] & termios.ICANON,
                                          paste_enabled, markers, starting_markers, now,
                                          ready_since, settings_watch, pre_gate))
                raise TimeoutError({
                    "ready": f"driver did not become ready for initial brief within {readiness_timeout}s"
                             + readiness_unmet(view, not termios.tcgetattr(master)[3] & termios.ICANON,
                                               paste_enabled, markers, starting_markers, now,
                                               ready_since, settings_watch, pre_gate),
                    "paste": f"driver did not read the initial brief within {readiness_timeout}s",
                    "submit": f"driver did not read the submit key within {readiness_timeout}s",
                }[stage])
            # Terminal query replies must reach the CLI during startup too;
            # waiting for brief delivery here deadlocks cursor-position probes.
            reads = [master] + ([0] if stdin_open else [])
            readable, writable, _ = select.select(reads, [master] if pending else [], [], 0.05)
            if master in readable:
                try:
                    output = os.read(master, min(65536, post_delivery_bytes) if post_delivery_bytes else 65536)
                    if post_delivery_bytes is not None:
                        post_delivery_bytes = max(0, post_delivery_bytes - len(output))
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    output = b""
                if not output:
                    break
                write_all(1, output)
                if not outer_tty:
                    query_buffer += output
                    consumed = 0
                    for query in QUERIES.finditer(query_buffer):
                        pending += REPLIES[query[1]]
                        consumed = query.end()
                    query_buffer = query_buffer[consumed:][-32:]
                # The screen stays current for the whole relay: later input is
                # checked against it, not only the initial delivery.
                if not delivered:
                    view.feed(output)
                    if pre_gate is not None and not gate_ready:
                        pre_gate.observe_output(output)
                elif guard_enabled:
                    try:
                        view.feed(output)
                    except Exception as error:
                        # Fail open, loudly: the brief is already delivered and the
                        # worker is long-lived, so an emulator bug disables the
                        # relay-input guard instead of terminating the session.
                        guard_enabled = False
                        log("relay_guard_disabled", error=repr(error))
                if not delivered:
                    check_blocking_dialog(view, blocking_dialog_markers, prompt if paste_started else b"")
                elif guard_enabled and post_submit_failure_markers and now < watch_until:
                    # An accepted paste does not prove a turn started: the CLI
                    # can discard the brief with a vendor error and fire no hook.
                    # Only rows that appeared after submit count, and only
                    # ones that are not a piece of the brief itself (however
                    # far it scrolled or however it was re-wrapped) and that
                    # carry the full vendor error shape, so a half-painted row
                    # cannot qualify.
                    rows = [_dialog_line(row) for row in view.text().splitlines()]
                    dropped = next((m for m in post_submit_failure_markers
                                    if any(_is_vendor_error(row, m) and row not in submit_rows
                                           and _squash(row) not in payload_squashed for row in rows)), None)
                    if dropped is not None:
                        log("post_submit_failure", marker=dropped.decode("utf-8", "replace"))
                        raise BriefDropped(dropped)
                if stage == "landing":
                    echo = (echo + output)[-65536:]
                if not paste_started:
                    screen = (screen + output)[-65536:]
                    # The mode transition can span reads. A raw terminal and
                    # driver chrome are both required: never paste into a shell
                    # or a canonical terminal that could truncate the brief.
                    enable = screen.rfind(b"\x1b[?2004h")
                    disable = screen.rfind(b"\x1b[?2004l")
                    if enable >= 0 or disable >= 0:
                        paste_enabled = enable > disable
            if not paste_started:
                raw = not termios.tcgetattr(master)[3] & termios.ICANON
                if pre_gate is not None and not gate_ready:
                    gate_bytes, gate_ready = pre_gate.step(
                        now, view, raw, paste_enabled, markers, starting_markers, not pending, log
                    )
                    pending += gate_bytes
                    if gate_ready:
                        deadline = now + readiness_timeout
                if settings_ready and gate_ready and ready_for_prompt(view, raw, paste_enabled, markers, starting_markers):
                    if ready_since is None:
                        ready_since = now
                    elif now - ready_since >= 0.2:
                        pending += b"\x1b[200~" + prompt + b"\x1b[201~"
                        paste_started = True
                        paste_queued_at = now
                        stage, deadline = "paste", now + readiness_timeout
                        log("ready", wait_ms=elapsed_ms(started))
                else:
                    ready_since = None
            if 0 in readable:
                data = os.read(0, 65536)
                if data:
                    if (settings_watch is not None and not settings_ready) or not gate_ready:
                        replies, stdin_reply_buf, refused = take_terminal_replies(data, stdin_reply_buf)
                        pending += replies
                        if refused:
                            if not gate_ready:
                                raise RuntimeError("pre-brief integrity gate has not completed; input refused")
                            raise RuntimeError("agy settings have not initialized; input refused")
                    else:
                        # A person may have supplied instructions while the
                        # automatic paste was still waiting. Missing hooks do
                        # not prove those bytes were harmless or unsubmitted.
                        if not paste_started and has_user_bytes(stdin_reply_buf + data):
                            user_input_before_brief = True
                        if stdin_reply_buf:
                            pending += stdin_reply_buf
                            stdin_reply_buf = b""
                        pending += data
                else:
                    stdin_open = False
            if master in writable:
                # Before delivery keep draining until quiet. Afterwards snapshot
                # the bytes already queued when user input is admitted, then
                # inspect that entire finite prefix before forwarding any keys.
                # Read boundaries do not delimit menus, and later spinner output
                # must not extend the snapshot and starve input indefinitely.
                if not delivered:
                    if select.select([master], [], [], 0)[0]:
                        continue
                elif has_user_bytes(pending):
                    if post_delivery_bytes is None:
                        post_delivery_bytes = queued_output_bytes(master)
                    if post_delivery_bytes:
                        continue
                if not delivered:
                    check_blocking_dialog(view, blocking_dialog_markers, prompt if paste_started else b"")
                elif guard_enabled:
                    check_relay_input(view, blocking_dialog_markers, pending)
                count = os.write(master, pending[:4096])
                pending = pending[count:]
                post_delivery_bytes = None
                if not pending and submitting and not delivered:
                    delivered = True
                    stage = "delivered"
                    runtime_deadline = now + readiness_timeout
                    # Durable proof the moment the submit bytes are fully
                    # written, not when the (long-lived) driver exits.
                    write_marker(DELIVERED_MARKER)
                    watch_until = time.monotonic() + POST_SUBMIT_WATCH
                    submit_rows = {_dialog_line(row) for row in view.text().splitlines()}
                    log("submit_sent")
                elif not pending and stage == "paste":
                    # Return follows only once the composer shows the brief.
                    # The composer cannot have reacted to the whole paste before
                    # its last byte was written, so this is what it must change.
                    baseline = view.text()
                    paste_written_at = time.monotonic()
                    stage, deadline = "landing", paste_written_at + landing_timeout
                    log("paste_sent", bytes=len(prompt), write_ms=elapsed_ms(paste_queued_at))
        if exit_status is None:
            _, exit_status = os.waitpid(pid, 0)
        status = exit_status
        code = os.WEXITSTATUS(status) if os.WIFEXITED(status) else 128 + os.WTERMSIG(status)
        if not delivered:
            log("driver_exited", exit_code=code)
            if settings_watch is not None and settings_watch.authentication in settings_watch.pending:
                raise DriverCredentialsUnavailable("agy", f"CLI exited without confirming authentication (exit status {code})")
            raise RuntimeError(f"driver exited before receiving the initial brief (exit status {code})")
        if not runtime_verified:
            if not pre_gate._run_check(pre_gate.runtime_check_argv, "first-turn driver verification failed"):
                raise RuntimeError("driver exited before first-turn verification: " + pre_gate.last_pending_detail)
        return code
    except Exception as error:
        # stdout and stderr share the child's PTY. Preserve its last visible
        # lines before cleanup, even when the CLI exits before creating a log.
        # Never capture a delivered brief or subsequent worker output here.
        if not delivered:
            log("startup_failed", reason=str(error), brief_attempted=paste_started or user_input_before_brief,
                output_tail=view.tail().decode("utf-8", "replace")[-4096:])
        raise
    finally:
        try:
            os.killpg(pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            # macOS reports EPERM for a group holding an unreaped zombie
            # (the exited driver); the live members still receive the signal.
            pass
        os.close(lifeline)
        os.close(master)
        if saved is not None:
            termios.tcsetattr(0, termios.TCSADRAIN, saved)
        # Closing our master hangs up only the child terminal, never another
        # worker. Reap the direct child when an input/setup error aborts launch.
        try:
            child, _ = os.waitpid(pid, os.WNOHANG)
            if child == 0:
                os.killpg(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
        except (ChildProcessError, ProcessLookupError, PermissionError):
            pass


# EX_USAGE: the driver never received the brief. Distinct from a driver that
# exits 1 after a delivered turn. The marker file is the durable signal.
BRIEF_NOT_DELIVERED_EXIT = 64
DELIVERED_MARKER = "initial-prompt.delivered"
UNDELIVERED_MARKER = "initial-prompt.undelivered"
# One JSON object per delivery step, for the engine to report: the pane is the
# driver's terminal, so the relay has nowhere else to log.
DELIVERY_LOG = "initial-prompt.delivery.jsonl"


def prompt_home():
    prompt_path = Path(__file__).with_name("initial-prompt.txt")
    try:
        return prompt_path.resolve().parent
    except OSError:
        return Path(__file__).parent


def write_marker(name, data=b"", flags=os.O_TRUNC):
    path = prompt_home() / name
    flags |= os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW
    try:
        fd = os.open(path, flags, 0o600)
        try:
            os.fchmod(fd, 0o600)
            write_all(fd, data)
        finally:
            os.close(fd)
    except OSError:
        pass


def log_delivery(step, **fields):
    record = {"step": step, "at_ms": int(time.time() * 1000), **fields}
    write_marker(DELIVERY_LOG, json.dumps(record).encode() + b"\n", os.O_APPEND)


def readiness_markers(config):
    markers = [s.encode() for s in config["agent_markers"]]
    alternative = config.get("composer_ready_marker")
    if alternative and not feature_flag_disabled(config["composer_ready_flag"]):
        markers.append(alternative.encode())
    return markers


def main():
    # Attempt-scoped evidence for remote cleanup; absent means inconclusive.
    Path(__file__).with_name("worker.pid").write_text(str(os.getpid()))
    argv = sys.argv[1:]
    if not argv:
        raise ValueError("missing worker driver")
    config = json.loads(Path(__file__).with_name("initial-prompt.json").read_text())
    markers = readiness_markers(config)
    starting_markers = [s.encode() for s in config["starting_markers"]]
    landed_markers = [s.encode() for s in config.get("paste_landed_markers", [])]
    if not markers:
        raise ValueError("missing driver readiness markers")
    prompt_path = Path(__file__).with_name("initial-prompt.txt")
    with prompt_path.open("rb") as prompt_file:
        if os.fstat(prompt_file.fileno()).st_mode & 0o777 != 0o600:
            raise PermissionError("initial brief must have mode 0600")
        prompt = prompt_file.read()
    # A retried launch starts its own record.
    write_marker(DELIVERY_LOG)
    return run(argv, prompt, markers, starting_markers, landed_markers=landed_markers, log=log_delivery,
               blocking_dialog_markers=[s.encode() for s in config.get("blocking_dialog_markers", [])],
               post_submit_failure_markers=[s.encode() for s in config.get("post_submit_failure_markers", [])],
               settings_check=Path(__file__).with_name("settings-log-check.json")
               if config.get("check_settings_log") else None,
               pre_brief_gate=Path(__file__).with_name("pre-brief-gate.json")
               if config.get("check_pre_brief_gate") else None)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as error:
        print(f"boss initial brief delivery failed: {error}", file=sys.stderr)
        log_delivery("failed", reason=str(error),
                     blocking_dialog_marker=error.marker if isinstance(error, BlockingDialogOnScreen) else None,
                     credential_failure={"driver": error.driver, "reason": error.reason}
                     if isinstance(error, DriverCredentialsUnavailable) else None)
        if (prompt_home() / DELIVERED_MARKER).is_file():
            sys.exit(1)
        write_marker(UNDELIVERED_MARKER)
        sys.exit(BRIEF_NOT_DELIVERED_EXIT)
