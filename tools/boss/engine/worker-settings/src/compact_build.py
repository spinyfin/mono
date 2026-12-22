"""Explicit, run-private Bazel output capture; never installed on PATH."""

import json
import fcntl
from contextlib import ExitStack
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import time
import uuid


PREFIX = "BOSS_COMPACT_BUILD_V1 "
PROGRESS = re.compile(
    r"^(?:Loading:|Analyzing:|Computing main repo mapping:|Fetching |"
    r"\[\d[\d,]* / [\d,]+\]|INFO: (?:Analyzed |Found |[\d,]+ processes:))"
)
COMPLETION = re.compile(r"^INFO: Build (?:completed successfully|did NOT complete successfully)")
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


def receipt(directory, event, **fields):
    record = dict(id=directory.name, event=event, **fields)
    line = PREFIX + json.dumps(record, sort_keys=True)
    # Receipts remain after explicit log cleanup; launch assignment is separate.
    with (directory.parent / "receipts.jsonl").open("a", encoding="utf-8") as out:
        fcntl.flock(out, fcntl.LOCK_EX)
        out.write(line + "\n")
        out.flush()
    print(line, file=sys.stderr, flush=True)


def replay(directory):
    for name, stream in (("stdout", sys.stdout.buffer), ("stderr", sys.stderr.buffer)):
        with (directory / name).open("rb") as source:
            shutil.copyfileobj(source, stream)
        stream.flush()


def summarize(directory):
    """Only remove known progress lines; retain all diagnostics without caps.

    Validate both streams before emitting anything. Unknown completion formats,
    binary output and decoder failures fall back to the original byte streams.
    A file on disk holds the summary so memory does not scale with the log.
    """
    paths = [directory / (name + ".summary") for name in ("stdout", "stderr")]
    try:
        recognized = False
        for name, path in zip(("stdout", "stderr"), paths):
            with (directory / name).open(encoding="utf-8") as source:
                with path.open("w", encoding="utf-8") as dest:
                    for line in source:
                        text = ANSI.sub("", line)
                        recognized |= bool(COMPLETION.match(text))
                        if name == "stdout" or not PROGRESS.match(text):
                            dest.write(line)
        if not recognized:
            raise ValueError("unrecognized Bazel completion; returning original output")
        for path, stream in zip(paths, (sys.stdout.buffer, sys.stderr.buffer)):
            with path.open("rb") as source:
                shutil.copyfileobj(source, stream)
            stream.flush()
    finally:
        for path in paths:
            path.unlink(missing_ok=True)


def exit_like_child(status):
    if status < 0:
        signum = -status
        if signum not in (signal.SIGKILL, signal.SIGSTOP):
            signal.signal(signum, signal.SIG_DFL)
        os.kill(os.getpid(), signum)
    return status


def run(root, command):
    # A separate child process group makes each forwarded cancellation arrive once.
    # No shell, flags, cache settings or stdin changes.
    directory = root / uuid.uuid4().hex
    try:
        lock = (root / ".active.lock").open("a")
        fcntl.flock(lock, fcntl.LOCK_SH)
        directory.mkdir(mode=0o700)
        stdout = (directory / "stdout").open("xb")
        stderr = (directory / "stderr").open("xb")
    except OSError as error:
        print(f"Compact capture unavailable ({error}); running original command", file=sys.stderr)
        os.execvp(command[0], command)

    child = None
    pending = []
    watchdog = None
    lifeline = None

    def forward(signum, _frame):
        if child is None:
            pending.append(signum)
        elif child.poll() is None:
            try:
                os.killpg(child.pid, signum)
            except ProcessLookupError:
                exit_like_child(-signum)
        else:
            exit_like_child(-signum)

    handlers = {sig: signal.signal(sig, forward) for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)}
    started = time.monotonic()
    try:
        with stdout, stderr:
            try:
                child = subprocess.Popen(command, stdout=stdout, stderr=stderr, start_new_session=True)
            except OSError as error:
                print(f"Cannot start {command[0]}: {error}", file=sys.stderr)
                return 127 if isinstance(error, FileNotFoundError) else 126
            # Keep forced tool-group cancellation effective even though the child
            # has its own group. EOF means the wrapper died without cleanup.
            read_fd = None
            try:
                read_fd, lifeline = os.pipe()
                watchdog = subprocess.Popen(
                    [sys.executable, "-c",
                     "import os, signal, sys; "
                     "alive = os.read(int(sys.argv[1]), 1); "
                     "os.killpg(int(sys.argv[2]), signal.SIGKILL) if not alive else None",
                     str(read_fd), str(child.pid)],
                    pass_fds=(read_fd,), start_new_session=True,
                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            except OSError as error:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
                if lifeline is not None:
                    os.close(lifeline)
                    lifeline = None
                print(f"Cannot start cancellation watcher: {error}", file=sys.stderr)
                return 126
            finally:
                if read_fd is not None:
                    os.close(read_fd)
            try:
                receipt(directory, "started", command=command, logs=str(directory))
            except OSError as error:
                print(f"Cannot save receipt: {error}; full logs: {directory}", file=sys.stderr, flush=True)
            for signum in pending:
                if child.poll() is None:
                    os.killpg(child.pid, signum)
            status = child.wait()
            for sig, previous in handlers.items():
                signal.signal(sig, previous)
            # The process-group id is no longer ours once the child is reaped.
            # Stop watching before potentially lengthy output processing.
            os.write(lifeline, b"done")
            os.close(lifeline)
            lifeline = None
            watchdog.wait()
            watchdog = None
        mode = "summary"
        try:
            summarize(directory)
        except Exception as error:
            mode = "fallback"
            print(f"Compact summary unavailable ({error}); original output follows", file=sys.stderr)
            replay(directory)
        try:
            receipt(directory, mode, status=status, elapsed_seconds=time.monotonic() - started)
        except OSError as error:
            print(f"Cannot save compact receipt: {error}; child status={status}", file=sys.stderr)
        print(f"Full stdout/stderr: {directory}; child status={status}", file=sys.stderr, flush=True)
    finally:
        for sig, previous in handlers.items():
            signal.signal(sig, previous)
        if lifeline is not None:
            os.write(lifeline, b"done")
            os.close(lifeline)
        if watchdog is not None:
            watchdog.wait()
        lock.close()
    return exit_like_child(status)


def main(argv):
    root = Path(__file__).resolve().parent
    if argv == ["cleanup"]:
        # Explicit end-of-run cleanup only, never expire a running command's logs.
        with (root / ".active.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                print("Build or log read still active; keep logs until it exits", file=sys.stderr)
                return 1
            for directory in root.iterdir():
                if re.fullmatch(r"[0-9a-f]{32}", directory.name) and not directory.is_symlink():
                    shutil.rmtree(directory)
        return 0
    if len(argv) == 2 and argv[0] == "logs" and re.fullmatch(r"[0-9a-f]{32}", argv[1]):
        directory = root / argv[1]
        with (root / ".active.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_SH)
            try:
                if directory.is_symlink() or not directory.is_dir():
                    raise OSError("invocation is not a real log directory")
                with ExitStack() as opened:
                    sources = [opened.enter_context((directory / name).open("rb"))
                               for name in ("stdout", "stderr")]
                    receipt(directory, "read", read_id=uuid.uuid4().hex)
                    for source, stream in zip(sources, (sys.stdout.buffer, sys.stderr.buffer)):
                        shutil.copyfileobj(source, stream)
                        stream.flush()
            except OSError as error:
                print(f"Cannot read compact build logs {argv[1]}: {error}", file=sys.stderr)
                return 1
        return 0
    if len(argv) < 2 or Path(argv[0]).name not in ("bazel", "bazelisk") or argv[1] not in ("build", "test"):
        print("Usage: python3 compact_build.py bazel build|test <unchanged arguments>\n"
              "       python3 compact_build.py logs <invocation id>\n"
              "       python3 compact_build.py cleanup", file=sys.stderr)
        return 2
    return run(root, argv)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
