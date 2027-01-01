#!/usr/bin/env python3
"""Refuse (exit 78) to start an Azure Spot worker that is not confined to Linux tests."""
import hashlib, json, os, re, socket, sys
from pathlib import Path

EX_CONFIG = 78
PRODUCER = "mono-re/tools/remote-execution/nativelink/spot_routing_attestation.py"
EXACT_KEYS = ("OSFamily", "local_only", "worker_tier", "worker-host")

def _parse_json5(text):
    stripped = re.sub(
        r'"(?:\\.|[^"\\])*"|(//[^\n]*)',
        lambda m: "" if m.group(1) else m.group(0),
        text,
    )
    quoted = re.sub(
        r'"(?:\\.|[^"\\])*"|([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)',
        lambda m: f'{m.group(1)}"{m.group(2)}"{m.group(3)}' if m.group(2) else m.group(0),
        stripped,
    )
    return json.loads(
        re.sub(
            r'"(?:\\.|[^"\\])*"|,\s*([}\]])',
            lambda m: m.group(1) if m.group(1) else m.group(0),
            quoted,
        )
    )

def need(ok, message):
    if not ok:
        raise RuntimeError(message)

def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()

def check_worker(cfg, host):
    need(re.fullmatch(r"[a-z]+", host), f"invalid Spot hostname {host!r}; expected ^[a-z]+$ until mono#5401 is deployed")
    workers = cfg.get("workers") or []
    need(len(workers) == 1 and "local" in workers[0], "expected exactly one local worker entry in worker.json5")
    local = workers[0]["local"]
    need(local.get("name") == f"{host}-", f"worker name prefix {local.get('name')!r} must be '{host}-'")
    need(local.get("entrypoint", "").endswith("/nativelink/action-sandbox.sh"), "worker entrypoint is not action-sandbox.sh")
    uri = (local.get("worker_api_endpoint") or {}).get("uri", "")
    need(uri.startswith(("grpc://", "grpcs://")) and ".local:" not in uri and "127.0.0.1" not in uri,
         f"worker_api_endpoint {uri!r} must use the private non-LAN hub endpoint")
    props = local.get("platform_properties") or {}
    for key, want in (("worker-host", host), ("OSFamily", "linux"), ("worker_tier", "spot")):
        got = (props.get(key) or {}).get("values")
        need(got == [want], f"{key} property {got!r} must equal [{want!r}]; the worker would not be confined to Linux tests")
    need("local_only" not in props, "a Spot worker must not declare local_only")
    return uri

def check_attestation(att, host, uri, worker_config, producer, version):
    for key, want in (
        ("schema", "nativelink-spot-routing/v1"),
        ("host", host),
        ("scheduler", "MAIN_SCHEDULER"),
        ("worker_api_uri", uri),
        ("worker_config_sha256", sha256(worker_config)),
        ("producer_sha256", sha256(producer)),
        ("hub_version", version),
        ("property_types", {key: "exact" for key in EXACT_KEYS}),
    ):
        need(att.get(key) == want, f"routing attestation {key} is {att.get(key)!r}, expected {want!r}; produce a new attestation")
    need(re.fullmatch(r"[0-9a-f]{40}", str(att.get("mono_commit"))), "routing attestation has no 40-hex mono_commit")
    need(re.fullmatch(r"[0-9a-f]{64}", str(att.get("hub_config_sha256"))), "routing attestation has no hub_config_sha256")
    spot = att.get("spot_spillover") or {}
    hosts, held = spot.get("spot_hosts"), spot.get("quarantined_hosts")
    need(isinstance(spot.get("enabled"), bool), "spot_spillover.enabled is not recorded")
    need(isinstance(hosts, list) and host in hosts, f"{host!r} is not an exact entry in spot_hosts {hosts!r}")
    need(isinstance(held, list) and set(held) <= set(hosts), "quarantined_hosts must be a subset of spot_hosts")
    need(spot.get("quarantine_on_connect") is True, "quarantine_on_connect must be true")
    static = att.get("static_workers")
    need(isinstance(static, list) and static, "routing attestation lists no static workers")
    for row in static:
        name = row.get("worker-host")
        need(name and name not in hosts and row.get("worker_tier") == "local" and row.get("local_only") == "1",
             f"static worker {row!r} is not marked worker_tier=local, local_only=1 with its own worker-host")

def check_upload(record):
    need(record.get("received_mbps", 0) >= record.get("required_mbps", 0) >= 155, "sustained upload gate (E9) has not passed")

def verify(home, host):
    base = home / "nativelink"
    uri = check_worker(_parse_json5((base / "worker.json5").read_text()), host)
    check_upload(json.loads((base / "upload-gate.json").read_text()))
    need((home / PRODUCER).is_file(), "routing attestation producer is missing from ~/mono-re; pull that checkout to the attesting commit before admission")
    need((base / "test-only-routing.json").is_file(), "missing routing attestation; Spot admission stays blocked")
    check_attestation(
        json.loads((base / "test-only-routing.json").read_text()), host, uri, base / "worker.json5",
        home / PRODUCER, json.loads((base / "release-state.json").read_text())["nativelink_version"])

if __name__ == "__main__":
    home = Path(os.environ.get("NL_CHECK_HOME", str(Path.home())))
    host = os.environ.get("NL_CHECK_HOST") or socket.gethostname().split(".")[0]
    try:
        verify(home, host)
    except Exception as exc:
        print(f"check-spot-admission: BLOCKED: {exc}", file=sys.stderr)
        raise SystemExit(EX_CONFIG)
    print(f"SPOT_TEST_ONLY_ADMISSION_OK host={host}")
