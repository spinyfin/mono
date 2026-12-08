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


class DeveloperToolsDenied(RuntimeError):
    """tccd assessed this identity for Developer Tools and did not allow it."""


IDENTIFIER = "com.brianduff.nativelink"
RULES = Path("/Library/Preferences/com.apple.networkextension.plist")
DEVELOPER_TOOLS_SETTINGS = (
    "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_DevTools"
)
SUBJECT = re.compile(r"AUTHREQ_SUBJECT: msgID=([0-9.]+), subject=([^,\s]+)")
RESULT = re.compile(r"AUTHREQ_RESULT: msgID=([0-9.]+), authValue=(\d+)")
HANDLING = re.compile(
    r"Handling access request to kTCCServiceDeveloperTool, from Sub:\{([^}]+)\}"
    r".*?Auth Right: ([A-Za-z ]+)"
)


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
    roots = [
        binary.resolve().parent,
        home / "nativelink",
        home,
        Path("/usr/local"),
        Path("/opt/homebrew"),
        Path("/Applications"),
        Path("/private/tmp"),
        Path("/private/var/tmp"),
    ]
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
    uuids = require(subprocess.run(["/usr/bin/xcrun", "dwarfdump", "--uuid", str(binary)],
                                   text=True, capture_output=True))
    values = set(re.findall(r"UUID: ([0-9A-Fa-f-]{36})", uuids))
    if not values:
        raise RuntimeError(f"Cannot determine LC_UUID for {binary}")
    return identifier_value, {value.upper() for value in values}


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

    for root in roots:
        for dirpath, dirnames, filenames in os.walk(root, onerror=on_walk_error, followlinks=False):
            current = Path(dirpath)
            try:
                stat = os.lstat(current)
            except FileNotFoundError:
                dirnames[:] = []
                continue
            key = (stat.st_dev, stat.st_ino)
            if key in visited_dirs:
                dirnames[:] = []
                continue
            visited_dirs.add(key)
            if current == home:
                dirnames[:] = [name for name in dirnames if name not in PRUNED_HOME_DIRS]
            if "nativelink" in filenames:
                candidates.append(current / "nativelink")

    seen_files = set()
    for path in candidates:
        try:
            other = path.resolve()
            if other == binary or other in seen_files or not other.is_file():
                continue
            seen_files.add(other)
            with other.open("rb") as source:
                magic = source.read(4)
        except FileNotFoundError:
            continue
        except OSError as err:
            raise RuntimeError(
                f"Cannot inspect {path} while scanning for nativelink binaries; "
                f"grant not attempted: {err}") from err
        if magic not in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf", b"\xca\xfe\xba\xbe",
                         b"\xbe\xba\xfe\xca", b"\xca\xfe\xba\xbf", b"\xbf\xba\xfe\xca"):
            continue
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


def run_agent(binary, home, arguments, prefix, *, timeout_error):
    binary, home = Path(binary).resolve(), Path(home).resolve()
    if os.getuid() == 0 or os.geteuid() == 0:
        raise RuntimeError("Run the grant helper probe as the worker login user, never root")
    domain = f"gui/{os.getuid()}"
    require(launchctl("print", domain))
    directory = Path(tempfile.mkdtemp(prefix=prefix, dir=home / "nativelink"))
    label = "com.brianduff.nativelink.network-check." + uuid.uuid4().hex
    target = f"{domain}/{label}"
    output = directory / "stdout"
    errors = directory / "stderr"
    plist = directory / "probe.plist"
    job = {
        "Label": label,
        "ProgramArguments": [str(binary), *arguments],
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
            exited = re.search(r"^\s*last exit code = (\d+)(?::\s*(\w+))?\s*$", status, re.MULTILINE)
            if exited:
                code = int(exited[1])
                symbol = exited[2]
                stdout = output.read_text() if output.exists() else ""
                stderr = errors.read_text() if errors.exists() else ""
                if symbol or code not in (0, 1):
                    reason = f"{code}: {symbol}" if symbol else str(code)
                    raise RuntimeError(
                        f"Temporary LaunchAgent {target} failed to launch or run probe: "
                        f"exit={reason} {stderr.strip()} {stdout.strip()}")
                return code, stdout, stderr
            time.sleep(0.25)
        stderr = errors.read_text() if errors.exists() else ""
        raise timeout_error(stderr.strip())
    finally:
        previous = signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT, signal.SIGTERM, signal.SIGHUP})
        try:
            cleanup(target, directory)
        finally:
            signal.pthread_sigmask(signal.SIG_SETMASK, previous)


def probe(binary, home, endpoint):
    def timeout(detail):
        return ConnectionFailed(f"Signed worker TCP check timed out for {endpoint}: {detail}")

    code, stdout, stderr = run_agent(
        binary, home, ["--tcp-probe", endpoint], "local-network-",
        timeout_error=timeout)
    if code != 0 or stdout.strip() != f"NATIVELINK_TCP_OK {endpoint}":
        raise ConnectionFailed(f"Signed worker could not connect to {endpoint}: "
                               f"exit={code} {stderr.strip()} {stdout.strip()}")


def make_exec_child(directory):
    """Ad-hoc unique Mach-O so syspolicyd treats this as a first execution."""
    source = Path(directory) / "probe.c"
    binary = Path(directory) / "probe"
    source.write_text("int main(void) { return 0; }\n")
    require(subprocess.run(["/usr/bin/clang", "-O0", "-o", str(binary), str(source)],
                           text=True, capture_output=True))
    require(subprocess.run(["/usr/bin/codesign", "-s", "-", "-f", str(binary)],
                           text=True, capture_output=True))
    unique = Path(directory) / f"fresh-{uuid.uuid4().hex}"
    shutil.copy2(binary, unique)
    unique.chmod(0o755)
    return unique


def parse_developer_tools_decision(log_text, identifier=IDENTIFIER):
    subjects = {match[1]: match[2] for match in SUBJECT.finditer(log_text)}
    allowed = False
    denied = False
    for match in RESULT.finditer(log_text):
        if subjects.get(match[1]) != identifier:
            continue
        if match[2] == "2":
            allowed = True
        else:
            denied = True
    for match in HANDLING.finditer(log_text):
        if match[1] != identifier:
            continue
        right = match[2].strip()
        if right.startswith("Allowed"):
            allowed = True
        elif right.startswith("Denied"):
            denied = True
    if allowed:
        return "allowed"
    if denied:
        return "denied"
    return "missing"


def read_developer_tools_log(since):
    result = subprocess.run(
        ["/usr/bin/log", "show", "--start", since, "--style", "compact", "--predicate",
         'process == "tccd" AND eventMessage CONTAINS "kTCCServiceDeveloperTool"'],
        text=True, capture_output=True)
    if result.returncode:
        raise RuntimeError(f"log show failed: {result.stderr.strip() or result.stdout.strip()}")
    return result.stdout


def exec_probe(binary, home, child):
    child = Path(child).resolve()

    def timeout(detail):
        return RuntimeError(f"Signed worker exec probe timed out for {child}: {detail}")

    code, stdout, stderr = run_agent(
        binary, home, ["--exec-probe", str(child)], "developer-tools-",
        timeout_error=timeout)
    expected = f"NATIVELINK_EXEC_OK {child}"
    if code != 0 or not stdout.strip().startswith(expected):
        hint = ""
        if "--exec-probe" in stderr or "unexpected argument" in stderr.lower():
            hint = (" Build a signed release whose nativelink accepts --exec-probe; "
                    "an older staged binary cannot verify Developer Tools.")
        raise RuntimeError(f"Signed worker exec probe failed for {child}: "
                           f"exit={code} {stderr.strip()} {stdout.strip()}.{hint}")
    return stdout.strip()


def print_developer_tools_steps(host, binary):
    path = Path(binary).resolve()
    print(
        f"macOS does not prompt for Developer Tools. On {host['name']}'s screen:\n"
        "  1. Open System Settings → Privacy & Security → Developer Tools\n"
        "  2. Click +\n"
        "  3. Press Command-Shift-G and enter this exact path:\n"
        f"       {path}\n"
        "  4. Select that nativelink executable and click Open\n"
        "  5. Enable the toggle for that NativeLink entry "
        f"(identifier {IDENTIFIER}, team 6ZYE3S7J62)\n"
        "Keep this terminal open.",
        flush=True)
    subprocess.run(["/usr/bin/open", DEVELOPER_TOOLS_SETTINGS], capture_output=True)


def verify_developer_tools(binary, home, child=None, log_text=None):
    if log_text is None:
        if child is None:
            raise RuntimeError("Developer Tools verification needs a child path or log text")
        since = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(time.time() - 2))
        exec_probe(binary, home, child)
        log_text = read_developer_tools_log(since)
    decision = parse_developer_tools_decision(log_text)
    if decision == "allowed":
        return
    if decision == "denied":
        raise DeveloperToolsDenied(
            f"tccd denied kTCCServiceDeveloperTool for {IDENTIFIER}. "
            "Enable the signed worker in System Settings → Privacy & Security → Developer Tools "
            "and rerun grant-local-network.")
    raise RuntimeError(
        f"No tccd Developer Tools decision for {IDENTIFIER} in unified logs. "
        "The signed worker must launch the fresh child so syspolicyd can query TCC; "
        "rerun grant-local-network while viewing the Mac's screen.")


def grant_developer_tools(binary, host):
    home = Path(host["home"])
    print_developer_tools_steps(host, binary)
    input("After the Developer Tools toggle is on, press Enter to verify: ")
    directory = Path(tempfile.mkdtemp(prefix="developer-tools-child-", dir=home / "nativelink"))
    try:
        child = make_exec_child(directory)
        verify_developer_tools(binary, home, child=child)
    finally:
        shutil.rmtree(directory, ignore_errors=True)
    print(f"Developer Tools grant for {IDENTIFIER} is allowed on {host['name']}.", flush=True)


def check(binary, host, grant=False, developer_tools=False):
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
        if developer_tools:
            grant_developer_tools(binary, host)
    print(f"Signed nativelink on {host['name']} connected to {host['hub_host']}:50051 "
          f"({endpoint}) in gui/{os.getuid()}.", flush=True)
