"""Check the signed worker's LAN access in an isolated user LaunchAgent."""

import os
from pathlib import Path
import plistlib
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import uuid


class ConnectionFailed(RuntimeError):
    """A completed probe did not establish a TCP connection."""


IDENTIFIER = "com.brianduff.nativelink"
RULES = Path("/Library/Preferences/com.apple.networkextension.plist")


def verify_grant(path=RULES):
    """Read the saved NEPathRules, rather than trusting a clicked Allow."""
    with path.open("rb") as source:
        preferences = plistlib.load(source)
    rules = []

    def collect(value):
        if isinstance(value, dict):
            if "SigningIdentifier" in value and "DenyAll" in value:
                rules.append(value)
            for child in value.values():
                collect(child)
        elif isinstance(value, list):
            for child in value:
                collect(child)

    collect(preferences)
    if any(rule.get("SigningIdentifier") == IDENTIFIER and rule.get("DenyAll") is False
           for rule in rules):
        return
    identifiers = sorted({str(rule.get("SigningIdentifier")) for rule in rules})
    raise RuntimeError(
        f"No enabled NEPathRule for exactly {IDENTIFIER}; stored identifiers: {identifiers}. "
        "Remove stale 'nativelink' rows in System Settings → Privacy & Security → Local Network "
        "and rerun grant-local-network with the rebuilt signed release.")


def binary_identity(binary):
    result = subprocess.run(["/usr/bin/codesign", "-d", "--verbose=4", str(binary)],
                            text=True, capture_output=True)
    require(result)
    identifier = re.search(r"^Identifier=(.+)$", result.stderr, re.MULTILINE)
    if not identifier:
        raise RuntimeError(f"Cannot determine signing identifier for {binary}")
    uuids = require(subprocess.run(["/usr/bin/xcrun", "dwarfdump", "--uuid", str(binary)],
                                   text=True, capture_output=True))
    values = set(re.findall(r"UUID: ([0-9A-Fa-f-]{36})", uuids))
    if not values:
        raise RuntimeError(f"Cannot determine LC_UUID for {binary}")
    return identifier[1], {value.upper() for value in values}


def verify_unique_identity(binary):
    identifier, uuids = binary_identity(binary)
    if identifier != IDENTIFIER:
        raise RuntimeError(f"Expected {IDENTIFIER}, found {identifier} on {binary}")
    # Scan mounted filesystems, including unindexed build and release directories.
    # Incomplete discovery must fail closed: a hidden collision can mis-key Allow.
    result = subprocess.run(["/usr/bin/find", "/", "-name", "nativelink", "-type", "f", "-print0"],
                            capture_output=True)
    if result.returncode:
        raise RuntimeError("Cannot inspect every nativelink binary on this host; grant not attempted. "
                           "Make the host inventory readable and rerun as the worker login user: "
                           + result.stderr.decode(errors="replace"))
    for name in result.stdout.split(b"\0"):
        if not name:
            continue
        other = Path(os.fsdecode(name)).resolve()
        if other == binary.resolve():
            continue
        with other.open("rb") as source:
            magic = source.read(4)
        if magic not in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xca\xfe\xba\xbe",
                         b"\xbe\xba\xfe\xca", b"\xca\xfe\xba\xbf", b"\xbf\xba\xfe\xca"):
            continue
        other_identifier, other_uuids = binary_identity(other)
        if uuids & other_uuids and other_identifier != identifier:
            raise RuntimeError(f"LC_UUID collision: {binary} ({identifier}) and {other} "
                               f"({other_identifier}). Rebuild the signed release with a unique "
                               "LC_UUID before granting Local Network access.")


def launchctl(*args):
    return subprocess.run(["/bin/launchctl", *args], text=True, capture_output=True)


def require(result):
    if result.returncode:
        raise RuntimeError(f"{' '.join(result.args)}: {result.stderr.strip()}")
    return result.stdout


def cleanup(target, directory):
    """Wait for this exact job to unload before removing its private files."""
    result = launchctl("bootout", target)
    for _ in range(40):
        status = launchctl("print", target)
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
            exited = re.search(r"^\s*last exit code = (\d+)(?::\s*\w+)?\s*$", status, re.MULTILINE)
            if exited:
                stdout = output.read_text() if output.exists() else ""
                stderr = errors.read_text() if errors.exists() else ""
                if int(exited[1]) != 0 or stdout.strip() != f"NATIVELINK_TCP_OK {endpoint}":
                    raise ConnectionFailed(f"Signed worker could not connect to {endpoint}: "
                                           f"exit={exited[1]} {stderr.strip()} {stdout.strip()}")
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
        verify_unique_identity(Path(binary).resolve())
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
