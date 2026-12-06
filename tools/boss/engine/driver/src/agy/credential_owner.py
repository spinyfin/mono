"""Single keychain writer; secrets never cross this process's stdout/stderr."""

import base64
import fcntl
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

TOKEN = Path(".gemini/antigravity-cli/antigravity-oauth-token")
KEYCHAIN = Path("Library/Keychains/login.keychain-db")
FILE_MODE = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE"


def private_path(path):
    for parent in [path, *path.parents]:
        # macOS system aliases, not run-controlled links.
        if str(parent) in ("/tmp", "/var"):
            continue
        try:
            info = parent.lstat()
        except FileNotFoundError:
            continue
        if stat.S_ISLNK(info.st_mode) or (stat.S_ISREG(info.st_mode) and info.st_nlink != 1):
            raise ValueError("aliased credential path")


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


def read_keychain(source):
    result = subprocess.run(
        ["/usr/bin/security", "find-generic-password", "-s", "gemini", "-a", "antigravity", "-w", str(source)],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
        check=True, timeout=10,
    )
    return validate_token(decode_keyring(result.stdout))


def atomic_seed(destination, raw):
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


def seed(binary, owner, source, home):
    destination = home / TOKEN
    private_path(destination)
    # A resumed home owns its refreshed copy. Never replace it with an older seed.
    if destination.exists():
        validate_token(destination.read_bytes())
        os.chmod(destination, 0o600)
        return
    private_path(owner)
    owner.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(owner, 0o700)
    lock_path = owner / "refresh.lock"
    private_path(lock_path)
    with os.fdopen(os.open(lock_path, os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600), "r+") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        private_path(destination)
        if destination.exists():
            validate_token(destination.read_bytes())
            os.chmod(destination, 0o600)
            return
        owner_home = owner / "home"
        private_path(owner_home)
        owner_home.mkdir(mode=0o700, exist_ok=True)
        bridge = owner_home / KEYCHAIN
        private_path(bridge.parent)
        bridge.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        if bridge.is_symlink():
            if bridge.readlink() != source:
                raise ValueError("wrong owner keychain")
        elif bridge.exists():
            raise ValueError("unexpected owner keychain file")
        else:
            bridge.symlink_to(source)
        private_path(owner_home / TOKEN)
        env = dict(os.environ, HOME=str(owner_home), AGY_CLI_DISABLE_AUTO_UPDATE="true", AGY_CLI_HIDE_ACCOUNT_INFO="true")
        env.pop(FILE_MODE, None)
        # Only this process can invoke a keychain-writing CLI, with the lock held
        # until it exits and the seed is published. No daemon survives the lock.
        subprocess.run(
            [str(binary), "--log-file", "/dev/null", "models"], env=env,
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            check=True, timeout=30, pass_fds=(lock.fileno(),),
        )
        # A vendor save failure may leave the owner's private fallback newer
        # than the keychain. Workers must never share that mutable file either.
        fallback = owner_home / TOKEN
        private_path(fallback)
        raw = validate_token(fallback.read_bytes()) if fallback.exists() else read_keychain(source)
        atomic_seed(destination, raw)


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
    except Exception:
        # Exceptions from JSON, subprocesses and decoding can contain secrets.
        # Report only the admission failure, never exception text or a traceback.
        sys.exit(1)
