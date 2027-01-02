"""Conservative release classification: only known configuration inputs avoid a build."""

import json
import re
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


def version_commit(version):
    if version == "imported":
        return None
    if not re.fullmatch(r"[0-9]+-[a-f0-9]{40}", version):
        raise ValueError(f"Invalid worker release version: {version!r}")
    return version.split("-", 1)[1]


def read_inventories(repo, base_rev, target_rev):
    return [
        subprocess.run(["git", "-C", str(repo), "show", f"{rev}:{INVENTORY}"],
                       check=True, capture_output=True, text=True).stdout
        for rev in (base_rev, target_rev)
    ]


def classify_range(repo, base_rev, target_rev):
    changed = subprocess.run(
        ["git", "-C", str(repo), "diff", "--name-only", "--no-renames", base_rev, target_rev],
        check=True, capture_output=True, text=True).stdout.splitlines()
    inventories = read_inventories(repo, base_rev, target_rev) if INVENTORY in changed else None
    return select(changed, inventories)


def require_no_unshipped_binary(repo, target_version, installed_binary_versions):
    target_commit = version_commit(target_version)
    checked = {}
    for host_name, binary_version in installed_binary_versions.items():
        base_commit = version_commit(binary_version)
        if base_commit is None:
            raise RuntimeError(
                f"Cannot verify config release against unmanaged host {host_name} "
                f"({binary_version}); run NATIVELINK_RELEASE=1"
            )
        if base_commit == target_commit:
            continue
        if base_commit not in checked:
            try:
                checked[base_commit] = classify_range(repo, base_commit, target_commit)
            except subprocess.CalledProcessError as error:
                detail = (error.stderr or error.stdout).strip()
                raise RuntimeError(
                    f"Cannot verify unshipped binary changes between {binary_version} and "
                    f"{target_version} on {host_name}: {detail or error}; run NATIVELINK_RELEASE=1"
                ) from error
        if checked[base_commit] == "binary":
            raise RuntimeError(
                f"Refusing config release {target_version}: unshipped binary change since "
                f"{host_name}'s installed binary {binary_version}; run NATIVELINK_RELEASE=1"
            )


if __name__ == "__main__":
    changed = sys.stdin.read().splitlines()
    inventories = read_inventories(sys.argv[1], "HEAD^", "HEAD") if INVENTORY in changed else None
    print(select(changed, inventories))
