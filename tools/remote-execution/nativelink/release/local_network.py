"""Check the signed worker's LAN access in an isolated user LaunchAgent."""

import json
import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import socket
import stat
import subprocess
import tempfile
import time
import uuid

import macho_uuid


class ConnectionFailed(RuntimeError):
    """A completed probe did not establish a TCP connection."""


IDENTIFIER = "com.brianduff.nativelink"
RULES = Path("/Library/Preferences/com.apple.networkextension.plist")


def verify_grant(path=RULES):
    """Read the saved NEPathRules, rather than trusting a clicked Allow."""
    with path.open("rb") as source:
        preferences = plistlib.load(source)
    if (not isinstance(preferences, dict)
            or preferences.get("$archiver") != "NSKeyedArchiver"
            or not isinstance(preferences.get("$objects"), list)
            or not isinstance(preferences.get("$top"), dict)):
        raise RuntimeError(
            f"Unrecognised networkextension rules file at {path}: expected an NSKeyedArchiver plist.")
    objects = preferences["$objects"]

    def resolve(value):
        if isinstance(value, plistlib.UID):
            if 0 <= value.data < len(objects):
                return objects[value.data]
            raise RuntimeError(f"Invalid NSKeyedArchiver UID {value.data} in {path}")
        return value

    rules = []
    for item in objects:
        if isinstance(item, dict) and "SigningIdentifier" in item and "DenyAll" in item:
            rules.append((resolve(item["SigningIdentifier"]), resolve(item["DenyAll"])))

    if any(identifier == IDENTIFIER and denied is False for identifier, denied in rules):
        return
    identifiers = sorted({str(identifier) for identifier, _ in rules if identifier not in (None, "$null")})
    raise RuntimeError(
        f"No enabled NEPathRule for exactly {IDENTIFIER}; stored identifiers: {identifiers}. "
        "Remove stale 'nativelink' rows in System Settings → Privacy & Security → Local Network "
        "and rerun grant-local-network with the rebuilt signed release.")


PRUNED_HOME_DIRS = frozenset({
    "Library",
    "Desktop",
    "Documents",
    "Downloads",
    "Movies",
    "Music",
    "Pictures",
    ".Trash",
})


def default_scan_roots(binary, home):
    worker = home / "nativelink"
    roots = [
        binary.resolve().parent,
        home / "nativelink",
        home,
        Path("/usr/local"),
        Path("/opt/homebrew"),
        Path("/Applications"),
        Path("/private/tmp"),
        Path("/private/var/tmp"),
        # CI stores this output base on an external volume via a directory link.
        Path("/private/var/tmp/bazel_darwin_ci_output_base"),
        # Release locations recorded below may sit outside the roots above.
        worker / "releases",
        worker / "release-snapshots",
        worker / "network-comparison",
        home / "nativelink-src/bazel-bin/nativelink",
    ]
    state_path = worker / "release-state.json"
    if state_path.exists():
        state = json.loads(state_path.read_text())
        records = [state.get("previous") or {}, *state.get("owned_snapshots", [])]
        roots.extend(Path(record["directory"]) for record in records if record.get("directory"))
        rollback = state.get("bootstrap_rollback") or {}
        if rollback.get("snapshot"):
            roots.append(Path(rollback["snapshot"]))
    roots.extend((home / ".cache/nativelink-release").glob("*/*/bazel-bin/nativelink"))
    resolved = []
    seen = set()
    for root in roots:
        if not root.exists():
            continue
        real = root.resolve()
        if real not in seen:
            seen.add(real)
            resolved.append(real)
    return resolved


def binary_identity(binary, *, require_signature=True):
    result = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", str(binary)],
                            text=True, capture_output=True)
    if result.returncode:
        if require_signature:
            require(result)
        identifier_value = None
    else:
        identifier = re.search(r"^Identifier=(.+)$", result.stderr, re.MULTILINE)
        if not identifier:
            if require_signature:
                raise RuntimeError(f"Cannot determine signing identifier for {binary}")
            identifier_value = None
        else:
            identifier_value = identifier[1]
    values = macho_uuid.require_uuid(binary)
    return identifier_value, set(values)


def _is_under(path, ancestors):
    try:
        resolved = Path(path).resolve()
    except OSError:
        resolved = Path(path)
    return any(resolved == ancestor or ancestor in resolved.parents for ancestor in ancestors)


def verify_unique_identity(binary, *, home=None, scan_roots=None):
    binary = Path(binary).resolve()
    home = (Path(home) if home is not None else Path.home()).resolve()
    identifier, uuids = binary_identity(binary)
    if identifier != IDENTIFIER:
        raise RuntimeError(f"Expected {IDENTIFIER}, found {identifier} on {binary}")
    # Scan worker, home, build, and release roots while pruning macOS TCC-protected
    # user directories and skipping other users' unreadable directories outside the
    # worker and candidate trees. Unexpected read errors still fail closed.
    roots = ([Path(root).resolve() for root in scan_roots]
             if scan_roots is not None else default_scan_roots(binary, home))
    strict_roots = [root.resolve() for root in (binary.parent, home / "nativelink") if root.exists()]
    visited_dirs = set()
    candidates = []

    def on_walk_error(err):
        failed_path = err.filename or ""
        if isinstance(err, FileNotFoundError):
            return
        if isinstance(err, PermissionError) and not _is_under(failed_path, strict_roots):
            try:
                if os.lstat(failed_path).st_uid != os.geteuid():
                    return
            except OSError:
                pass
        raise RuntimeError(
            f"Cannot inspect {failed_path} while scanning for nativelink binaries; "
            f"grant not attempted: {err}")

    # Physical Bazel outputs/caches, cube trees, and VCS internals are scanned:
    # their names cannot prove that a nativelink copy was never executed.
    # Entry types are read without following links, so symlink forests require
    # no target stats. Directory links are not traversed; roots are resolved,
    # including the default CI output-base link to external storage.
    # Entries named nativelink are always inspected, including file links.
    pending = [str(root) for root in reversed(roots)]
    home_path = str(home)
    while pending:
        current = pending.pop()
        try:
            info = os.lstat(current)
            key = (info.st_dev, info.st_ino)
            if stat.S_ISREG(info.st_mode):
                # An explicit file root; entries below directories are filtered by name.
                candidates.append(Path(current))
                continue
            if key in visited_dirs or not stat.S_ISDIR(info.st_mode):
                continue
            visited_dirs.add(key)
            with os.scandir(current) as entries:
                for entry in entries:
                    if entry.name == "nativelink":
                        candidates.append(Path(entry.path))
                    try:
                        is_directory = entry.is_dir(follow_symlinks=False)
                    except OSError as err:
                        on_walk_error(err)
                        continue
                    if is_directory:
                        if current == home_path and entry.name in PRUNED_HOME_DIRS:
                            continue
                        pending.append(entry.path)
        except OSError as err:
            on_walk_error(err)

    seen_files = set()
    for path in candidates:
        try:
            other = path.resolve()
            if other == binary or other in seen_files or not other.is_file():
                continue
            seen_files.add(other)
            try:
                macho_uuid.read_uuids(other)
            except ValueError as error:
                if str(error).startswith("not a Mach-O"):
                    continue
                raise
        except FileNotFoundError:
            continue
        except OSError as err:
            raise RuntimeError(
                f"Cannot inspect {path} while scanning for nativelink binaries; "
                f"grant not attempted: {err}") from err
        other_identifier, other_uuids = binary_identity(other, require_signature=False)
        if uuids & other_uuids and other_identifier != identifier:
            other_label = other_identifier or "unsigned"
            raise RuntimeError(f"LC_UUID collision: {binary} ({identifier}) and {other} "
                               f"({other_label}). Rebuild the signed release with a unique "
                               "LC_UUID before granting Local Network access.")


def launchctl(*args):
    return subprocess.run(["/bin/launchctl", *args], text=True, capture_output=True)


def require(result):
    if result.returncode:
        raise RuntimeError(f"{' '.join(result.args)}: {result.stderr.strip()}")
    return result.stdout


def cleanup(target, directory, *, runner=None):
    """Wait for this exact job to unload before removing its private files."""
    runner = runner or launchctl
    result = runner("bootout", target)
    for _ in range(40):
        status = runner("print", target)
        if status.returncode == 113:  # launchd's specific service-not-found result
            shutil.rmtree(directory)
            return
        require(status)
        if result.returncode not in (0, 3, 36, 113):
            require(result)
        time.sleep(0.25)
    raise RuntimeError(f"Temporary probe {target} did not unload; files retained at {directory}")


def probe(binary, home, endpoint):
    binary, home = Path(binary).resolve(), Path(home).resolve()
    if os.getuid() == 0 or os.geteuid() == 0:
        raise RuntimeError("Run the Local Network probe as the worker login user, never root")
    domain = f"gui/{os.getuid()}"
    require(launchctl("print", domain))
    directory = Path(tempfile.mkdtemp(prefix="local-network-", dir=home / "nativelink"))
    label = "com.brianduff.nativelink.network-check." + uuid.uuid4().hex
    target = f"{domain}/{label}"
    output = directory / "stdout"
    errors = directory / "stderr"
    plist = directory / "probe.plist"
    job = {
        "Label": label,
        "ProgramArguments": [str(binary), "--tcp-probe", endpoint],
        "RunAtLoad": True,
        "ProcessType": "Interactive",
        "WorkingDirectory": str(home / "nativelink"),
        "EnvironmentVariables": {"HOME": str(home)},
        "StandardOutPath": str(output),
        "StandardErrorPath": str(errors),
    }
    try:
        plist.write_bytes(plistlib.dumps(job))
        require(launchctl("bootstrap", domain, str(plist)))
        for _ in range(160):
            status = require(launchctl("print", target))
            exited = re.search(r"^\s*last exit code = (\d+)[^\n]*", status, re.MULTILINE)
            if exited:
                code = int(exited[1])
                stdout = output.read_text() if output.exists() else ""
                stderr = errors.read_text() if errors.exists() else ""
                if code not in (0, 1):
                    reason = exited[0].strip().removeprefix("last exit code = ")
                    raise RuntimeError(
                        f"Temporary LaunchAgent {target} failed to launch or run probe: "
                        f"exit={reason} {stderr.strip()} {stdout.strip()}")
                if code != 0 or stdout.strip() != f"NATIVELINK_TCP_OK {endpoint}":
                    raise ConnectionFailed(f"Signed worker could not connect to {endpoint}: "
                                           f"exit={code} {stderr.strip()} {stdout.strip()}")
                return
            time.sleep(0.25)
        stderr = errors.read_text() if errors.exists() else ""
        raise ConnectionFailed(f"Signed worker TCP check timed out for {endpoint}: {stderr.strip()}")
    finally:
        previous = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM, signal.SIGHUP})
        try:
            cleanup(target, directory)
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, previous)


def check(binary, host, grant=False):
    # Resolve on the target Mac, then pass one numeric LAN endpoint so the
    # signed process retries long enough for nehelper to resolve its live pid.
    address = socket.getaddrinfo(host["hub_host"], 50051, socket.AF_INET, socket.SOCK_STREAM)[0][4][0]
    endpoint = f"{address}:50051"
    home = Path(host["home"])
    if grant:
        verify_unique_identity(Path(binary).resolve(), home=home)
        print(f"Click Allow on {host['name']}'s screen when macOS asks whether nativelink "
              "may access the Local Network. Keep this terminal open.", flush=True)
        try:
            probe(binary, home, endpoint)
        except ConnectionFailed as error:
            print(f"Initial connection attempt: {error}", flush=True)
            input("After clicking Allow (or enabling nativelink in System Settings > Privacy & "
                  "Security > Local Network), press Enter to verify: ")
        else:
            print(f"Initial connection worked on {host['name']}; verifying a fresh LaunchAgent.", flush=True)
        verify_grant()
    probe(binary, home, endpoint)
    if grant:
        verify_grant()
    print(f"Signed nativelink on {host['name']} connected to {host['hub_host']}:50051 "
          f"({endpoint}) in gui/{os.getuid()}.", flush=True)
