"""Destinations and modes shared by config comparison, install and rollback.

Add future per-host files here and in config.render so they participate in the
same transaction. Logical names keep host-specific absolute paths out of bundles.
"""

from pathlib import Path

import log_service


def paths(host):
    home = Path(host["home"])
    root = home / "nativelink"
    if host["platform"].startswith("darwin"):
        return {
            "worker-macos.json5": (root / "worker-macos.json5", 0o644),
            "action-env.sh": (root / "action-env.sh", 0o755),
            "service": (home / "Library/LaunchAgents/com.brianduff.nativelink.plist", 0o644),
            "log-service": (log_service.service_path(home), 0o644),
            "log-config.json": (root / "log-config.json", 0o644),
            "log_writer.py": (root / "log_writer.py", 0o644),
        }
    return {
        "worker.json5": (root / "worker.json5", 0o644),
        "memory.conf": (home / ".config/systemd/user/nativelink-worker.service.d/memory.conf", 0o644),
        "service": (home / ".config/systemd/user/nativelink-worker.service.d/90-release.conf", 0o644),
    }
