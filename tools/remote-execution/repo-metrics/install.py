#!/usr/bin/env python3
"""Install the collector for the current user; activation is a separate step."""

import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent
TARGET = "//tools/remote-execution/repo-metrics:scc_linux_amd64_bin"
UNITS = (
    "repo-metrics.service",
    "repo-metrics-collect.service",
    "repo-metrics-collect.timer",
    "repo-metrics-prometheus.service",
)
SCRIPTS = ("repo_metrics.py", "count.py")


def replace_file(source, destination, mode):
    """Replace via rename, including when the old binary is still running."""
    fd, temporary = tempfile.mkstemp(prefix=".install-", dir=destination.parent)
    try:
        with os.fdopen(fd, "wb") as output, source.open("rb") as contents:
            shutil.copyfileobj(contents, output)
            os.fchmod(output.fileno(), mode)
        os.replace(temporary, destination)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def install(home):
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise ValueError("The pinned scc binary supports Linux x86_64 hosts only")

    directory = home / "repo-metrics"
    directory.mkdir(mode=0o700, exist_ok=True)
    directory.chmod(0o700)
    (directory / "keys").mkdir(mode=0o700, exist_ok=True)
    (directory / "keys").chmod(0o700)

    example = HERE / "repos.example.json"
    config_path = directory / "repos.json"
    if not config_path.exists():
        replace_file(example, config_path, 0o600)

    sys.path.insert(0, str(HERE))
    import repo_metrics
    config = repo_metrics.load_config(config_path)
    repo_metrics.require_deploy_keys(config, for_install=True)

    repo = HERE.parents[2]
    subprocess.run(
        ["bazel", "build", "--remote_download_outputs=toplevel", TARGET],
        cwd=repo, check=True,
    )
    bazel_bin = subprocess.run(
        ["bazel", "info", "bazel-bin"], cwd=repo, check=True, capture_output=True, text=True,
    ).stdout.strip()
    scc = Path(bazel_bin) / "tools/remote-execution/repo-metrics/scc"
    if not scc.is_file():
        raise ValueError(f"Bazel did not materialize the pinned scc binary: {scc}")

    for name in SCRIPTS:
        replace_file(HERE / name, directory / name, 0o755)
    replace_file(scc, directory / "scc", 0o755)
    replace_file(HERE / "github_known_hosts", directory / "github_known_hosts", 0o644)
    replace_file(HERE / "prometheus.yml", directory / "prometheus.yml", 0o644)
    units = home / ".config/systemd/user"
    units.mkdir(parents=True, exist_ok=True)
    for name in UNITS:
        replace_file(HERE / name, units / name, 0o644)
    print("Installed collector, scc, Prometheus config and user units. To activate as this user:")
    print("  systemctl --user daemon-reload")
    print("  systemctl --user enable --now repo-metrics.service repo-metrics-prometheus.service repo-metrics-collect.timer")
    print("  systemctl --user start repo-metrics-collect.service")
    print("See README.md for backfill, Grafana datasource, and helper reinstall.")


if __name__ == "__main__":
    try:
        install(Path.home())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from error
