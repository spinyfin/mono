"""Scheduler observations and draining for a single release transaction."""

import json
import subprocess
import time
import urllib.parse
import urllib.request

# The controller forwards the client API to this loopback port on each worker.
# Probes need only loopback access on a Mac; they do not introduce another
# local-network privacy grant alongside the signed worker's grant.
CLIENT_ENDPOINT = "http://127.0.0.1:19782"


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


def cas_probe(probe, endpoint):
    """One CAS-only health attempt: no scheduler or worker is consulted."""
    subprocess.run([str(probe), "cas", endpoint], check=True)


def cas_healthy(probe, endpoint, timeout=90):
    """Wait for the CAS role to accept writes, serve reads and find blobs."""
    until = time.monotonic() + timeout
    while True:
        try:
            cas_probe(probe, endpoint)
            return
        except (OSError, subprocess.CalledProcessError) as error:
            if time.monotonic() >= until:
                raise RuntimeError(
                    f"CAS server did not become healthy at {endpoint}: {error}") from error
            time.sleep(2)
