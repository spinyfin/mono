"""Conservative release classification: only known configuration inputs avoid a build."""

import sys

PREFIX = "tools/remote-execution/nativelink/"
CONFIG_INPUTS = {
    PREFIX + name for name in (
        "release/hosts.json", "release/config.py", "release/managed_files.py", "release/log_service.py",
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


def select(paths):
    relevant = {p for p in paths if p.startswith((PREFIX, "tools/remote-execution/tests/"))
                or p in RELEASE_INPUTS}
    if not relevant:
        return "none"
    return "config" if relevant <= CONFIG_INPUTS else "binary"


if __name__ == "__main__":
    print(select(sys.stdin.read().splitlines()))
