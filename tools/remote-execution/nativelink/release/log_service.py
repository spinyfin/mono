"""Release-owned configuration and lifecycle for the macOS log consumer."""

import fcntl
import json
from pathlib import Path
import plistlib
import time

from log_writer import ensure_fifo, migrate_legacy

LABEL = "com.brianduff.nativelink-log"
FILES = {"log-service", "log-config.json", "log_writer.py"}


def service_path(home):
    return Path(home) / "Library/LaunchAgents" / f"{LABEL}.plist"


def render(host, source, worker_plist):
    root = Path(host["home"]) / "nativelink"
    logs = Path(host["home"]) / "Library/Logs/nativelink"
    settings = {"path": str(logs / "nativelink.log"), "fifo": str(logs / "nativelink.pipe"),
                "max_bytes": host["log_max_bytes"], "backups": host["log_backups"]}
    for key in ("StandardOutPath", "StandardErrorPath"):
        worker_plist[key] = settings["fifo"]
    service = {
        "Label": LABEL,
        "ProgramArguments": ["/usr/bin/env", "python3", "-B", str(root / "log_writer.py"),
                             str(root / "log-config.json")],
        "EnvironmentVariables": {"PATH": worker_plist["EnvironmentVariables"]["PATH"]},
        # xpcproxy opens the worker's StandardOutPath/StandardErrorPath FIFO
        # with O_RDWR, keeping a read endpoint across logger restarts; the
        # consumer opens the FIFO directly rather than reading stdin.
        "RunAtLoad": True,
        "KeepAlive": True,
        "ThrottleInterval": 1,
    }
    return {"log-service": plistlib.dumps(service),
            "log-config.json": (json.dumps(settings, indent=2) + "\n").encode(),
            "log_writer.py": (source / "release/log_writer.py").read_bytes()}


def uses_logger(service):
    return plistlib.loads(service).get("StandardOutPath", "").endswith("/nativelink.pipe")


def prepare(root):
    settings = json.loads((root / "log-config.json").read_text())
    ensure_fifo(Path(settings["fifo"]))
    migrate_legacy(Path(settings["path"]), settings["max_bytes"], settings["backups"])


def remove_endpoint(home):
    # Both services have been unloaded. Keep the retained logs on rollback.
    fifo = Path(home) / "Library/Logs/nativelink/nativelink.pipe"
    for path in (fifo, Path(str(fifo) + ".lock"), Path(str(fifo) + ".ready")):
        path.unlink(missing_ok=True)


def _ready_lock_held(ready):
    if not ready.exists():
        return False
    with ready.open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
    return False


def is_ready(root):
    config_path = root / "log-config.json"
    if not config_path.is_file():
        return False
    settings = json.loads(config_path.read_text())
    return _ready_lock_held(Path(settings["fifo"] + ".ready"))


def start(installation):
    if not uses_logger(installation.service.read_bytes()):
        return
    if is_ready(installation.root):
        return
    prepare(installation.root)
    domain = installation._macos_domain()
    target = f"{domain}/{LABEL}"
    installation._start_macos_service(target, service_path(installation.host["home"]))
    settings = json.loads((installation.root / "log-config.json").read_text())
    ready = Path(settings["fifo"] + ".ready")
    for _ in range(100):
        if _ready_lock_held(ready):
            return
        time.sleep(0.1)
    raise RuntimeError(f"NativeLink log writer did not become ready: {target}; inspect unified log")
