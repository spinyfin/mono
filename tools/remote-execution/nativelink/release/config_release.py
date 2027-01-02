"""Prepare config transactions using a host's verified, already installed binaries.

The resulting release is self-contained for the existing recovery/retention path.
Only rendered files cross the deployment boundary; no binary is downloaded or
installed. File comparison uses the renderer's entire file set, not slot fields.
"""

import json
from pathlib import Path
import shutil
import tempfile

from bundle import digest, verify


def differing_files(installation, release_dir=None):
    files = (release_dir or installation.release) / "hosts" / installation.host["name"]
    return [
        candidate.name
        for candidate in sorted(files.iterdir())
        if not (installed := installation.installed_path(candidate.name)).is_file()
        or installed.is_symlink()
        or digest(installed) != digest(candidate)
    ]


def matches(installation, release_dir=None):
    return not differing_files(installation, release_dir)


def require_binary(installation, manifest):
    if manifest.get("mode") != "config":
        return
    binary = installation.root / "nativelink"
    if (installation.active_binary() != binary or binary.is_symlink()
            or digest(binary) != manifest["files"]["nativelink"]
            or installation.state.get("binary_version", installation.state.get("version"))
            != manifest["binary_version"]):
        raise RuntimeError("Installed binary changed since config release preparation")


def prepare(installation):
    payload = installation.release
    manifest = verify(payload)
    if manifest.get("mode") != "config" or "nativelink" in manifest["files"]:
        raise ValueError("Expected a config-only payload")
    state = installation.state
    if state.get("pending") or not state.get("release"):
        raise RuntimeError("Config rollout requires a completed managed binary release")
    baseline = Path(state["release"])
    if (baseline.parent != installation.root / "releases" or baseline.is_symlink()
            or baseline.resolve() != baseline):
        raise RuntimeError("Invalid installed release directory")
    previous = verify(baseline)
    if (previous["platform"] != manifest["platform"]
            or previous["version"] != state.get("version")):
        raise RuntimeError("Installed release state does not match its manifest")
    binary = installation.root / "nativelink"
    if (installation.active_binary() != binary or binary.is_symlink()
            or digest(binary) != previous["files"]["nativelink"]):
        raise RuntimeError("Installed binary differs from recorded release")
    installation.signature(binary)
    if matches(installation):
        shutil.rmtree(payload)
        return None
    destination = installation.root / "releases" / manifest["version"]
    with tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        staged = Path(temp) / "release"
        shutil.copytree(payload, staged)
        for name in ("nativelink", "release-probe", "LICENSE"):
            shutil.copy2(baseline / name, staged / name)
            manifest["files"][name] = previous["files"][name]
        manifest["binary_version"] = previous.get("binary_version", previous["version"])
        (staged / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        verify(staged)
        if destination.exists():
            if destination.is_symlink() or verify(destination) != manifest:
                raise RuntimeError("Refusing to replace a different prepared config release")
        else:
            staged.rename(destination)
    # The prepared release includes its own runtime and is now the retry and
    # rollback target. The transport can re-stage this small payload if needed.
    shutil.rmtree(payload)
    return destination
