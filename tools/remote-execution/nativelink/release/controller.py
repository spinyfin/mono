"""Serial SSH rollout from the hub, with a durable interrupted-host fence."""

import argparse
import copy
import fcntl
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import socket
import subprocess
import tempfile

from bundle import digest, unpack, verify
from config import inventory
from health import Scheduler, registration_slots
from install import RESTORED_EXIT_CODE, save


class DeployRestoredError(RuntimeError):
    """Remote deploy failed, but restored and re-verified the previous worker."""


class Transport:
    def __init__(self, identity, known_hosts):
        self.options = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
                        "-o", "StrictHostKeyChecking=yes", "-o", "IdentitiesOnly=yes",
                        "-o", f"UserKnownHostsFile={known_hosts}", "-i", str(identity)]

    @staticmethod
    def address(host):
        return f"{host['user']}@{host['name']}"

    def command(self, host, args, tunnel=False):
        options = [*self.options]
        if tunnel:
            options += ["-o", "ExitOnForwardFailure=yes", "-R", "127.0.0.1:19781:127.0.0.1:50071",
                        "-R", "127.0.0.1:19782:127.0.0.1:50051"]
        subprocess.run(["ssh", *options, self.address(host), shlex.join(map(str, args))], check=True)

    def copy(self, host, source, destination):
        subprocess.run(["scp", *self.options, str(source), f"{self.address(host)}:{destination}"], check=True)

    def installed_slots(self, host):
        """Read the live worker slot count from the host's installed config."""
        if host["platform"].startswith("darwin"):
            path = f"{host['home']}/Library/LaunchAgents/com.brianduff.nativelink.plist"
            script = (
                "import plistlib,sys;"
                "print(int(plistlib.load(open(sys.argv[1],'rb'))"
                "['EnvironmentVariables']['NL_WORKER_SLOTS']))"
            )
        else:
            path = f"{host['home']}/nativelink/worker.json5"
            script = (
                "import re,sys;"
                "t=re.sub(r'//[^\\n]*','',open(sys.argv[1]).read());"
                "print(int(re.search(r'max_inflight_tasks\\s*:\\s*(\\d+)',t)[1]))"
            )
        result = subprocess.run(
            ["ssh", *self.options, self.address(host),
             shlex.join(["python3", "-c", script, path])],
            check=True, text=True, capture_output=True)
        return int(result.stdout.strip())

    def stage(self, host, archive, release, bootstrap):
        root = Path(host["home"]) / "nativelink"
        destination = root / "releases" / release
        incoming = root / "release-incoming"
        self.command(host, ["mkdir", "-p", incoming])
        self.copy(host, archive, incoming / "bundle.tar.gz")
        self.copy(host, bootstrap, incoming / "bundle.py")
        self.command(host, ["python3", "-B", incoming / "bundle.py", "unpack", incoming / "bundle.tar.gz",
                            digest(archive), destination])
        return destination

    def install(self, host, command, release, team, pending_release=None):
        args = ["python3", "-B", release / "runtime/install.py", command,
                release, host["name"], team]
        if pending_release and pending_release != release:
            args += ["--pending-release", pending_release]
        try:
            self.command(host, args, tunnel=True)
        except subprocess.CalledProcessError as error:
            if command == "deploy" and error.returncode == RESTORED_EXIT_CODE:
                raise DeployRestoredError(
                    f"Deploy failed on {host['name']} and restored the previous worker") from error
            raise


def annotate_installed_slots(hosts, transport):
    """Record each host's live installed slot count for pre-deploy scheduler checks."""
    for host in hosts:
        if "installed_slots" not in host:
            host["installed_slots"] = transport.installed_slots(host)


def fleet_ready(scheduler, hosts):
    workers = scheduler.workers()
    expected = {h["name"] for h in hosts}
    actual = [w["platform_properties"].get("worker-host") for w in workers]
    if set(actual) != expected or len(actual) != len(expected):
        raise RuntimeError(f"Fleet inventory mismatch: expected={sorted(expected)}, connected={actual}")
    for host in hosts:
        worker = scheduler.worker(host, expected_slots=registration_slots(host))
        if worker["is_paused"] or worker["is_draining"]:
            raise RuntimeError(f"Fleet already missing capacity: {host['name']}")


def rollout(hosts, releases, transport, scheduler, team, state_path):
    if state_path.exists():
        raise RuntimeError(f"Interrupted rollout recorded in {state_path}; roll back that host first")
    fleet_ready(scheduler, hosts)
    for host in hosts:
        transport.install(host, "preflight", releases[host["name"]], team)
    for host in hosts:
        # Check before every drain: an unrelated host failure must not combine
        # with this rollout to remove two hosts' capacity. A host that still
        # runs the last deployed slot count is not drift; one that matches
        # neither that count nor the newly declared count is.
        fleet_ready(scheduler, hosts)
        release = releases[host["name"]]
        save(state_path, {"host": host["name"], "release": str(release)})
        print(f"--- Deploying {host['name']} from {release}", flush=True)
        try:
            transport.install(host, "deploy", release, team)
        except DeployRestoredError:
            state_path.unlink(missing_ok=True)
            raise
        if "installed_slots" in host:
            host["installed_slots"] = host["slots"]
        state_path.unlink()


def controller_state_dir(fleet):
    if socket.gethostname().split(".")[0] != fleet["hub"]:
        raise RuntimeError(f"Run the controller on the NativeLink hub ({fleet['hub']})")
    uid = os.getuid()
    if uid == 0:
        raise RuntimeError(f"Run the controller as {fleet['controller_user']}, not root")
    account = pwd.getpwuid(uid)
    expected_user = fleet["controller_user"]
    if account.pw_name != expected_user:
        raise RuntimeError(
            f"Run the controller as {expected_user} (current account is {account.pw_name})")
    expected_home = Path(account.pw_dir).resolve()
    if Path.home().resolve() != expected_home:
        raise RuntimeError(
            f"HOME ({Path.home()}) must match {expected_user}'s home directory ({expected_home})")
    return expected_home / "nativelink-release"


def rollback_host(fleet, args, transport, state_path):
    pending = json.loads(state_path.read_text()) if state_path.exists() else None
    name = args.host or (pending or {}).get("host")
    if not name:
        raise ValueError("No pending rollout recorded; pass --host and --release for an explicit rollback")
    host = next((h for h in fleet["hosts"] if h["name"] == name), None)
    if not host:
        raise ValueError(f"Unknown host: {name}")
    if pending and pending["host"] != name:
        raise RuntimeError("Recover the pending host before touching another")
    release = args.release or (pending or {}).get("release")
    if not release:
        raise ValueError("--release is required when no interrupted rollout exists")
    path = Path(release)
    if path.parent != Path(host["home"]) / "nativelink/releases":
        raise ValueError("Rollback must name an installed release directory")
    pending_release = Path(pending["release"]) if pending else None
    transport.install(host, "recover_pending" if pending else "rollback",
                      path, args.team, pending_release=pending_release)
    if pending:
        state_path.unlink()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("deploy", "rollback"))
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--host")
    parser.add_argument("--release", help="Installed version directory for one-host rollback or recovery")
    parser.add_argument("--identity", required=True, type=Path)
    parser.add_argument("--known-hosts", required=True, type=Path)
    parser.add_argument("--team", required=True)
    args = parser.parse_args(argv)
    fleet = inventory(Path(__file__).with_name("hosts.json"))
    state_dir = controller_state_dir(fleet)
    if not re.fullmatch(r"[A-Z0-9]{10}", args.team):
        raise ValueError("Expected Apple team ID is required")
    state_dir.mkdir(exist_ok=True)
    state_path = state_dir / "pending.json"
    with (state_dir / "fleet.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        transport = Transport(args.identity, args.known_hosts)
        scheduler = Scheduler(fleet["admin"])
        if args.command == "rollback":
            rollback_host(fleet, args, transport, state_path)
            return
        if not args.artifacts:
            raise ValueError("--artifacts is required")
        if state_path.exists():
            raise RuntimeError("Recover pending host before staging another release")
        releases = {}
        version = None
        with tempfile.TemporaryDirectory(dir=state_dir) as temp:
            for platform in sorted({h["platform"] for h in fleet["hosts"]}):
                archive = args.artifacts / f"{platform}.tar.gz"
                checksum = archive.with_suffix(".gz.sha256").read_text().split()[0]
                root = Path(temp) / platform
                unpack(archive, checksum, root)
                manifest = verify(root)
                if manifest["version"] != args.artifacts.name:
                    raise RuntimeError("Artifact version differs from selected release directory")
                if manifest["platform"] != platform or (version and version != manifest["version"]):
                    raise RuntimeError("Release platforms/versions do not match")
                version = manifest["version"]
                if inventory(root / "hosts.json") != fleet:
                    raise RuntimeError("Artifact inventory differs from controller checkout")
            hosts = copy.deepcopy(fleet["hosts"])
            annotate_installed_slots(hosts, transport)
            fleet_ready(scheduler, hosts)
            for host in hosts:
                archive = args.artifacts / f"{host['platform']}.tar.gz"
                releases[host["name"]] = transport.stage(
                    host, archive, version, Path(__file__).with_name("bundle.py"))
            rollout(hosts, releases, transport, scheduler, args.team, state_path)


if __name__ == "__main__":
    main()
