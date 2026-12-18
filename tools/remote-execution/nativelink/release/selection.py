"""Conservative release classification: only known configuration inputs avoid a build."""

import json
import subprocess
import sys

PREFIX = "tools/remote-execution/nativelink/"
INVENTORY = PREFIX + "release/hosts.json"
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
    "tools/boss/installer/signing-keychain.sh",
    ".buildkite/steps/boss-signing-env.sh", ".buildkite/steps/nativelink-release.sh",
    ".buildkite/pipeline-nativelink-release.yml",
    ".buildkite/pipeline-nativelink-config-release.yml", ".buildkite/pipeline.yml",
}


def never_ships(path):
    """Tests and NativeLink docs are not part of any release payload."""
    return path.startswith("tools/remote-execution/tests/") or (
        path.startswith(PREFIX) and path.endswith(".md"))


def hub_inventory(text):
    """The part of hosts.json that is rendered into the hub's hub.env."""
    value = json.loads(text)
    return sorted(h["name"] for h in value["hosts"]), value.get("ephemeral_hosts", [])


def select(paths, inventories=None):
    relevant = {p for p in paths if p.startswith((PREFIX, "tools/remote-execution/tests/"))
                or p in RELEASE_INPUTS}
    if not relevant:
        return "none"
    # Non-shipping files may accompany config inputs; alone they stay binary.
    shipped = {p for p in relevant if not never_ships(p)}
    if not shipped or not shipped <= CONFIG_INPUTS:
        return "binary"
    # Only the binary pipeline offers a hub rollout.
    if inventories and hub_inventory(inventories[0]) != hub_inventory(inventories[1]):
        return "binary"
    return "config"


if __name__ == "__main__":
    changed = sys.stdin.read().splitlines()
    inventories = None
    if INVENTORY in changed:
        inventories = [
            subprocess.run(["git", "-C", sys.argv[1], "show", f"{rev}:{INVENTORY}"],
                           check=True, capture_output=True, text=True).stdout
            for rev in ("HEAD^", "HEAD")
        ]
    print(select(changed, inventories))
