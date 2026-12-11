"""Versioned, checksummed NativeLink release bundles and strict extraction."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import tarfile
import tempfile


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


def pack(repo, binaries, output, version, platform):
    from config import inventory, render, render_cas_server

    source = repo / "tools/remote-execution/nativelink"
    fleet = inventory(source / "release/hosts.json")
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as temp:
        root = Path(temp)
        for name in ("nativelink", "release-probe"):
            shutil.copy2(binaries / name, root / name)
        if platform == "linux-x86_64":
            # The hub is a separate artifact, installed by the owner during a
            # maintenance window. The worker controller never installs it.
            (root / "hub").mkdir()
            shutil.copy2(binaries / "hub/nativelink", root / "hub/nativelink")
            for name in ("hub.json5", "worker-slots-exporter.py"):
                shutil.copy2(source / name, root / "hub" / name)
        # Preserve the pinned upstream's license with the binary.
        shutil.copy2(binaries / "LICENSE", root / "LICENSE")
        for path in (source / "release").glob("*.py"):
            (root / "runtime").mkdir(exist_ok=True)
            shutil.copy2(path, root / "runtime" / path.name)
        shutil.copy2(source / "release/hosts.json", root / "hosts.json")
        (root / "signer").mkdir()
        for name in ("sign-boss-app.sh", "sign-standalone-tool.sh"):
            shutil.copy2(repo / "tools/boss/installer" / name, root / "signer" / name)
        for role in fleet.get("cas_servers", []):
            host = next(h for h in fleet["hosts"] if h["name"] == role["host"])
            if host["platform"] == platform:
                # CAS roles use the hub-patched binary above; only the
                # rendered config and unit live in the role's directory.
                directory = root / "cas" / host["name"]
                directory.mkdir(parents=True)
                for name, data in render_cas_server(role, source).items():
                    (directory / name).write_bytes(data)
        for host in fleet["hosts"]:
            if host["platform"] == platform:
                directory = root / "hosts" / host["name"]
                directory.mkdir(parents=True)
                for name, data in render(host, source).items():
                    (directory / name).write_bytes(data)
        files = {str(p.relative_to(root)): digest(p) for p in sorted(root.rglob("*")) if p.is_file()}
        (root / "manifest.json").write_text(json.dumps({
            "version": version, "platform": platform, "files": files,
        }, indent=2) + "\n")
        verify(root)
        archive = output / f"{platform}.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            for path in sorted(root.rglob("*")):
                if path.is_file():
                    tar.add(path, arcname=str(path.relative_to(root)), recursive=False)
        archive.with_suffix(".gz.sha256").write_text(f"{digest(archive)}  {archive.name}\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    create = commands.add_parser("pack")
    for flag in ("repo", "binaries", "output"):
        create.add_argument(f"--{flag}", required=True, type=Path)
    create.add_argument("--version", required=True)
    create.add_argument("--platform", required=True)
    extract = commands.add_parser("unpack")
    extract.add_argument("archive", type=Path)
    extract.add_argument("checksum")
    extract.add_argument("destination", type=Path)
    args = vars(parser.parse_args())
    command = args.pop("command")
    (pack if command == "pack" else unpack)(**args)
