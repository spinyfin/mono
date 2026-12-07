"""Shared private authentication bridge and allowlisted probe environment."""

from __future__ import annotations

import json
import os
from pathlib import Path
import pwd

def resolve_host_auth_dir() -> Path:
    for candidate_home in [
        os.environ.get("HOME", ""),
        pwd.getpwuid(os.getuid()).pw_dir,
    ]:
        if not candidate_home:
            continue
        support = Path(candidate_home) / "Library/Application Support/kiro-cli"
        if (support / "data.sqlite3").is_file():
            return support
    raise RuntimeError("No signed-in ~/Library/Application Support/kiro-cli/data.sqlite3 found on this Mac")


def make_scoped_home(case_dir: Path, auth_support: Path | None) -> Path:
    phome = case_dir / "process-home"
    phome.mkdir(parents=True, exist_ok=True)
    if auth_support is not None:
        bridge = phome / "Library/Application Support/kiro-cli"
        bridge.parent.mkdir(parents=True, exist_ok=True)
        bridge.symlink_to(auth_support)
    return phome


def allowlisted_env(phome: Path, khome: Path, runtime_dir: Path, tmp_dir: Path, dump_dir: Path | None = None) -> dict:
    tmp_dir.mkdir(parents=True, exist_ok=True)
    env = {
        "HOME": str(phome),
        "KIRO_HOME": str(khome),
        "KIRO_RUNTIME_DIR": str(runtime_dir),
        "KIRO_NO_AUTO_UPDATE": "1",
        "KIRO_LOG_LEVEL": "debug",
        "PATH": "/usr/bin:/bin:/usr/sbin:/sbin",
        "TMPDIR": str(tmp_dir),
        "TERM": "xterm-256color",
    }
    for k in ("USER", "LOGNAME"):
        if k in os.environ:
            env[k] = os.environ[k]
    if dump_dir is not None:
        dump_dir.mkdir(parents=True, exist_ok=True)
        env["KIRO_DUMP_CONFIGURATION"] = "1"
        env["KIRO_DUMP_CONFIGURATION_DIR"] = str(dump_dir)
    return env


def disable_updates(khome: Path):
    (khome / "settings").mkdir(parents=True, exist_ok=True)
    (khome / "settings/cli.json").write_text(json.dumps({"app.disableAutoupdates": True}) + "\n")
