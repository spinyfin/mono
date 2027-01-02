"""Hub-side pack, canary-then-serial rollout, mTLS issue, and endpoint inventory.

Reads Darwin hosts from NativeLink's validated hosts.json. Capture drain,
labels, and transaction state stay in install.py; NativeLink scheduler and
health adapters are not imported.
"""

from __future__ import annotations

import argparse
import fcntl
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile

HERE = Path(__file__).resolve().parent


def _deploy_dir():
    override = os.environ.get("CAPTURE_DEPLOY_DIR")
    if override:
        return Path(override)
    return HERE


def _nativelink_release():
    override = os.environ.get("NATIVELINK_RELEASE_DIR")
    if override:
        return Path(override)
    return _deploy_dir().parents[1] / "remote-execution" / "nativelink" / "release"


def _put_on_path(directory, *, first):
    directory = str(directory)
    sys.path[:] = [p for p in sys.path if p != directory]
    if first:
        sys.path.insert(0, directory)
    else:
        sys.path.append(directory)


# Put NativeLink's shared release directory on sys.path before importing
# capture's install.py (which imports service_install), while keeping
# capture's deploy directory first so `install` binds to capture's module.
_NL = _nativelink_release()
_put_on_path(_NL, first=False)
_put_on_path(_deploy_dir(), first=True)
import install as capture_install  # noqa: E402

from config import inventory  # noqa: E402
from service_install import digest, save, ssh_options  # noqa: E402

PRODUCT = "capture-service"
PLATFORM = "darwin-arm64"
BINARIES = capture_install.BINARIES
SIGN_IDENTIFIERS = capture_install.IDENTIFIERS
PREFLIGHT_EXIT_CODE = capture_install.PREFLIGHT_EXIT_CODE
RESTORED_EXIT_CODE = capture_install.RESTORED_EXIT_CODE
RESTORE_FAILED_EXIT_CODE = capture_install.RESTORE_FAILED_EXIT_CODE
FIRST_INSTALL_FAILED_EXIT_CODE = capture_install.FIRST_INSTALL_FAILED_EXIT_CODE


class DeployRestoredError(RuntimeError):
    """Remote deploy failed, and the previous capture service was restored and verified."""


class RestoreFailedError(RuntimeError):
    """Remote deploy failed and restoring the previous capture service failed; host remains fenced."""


class FirstInstallFailedError(RuntimeError):
    """First install failed; partial install was removed with nothing to restore."""


class PreflightFailed(RuntimeError):
    """Fleet preflight failed before any capture host was drained."""


def load_json(path):
    value = json.loads(Path(path).read_text(encoding="utf-8"))
    if not isinstance(value, dict):
        raise ValueError(f"{path} must be a JSON object")
    return value


def load_capture_config(path=None):
    config = load_json(path or _deploy_dir() / "config.json")
    return capture_install.validate_capture_config(config)


def darwin_hosts(fleet, capture_config):
    hosts = [h for h in fleet["hosts"] if h["platform"] == PLATFORM]
    if not hosts:
        raise ValueError("hosts.json has no darwin-arm64 entries")
    canary = capture_config["canary"]
    names = {h["name"] for h in hosts}
    if canary not in names:
        raise ValueError(f"Capture canary {canary} is not a darwin-arm64 inventory host")
    return [h for h in hosts if h["name"] == canary] + [h for h in hosts if h["name"] != canary]


def endpoints_payload(hosts, capture_config):
    """Generate version 1 inventory matching tools/boss/capture-client/src/config.rs."""
    suffix = capture_config["dns_suffix"]
    port = int(capture_config["port"])
    repos = list(capture_config["allowed_repositories"])
    return {
        "version": 1,
        "hosts": [
            {
                "name": host["name"],
                "endpoint": f"https://{host['name']}.{suffix}:{port}",
                "server_name": f"{host['name']}.{suffix}",
                "repositories": list(repos),
            }
            for host in hosts
        ],
    }


def pack_bundle(repo, binaries, output, version, prerequisites=None, capture_config=None):
    repo = Path(repo)
    binaries = Path(binaries)
    output = Path(output)
    capture_config = capture_config or load_capture_config()
    fleet = inventory(_nativelink_release() / "hosts.json")
    hosts = darwin_hosts(fleet, capture_config)
    output.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output) as temp:
        root = Path(temp)
        for name in BINARIES:
            source = binaries / name
            if not source.is_file() or source.is_symlink():
                raise RuntimeError(f"Missing release binary: {name}")
            shutil.copy2(source, root / name)
        runtime = root / "runtime"
        runtime.mkdir()
        shutil.copy2(_deploy_dir() / "install.py", runtime / "install.py")
        shutil.copy2(_nativelink_release() / "service_install.py", runtime / "service_install.py")
        signer = root / "signer"
        signer.mkdir()
        for name in ("sign-boss-app.sh", "sign-standalone-tool.sh", "signing-keychain.sh"):
            shutil.copy2(repo / "tools/boss/installer" / name, signer / name)
        for name in (
            "com.brianduff.capture-service.plist",
            "com.brianduff.capture-watchdog.plist",
        ):
            shutil.copy2(_deploy_dir() / name, root / name)
        prerequisites = dict(prerequisites or {})
        prerequisites.setdefault("helper", SIGN_IDENTIFIERS["capture-helper"])
        (root / "capture-config.json").write_text(
            json.dumps(capture_config, indent=2) + "\n", encoding="utf-8"
        )
        for host in hosts:
            directory = root / "hosts" / host["name"]
            directory.mkdir(parents=True)
            save(directory / "host.json", {
                "name": host["name"],
                "platform": host["platform"],
                "user": host["user"],
                "home": host["home"],
            })
        files = {str(p.relative_to(root)): digest(p)
                 for p in sorted(root.rglob("*")) if p.is_file()}
        (root / "manifest.json").write_text(json.dumps({
            "product": PRODUCT,
            "version": version,
            "platform": PLATFORM,
            "prerequisites": prerequisites or {},
            "files": files,
        }, indent=2) + "\n")
        capture_install.verify_release(root)
        archive = output / f"{PRODUCT}-{version}-{PLATFORM}.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            for path in sorted(root.rglob("*")):
                if path.is_file():
                    tar.add(path, arcname=str(path.relative_to(root)), recursive=False)
        archive.with_suffix(".gz.sha256").write_text(
            f"{digest(archive)}  {archive.name}\n", encoding="utf-8"
        )
        return archive


def issue_server_cert(ca_cert, ca_key, hostname, days, dest):
    """Issue a per-host leaf with a DNS SAN. The CA key never leaves the hub."""
    dest = Path(dest)
    dest.mkdir(parents=True, exist_ok=True)
    key_path = dest / "server-key.pem"
    csr_path = dest / "server.csr"
    ext_path = dest / "san.cnf"
    cert_path = dest / "server.pem"
    ext_path.write_text(
        "[req]\ndistinguished_name=req\n"
        "[san]\nsubjectAltName=DNS:" + hostname + "\n",
        encoding="utf-8",
    )
    subprocess.run(
        ["openssl", "req", "-new", "-newkey", "rsa:2048", "-nodes",
         "-keyout", str(key_path), "-out", str(csr_path),
         "-subj", f"/CN={hostname}", "-addext", f"subjectAltName=DNS:{hostname}"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    )
    subprocess.run(
        ["openssl", "x509", "-req", "-in", str(csr_path),
         "-CA", str(ca_cert), "-CAkey", str(ca_key), "-CAcreateserial",
         "-days", str(int(days)), "-out", str(cert_path),
         "-extfile", str(ext_path), "-extensions", "san"],
        check=True, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
    )
    os.chmod(key_path, 0o600)
    shutil.copy2(ca_cert, dest / "client-ca.pem")
    csr_path.unlink(missing_ok=True)
    ext_path.unlink(missing_ok=True)
    return dest


class Transport:
    def __init__(self, identity, known_hosts):
        self.options = ssh_options(identity, known_hosts)

    @staticmethod
    def address(host):
        return f"{host['user']}@{host['name']}"

    def command(self, host, args, capture=False):
        return subprocess.run(
            ["ssh", *self.options, self.address(host), shlex.join(map(str, args))],
            check=True, stdout=subprocess.PIPE if capture else None, text=capture,
        )

    def copy(self, host, source, destination):
        subprocess.run(
            ["scp", *self.options, str(source), f"{self.address(host)}:{destination}"],
            check=True,
        )

    def stage(self, host, archive, release):
        root = Path(host["home"]) / capture_install.INSTALL_DIRNAME
        destination = root / "releases" / release
        incoming = root / "release-incoming"
        self.command(host, ["mkdir", "-p", incoming])
        self.copy(host, archive, incoming / "bundle.tar.gz")
        self.copy(host, _deploy_dir() / "install.py", incoming / "install.py")
        self.copy(host, _nativelink_release() / "service_install.py", incoming / "service_install.py")
        self.command(host, [
            "python3", "-B", incoming / "install.py", "unpack",
            incoming / "bundle.tar.gz", digest(archive), destination,
        ])
        return destination

    def install(self, host, command, release, team, pending_release=None, tls_dir=None):
        args = ["python3", "-B", release / "runtime/install.py", command,
                release, host["name"], team]
        if pending_release and pending_release != release:
            args += ["--pending-release", pending_release]
        if tls_dir:
            args += ["--tls-dir", tls_dir]
        try:
            return self.command(host, args)
        except subprocess.CalledProcessError as error:
            if command in ("deploy", "recover_pending", "rollback"):
                if error.returncode == RESTORED_EXIT_CODE:
                    raise DeployRestoredError(
                        f"{command} failed on {host['name']} and restored the previous capture service"
                    ) from error
                if error.returncode == RESTORE_FAILED_EXIT_CODE:
                    raise RestoreFailedError(
                        f"{command} failed on {host['name']} and restore did NOT verify; host remains fenced"
                    ) from error
                if error.returncode == FIRST_INSTALL_FAILED_EXIT_CODE:
                    raise FirstInstallFailedError(
                        f"First install failed on {host['name']}; nothing to restore"
                    ) from error
            if command == "preflight" and error.returncode == PREFLIGHT_EXIT_CODE:
                raise PreflightFailed(f"{host['name']} is missing a GUI session or privacy grant") from error
            raise


def controller_state_dir(fleet):
    if socket.gethostname().split(".")[0] != fleet["hub"]:
        raise RuntimeError(f"Run the capture controller on the NativeLink hub ({fleet['hub']})")
    uid = os.getuid()
    if uid == 0:
        raise RuntimeError(f"Run the controller as {fleet['controller_user']}, not root")
    account = pwd.getpwuid(uid)
    expected_user = fleet["controller_user"]
    if account.pw_name != expected_user:
        raise RuntimeError(
            f"Run the controller as {expected_user} (current account is {account.pw_name})"
        )
    expected_home = Path(account.pw_dir).resolve()
    if Path.home().resolve() != expected_home:
        raise RuntimeError(
            f"HOME ({Path.home()}) must match {expected_user}'s home directory ({expected_home})"
        )
    return expected_home / "capture-release"


def write_engine_inventory(state_dir, hosts, capture_config, ca_cert,
                           previous_ca=None, engine_cert=None, engine_key=None):
    """Write v1 inventory.json, ca.crt (with optional overlap bundle), and engine client identity.

    Never writes the CA signing key (ca-key.pem) into state_dir.
    """
    state_dir = Path(state_dir)
    state_dir.mkdir(parents=True, exist_ok=True)
    ca_bytes = Path(ca_cert).read_bytes()
    if previous_ca and Path(previous_ca).is_file():
        ca_bytes = capture_install.merge_ca_bundles(Path(previous_ca).read_bytes(), ca_bytes)
    capture_install.atomic(state_dir / "ca.crt", ca_bytes, 0o644)
    if engine_cert is not None or engine_key is not None:
        if engine_cert is None or engine_key is None:
            raise ValueError("engine_cert and engine_key must be provided together")
        capture_install.atomic(state_dir / "client.crt", Path(engine_cert).read_bytes(), 0o644)
        capture_install.atomic(state_dir / "client.key", Path(engine_key).read_bytes(), 0o600)
        if os.stat(state_dir / "client.key").st_mode & 0o077:
            raise RuntimeError("Engine client key must be owner-only")
    save(state_dir / "inventory.json", endpoints_payload(hosts, capture_config))
    if (state_dir / "ca-key.pem").exists():
        raise RuntimeError("Refusing to leave CA signing key in engine capture directory")


def diagnose(diagnose_bin, host, capture_config, ca, cert, key):
    hostname = f"{host['name']}.{capture_config['dns_suffix']}"
    endpoint = f"https://{hostname}:{int(capture_config['port'])}"
    subprocess.run(
        [str(diagnose_bin), "diagnose",
         "--endpoint", endpoint, "--server-name", hostname,
         "--ca", str(ca), "--cert", str(cert), "--key", str(key)],
        check=True,
    )


def _archive_version(archive):
    name = Path(archive).name
    prefix = f"{PRODUCT}-"
    suffix = f"-{PLATFORM}.tar.gz"
    if not (name.startswith(prefix) and name.endswith(suffix)):
        raise ValueError(f"Unexpected capture archive name: {name}")
    return name[len(prefix):-len(suffix)]


def rollout_from_manifest(hosts, archive, transport, team, state_path, tls_root,
                          diagnose_bin, capture_config, state_dir,
                          engine_dir=None, previous_ca=None):
    if state_path.exists():
        raise RuntimeError(
            f"Interrupted capture rollout recorded in {state_path}; roll back that host first"
        )
    capture_install.validate_capture_config(capture_config)
    version = _archive_version(archive)
    ca_cert = tls_root / "ca.pem"
    engine_cert = tls_root / "engine-client.pem"
    engine_key = tls_root / "engine-client-key.pem"
    if engine_dir:
        write_engine_inventory(
            engine_dir, hosts, capture_config, ca_cert,
            previous_ca=previous_ca, engine_cert=engine_cert, engine_key=engine_key,
        )
    staged = {}
    preflight_failures = []
    for host in hosts:
        print(f"--- Staging {host['name']}", flush=True)
        staged[host["name"]] = transport.stage(host, archive, version)
        try:
            transport.install(host, "preflight", staged[host["name"]], team)
        except PreflightFailed as error:
            preflight_failures.append(f"{host['name']}: {error}")
        except subprocess.CalledProcessError as error:
            preflight_failures.append(f"{host['name']}: {error}")
    if preflight_failures:
        raise RuntimeError(
            "Capture preflight failed before any drain:\n" + "\n".join(preflight_failures)
        )
    leaf_days = int((capture_config.get("tls") or {}).get("leaf_days") or 90)
    for host in hosts:
        release = staged[host["name"]]
        save(state_path, {"host": host["name"], "release": str(release)})
        print(f"--- Deploying capture service on {host['name']} from {release}", flush=True)
        hostname = f"{host['name']}.{capture_config['dns_suffix']}"
        with tempfile.TemporaryDirectory(dir=state_dir) as leaf_temp:
            leaf = issue_server_cert(
                ca_cert, tls_root / "ca-key.pem", hostname, leaf_days, leaf_temp,
            )
            if previous_ca and Path(previous_ca).is_file():
                merged = capture_install.merge_ca_bundles(
                    Path(previous_ca).read_bytes(),
                    (leaf / "client-ca.pem").read_bytes(),
                )
                capture_install.atomic(leaf / "client-ca.pem", merged, 0o644)
                shutil.copy2(previous_ca, leaf / "previous-ca.pem")
            remote_tls = Path(host["home"]) / capture_install.INSTALL_DIRNAME / "release-incoming" / "tls"
            transport.command(host, ["mkdir", "-p", remote_tls])
            for name in ("server.pem", "server-key.pem", "client-ca.pem", "previous-ca.pem"):
                if (leaf / name).is_file():
                    transport.copy(host, leaf / name, remote_tls / name)
            try:
                transport.install(
                    host, "deploy", release, team, tls_dir=remote_tls,
                )
            except DeployRestoredError:
                state_path.unlink(missing_ok=True)
                raise
            except (RestoreFailedError, FirstInstallFailedError):
                # Host remains fenced (restore failed or first install had nothing to restore).
                raise
            # Keep the host transaction open through smoke and diagnose.
            try:
                transport.install(host, "smoke", release, team)
                diagnose(
                    diagnose_bin, host, capture_config,
                    ca_cert, engine_cert, engine_key,
                )
            except Exception as check_error:
                try:
                    transport.install(
                        host, "recover_pending", release, team, pending_release=release,
                    )
                except DeployRestoredError:
                    state_path.unlink(missing_ok=True)
                    raise RuntimeError(
                        f"Post-deploy check failed on {host['name']} and previous service was restored: {check_error}"
                    ) from check_error
                except (RestoreFailedError, FirstInstallFailedError):
                    raise
                state_path.unlink(missing_ok=True)
                raise RuntimeError(
                    f"Post-deploy check failed on {host['name']} and previous service was restored: {check_error}"
                ) from check_error
        state_path.unlink()
    write_engine_inventory(
        state_dir, hosts, capture_config, ca_cert,
        previous_ca=previous_ca,
        engine_cert=engine_cert if engine_cert.is_file() else None,
        engine_key=engine_key if engine_key.is_file() else None,
    )
    if engine_dir:
        write_engine_inventory(
            engine_dir, hosts, capture_config, ca_cert,
            previous_ca=previous_ca, engine_cert=engine_cert, engine_key=engine_key,
        )


def rollback_host(fleet, args, transport, state_path, capture_config):
    pending = json.loads(state_path.read_text()) if state_path.exists() else None
    name = args.host or (pending or {}).get("host")
    if not name:
        raise ValueError("No pending rollout recorded; pass --host and --release")
    host = next((h for h in darwin_hosts(fleet, capture_config) if h["name"] == name), None)
    if not host:
        raise ValueError(f"Unknown darwin host: {name}")
    if pending and pending["host"] != name:
        raise RuntimeError("Recover the pending host before touching another")
    release = args.release or (pending or {}).get("release")
    if not release:
        raise ValueError("--release is required when no interrupted rollout exists")
    path = Path(release)
    if path.parent != Path(host["home"]) / capture_install.INSTALL_DIRNAME / "releases":
        raise ValueError("Rollback must name an installed capture release directory")
    pending_release = Path(pending["release"]) if pending else None
    transport.install(
        host, "recover_pending" if pending else "rollback",
        path, args.team, pending_release=pending_release,
    )
    if pending:
        state_path.unlink()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("pack", "deploy", "rollback", "install-engine"))
    parser.add_argument("--repo", type=Path)
    parser.add_argument("--binaries", type=Path)
    parser.add_argument("--output", type=Path)
    parser.add_argument("--version")
    parser.add_argument("--prerequisites", type=Path)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--identity", type=Path)
    parser.add_argument("--known-hosts", type=Path)
    parser.add_argument("--team", default="")
    parser.add_argument("--tls-dir", type=Path)
    parser.add_argument("--previous-ca", type=Path)
    parser.add_argument("--engine-dir", type=Path)
    parser.add_argument("--diagnose-bin", type=Path)
    parser.add_argument("--host")
    parser.add_argument("--release")
    args = parser.parse_args(argv)
    if args.command == "pack":
        if not args.repo or not args.binaries or not args.output or not args.version:
            raise ValueError("--repo, --binaries, --output and --version are required")
        prerequisites = load_json(args.prerequisites) if args.prerequisites else {}
        archive = pack_bundle(
            args.repo, args.binaries, args.output, args.version, prerequisites=prerequisites,
        )
        print(archive, flush=True)
        return
    if args.command == "install-engine":
        if not args.tls_dir or not args.engine_dir:
            raise ValueError("--tls-dir and --engine-dir are required")
        fleet = inventory(_nativelink_release() / "hosts.json")
        capture_config = load_capture_config()
        hosts = darwin_hosts(fleet, capture_config)
        write_engine_inventory(
            args.engine_dir, hosts, capture_config,
            args.tls_dir / "ca.pem",
            previous_ca=args.previous_ca,
            engine_cert=args.tls_dir / "engine-client.pem",
            engine_key=args.tls_dir / "engine-client-key.pem",
        )
        return
    if not args.identity or not args.known_hosts:
        raise ValueError("--identity and --known-hosts are required")
    if not re.fullmatch(r"[A-Z0-9]{10}", args.team or ""):
        raise ValueError("Expected Apple team ID is required")
    fleet = inventory(_nativelink_release() / "hosts.json")
    capture_config = load_capture_config()
    hosts = darwin_hosts(fleet, capture_config)
    transport = Transport(args.identity, args.known_hosts)
    if args.command == "rollback":
        state_dir = controller_state_dir(fleet)
        rollback_host(fleet, args, transport, state_dir / "pending.json", capture_config)
        return
    if not args.artifacts or not args.tls_dir or not args.diagnose_bin:
        raise ValueError("--artifacts, --tls-dir and --diagnose-bin are required")
    state_dir = controller_state_dir(fleet)
    state_dir.mkdir(exist_ok=True)
    state_path = state_dir / "pending.json"
    version_dirs = list(args.artifacts.glob(f"{PRODUCT}-*-{PLATFORM}.tar.gz"))
    if len(version_dirs) != 1:
        raise RuntimeError(f"Expected one capture archive in {args.artifacts}")
    archive = version_dirs[0]
    checksum_file = archive.with_suffix(".gz.sha256")
    expected = checksum_file.read_text(encoding="utf-8").split()[0]
    if digest(archive) != expected:
        raise RuntimeError("Capture archive checksum mismatch")
    for name in ("ca.pem", "ca-key.pem", "engine-client.pem", "engine-client-key.pem"):
        path = args.tls_dir / name
        if not path.is_file() or path.is_symlink():
            raise RuntimeError(f"Missing protected TLS file: {name}")
    if os.stat(args.tls_dir / "ca-key.pem").st_mode & 0o077:
        raise RuntimeError("Capture CA key must be owner-only")
    if os.stat(args.tls_dir / "engine-client-key.pem").st_mode & 0o077:
        raise RuntimeError("Engine client key must be owner-only")
    with (state_dir / "fleet.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        rollout_from_manifest(
            hosts, archive, transport, args.team, state_path, args.tls_dir,
            args.diagnose_bin, capture_config, state_dir,
            engine_dir=args.engine_dir, previous_ca=args.previous_ca,
        )


if __name__ == "__main__":
    main()
