#!/usr/bin/env python3
"""Install the exporters for the current user; activation is a separate step."""

import os
from pathlib import Path
import platform
import shutil
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
TARGET = "//tools/remote-execution/buildkite-metrics:collector"
UNITS = ("buildkite-builds-exporter.service", "buildkite-agent-metrics.service")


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
    directory = home / "buildkite-metrics"
    # Do not open, create, rewrite or print credentials. Check before fetching
    # anything or changing the installation, including on an existing host.
    for name in ("api-token", "agent-metrics.env"):
        secret = directory / name
        if not secret.is_file() or not secret.stat().st_size or not os.access(secret, os.R_OK):
            raise ValueError(f"Required nonempty, readable secret file missing: {secret}; see README.md")
    if platform.system() != "Linux" or platform.machine() != "x86_64":
        raise ValueError("The pinned collector supports Linux x86_64 hosts only")

    repo = HERE.parents[2]
    subprocess.run(
        ["bazel", "build", "--remote_download_outputs=toplevel", TARGET],
        cwd=repo, check=True,
    )
    bazel_bin = subprocess.run(
        ["bazel", "info", "bazel-bin"], cwd=repo, check=True, capture_output=True, text=True,
    ).stdout.strip()
    collector = Path(bazel_bin) / "tools/remote-execution/buildkite-metrics/buildkite-agent-metrics"
    if not collector.is_file():
        raise ValueError(f"Bazel did not materialize the pinned collector: {collector}")

    directory.chmod(0o700)
    for name in ("buildkite-builds-exporter.py", "make-dashboard.py"):
        replace_file(HERE / name, directory / name, 0o755)
    replace_file(collector, directory / "buildkite-agent-metrics", 0o755)
    units = home / ".config/systemd/user"
    units.mkdir(parents=True, exist_ok=True)
    for name in UNITS:
        replace_file(HERE / name, units / name, 0o644)
    print("Installed exporters and user units. To activate as this user:")
    print("  systemctl --user daemon-reload")
    print("  systemctl --user enable " + " ".join(UNITS))
    print("  systemctl --user restart " + " ".join(UNITS))


if __name__ == "__main__":
    try:
        install(Path.home())
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        raise SystemExit(str(error)) from error
