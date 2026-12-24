"""Shared NativeLink worker identity parsing and per-worker classification.

Stdlib-only so the hub exporter, hub-health.sh, release health checks, and
hub install can all load the same contract. Counting and readiness policy stay
in each consumer.
"""
from collections import namedtuple
import json
import os
import re

HOST_NAME_RE = re.compile(r"[a-z][a-z0-9-]*")
VALID_PLATFORMS = frozenset(("darwin-arm64", "linux-x86_64"))
_WORKER_UUID_ID = re.compile(
    r"^([a-z][a-z0-9-]*)-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
)
_WORKER_NAMED_ID = re.compile(r"^([a-z][a-z0-9-]*)-worker-[A-Za-z0-9_]+$")
_WORKER_TOKEN_ID = re.compile(r"^([a-z][a-z0-9-]*)-[0-9a-f]+$")
_WORKER_FALLBACK_ID = re.compile(r"^([a-z][a-z0-9-]*)-[^-]+$")
_JOURNAL_WORKER_ID_RE = re.compile(r'"worker_id"\s*:\s*"([^"]+)"')

KIND_STATIC = "static"
KIND_EPHEMERAL = "ephemeral"
KIND_UNEXPECTED = "unexpected"

EXPECTED_WORKERS_HELP = (
    "Expected required static workers (NL_HEALTH_EXPECTED_WORKERS from hub.env)."
)

Classification = namedtuple(
    "Classification",
    ("kind", "host", "reason", "worker_id", "os_family", "slots"),
)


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


def expected_os_family(platform):
    """Map a hosts.json platform string to the scheduler OSFamily value."""
    if not isinstance(platform, str) or not platform:
        return None
    return "macos" if platform.startswith("darwin") else "linux"


def parse_csv_hosts(raw, label="worker", with_reason=False):
    """Parse a comma-separated worker-host list.

    Returns (names, ok), or (names, ok, reason) when with_reason is true.
    """
    raw = (raw or "").strip()
    if not raw:
        return (frozenset(), True, "") if with_reason else (frozenset(), True)
    seen = set()
    for token in raw.split(","):
        if not HOST_NAME_RE.fullmatch(token) or token in seen:
            reason = f"invalid or duplicate {label} entry: {token!r}"
            return (frozenset(), False, reason) if with_reason else (frozenset(), False)
        seen.add(token)
    names = frozenset(seen)
    return (names, True, "") if with_reason else (names, True)


def specs_from_names(names):
    """Build name-only specs when platform/slots are unknown (CSV config)."""
    return {name: {"name": name} for name in names}


def parse_ephemeral_specs(raw):
    """Parse comma-separated name:platform[:slots] ephemeral worker specs.

    Returns (specs_dict, ok).
    """
    raw = (raw or "").strip()
    if not raw:
        return {}, True
    specs = {}
    for token in raw.split(","):
        parts = token.split(":")
        if len(parts) not in (2, 3):
            return {}, False
        name, platform = parts[0], parts[1]
        if not HOST_NAME_RE.fullmatch(name) or name in specs:
            return {}, False
        if platform not in VALID_PLATFORMS:
            return {}, False
        spec = {"name": name, "platform": platform, "tier": "spot"}
        if len(parts) == 3:
            slots_raw = parts[2]
            if not slots_raw.isdigit() or int(slots_raw) <= 0:
                return {}, False
            spec["slots"] = int(slots_raw)
        specs[name] = spec
    return specs, True


def ephemeral_workers_state(env=None):
    """Return (enabled, config_ok) for NL_HEALTH_EPHEMERAL_WORKERS_ENABLED."""
    source = os.environ if env is None else env
    raw = source.get("NL_HEALTH_EPHEMERAL_WORKERS_ENABLED", "1")
    raw = "" if raw is None else str(raw).strip()
    if raw == "0":
        return False, True
    if raw in ("", "1"):
        return True, True
    return True, False


def fleet_worker_config(env=None, with_reason=False):
    """Load configured static and approved ephemeral specs.

    Returns (static_specs, ephemeral_specs, config_ok), or those three values
    plus an error reason when with_reason is true. An ephemeral list without a
    static list is config_ok=False so unknown legacy workers cannot be counted
    as required static capacity.
    """
    def result(static, ephemeral, ok, reason=""):
        return (static, ephemeral, ok, reason) if with_reason else (static, ephemeral, ok)

    source = os.environ if env is None else env
    enabled, switch_ok = ephemeral_workers_state(source)
    if not enabled:
        return result({}, {}, True)
    if not switch_ok:
        return result({}, {}, False, "NL_HEALTH_EPHEMERAL_WORKERS_ENABLED must be 0 or 1")

    static_names, static_ok, static_reason = parse_csv_hosts(
        source.get("NL_HEALTH_STATIC_WORKERS", ""),
        label="NL_HEALTH_STATIC_WORKERS",
        with_reason=True,
    )
    ephemeral_names, eph_ok, eph_reason = parse_csv_hosts(
        source.get("NL_HEALTH_EPHEMERAL_WORKERS", ""),
        label="NL_HEALTH_EPHEMERAL_WORKERS",
        with_reason=True,
    )
    parsed_eph_specs, eph_specs_ok = parse_ephemeral_specs(
        source.get("NL_HEALTH_EPHEMERAL_SPECS", "")
    )
    if not static_ok:
        return result({}, {}, False, static_reason)
    if not eph_ok:
        return result({}, {}, False, eph_reason)
    if not eph_specs_ok:
        return result({}, {}, False, "invalid NL_HEALTH_EPHEMERAL_SPECS")

    static_specs = specs_from_names(static_names)
    if parsed_eph_specs:
        if ephemeral_names and ephemeral_names != set(parsed_eph_specs):
            return result(
                {}, {}, False,
                "NL_HEALTH_EPHEMERAL_WORKERS and NL_HEALTH_EPHEMERAL_SPECS differ",
            )
        ephemeral_specs = parsed_eph_specs
    else:
        ephemeral_specs = specs_from_names(ephemeral_names)

    overlap = sorted(set(static_specs) & set(ephemeral_specs))
    if overlap:
        return result(
            {}, {}, False,
            "NL_HEALTH_STATIC_WORKERS and NL_HEALTH_EPHEMERAL_WORKERS "
            f"overlap: {overlap}",
        )
    if ephemeral_specs and not static_specs:
        return result(
            {}, {}, False,
            "NL_HEALTH_EPHEMERAL_WORKERS requires a non-empty "
            "NL_HEALTH_STATIC_WORKERS list",
        )
    raw_exp = (source.get("NL_HEALTH_EXPECTED_WORKERS") or "").strip()
    if raw_exp and static_specs:
        if not raw_exp.isdigit():
            return result(
                static_specs, {}, False,
                f"invalid NL_HEALTH_EXPECTED_WORKERS: {raw_exp!r}",
            )
        if int(raw_exp) != len(static_specs):
            return result(
                static_specs, {}, False,
                f"NL_HEALTH_EXPECTED_WORKERS ({raw_exp}) differs from "
                f"NL_HEALTH_STATIC_WORKERS count ({len(static_specs)})",
            )
    return result(static_specs, ephemeral_specs, True)


def extract_host_label(props, wid):
    """Return (label, prop_host_or_None, prop_host_ok) for metric series."""
    if "worker-host" in props:
        raw_host = props.get("worker-host")
        if isinstance(raw_host, str) and HOST_NAME_RE.fullmatch(raw_host):
            return raw_host, raw_host, True
        return "unknown", None, False
    id_host, _ = parse_worker_id_host(wid)
    if id_host:
        return id_host, None, True
    match = _WORKER_FALLBACK_ID.match(wid) if isinstance(wid, str) else None
    return (match.group(1) if match else "unknown"), None, True


def extract_journal_worker_id(line):
    """Pull worker_id from a NativeLink JSON journal line, or None."""
    if not isinstance(line, str) or not line:
        return None
    try:
        parsed = json.loads(line)
        if isinstance(parsed, dict):
            fields = parsed.get("fields")
            if isinstance(fields, dict) and isinstance(fields.get("worker_id"), str):
                return fields["worker_id"]
            if isinstance(parsed.get("worker_id"), str):
                return parsed["worker_id"]
    except (ValueError, TypeError):
        pass
    match = _JOURNAL_WORKER_ID_RE.search(line)
    return match.group(1) if match else None


def _id_mismatch(prop_host, id_host, id_structured, known_hosts):
    return bool(
        prop_host
        and id_host
        and (id_structured or id_host in known_hosts)
        and id_host != prop_host
    )


def _spec_os_slots_reason(prefix, host_name, spec, props, worker):
    """Return a mismatch reason when the spec declares platform and/or slots."""
    want_os = expected_os_family(spec.get("platform"))
    if want_os is not None and props.get("OSFamily") != want_os:
        return (
            f"{prefix} {host_name} has mismatched OSFamily "
            f"{props.get('OSFamily')!r}; expected {want_os!r}"
        )
    if "slots" in spec and worker.get("max_inflight_tasks") != spec["slots"]:
        kind = "ephemeral worker" if prefix.startswith("Ephemeral") else "static worker"
        return (
            f"Slot drift on {kind} {host_name}: "
            f"expected {spec['slots']}, got {worker.get('max_inflight_tasks')}"
        )
    return None


def classify_worker(
    worker,
    static_specs,
    ephemeral_specs,
    seen_static,
    seen_ephemeral,
    enabled=True,
):
    """Classify one scheduler worker against approved static and ephemeral specs.

    `static_specs` / `ephemeral_specs` map worker-host name to a spec dict.
    OSFamily is checked when the spec includes `platform`; slot count is
    checked when the spec includes `slots`. Duplicate detection uses the
    caller-owned `seen_static` / `seen_ephemeral` sets, which this function
    updates for accepted workers.
    """
    props = worker.get("platform_properties") or {}
    wid = worker.get("id") if isinstance(worker.get("id"), str) else ""
    os_family = props.get("OSFamily") if isinstance(props.get("OSFamily"), str) else ""
    slots = worker.get("max_inflight_tasks")
    host_name = props.get("worker-host")
    has_tier = "worker_tier" in props
    raw_tier = props.get("worker_tier")
    id_host, id_structured = parse_worker_id_host(wid)
    known_hosts = set(static_specs) | set(ephemeral_specs)

    def unexpected(host, reason):
        return Classification(KIND_UNEXPECTED, host, reason, wid, os_family, slots)

    if not enabled:
        label, _, _ = extract_host_label(props, wid)
        return Classification(KIND_STATIC, label, "", wid, os_family, slots)

    if isinstance(host_name, str) and host_name in ephemeral_specs:
        spec = ephemeral_specs[host_name]
        if host_name in seen_ephemeral:
            return unexpected(host_name, f"Duplicate ephemeral worker registration: {host_name}")
        if not wid or id_host != host_name:
            return unexpected(
                host_name,
                f"Ephemeral worker {host_name} has mismatched worker id {wid or 'missing'!r}",
            )
        if raw_tier != "spot":
            return unexpected(
                host_name,
                f"Ephemeral worker {host_name} has invalid worker_tier {raw_tier!r}; "
                "expected 'spot'",
            )
        mismatch = _spec_os_slots_reason("Ephemeral worker", host_name, spec, props, worker)
        if mismatch:
            return unexpected(host_name, mismatch)
        seen_ephemeral.add(host_name)
        return Classification(KIND_EPHEMERAL, host_name, "", wid, os_family, slots)

    if isinstance(host_name, str) and host_name in static_specs:
        if has_tier and raw_tier != "local":
            return unexpected(
                host_name,
                f"Static worker {host_name} has mismatched worker_tier {raw_tier!r}",
            )
        if _id_mismatch(host_name, id_host, id_structured, known_hosts):
            return unexpected(
                host_name, f"Static worker {host_name} has mismatched worker id {wid!r}"
            )
        if host_name in seen_static:
            return unexpected(host_name, f"duplicate worker registration for {host_name}")
        seen_static.add(host_name)
        return Classification(KIND_STATIC, host_name, "", wid, os_family, slots)

    label, prop_host, prop_host_ok = extract_host_label(props, wid)
    if not prop_host_ok:
        return unexpected(label, f"worker {wid or 'unknown'} has invalid worker-host {host_name!r}")
    if _id_mismatch(prop_host, id_host, id_structured, known_hosts):
        return unexpected(prop_host, f"worker {prop_host} has mismatched worker id {wid}")
    if has_tier and raw_tier == "spot":
        return unexpected(label, f"unapproved spot worker connected: {label}")
    if has_tier and raw_tier != "local":
        return unexpected(label, f"worker {label} reported invalid worker_tier={raw_tier!r}")
    if static_specs:
        return unexpected(label, f"unexpected worker connected: {label or wid or 'unknown'}")
    if label and label != "unknown" and label in seen_static:
        return unexpected(label, f"duplicate worker registration for {label}")
    if label and label != "unknown":
        seen_static.add(label)
    return Classification(KIND_STATIC, label, "", wid, os_family, slots)
