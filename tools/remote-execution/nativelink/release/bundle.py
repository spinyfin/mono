"""Versioned, checksummed NativeLink release bundles and strict extraction."""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import tarfile
import tempfile
import time


def digest(path):
    with Path(path).open("rb") as stream:
        value = hashlib.sha256()
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            value.update(chunk)
        return value.hexdigest()


def verify(root):
    manifest = json.loads((root / "manifest.json").read_text())
    if not re.fullmatch(r"[0-9]+-[a-f0-9]{40}", manifest["version"]):
        raise ValueError("Invalid release version")
    expected = manifest["files"]
    actual = {str(p.relative_to(root)) for p in root.rglob("*") if p.is_file()}
    if actual != set(expected) | {"manifest.json"}:
        raise ValueError("Unexpected or missing release files")
    for name, checksum in expected.items():
        path = root / name
        if path.is_symlink() or not path.resolve().is_relative_to(root.resolve()):
            raise ValueError(f"Unsafe release path: {name}")
        if digest(path) != checksum:
            raise ValueError(f"Checksum mismatch: {name}")
    return manifest


def unpack(archive, checksum, destination):
    if digest(archive) != checksum:
        raise ValueError("Archive checksum mismatch")
    destination.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        root = Path(temp)
        with tarfile.open(archive) as tar:
            members = tar.getmembers()
            names = set()
            for member in members:
                path = root / member.name
                if (member.name in names or not member.isfile()
                        or not path.resolve().is_relative_to(root.resolve())
                        or Path(member.name).is_absolute()):
                    raise ValueError(f"Unsafe archive member: {member.name}")
                names.add(member.name)
            # Only regular files with validated paths; no links or devices.
            for member in members:
                path = root / member.name
                path.parent.mkdir(parents=True, exist_ok=True)
                with tar.extractfile(member) as src, path.open("wb") as dst:
                    shutil.copyfileobj(src, dst)
                path.chmod(member.mode & 0o755)
        verify(root)
        if destination.exists():
            verify(destination)
            if destination.is_symlink() or (destination / "manifest.json").read_bytes() != (root / "manifest.json").read_bytes():
                raise ValueError(f"Refusing to overwrite different release {destination}")
            return
        root.rename(destination)


def pack(repo, binaries, output, version, platform, mode="binary"):
    from config import hub_config, inventory, render, render_hub_env

    source = repo / "tools/remote-execution/nativelink"
    fleet = inventory(source / "release/hosts.json")
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as temp:
        root = Path(temp)
        if mode == "binary":
            for name in ("nativelink", "release-probe"):
                shutil.copy2(binaries / name, root / name)
            if platform == "linux-x86_64":
                # The hub is deployed by its own gated release step, independent of
                # the worker rollout. Keep its binary, config, rendered hub.env,
                # exporter, and Grafana alert rules in the checksummed bundle.
                hub_json5_text = (source / "hub.json5").read_text()
                hub_cfg = hub_config(
                    source / "release/hub.json", hub_json5_text=hub_json5_text, fleet=fleet
                )
                (root / "hub").mkdir()
                shutil.copy2(binaries / "hub/nativelink", root / "hub/nativelink")
                for name in ("hub.json5", "worker-slots-exporter.py", "worker_identity.py",
                             "hub-health.sh", "hub-textfile-metrics.sh"):
                    shutil.copy2(source / name, root / "hub" / name)
                (root / "hub/hub.env").write_bytes(
                    render_hub_env(hub_cfg, hub_json5_text=hub_json5_text, fleet=fleet)
                )
                alerts_src = repo / "tools/remote-execution/grafana/alerting/nativelink-hub.yaml"
                shutil.copy2(alerts_src, root / "hub/nativelink-hub-alerts.yaml")
                shutil.copy2(source / "release/hub.json", root / "hub.json")
            # Preserve the pinned upstream's license with the binary.
            shutil.copy2(binaries / "LICENSE", root / "LICENSE")
        for path in (source / "release").glob("*.py"):
            (root / "runtime").mkdir(exist_ok=True)
            shutil.copy2(path, root / "runtime" / path.name)
        # runtime/install.py imports worker_identity from its own directory;
        # the hub copy under hub/ is a separate deploy artifact.
        shutil.copy2(source / "worker_identity.py", root / "runtime" / "worker_identity.py")
        shutil.copy2(source / "release/hosts.json", root / "hosts.json")
        (root / "signer").mkdir()
        for name in ("sign-boss-app.sh", "sign-standalone-tool.sh", "signing-keychain.sh"):
            shutil.copy2(repo / "tools/boss/installer" / name, root / "signer" / name)
        for host in fleet["hosts"]:
            if host["platform"] == platform:
                directory = root / "hosts" / host["name"]
                directory.mkdir(parents=True)
                for name, data in render(host, source).items():
                    (directory / name).write_bytes(data)
        files = {str(p.relative_to(root)): digest(p) for p in sorted(root.rglob("*")) if p.is_file()}
        (root / "manifest.json").write_text(json.dumps({
            "version": version, "platform": platform, "files": files, "mode": mode,
        }, indent=2) + "\n")
        verify(root)
        archive = output / f"{platform}.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            for path in sorted(root.rglob("*")):
                if path.is_file():
                    tar.add(path, arcname=str(path.relative_to(root)), recursive=False)
        archive.with_suffix(".gz.sha256").write_text(f"{digest(archive)}  {archive.name}\n")


_MAX_LATEST_HISTORY = 500


def _merge_latest_history(existing, build_number, recorded_at):
    """Return sorted history of {build_number, recorded_at} entries without resetting old timestamps."""
    by_build = {}
    raw_history = existing.get("history") if isinstance(existing.get("history"), list) else []
    for entry in raw_history:
        if not isinstance(entry, dict):
            continue
        try:
            b = int(entry.get("build_number") or 0)
            t = int(entry.get("recorded_at") or 0)
        except (TypeError, ValueError):
            continue
        if b > 0 and t > 0:
            by_build[b] = min(by_build[b], t) if b in by_build else t
    existing_build = int(existing.get("build_number") or 0)
    existing_ts = int(existing.get("recorded_at") or 0)
    if existing_build > 0 and existing_ts > 0:
        by_build[existing_build] = (
            min(by_build[existing_build], existing_ts) if existing_build in by_build else existing_ts
        )
    if build_number > 0 and recorded_at > 0 and build_number not in by_build:
        by_build[build_number] = recorded_at
    ordered = [
        {"build_number": b, "recorded_at": by_build[b]}
        for b in sorted(by_build)
    ]
    if len(ordered) > _MAX_LATEST_HISTORY:
        # Preserve the earliest recorded entry so long-behind drift age is never lost.
        ordered = [ordered[0], *ordered[-(_MAX_LATEST_HISTORY - 1):]]
    return ordered


def record_latest(install_dir, kind, version, binary_version="", binary_sha256="",
                  source="", now=None):
    """Monotonically record the latest built or approved release metadata for drift alerting."""
    if kind not in ("built", "approved"):
        raise ValueError(f"Invalid release-latest kind: {kind!r}")
    match = re.fullmatch(r"([0-9]+)-([a-f0-9]{40})", str(version))
    if not match:
        raise ValueError(f"Invalid release version: {version!r}")
    build_number, commit = int(match.group(1)), match.group(2)
    root = Path(install_dir)
    root.mkdir(parents=True, exist_ok=True)
    path = root / f"release-latest-{kind}.json"
    with (root / f".release-latest-{kind}.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        existing = json.loads(path.read_text()) if path.exists() else {}
        existing_build = int(existing.get("build_number") or 0)
        ts = int(time.time() if now is None else now)
        if existing_build > build_number:
            return existing
        if existing_build == build_number and existing.get("version") == version:
            ts = int(existing.get("recorded_at") or ts)
        history = _merge_latest_history(existing, build_number, ts)
        payload = {
            "version": version,
            "build_number": build_number,
            "commit": commit,
            "recorded_at": ts,
            "history": history,
        }
        if binary_version:
            payload["binary_version"] = binary_version
        elif existing.get("binary_version") and existing.get("version") == version:
            payload["binary_version"] = existing["binary_version"]
        if binary_sha256:
            payload["binary_sha256"] = binary_sha256
        elif existing.get("binary_sha256") and existing.get("version") == version:
            payload["binary_sha256"] = existing["binary_sha256"]
        if source:
            payload["source"] = source
        data = (json.dumps(payload, indent=2) + "\n").encode()
        with tempfile.NamedTemporaryFile(dir=root, delete=False) as temp:
            temp.write(data)
            temp.flush()
            os.fsync(temp.fileno())
            tmp_name = temp.name
        os.chmod(tmp_name, 0o644)
        os.replace(tmp_name, path)
        return payload


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    create = commands.add_parser("pack")
    for flag in ("repo", "output"):
        create.add_argument(f"--{flag}", required=True, type=Path)
    create.add_argument("--binaries", type=Path)
    create.add_argument("--mode", choices=("binary", "config"), default="binary")
    create.add_argument("--version", required=True)
    create.add_argument("--platform", required=True)
    extract = commands.add_parser("unpack")
    extract.add_argument("archive", type=Path)
    extract.add_argument("checksum")
    extract.add_argument("destination", type=Path)
    rec = commands.add_parser("record-latest")
    rec.add_argument("--install-dir", required=True, type=Path)
    rec.add_argument("--kind", required=True, choices=("built", "approved"))
    rec.add_argument("--version", required=True)
    rec.add_argument("--binary-version", default="")
    rec.add_argument("--binary-sha256", default="")
    rec.add_argument("--source", default="")
    args = vars(parser.parse_args())
    command = args.pop("command")
    if command == "pack":
        pack(**args)
    elif command == "unpack":
        unpack(**args)
    else:
        payload = record_latest(**args)
        print(f"recorded latest {args['kind']} release: {payload['version']}", flush=True)
