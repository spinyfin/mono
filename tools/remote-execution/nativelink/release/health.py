"""Scheduler observations and draining for a single release transaction."""

import json
import re
import subprocess
import time
import urllib.parse
import urllib.request

from config import ephemeral_workers_enabled

# The controller forwards the client API to this loopback port on each worker.
# Probes need only loopback access on a Mac; they do not introduce another
# local-network privacy grant alongside the signed worker's grant.
CLIENT_ENDPOINT = "http://127.0.0.1:19782"

_WORKER_UUID_ID = re.compile(
    r"^([a-z][a-z0-9-]*)-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
)
_WORKER_NAMED_ID = re.compile(r"^([a-z][a-z0-9-]*)-worker-[A-Za-z0-9_]+$")
_WORKER_TOKEN_ID = re.compile(r"^([a-z][a-z0-9-]*)-[0-9a-f]+$")


def parse_worker_id_host(worker_id):
    """Extract (host_prefix, is_structured_id) from a NativeLink scheduler worker id."""
    if not isinstance(worker_id, str) or not worker_id:
        return None, False
    for pattern in (_WORKER_UUID_ID, _WORKER_NAMED_ID):
        match = pattern.match(worker_id)
        if match:
            return match.group(1), True
    match = _WORKER_TOKEN_ID.match(worker_id)
    if match:
        return match.group(1), False
    return None, False


def partition_fleet_workers(workers, hosts, ephemeral_hosts=(), allow_ephemeral=None):
    """Validate and partition scheduler workers into required static vs approved ephemeral sets.

    Older static payloads (without worker_tier) and fork static payloads (worker_tier='local')
    are accepted for declared static hosts only. Approved ephemeral workers require both an
    explicitly configured name in ephemeral_hosts and worker_tier='spot' with matching worker id
    and OSFamily; prefix or tier alone never classifies an unknown, mismatched, or duplicate
    worker as optional.
    """
    enabled = ephemeral_workers_enabled() if allow_ephemeral is None else bool(allow_ephemeral)
    expected_static = {h["name"]: h for h in hosts}
    if len(expected_static) != len(hosts):
        raise ValueError("Duplicate host in static hosts configuration")
    approved_ephemeral = {}
    if enabled and ephemeral_hosts:
        for spec in ephemeral_hosts:
            name = spec["name"]
            if name in expected_static or name in approved_ephemeral:
                raise ValueError(f"Duplicate or colliding ephemeral host: {name}")
            if spec.get("tier") != "spot":
                raise ValueError(f"Ephemeral host {name} must declare tier 'spot'")
            approved_ephemeral[name] = spec

    known_hosts = set(expected_static) | set(approved_ephemeral)
    static_actual = []
    static_by_name = {}
    ephemeral_by_name = {}

    for worker in workers:
        props = worker.get("platform_properties") or {}
        host_name = props.get("worker-host")
        has_tier = "worker_tier" in props
        raw_tier = props.get("worker_tier")
        wid = worker.get("id")
        id_host, id_structured = parse_worker_id_host(wid)

        if isinstance(host_name, str) and host_name in approved_ephemeral:
            spec = approved_ephemeral[host_name]
            if host_name in ephemeral_by_name:
                raise RuntimeError(f"Duplicate ephemeral worker registration: {host_name}")
            if not isinstance(wid, str) or id_host != host_name:
                raise RuntimeError(
                    f"Ephemeral worker {host_name} has mismatched worker id {wid!r}"
                )
            if raw_tier != "spot":
                raise RuntimeError(
                    f"Ephemeral worker {host_name} has invalid worker_tier {raw_tier!r}; "
                    "expected 'spot'"
                )
            want_os = "macos" if spec["platform"].startswith("darwin") else "linux"
            if props.get("OSFamily") != want_os:
                raise RuntimeError(
                    f"Ephemeral worker {host_name} has mismatched OSFamily "
                    f"{props.get('OSFamily')!r}; expected {want_os!r}"
                )
            if "slots" in spec and worker.get("max_inflight_tasks") != spec["slots"]:
                raise RuntimeError(
                    f"Slot drift on ephemeral worker {host_name}: "
                    f"expected {spec['slots']}, got {worker.get('max_inflight_tasks')}"
                )
            ephemeral_by_name[host_name] = worker
        elif isinstance(host_name, str) and host_name in expected_static:
            if has_tier and raw_tier != "local":
                raise RuntimeError(
                    f"Static worker {host_name} has mismatched worker_tier {raw_tier!r}"
                )
            if (
                id_host is not None
                and (id_structured or id_host in known_hosts)
                and id_host != host_name
            ):
                raise RuntimeError(
                    f"Static worker {host_name} has mismatched worker id {wid!r}"
                )
            static_actual.append(host_name)
            static_by_name[host_name] = worker
        else:
            static_actual.append(host_name)

    if set(static_actual) != set(expected_static) or len(static_actual) != len(expected_static):
        all_actual = [(w.get("platform_properties") or {}).get("worker-host") for w in workers]
        raise RuntimeError(
            f"Fleet inventory mismatch: expected={sorted(expected_static)}, connected={all_actual}"
        )
    return {"static": static_by_name, "ephemeral": ephemeral_by_name}


def registration_slots(host):
    """Slot counts the scheduler may report for host during a planned capacity change.

    Declared slots come from hosts.json. installed_slots is the verified live
    config (matching the last deployed declaration) when the controller has
    read it. A registered count in this set is not drift; any other count is.
    """
    allowed = {host["slots"]}
    installed = host.get("installed_slots")
    if installed is not None:
        allowed.add(installed)
    return allowed


def _allowed_slots(host, expected_slots):
    if expected_slots is None:
        return (host["slots"],)
    if isinstance(expected_slots, int):
        return (expected_slots,)
    return tuple(expected_slots)


class Scheduler:
    def __init__(self, base):
        self.base = base.rstrip("/") + "/admin/scheduler/MAIN_SCHEDULER"
        self.http = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def workers(self):
        with self.http.open(self.base + "/workers", timeout=10) as response:
            return json.load(response)

    def worker(self, host, expected_slots=None):
        matches = [w for w in self.workers()
                   if w["platform_properties"].get("worker-host") == host["name"]]
        if len(matches) != 1:
            raise RuntimeError(f"Expected one registered worker for {host['name']}, got {len(matches)}")
        worker = matches[0]
        if worker["max_inflight_tasks"] not in _allowed_slots(host, expected_slots):
            raise RuntimeError(f"Slot drift on {host['name']}")
        return worker

    def set_drain(self, worker_id, enabled):
        path = f"/set_drain_worker/{urllib.parse.quote(worker_id, safe='')}/{int(enabled)}"
        with self.http.open(urllib.request.Request(self.base + path, data=b"", method="POST"),
                            timeout=10) as response:
            response.read()

    def drain(self, host, expected_slots=None):
        worker = self.worker(host, expected_slots=expected_slots)
        if worker["is_paused"] or worker["is_draining"]:
            raise RuntimeError(f"Worker already paused or draining: {host['name']}")
        try:
            self.set_drain(worker["id"], True)
            until = time.monotonic() + 2700
            while time.monotonic() < until:
                current = self.worker(host, expected_slots=expected_slots)
                if current["id"] != worker["id"] or not current["is_draining"]:
                    raise RuntimeError("Worker changed while draining")
                if current["running_actions"] == 0:
                    return worker["id"]
                time.sleep(2)
            raise RuntimeError("Worker did not drain in 45 minutes")
        except BaseException:
            self.set_drain(worker["id"], False)
            raise

    def healthy(self, host, probe, old_id, expected_slots=None):
        until = time.monotonic() + 90
        while True:
            try:
                worker = self.worker(host, expected_slots=expected_slots)
                if (worker["id"] != old_id and not worker["is_paused"]
                        and not worker["is_draining"]):
                    break
            except (RuntimeError, OSError):
                pass
            if time.monotonic() >= until:
                raise RuntimeError(f"New worker did not register: {host['name']}")
            time.sleep(2)
        os_name = "macos" if host["platform"].startswith("darwin") else "linux"
        subprocess.run([str(probe), CLIENT_ENDPOINT, host["name"], os_name, worker["id"]], check=True)
        if self.worker(host, expected_slots=expected_slots)["id"] != worker["id"]:
            raise RuntimeError("Worker restarted during health action")
        return worker["id"]
