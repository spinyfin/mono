"""Single keychain writer; secrets never cross this process's stdout/stderr."""

import base64
import binascii
import datetime
import fcntl
import hashlib
import json
import os
from pathlib import Path
import select
import signal
import stat
import subprocess
import sys
import tempfile
import time

TOKEN = Path(".gemini/antigravity-cli/antigravity-oauth-token")
KEYCHAIN = Path("Library/Keychains/login.keychain-db")
FILE_MODE = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE"
KEYCHAIN_TIMEOUT_S = 10
VENDOR_TIMEOUT_S = 30
STOP_WAIT_S = 5
# Holder: keychain read + vendor + kill wait + publish read, plus slack.
LOCK_WAIT_S = KEYCHAIN_TIMEOUT_S + VENDOR_TIMEOUT_S + STOP_WAIT_S + KEYCHAIN_TIMEOUT_S + 5
REFRESH_MARGIN_S = 10 * 60
# Secret-free stage codes for credentials.rs. Never put exception text on stderr.
VENDOR = 3
KEYCHAIN_ITEM = 4
VALIDATE = 5
ALIASED = 6
OWNER_DIR = 7
LOCK = 8


class OwnerError(Exception):
    def __init__(self, code):
        self.code = code


def private_path(path):
    for parent in [path, *path.parents]:
        # macOS system aliases, not run-controlled links.
        if str(parent) in ("/tmp", "/var"):
            continue
        try:
            info = parent.lstat()
        except FileNotFoundError:
            continue
        except OSError:
            raise OwnerError(OWNER_DIR) from None
        if stat.S_ISLNK(info.st_mode) or (stat.S_ISREG(info.st_mode) and info.st_nlink != 1):
            raise OwnerError(ALIASED)


def decode_keyring(raw):
    raw = raw.strip()
    if raw.startswith(b"go-keyring-encoded:"):
        raw = bytes.fromhex(raw[len(b"go-keyring-encoded:"):].decode("ascii"))
    elif raw.startswith(b"go-keyring-base64:"):
        raw = base64.b64decode(raw[len(b"go-keyring-base64:"):], validate=True)
    return raw


def validate_token(raw):
    stored = json.loads(raw)
    # Vendor storage accepts both StoredToken and the older bare OAuth token.
    token = stored.get("Token", stored.get("token", stored))
    if not isinstance(token, dict) or not token.get("refresh_token"):
        raise ValueError("missing refresh token")
    return raw


def token_payload(raw):
    stored = json.loads(raw)
    token = stored.get("Token", stored.get("token", stored))
    return token if isinstance(token, dict) else {}


def parse_expiry(expiry):
    """Parse Go RFC3339Nano timestamps on Python versions before 3.11."""
    text = expiry.strip()
    if not text or text.startswith("0001-"):
        return None
    if text.endswith(("Z", "z")):
        text = text[:-1] + "+00:00"
    zone_at = None
    for index in range(len(text) - 1, 9, -1):
        if text[index] in "+-":
            zone_at = index
            break
    if zone_at is None:
        body, zone = text, "+00:00"
    else:
        body, zone = text[:zone_at], text[zone_at:]
    if len(zone) == 5 and zone[0] in "+-" and zone[1:].isdigit():
        zone = f"{zone[:3]}:{zone[3:]}"
    if "." in body:
        head, fraction = body.split(".", 1)
        if not fraction.isdigit():
            return None
        body = f"{head}.{(fraction + '000000')[:6]}"
    try:
        parsed = datetime.datetime.fromisoformat(body + zone)
    except ValueError:
        return None
    if parsed.tzinfo is None:
        parsed = parsed.replace(tzinfo=datetime.timezone.utc)
    return parsed


def needs_refresh(raw):
    token = token_payload(raw)
    expiry = token.get("expiry", token.get("Expiry"))
    if expiry is None:
        return True
    if isinstance(expiry, (int, float)):
        seconds = float(expiry)
        if seconds > 1e12:
            seconds /= 1000.0
        return seconds <= time.time() + REFRESH_MARGIN_S
    if not isinstance(expiry, str):
        return True
    parsed = parse_expiry(expiry)
    if parsed is None:
        return True
    return parsed.timestamp() <= time.time() + REFRESH_MARGIN_S


def read_keychain(source):
    result = subprocess.run(
        ["/usr/bin/security", "find-generic-password", "-s", "gemini", "-a", "antigravity", "-w", str(source)],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        check=True, timeout=KEYCHAIN_TIMEOUT_S,
    )
    return validate_token(decode_keyring(result.stdout))


def try_read_keychain(source):
    try:
        return read_keychain(source)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired, OSError, ValueError, json.JSONDecodeError,
            UnicodeDecodeError, AttributeError, binascii.Error):
        return None


def atomic_seed(destination, raw):
    try:
        private_path(destination)
        destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        descriptor, staging = tempfile.mkstemp(prefix=".token-", dir=destination.parent)
        try:
            with os.fdopen(descriptor, "wb") as handle:
                handle.write(raw)
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(staging, destination)
        finally:
            if os.path.exists(staging):
                os.unlink(staging)
    except OwnerError:
        raise
    except (PermissionError, OSError):
        raise OwnerError(OWNER_DIR) from None


def discard_fallback(fallback):
    private_path(fallback)
    try:
        fallback.unlink()
    except FileNotFoundError:
        return
    except (PermissionError, OSError):
        raise OwnerError(OWNER_DIR) from None


def lock_exclusive(lock):
    deadline = time.monotonic() + LOCK_WAIT_S
    while True:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            return
        except BlockingIOError:
            if time.monotonic() >= deadline:
                raise OwnerError(LOCK)
            time.sleep(0.05)
        except OSError:
            raise OwnerError(LOCK) from None


def close_fd(fd):
    try:
        os.close(fd)
    except OSError:
        pass


def reap_pid(pid):
    try:
        return os.waitpid(pid, 0)
    except ChildProcessError:
        return pid, 0


def kill_vendor_group(vendor):
    try:
        os.killpg(vendor, signal.SIGKILL)
    except ProcessLookupError:
        return
    deadline = time.monotonic() + STOP_WAIT_S
    while time.monotonic() < deadline:
        try:
            os.killpg(vendor, 0)
        except ProcessLookupError:
            return
        time.sleep(0.01)


def stop_supervised_vendor(pid):
    deadline = time.monotonic() + STOP_WAIT_S
    while time.monotonic() < deadline:
        try:
            ended, _ = os.waitpid(pid, os.WNOHANG)
        except ChildProcessError:
            return
        if ended:
            return
        time.sleep(0.05)
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    reap_pid(pid)


def supervise_vendor(binary, env, reader):
    # Own session so an engine SIGKILL of the helper group cannot drop the
    # lock while the vendor tree is still writing. The vendor then starts
    # another session so timeout/EOF or leader exit can kill its descendants
    # without killing this supervisor first.
    os.setsid()
    for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(signum, signal.SIG_IGN)
    ready_r, ready_w = os.pipe()
    vendor = os.fork()
    if vendor == 0:
        try:
            os.close(ready_r)
            os.close(reader)
            for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
                signal.signal(signum, signal.SIG_DFL)
            os.setsid()
            os.close(ready_w)
            null = os.open(os.devnull, os.O_RDWR)
            os.dup2(null, 0)
            os.dup2(null, 1)
            os.dup2(null, 2)
            if null > 2:
                os.close(null)
            os.execve(str(binary), [str(binary), "--log-file", "/dev/null", "models"], env)
        finally:
            os._exit(127)
    os.close(ready_w)
    try:
        os.read(ready_r, 1)
    finally:
        close_fd(ready_r)
    while True:
        ended, status = os.waitpid(vendor, os.WNOHANG)
        if ended:
            kill_vendor_group(vendor)
            if os.WIFEXITED(status):
                os._exit(os.WEXITSTATUS(status))
            os._exit(128 + (os.WTERMSIG(status) or 1))
        readable, _, _ = select.select([reader], [], [], 0.05)
        if readable and not os.read(reader, 1):
            try:
                os.killpg(vendor, signal.SIGKILL)
            except ProcessLookupError:
                try:
                    os.kill(vendor, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            reap_pid(vendor)
            kill_vendor_group(vendor)
            os._exit(1)


def wait_supervised_vendor(pid, writer):
    closed = False

    def shutdown():
        nonlocal closed
        if not closed:
            close_fd(writer)
            closed = True
        stop_supervised_vendor(pid)

    try:
        deadline = time.monotonic() + VENDOR_TIMEOUT_S
        while True:
            ended, status = os.waitpid(pid, os.WNOHANG)
            if ended:
                if os.WIFEXITED(status) and os.WEXITSTATUS(status) == 0:
                    return
                raise OwnerError(VENDOR)
            if time.monotonic() >= deadline:
                shutdown()
                raise OwnerError(VENDOR)
            time.sleep(0.05)
    except OwnerError:
        if not closed:
            shutdown()
        raise
    except Exception:
        shutdown()
        raise
    finally:
        if not closed:
            close_fd(writer)


def run_vendor(binary, env, lock_fd):
    # The vendor inherits the lock fd across exec so a writer that outlives
    # an abrupt supervisor death still excludes a second owner.
    os.set_inheritable(lock_fd, True)
    reader, writer = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(writer)
        try:
            supervise_vendor(binary, env, reader)
        except Exception:
            os._exit(1)
        os._exit(1)
    os.close(reader)
    wait_supervised_vendor(pid, writer)


def prepare_owner_home(owner, source):
    try:
        private_path(owner)
        owner.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(owner, 0o700)
        owner_home = owner / "home"
        private_path(owner_home)
        owner_home.mkdir(mode=0o700, exist_ok=True)
        bridge = owner_home / KEYCHAIN
        private_path(bridge.parent)
        bridge.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        if bridge.is_symlink():
            if bridge.readlink() != source:
                raise OwnerError(ALIASED)
        elif bridge.exists():
            raise OwnerError(ALIASED)
        else:
            bridge.symlink_to(source)
        private_path(owner_home / TOKEN)
        return owner_home
    except OwnerError:
        raise
    except (PermissionError, OSError):
        raise OwnerError(OWNER_DIR) from None


def path_exists(path):
    try:
        return path.exists()
    except OSError:
        raise OwnerError(OWNER_DIR) from None


def read_token_file(path):
    private_path(path)
    try:
        raw = path.read_bytes()
    except OSError:
        raise OwnerError(OWNER_DIR) from None
    try:
        return validate_token(raw)
    except (ValueError, json.JSONDecodeError, UnicodeDecodeError):
        raise OwnerError(VALIDATE) from None


def keep_existing_token(destination):
    private_path(destination)
    if not path_exists(destination):
        return False
    read_token_file(destination)
    try:
        os.chmod(destination, 0o600)
    except OSError:
        raise OwnerError(OWNER_DIR) from None
    return True


def publish(destination, source, fallback):
    raw = try_read_keychain(source)
    if raw is not None:
        if path_exists(fallback):
            discard_fallback(fallback)
        atomic_seed(destination, raw)
        return
    if path_exists(fallback):
        raw = read_token_file(fallback)
        atomic_seed(destination, raw)
        return
    raise OwnerError(KEYCHAIN_ITEM)


def seed(binary, owner, source, home):
    destination = home / TOKEN
    # A resumed home owns its refreshed copy. Never replace it with an older seed.
    if keep_existing_token(destination):
        return
    try:
        private_path(owner)
        owner.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(owner, 0o700)
        lock_path = owner / "refresh.lock"
        private_path(lock_path)
        lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    except OwnerError:
        raise
    except (PermissionError, OSError):
        raise OwnerError(OWNER_DIR) from None
    with os.fdopen(lock_fd, "r+") as lock:
        lock_exclusive(lock)
        if keep_existing_token(destination):
            return
        fallback = owner / "home" / TOKEN
        stored = try_read_keychain(source)
        had_item = stored is not None
        if had_item and not needs_refresh(stored):
            if path_exists(fallback):
                discard_fallback(fallback)
            atomic_seed(destination, stored)
            return
        owner_home = prepare_owner_home(owner, source)
        env = dict(os.environ, HOME=str(owner_home), AGY_CLI_DISABLE_AUTO_UPDATE="true", AGY_CLI_HIDE_ACCOUNT_INFO="true")
        env.pop(FILE_MODE, None)
        # Supervisor inherits the lock fd and a lifetime pipe. Helper death
        # closes the pipe; the supervisor then kills the vendor session
        # before it exits and drops the lock.
        try:
            run_vendor(binary, env, lock.fileno())
        except OwnerError as error:
            if error.code == VENDOR and not had_item:
                raise OwnerError(KEYCHAIN_ITEM) from None
            raise
        publish(destination, source, fallback)


if __name__ == "__main__":
    try:
        os.umask(0o077)
        binary, source, home = (Path(arg) for arg in sys.argv[1:])
        source = source.resolve(strict=True)
        # Independent engine instances / homes-root overrides must share the
        # same owner for the same host store. Never key the lock by run id.
        identity = hashlib.sha256(os.fsencode(source)).hexdigest()
        owner = Path("/tmp") / f"boss-agy-credential-owner-{os.getuid()}-{identity}"
        seed(binary, owner, source, home)
    except OwnerError as error:
        sys.exit(error.code)
    except Exception:
        # Exceptions from JSON, subprocesses and decoding can contain secrets.
        # Report only the admission failure, never exception text or a traceback.
        sys.exit(1)
