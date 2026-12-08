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
                # Open the replacement before closing the current file. Failure
                # is fatal and visible through syslog, never a silent log sink.
                with tempfile.NamedTemporaryFile(dir=self.path.parent, delete=False) as new:
                    replacement = Path(new.name)
                try:
                    for number in range(self.backups, 1, -1):
                        previous = self.generation(number - 1)
                        if previous.exists():
                            previous.replace(self.generation(number))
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


def migrate_legacy(path, max_bytes, backups):
    """Worker and logger must be stopped. Keep the newest bounded byte history."""
    if not path.exists() or path.stat().st_size <= max_bytes:
        return
    size = path.stat().st_size
    retained = min(size, max_bytes * (backups + 1))
    print(f"NativeLink log migration: {size} bytes -> {retained} bytes retained; "
          f"{size - retained} oldest bytes discarded by retention policy", flush=True)
    # Stage bounded chunks first; leave the original intact until all history
    # is written. Repeating after interruption reads that same original again.
    with tempfile.TemporaryDirectory(prefix=".log-migration-", dir=path.parent) as temp:
        staged = Path(temp)
        with path.open("rb") as source:
            source.seek(size - retained)
            count = (retained - 1) // max_bytes
            for number in range(count, -1, -1):
                length = retained - count * max_bytes if number == count else max_bytes
                with (staged / str(number)).open("wb") as target:
                    remaining = length
                    while remaining:
                        chunk = source.read(min(remaining, 1024 * 1024))
                        if not chunk:
                            raise RuntimeError("Log changed during stopped-worker migration")
                        target.write(chunk)
                        remaining -= len(chunk)
                    target.flush()
                    os.fsync(target.fileno())
        for number in range(count, -1, -1):
            destination = path if number == 0 else path.with_name(f"{path.name}.{number}")
            (staged / str(number)).replace(destination)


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
        try:
            with Path(str(fifo) + ".ready").open("a") as ready:
                # Installer readiness probes hold this lock only briefly.
                fcntl.flock(ready, fcntl.LOCK_EX)
                while True:
                    readable, _, _ = select.select([fd], [], [], 0 if stopping else 0.25)
                    if readable:
                        writer.write(os.read(fd, 64 * 1024))
                    elif stopping:
                        break
        finally:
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
