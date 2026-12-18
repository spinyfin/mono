"""Conservative release classification: only known configuration inputs avoid a build."""

import sys

PREFIX = "tools/remote-execution/nativelink/"
CONFIG_INPUTS = {
    PREFIX + name for name in (
        "release/hosts.json", "release/managed_files.py", "release/log_service.py",
        "release/log_writer.py", "com.brianduff.nativelink.plist",
        "worker-macos.json5", "headcrash-worker/worker.json5", "action-env.sh",
    )
}
RELEASE_INPUTS = {
    "tools/remote-execution/grafana/alerting/nativelink-hub.yaml",
    "tools/boss/installer/sign-boss-app.sh", "tools/boss/installer/sign-standalone-tool.sh",
    ".buildkite/steps/boss-signing-env.sh", ".buildkite/steps/nativelink-release.sh",
    ".buildkite/pipeline-nativelink-release.yml",
    ".buildkite/pipeline-nativelink-config-release.yml", ".buildkite/pipeline.yml",
}


def never_ships(path):
    """Tests and NativeLink docs are not part of any release payload."""
    return path.startswith("tools/remote-execution/tests/") or (
        path.startswith(PREFIX) and path.endswith(".md"))


def select(paths):
    relevant = {p for p in paths if p.startswith((PREFIX, "tools/remote-execution/tests/"))
                or p in RELEASE_INPUTS}
    if not relevant:
        return "none"
    # Non-shipping files may accompany config inputs; alone they stay binary.
    shipped = {p for p in relevant if not never_ships(p)}
    return "config" if shipped and shipped <= CONFIG_INPUTS else "binary"


if __name__ == "__main__":
    print(select(sys.stdin.read().splitlines()))
