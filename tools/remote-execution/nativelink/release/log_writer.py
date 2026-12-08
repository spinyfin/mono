"""User-level FIFO consumer; the signed worker remains launchd's direct child."""

import argparse
import fcntl
import json
import os
from pathlib import Path
import select
import signal
import stat
import syslog
import tempfile
import time

ERROR_LOG_INTERVAL_SECONDS = 60.0


def ensure_fifo(path):
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.mkfifo(path, 0o600)
    except FileExistsError:
        if not stat.S_ISFIFO(path.lstat().st_mode):
            raise RuntimeError(f"Refusing non-FIFO log endpoint: {path}")


class RotatingLog:
    def __init__(self, path, max_bytes, backups):
        self.path = path
        self.max_bytes = max_bytes
        self.backups = backups
        if max_bytes <= 0 or backups <= 0:
            raise ValueError("Log size and generations must be positive")
        path.parent.mkdir(parents=True, exist_ok=True)
        self.stream = path.open("ab", buffering=0)

    def generation(self, number):
        return self.path.with_name(f"{self.path.name}.{number}")

    def write(self, data):
        data = memoryview(data)
        while data:
            available = self.max_bytes - self.stream.tell()
            if available <= 0:
                # Open the replacement before closing the current file so a
                # failed rotation leaves self.stream usable for later retries.
                with tempfile.NamedTemporaryFile(dir=self.path.parent, delete=False) as new:
                    replacement = Path(new.name)
                try:
                    for number in range(self.backups, 1, -1):
                        previous = self.generation(number - 1)
                        if previous.exists():
                            previous.replace(self.generation(number))
                    if self.path.exists():
                        self.path.replace(self.generation(1))
                    replacement.replace(self.path)
                    stream = self.path.open("ab", buffering=0)
                finally:
                    replacement.unlink(missing_ok=True)
                self.stream.close()
                self.stream = stream
                available = self.max_bytes
            written = self.stream.write(data[:available])
            data = data[written:]

    def close(self):
        self.stream.close()


def _iter_tail_chunks(sources, skip):
    remaining_skip = skip
    for source_path, source_size in sources:
        if remaining_skip >= source_size:
            remaining_skip -= source_size
            continue
        with source_path.open("rb") as stream:
            if remaining_skip:
                stream.seek(remaining_skip)
                remaining_skip = 0
            to_read = source_size - stream.tell()
            while to_read:
                chunk = stream.read(min(to_read, 1024 * 1024))
                if not chunk:
                    raise RuntimeError("Log changed during stopped-worker migration")
                yield chunk
                to_read -= len(chunk)


def migrate_legacy(path, max_bytes, backups):
    """Worker and logger must be stopped. Keep the newest bounded byte history."""
    if not path.exists() or path.stat().st_size <= max_bytes:
        return
    # Fold any pre-existing rotated generations (for example after a rollback
    # to legacy logging) together with the active file into the retention window.
    candidates = [path.with_name(f"{path.name}.{n}") for n in range(backups, 0, -1)] + [path]
    sources = [(p, p.stat().st_size) for p in candidates if p.exists()]
    total_size = sum(size for _, size in sources)
    retained = min(total_size, max_bytes * (backups + 1))
    print(f"NativeLink log migration: {total_size} bytes -> {retained} bytes retained; "
          f"{total_size - retained} oldest bytes discarded by retention policy", flush=True)
    # Stage bounded chunks first; leave existing files intact until all history
    # is written. Repeating after interruption reads the same inputs again.
    with tempfile.TemporaryDirectory(prefix=".log-migration-", dir=path.parent) as temp:
        staged = Path(temp)
        chunks = _iter_tail_chunks(sources, total_size - retained)
        buf = b""
        count = (retained - 1) // max_bytes
        for number in range(count, -1, -1):
            length = retained - count * max_bytes if number == count else max_bytes
            with (staged / str(number)).open("wb") as target:
                remaining = length
                while remaining:
                    if not buf:
                        try:
                            buf = next(chunks)
                        except StopIteration:
                            raise RuntimeError("Log changed during stopped-worker migration")
                    take = min(remaining, len(buf))
                    target.write(buf[:take])
                    buf = buf[take:]
                    remaining -= take
                target.flush()
                os.fsync(target.fileno())
        for number in range(count, -1, -1):
            destination = path if number == 0 else path.with_name(f"{path.name}.{number}")
            (staged / str(number)).replace(destination)
        for number in range(count + 1, backups + 1):
            path.with_name(f"{path.name}.{number}").unlink(missing_ok=True)


def consume(settings):
    path = Path(settings["path"])
    fifo = Path(settings["fifo"])
    ensure_fifo(fifo)
    stopping = False

    def stop(_signum, _frame):
        nonlocal stopping
        stopping = True

    for signum in (signal.SIGTERM, signal.SIGINT):
        signal.signal(signum, stop)
    # O_RDWR keeps the pipe alive between worker launches. A separate lock
    # serializes consumers; the ready lock is acquired only after opening the
    # output and pipe, so installer readiness means logging is usable.
    with Path(str(fifo) + ".lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        writer = RotatingLog(path, settings["max_bytes"], settings["backups"])
        fd = os.open(fifo, os.O_RDWR | os.O_NONBLOCK)
        dropped_bytes = 0
        last_error_at = None
        try:
            with Path(str(fifo) + ".ready").open("a") as ready:
                # Installer readiness probes hold this lock only briefly.
                fcntl.flock(ready, fcntl.LOCK_EX)
                while True:
                    readable, _, _ = select.select([fd], [], [], 0 if stopping else 0.25)
                    if readable:
                        try:
                            chunk = os.read(fd, 64 * 1024)
                        except BlockingIOError:
                            continue
                        if not chunk:
                            continue
                        try:
                            writer.write(chunk)
                        except OSError as error:
                            # Keep draining the pipe so a persistent disk error
                            # (e.g. ENOSPC) drops logs rather than stalling the worker.
                            dropped_bytes += len(chunk)
                            now = time.monotonic()
                            if last_error_at is None or now - last_error_at >= ERROR_LOG_INTERVAL_SECONDS:
                                syslog.syslog(
                                    syslog.LOG_ERR,
                                    f"NativeLink log write failed ({error}); dropping pipe data "
                                    f"({dropped_bytes} bytes dropped since last report)",
                                )
                                dropped_bytes = 0
                                last_error_at = now
                        else:
                            if last_error_at is not None:
                                syslog.syslog(
                                    syslog.LOG_NOTICE,
                                    f"NativeLink log writes recovered ({dropped_bytes} additional "
                                    f"bytes dropped before recovery)",
                                )
                                dropped_bytes = 0
                                last_error_at = None
                    elif stopping:
                        break
        finally:
            if dropped_bytes:
                syslog.syslog(
                    syslog.LOG_ERR,
                    f"NativeLink log writer stopping with {dropped_bytes} unreported dropped bytes",
                )
            os.close(fd)
            writer.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("config", type=Path)
    args = parser.parse_args()
    try:
        consume(json.loads(args.config.read_text()))
    except Exception as error:
        syslog.syslog(syslog.LOG_ERR, f"NativeLink log writer failed: {error}")
        raise
