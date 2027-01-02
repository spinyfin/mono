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
import sys
import tempfile
import uuid

from bundle import digest, unpack, verify
from config import capacity, ephemeral_workers_enabled, hub_config, inventory
from health import Scheduler, partition_fleet_workers, registration_slots
from hub_install import ALERTS_SYNC_EXIT_CODE
from developer_tools import FIX as DEVELOPER_TOOLS_FIX
from install import DEVELOPER_TOOLS_EXIT_CODE, RESTORED_EXIT_CODE, save


class DeployRestoredError(RuntimeError):
    """Remote deploy failed, but restored and re-verified the previous worker."""


class DeveloperToolsFailed(RuntimeError):
    """Deployed and healthy, but the Developer Tools grant was not shown to be held."""


class HubAlertsSyncFailed(RuntimeError):
    """Hub deploy committed and is healthy, but post-commit Grafana alert sync failed."""


class Transport:
    def __init__(self, identity, known_hosts):
        self.options = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
                        "-o", "StrictHostKeyChecking=yes", "-o", "IdentitiesOnly=yes",
                        "-o", f"UserKnownHostsFile={known_hosts}", "-i", str(identity)]

    @staticmethod
    def address(host):
        return f"{host['user']}@{host['name']}"

    def command(self, host, args, tunnel=False, tty=False, capture=False):
        options = [*self.options]
        if tty:
            options += ["-t"]
        if tunnel:
            options += ["-o", "ExitOnForwardFailure=yes", "-R", "127.0.0.1:19781:127.0.0.1:50071",
                        "-R", "127.0.0.1:19782:127.0.0.1:50051"]
        return subprocess.run(["ssh", *options, self.address(host), shlex.join(map(str, args))],
                              check=True, stdout=subprocess.PIPE if capture else None, text=capture)

    def copy(self, host, source, destination):
        subprocess.run(["scp", *self.options, str(source), f"{self.address(host)}:{destination}"], check=True)

    def installed_slots(self, host):
        """Read the live worker slot count from the host's installed config."""
        mac = host["platform"].startswith("darwin")
        path = (f"{host['home']}/Library/LaunchAgents/com.brianduff.nativelink.plist"
                if mac else f"{host['home']}/nativelink/worker.json5")
        result = subprocess.run(
            ["ssh", *self.options, self.address(host), shlex.join(["cat", path])],
            check=True, stdout=subprocess.PIPE)
        return capacity(host, b"" if mac else result.stdout,
                        result.stdout if mac else b"")[0]

    def _installed_state_version(self, host, field="version"):
        root = str(Path(host["home"]) / "nativelink")
        code = (
            "import json, os, stat, sys\n"
            "root, field = sys.argv[1], sys.argv[2]\n"
            "if os.path.islink(root) or not os.path.isdir(root):\n"
            "    raise RuntimeError(f'missing nativelink directory: {root}')\n"
            "path = os.path.join(root, 'release-state.json')\n"
            "try:\n"
            "    st = os.lstat(path)\n"
            "except FileNotFoundError:\n"
            "    print('imported')\n"
            "    sys.exit(0)\n"
            "if not stat.S_ISREG(st.st_mode):\n"
            "    raise RuntimeError(f'unsafe release-state.json: {path}')\n"
            "fd = os.open(path, os.O_RDONLY | getattr(os, 'O_NOFOLLOW', 0))\n"
            "with os.fdopen(fd, 'r', encoding='utf-8') as f:\n"
            "    state = json.load(f)\n"
            "if not isinstance(state, dict):\n"
            "    raise ValueError('release-state.json must be a JSON object')\n"
            "version, release = state.get('version'), state.get('release')\n"
            "if field == 'binary_version' and isinstance(state.get(field), str) and state.get(field):\n"
            "    print(state[field])\n"
            "elif not version and not release:\n"
            "    print('imported')\n"
            "elif isinstance(version, str) and version:\n"
            "    print(version)\n"
            "else:\n"
            "    raise ValueError('release-state.json has release set without a valid version')\n"
        )
        result = subprocess.run(
            ["ssh", *self.options, self.address(host),
             shlex.join(["python3", "-c", code, root, field])],
            check=True, stdout=subprocess.PIPE, text=True)
        version = result.stdout.strip()
        from worker_policy import build_number
        build_number(version)
        return version

    def installed_version(self, host):
        return self._installed_state_version(host, "version")

    def installed_binary_version(self, host):
        return self._installed_state_version(host, "binary_version")

    def grant_command(self, host, release, team):
        # The controller's temporary secret files do not exist on the owner's
        # workstation. Use that workstation's configured key and pinned hosts.
        return shlex.join(["ssh", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes",
                           "-t", self.address(host), shlex.join([
            "python3", "-B", str(release / "runtime/install.py"), "grant_local_network",
            str(release), host["name"], team])])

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

    @staticmethod
    def _hub_target(hub_cfg):
        return {"name": hub_cfg["host"], "user": hub_cfg["user"]}

    def stage_hub(self, hub_cfg, archive, release, bootstrap, destination=None):
        target = self._hub_target(hub_cfg)
        root = Path(hub_cfg["install_dir"])
        incoming = destination.parent if destination is not None else root / "release-incoming"
        destination = destination or root / "releases" / release
        self.command(target, ["mkdir", "-p", incoming])
        self.copy(target, archive, incoming / "bundle.tar.gz")
        self.copy(target, bootstrap, incoming / "bundle.py")
        self.command(target, ["python3", "-B", incoming / "bundle.py", "unpack", incoming / "bundle.tar.gz",
                              digest(archive), destination])
        return destination

    def sync_worker_alerts(self, hub_cfg, archive, release, bootstrap):
        destination = Path(hub_cfg["install_dir"]) / "release-incoming" / f"alerts-{uuid.uuid4().hex}"
        try:
            self.stage_hub(hub_cfg, archive, release, bootstrap, destination=destination / "release")
            self.hub_install(hub_cfg, "sync-alerts", destination / "release")
        finally:
            # Worker releases must not accumulate unowned hub release trees.
            # Only this invocation's randomly named staging tree is removed.
            try:
                self.command(self._hub_target(hub_cfg), ["rm", "-rf", "--", destination])
            except Exception as error:
                print(
                    f"WARNING: failed to clean up temporary alert staging directory "
                    f"{destination}: {error}",
                    file=sys.stderr,
                    flush=True,
                )

    def record_latest(self, hub_cfg, kind, version, bootstrap, binary_version="",
                      binary_sha256="", source=""):
        target = self._hub_target(hub_cfg)
        root = Path(hub_cfg["install_dir"])
        incoming = root / "release-incoming"
        remote_bootstrap = incoming / f"bundle-record-{uuid.uuid4().hex}.py"
        self.command(target, ["mkdir", "-p", incoming])
        self.copy(target, bootstrap, remote_bootstrap)
        args = [
            "python3", "-B", remote_bootstrap, "record-latest",
            "--install-dir", root,
            "--kind", kind,
            "--version", version,
        ]
        if binary_version:
            args += ["--binary-version", binary_version]
        if binary_sha256:
            args += ["--binary-sha256", binary_sha256]
        if source:
            args += ["--source", source]
        try:
            self.command(target, args)
        finally:
            try:
                self.command(target, ["rm", "-f", remote_bootstrap])
            except Exception:
                pass

    def hub_install(self, hub_cfg, command, release, pending_release=None,
                    watch_seconds=None, tx_id=None, pending_tx_id=None):
        target = self._hub_target(hub_cfg)
        args = ["python3", "-B", release / "runtime/hub_install.py", command, release]
        if pending_release and pending_release != release:
            args += ["--pending-release", pending_release]
        if command == "deploy" and tx_id:
            args += ["--tx-id", tx_id]
        if command == "recover_pending" and pending_tx_id:
            args += ["--pending-tx-id", pending_tx_id]
        if command == "deploy" and watch_seconds is not None:
            args += ["--watch-seconds", str(watch_seconds)]
        try:
            self.command(target, args)
        except subprocess.CalledProcessError as error:
            if command == "deploy" and error.returncode == RESTORED_EXIT_CODE:
                raise DeployRestoredError(
                    f"Hub deploy failed on {hub_cfg['host']} and restored the previous hub"
                ) from error
            if command == "deploy" and error.returncode == ALERTS_SYNC_EXIT_CODE:
                raise HubAlertsSyncFailed(
                    f"Hub deploy committed on {hub_cfg['host']}, but Grafana alert sync failed"
                ) from error
            raise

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
            if command in ("deploy", "check_developer_tools") and error.returncode == DEVELOPER_TOOLS_EXIT_CODE:
                raise DeveloperToolsFailed(host["name"]) from error
            raise

    def config_changed(self, host, release, team):
        result = self.command(host, ["python3", "-B", release / "runtime/install.py",
                                    "config_status", release, host["name"], team], capture=True)
        return json.loads(result.stdout)["changed"]

    def prepare_config(self, host, release, team):
        result = self.command(host, ["python3", "-B", release / "runtime/install.py",
                                    "prepare_config", release, host["name"], team], capture=True)
        prepared = json.loads(result.stdout)["release"]
        return Path(prepared) if prepared else None


def annotate_installed_slots(hosts, transport):
    """Record each host's live installed slot count for pre-deploy scheduler checks."""
    for host in hosts:
        if "installed_slots" not in host:
            host["installed_slots"] = transport.installed_slots(host)


def fleet_ready(scheduler, hosts, ephemeral_hosts=(), allow_ephemeral=None, hub=None):
    if allow_ephemeral is None and hub is not None:
        allow_ephemeral = ephemeral_workers_enabled(hub=hub)
    workers = scheduler.workers()
    partition_fleet_workers(
        workers, hosts, ephemeral_hosts=ephemeral_hosts, allow_ephemeral=allow_ephemeral
    )
    for host in hosts:
        worker = scheduler.worker(host, expected_slots=registration_slots(host))
        if worker["is_paused"] or worker["is_draining"]:
            raise RuntimeError(f"Fleet already missing capacity: {host['name']}")


def rollout(hosts, releases, transport, scheduler, team, state_path, ephemeral_hosts=(),
            allow_ephemeral=None, hub=None, mode="binary"):
    if state_path.exists():
        raise RuntimeError(f"Interrupted rollout recorded in {state_path}; roll back that host first")
    fleet_ready(
        scheduler, hosts, ephemeral_hosts=ephemeral_hosts, allow_ephemeral=allow_ephemeral, hub=hub
    )
    targets = hosts
    if mode == "config":
        targets = []
        for host in hosts:
            if (host["name"] in releases
                    and transport.config_changed(host, releases[host["name"]], team)):
                targets.append(host)
            else:
                print(f"--- Skipping {host['name']}: rendered config unchanged", flush=True)
        if not targets:
            from worker_policy import SKIPPED
            reason = "rendered config is unchanged on every worker"
            print(f"Nothing was deployed: {reason}", flush=True)
            if marker := os.environ.get("NATIVELINK_WORKER_SKIP_FILE"):
                Path(marker).write_text(reason)
            sys.exit(SKIPPED)
    failures = []
    for host in targets:
        release = releases[host["name"]]
        try:
            transport.install(host, "preflight", release, team)
        except subprocess.CalledProcessError:
            failures.append(host["name"])
            if host["platform"].startswith("darwin"):
                print(f"Preflight failed on {host['name']}. For a Local Network denial, "
                      "run this from your workstation while viewing the Mac's screen:\n"
                      + transport.grant_command(host, release, team), flush=True)
    if failures:
        raise RuntimeError("Fleet preflight failed before any drain: " + ", ".join(failures))
    missing_grant = []
    for host in targets:
        # Check before every drain: an unrelated host failure must not combine
        # with this rollout to remove two hosts' capacity. A host that still
        # runs the last deployed slot count is not drift; one that matches
        # neither that count nor the newly declared count is.
        fleet_ready(
            scheduler, hosts, ephemeral_hosts=ephemeral_hosts,
            allow_ephemeral=allow_ephemeral, hub=hub,
        )
        release = releases[host["name"]]
        save(state_path, {"host": host["name"], "release": str(release)})
        print(f"--- Deploying {host['name']} from {release}", flush=True)
        try:
            transport.install(host, "deploy", release, team)
        except DeployRestoredError:
            state_path.unlink(missing_ok=True)
            raise
        except DeveloperToolsFailed:
            # The deploy committed and the worker is healthy; only the grant
            # is unproven. Keep rolling (a release must not be withheld from
            # the fleet over a performance grant), then fail the step by name.
            missing_grant.append(host["name"])
        if "installed_slots" in host:
            host["installed_slots"] = host["slots"]
        state_path.unlink()
    if missing_grant:
        annotate_developer_tools(missing_grant)
        raise RuntimeError("Rollout deployed every host, but the Developer Tools grant is missing "
                           "or unverified on: " + ", ".join(missing_grant))


def annotate_developer_tools(hosts):
    """Name the hosts missing the Developer Tools grant in the Buildkite build."""
    names = ", ".join(f"`{name}`" for name in hosts)
    message = (f"**NativeLink rollout finished, but these Mac workers are not shown to hold the "
               f"Developer Tools grant: {names}.** The new worker is deployed and healthy on every "
               f"host; macOS is still security-assessing every fresh executable their actions run, "
               f"which burns syspolicyd/XprotectService CPU. The per-host reason is in this step's "
               f"log. Fix on each named Mac: {DEVELOPER_TOOLS_FIX}.")
    if os.environ.get("BUILDKITE") != "true":
        return
    try:
        subprocess.run(["buildkite-agent", "annotate", "--style", "error",
                        "--context", "nativelink-developer-tools", message], check=True)
    except (OSError, subprocess.CalledProcessError) as error:
        # The step still fails below; a missing annotation must not hide that.
        print(f"Could not write the build annotation: {error}", flush=True)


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


def check_developer_tools(fleet, args, transport):
    """Measure one Mac's Developer Tools grant on its installed release; nothing is deployed."""
    host = next((h for h in fleet["hosts"] if h["name"] == args.host), None)
    if not host or not args.release:
        raise ValueError("--host (a Mac in hosts.json) and its installed --release are required")
    if not host["platform"].startswith("darwin"):
        raise ValueError("The Developer Tools grant applies only to Mac workers")
    path = Path(args.release)
    if path.parent != Path(host["home"]) / "nativelink/releases":
        raise ValueError("The check must name an installed release directory")
    try:
        transport.install(host, "check_developer_tools", path, args.team)
    except DeveloperToolsFailed as error:
        raise RuntimeError(f"{error} is not shown to hold the Developer Tools grant; "
                           "see the output above for the reason and the fix") from error


def rollout_hub(hub_cfg, release, transport, hub_state_path, worker_state_path=None,
                watch_seconds=None):
    if worker_state_path is not None and worker_state_path.exists():
        raise RuntimeError(
            f"Interrupted worker rollout recorded in {worker_state_path}; roll back that host first"
        )
    if hub_state_path.exists():
        # An earlier rollout whose automatic rollback could not be confirmed leaves
        # its fence behind even when the rollback restored a healthy hub. Clear it
        # when the running hub is provably the recorded pre-deploy installation, so
        # this approved rollout needs no separate rollback-hub restart.
        pending = json.loads(hub_state_path.read_text())
        print(
            f"--- Settling the interrupted hub rollout recorded in {hub_state_path} "
            "(no restart)",
            flush=True,
        )
        try:
            transport.hub_install(
                hub_cfg,
                "settle_pending",
                release,
                pending_release=Path(pending["release"]) if pending.get("release") else None,
            )
        except subprocess.CalledProcessError as error:
            raise RuntimeError(
                f"Interrupted hub rollout recorded in {hub_state_path} cannot be settled "
                "without restarting the hub; run rollback-hub first"
            ) from error
        hub_state_path.unlink()
    transport.hub_install(hub_cfg, "preflight", release)
    tx_id = uuid.uuid4().hex
    save(hub_state_path, {"host": hub_cfg["host"], "release": str(release), "tx_id": tx_id})
    print(f"--- Deploying NativeLink hub on {hub_cfg['host']} from {release}", flush=True)
    try:
        transport.hub_install(
            hub_cfg, "deploy", release, watch_seconds=watch_seconds, tx_id=tx_id
        )
    except (DeployRestoredError, HubAlertsSyncFailed):
        hub_state_path.unlink(missing_ok=True)
        raise
    hub_state_path.unlink()


def rollback_hub(hub_cfg, args, transport, hub_state_path):
    pending = json.loads(hub_state_path.read_text()) if hub_state_path.exists() else None
    release = args.release or (pending or {}).get("release")
    if not release:
        raise ValueError(
            "No pending hub rollout recorded; pass --release naming an installed hub release directory"
        )
    path = Path(release)
    if path.parent != Path(hub_cfg["install_dir"]) / "releases":
        raise ValueError("Hub rollback must name an installed hub release directory")
    pending_release = Path(pending["release"]) if pending else None
    pending_tx_id = (pending or {}).get("tx_id")
    transport.hub_install(
        hub_cfg,
        "recover_pending" if pending else "rollback",
        path,
        pending_release=pending_release,
        pending_tx_id=pending_tx_id,
    )
    if pending:
        hub_state_path.unlink()


def _record_latest_best_effort(transport, version, bootstrap, binary_version="",
                               binary_sha256="", source=""):
    """Best-effort drift metadata write; never aborts an approved worker rollout."""
    try:
        hub_cfg = _load_hub_cfg()
        transport.record_latest(
            hub_cfg,
            "approved",
            version,
            bootstrap,
            binary_version=binary_version,
            binary_sha256=binary_sha256,
            source=source,
        )
    except Exception as error:
        print(
            f"WARNING: failed to record latest approved release metadata on hub "
            f"(continuing worker rollout): {error}",
            file=sys.stderr,
            flush=True,
        )


def _load_hub_cfg(fleet=None):
    here = Path(__file__).resolve().parent
    hub_json5 = (here.parent / "hub.json5").read_text()
    return hub_config(here / "hub.json", hub_json5_text=hub_json5, fleet=fleet)


def _verify_linux_artifact(artifacts_dir, temp_dir, fleet, expected_hub_cfg=None):
    archive = artifacts_dir / "linux-x86_64.tar.gz"
    checksum = archive.with_suffix(".gz.sha256").read_text().split()[0]
    root = Path(temp_dir) / "linux-x86_64"
    unpack(archive, checksum, root)
    manifest = verify(root)
    if manifest["version"] != artifacts_dir.name:
        raise RuntimeError("Artifact version differs from selected release directory")
    if manifest["platform"] != "linux-x86_64":
        raise RuntimeError("Release platform is not linux-x86_64")
    if inventory(root / "hosts.json") != fleet:
        raise RuntimeError("Artifact inventory differs from controller checkout")
    artifact_hub = hub_config(
        root / "hub.json", hub_json5_text=(root / "hub/hub.json5").read_text(), fleet=fleet
    )
    if expected_hub_cfg is not None and artifact_hub != expected_hub_cfg:
        raise RuntimeError("Artifact hub config differs from controller checkout")
    return archive, root, manifest, artifact_hub


def _binary_version_best_effort(binary):
    try:
        proc = subprocess.run([str(binary), "--version"], check=True, text=True, capture_output=True)
        return proc.stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return ""


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "command",
        choices=(
            "deploy",
            "rollback",
            "grant-local-network",
            "check-developer-tools",
            "deploy-hub",
            "rollback-hub",
            "record-release",
        ),
    )
    parser.add_argument("--ci-policy", action="store_true")
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--mode", choices=("binary", "config"), default="binary")
    parser.add_argument("--host")
    parser.add_argument("--release", help="Installed version directory for one-host rollback or recovery")
    parser.add_argument("--identity", required=True, type=Path)
    parser.add_argument("--known-hosts", required=True, type=Path)
    parser.add_argument("--team", default="")
    parser.add_argument("--watch-seconds", type=int, default=None)
    args = parser.parse_args(argv)
    fleet = inventory(Path(__file__).with_name("hosts.json"))
    hub_commands = ("deploy-hub", "rollback-hub", "record-release")
    if args.command not in hub_commands and not re.fullmatch(r"[A-Z0-9]{10}", args.team or ""):
        raise ValueError("Expected Apple team ID is required")
    if args.command == "grant-local-network":
        if not args.host or not args.release or not Path(args.release).is_absolute():
            raise ValueError("--host and an absolute staged --release directory are required")
        host = next((h for h in fleet["hosts"] if h["name"] == args.host), None)
        if not host:
            raise ValueError(f"Unknown host: {args.host}")
        if Path(args.release).parent != Path(host["home"]) / "nativelink/releases":
            raise ValueError("Local Network grant must name an installed release directory")
        if not host["platform"].startswith("darwin"):
            raise ValueError("Local Network grants apply only to Mac workers")
        Transport(args.identity, args.known_hosts).command(host, [
            "python3", "-B", Path(args.release) / "runtime/install.py", "grant_local_network",
            args.release, host["name"], args.team], tty=True)
        return
    state_dir = controller_state_dir(fleet)
    state_dir.mkdir(exist_ok=True)
    state_path = state_dir / "pending.json"
    hub_state_path = state_dir / "hub-pending.json"
    bootstrap = Path(__file__).with_name("bundle.py")
    if args.command == "record-release":
        # Publish drift metadata and provision Grafana alerting before the worker
        # job can start. Neither touches NativeLink services or pending fences.
        # Alert sync takes the hub-side lock; metadata has its own lock.
        if not args.artifacts:
            raise ValueError("--artifacts is required")
        transport = Transport(args.identity, args.known_hosts)
        hub_cfg = _load_hub_cfg(fleet=fleet)
        with tempfile.TemporaryDirectory(dir=state_dir) as temp:
            archive, root, manifest, _ = _verify_linux_artifact(args.artifacts, temp, fleet, hub_cfg)
            transport.sync_worker_alerts(hub_cfg, archive, manifest["version"], bootstrap)
            hub_bin = root / "hub/nativelink"
            transport.record_latest(
                hub_cfg,
                "built",
                manifest["version"],
                bootstrap,
                binary_version=_binary_version_best_effort(hub_bin),
                binary_sha256=digest(hub_bin),
                source="main-build",
            )
        return
    with (state_dir / "fleet.lock").open("a") as lock:
        lock_mode = fcntl.LOCK_EX if (args.command == "deploy" and args.ci_policy) else (fcntl.LOCK_EX | fcntl.LOCK_NB)
        fcntl.flock(lock, lock_mode)
        transport = Transport(args.identity, args.known_hosts)
        if args.command == "rollback-hub":
            rollback_hub(_load_hub_cfg(fleet=fleet), args, transport, hub_state_path)
            return
        if args.command == "deploy-hub":
            if not args.artifacts:
                raise ValueError("--artifacts is required")
            if state_path.exists():
                raise RuntimeError("Recover pending worker host before deploying hub")
            hub_cfg = _load_hub_cfg(fleet=fleet)
            with tempfile.TemporaryDirectory(dir=state_dir) as temp:
                archive, root, manifest, _ = _verify_linux_artifact(
                    args.artifacts, temp, fleet, hub_cfg
                )
                hub_bin = root / "hub/nativelink"
                version = manifest["version"]
                staged = transport.stage_hub(hub_cfg, archive, version, bootstrap)
                transport.record_latest(
                    hub_cfg,
                    "approved",
                    version,
                    bootstrap,
                    binary_version=_binary_version_best_effort(hub_bin),
                    binary_sha256=digest(hub_bin),
                    source="hub",
                )
                rollout_hub(
                    hub_cfg,
                    staged,
                    transport,
                    hub_state_path,
                    worker_state_path=state_path,
                    watch_seconds=args.watch_seconds,
                )
            return
        scheduler = Scheduler(fleet["admin"])
        if args.command == "rollback":
            rollback_host(fleet, args, transport, state_path)
            return
        if args.command == "check-developer-tools":
            check_developer_tools(fleet, args, transport)
            return
        if not args.artifacts:
            raise ValueError("--artifacts is required")
        if state_path.exists():
            raise RuntimeError("Recover pending host before staging another release")
        if hub_state_path.exists():
            raise RuntimeError("Recover pending hub rollout before staging another release")
        if args.ci_policy:
            from worker_policy import SKIPPED, parse_auto_rollout, skip_reason
            reason = skip_reason(
                args.artifacts.name,
                [transport.installed_version(h) for h in fleet["hosts"]])
            if reason:
                automatic = parse_auto_rollout(os.environ.get("NATIVELINK_WORKER_AUTO_ROLLOUT", "1"))
                if automatic:
                    print(f"Skipping NativeLink worker rollout: {reason}", flush=True)
                else:
                    print(f"Nothing was deployed: {reason}", flush=True)
                if marker := os.environ.get("NATIVELINK_WORKER_SKIP_FILE"):
                    Path(marker).write_text(reason)
                sys.exit(SKIPPED)
        releases = {}
        version = None
        hub_bin_ver = ""
        hub_bin_sha = ""
        with tempfile.TemporaryDirectory(dir=state_dir) as temp:
            for platform in sorted({h["platform"] for h in fleet["hosts"]}):
                archive = args.artifacts / f"{platform}.tar.gz"
                checksum = archive.with_suffix(".gz.sha256").read_text().split()[0]
                root = Path(temp) / platform
                unpack(archive, checksum, root)
                manifest = verify(root)
                if manifest.get("mode", "binary") != args.mode:
                    raise RuntimeError("Artifact mode differs from selected rollout mode")
                if manifest["version"] != args.artifacts.name:
                    raise RuntimeError("Artifact version differs from selected release directory")
                if manifest["platform"] != platform or (version and version != manifest["version"]):
                    raise RuntimeError("Release platforms/versions do not match")
                version = manifest["version"]
                if inventory(root / "hosts.json") != fleet:
                    raise RuntimeError("Artifact inventory differs from controller checkout")
                if platform == "linux-x86_64" and (root / "hub/nativelink").is_file():
                    hub_bin_ver = _binary_version_best_effort(root / "hub/nativelink")
                    hub_bin_sha = digest(root / "hub/nativelink")
            if args.mode == "config":
                from selection import require_no_unshipped_binary
                repo = Path(__file__).resolve().parents[4]
                installed_binaries = {
                    h["name"]: transport.installed_binary_version(h) for h in fleet["hosts"]
                }
                require_no_unshipped_binary(repo, version, installed_binaries)
            hosts = copy.deepcopy(fleet["hosts"])
            ephemeral_hosts = copy.deepcopy(fleet.get("ephemeral_hosts", []))
            hub_cfg = _load_hub_cfg(fleet=fleet)
            allow_ephemeral = ephemeral_workers_enabled(hub=hub_cfg)
            annotate_installed_slots(hosts, transport)
            fleet_ready(
                scheduler, hosts, ephemeral_hosts=ephemeral_hosts, allow_ephemeral=allow_ephemeral
            )
            if args.mode == "binary":
                _record_latest_best_effort(
                    transport,
                    version,
                    bootstrap,
                    binary_version=hub_bin_ver,
                    binary_sha256=hub_bin_sha,
                    source="workers",
                )
            for host in hosts:
                archive = args.artifacts / f"{host['platform']}.tar.gz"
                staged = transport.stage(
                    host, archive, version + ("-config-input" if args.mode == "config" else ""),
                    bootstrap)
                if args.mode == "config":
                    staged = transport.prepare_config(host, staged, args.team)
                if staged:
                    releases[host["name"]] = staged
            rollout(
                hosts,
                releases,
                transport,
                scheduler,
                args.team,
                state_path,
                ephemeral_hosts=ephemeral_hosts,
                allow_ephemeral=allow_ephemeral,
                mode=args.mode,
            )


if __name__ == "__main__":
    main()
