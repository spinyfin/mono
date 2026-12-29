"""Render reviewed host settings; never size a worker from hardware guesses."""

import json
import os
from pathlib import Path
import plistlib
import re

import log_service


_HOST_NAME = re.compile(r"[a-z][a-z0-9-]*")
VALID_WORKER_TIERS = ("local", "spot")
EPHEMERAL_ROLLBACK_ENV = "NL_HEALTH_EPHEMERAL_WORKERS_ENABLED"
_RENDERED_HEALTH_ENV_KEYS = frozenset((
    "NL_HEALTH_EXPECTED_WORKERS",
    "NL_HEALTH_STATIC_WORKERS",
    "NL_HEALTH_EPHEMERAL_WORKERS",
    "NL_HEALTH_EPHEMERAL_SPECS",
))


def ephemeral_workers_enabled(env=None, hub=None):
    """Return True unless the runtime rollback switch disables ephemeral worker handling."""
    source = os.environ if env is None else env
    raw = source.get(EPHEMERAL_ROLLBACK_ENV)
    if raw is None and isinstance(hub, dict):
        hub_val = (hub.get("health_env") or {}).get(EPHEMERAL_ROLLBACK_ENV)
        if hub_val is not None:
            raw = str(hub_val)
    if raw is None:
        return True
    val = str(raw).strip()
    if val == "1":
        return True
    if val == "0":
        return False
    raise ValueError(f"Invalid {EPHEMERAL_ROLLBACK_ENV}: {raw!r} (expected '0' or '1')")


# Linux worker.json5 is the shared template for every Linux host. Slot counts
# come from hosts.json; the template's literals are not part of the contract.
_LINUX_SLOT_TASKS = re.compile(r"max_inflight_tasks: \d+")
_LINUX_SLOT_CPU = re.compile(r'cpu_count: \{ values: \["\d+"\] \}')
# The template declares a static worker's tier; a Spot worker replaces these two.
_LINUX_TIER_LINE = re.compile(r'^([ \t]*worker_tier: \{ values: \[)"local"(\] \},)$', re.M)
_LINUX_LOCAL_ONLY_LINE = re.compile(r'^[ \t]*local_only: \{ values: \["1"\] \},\n', re.M)


def _replace_linux_slots(text, slots):
    text, n_tasks = _LINUX_SLOT_TASKS.subn(f"max_inflight_tasks: {slots}", text)
    text, n_cpu = _LINUX_SLOT_CPU.subn(
        f'cpu_count: {{ values: ["{slots}"] }}', text)
    if n_tasks != 1 or n_cpu != 1:
        raise ValueError("Linux worker template must set max_inflight_tasks and cpu_count once")
    return text


def inventory(path):
    value = json.loads(Path(path).read_text()) if not isinstance(path, dict) else copy_json_dict(path)
    if not re.fullmatch(r"[a-z][a-z0-9_-]*", value.get("controller_user", "")):
        raise ValueError("Invalid or missing controller_user")
    hub_name = value.get("hub", "")
    names = set()
    for host in value["hosts"]:
        name = host["name"]
        if not _HOST_NAME.fullmatch(name) or name in names:
            raise ValueError(f"Invalid or duplicate host: {name}")
        names.add(name)
        if "tier" in host and host["tier"] != "local":
            raise ValueError(f"Static host {name} must have tier 'local', got {host['tier']!r}")
        if not re.fullmatch(r"[a-z][a-z0-9_-]*", host["user"]):
            raise ValueError(f"Invalid login user for {name}")
        if host["platform"] not in ("darwin-arm64", "linux-x86_64"):
            raise ValueError(f"Unsupported platform: {host['platform']}")
        if not re.fullmatch(r"[a-zA-Z0-9._-]+", host.get("hub_host", "")):
            raise ValueError(f"Invalid hub_host for {name}")
        if not host["platform"].startswith("darwin") and not isinstance(
                host.get("remote_cache_compression"), bool):
            raise ValueError(f"Invalid remote_cache_compression for {name}")
        if host["platform"].startswith("darwin"):
            for key in ("log_max_bytes", "log_backups"):
                if type(host.get(key)) is not int or host[key] <= 0:
                    raise ValueError(f"Invalid {key} for {name}")
        if host["slots"] <= 0 or host["store_cap"] <= 0:
            raise ValueError(f"Invalid capacity: {name}")
        if "previous_slots" in host:
            prev = host["previous_slots"]
            if isinstance(prev, bool) or not isinstance(prev, int) or prev <= 0:
                raise ValueError(f"Invalid previous_slots: {name}")
        for key in ("home", "data", *(["previous_data"] if "previous_data" in host else [])):
            raw_path = host[key]
            if not isinstance(raw_path, str) or not raw_path:
                raise ValueError(f"Invalid {key}: {raw_path!r}")
            path_obj = Path(raw_path)
            if not path_obj.is_absolute() or ".." in path_obj.parts:
                raise ValueError(f"Invalid {key}: {path_obj}")
            if key in ("data", "previous_data") and path_obj.parts[:2] == ("/", "Volumes"):
                if len(path_obj.parts) < 4:
                    raise ValueError(
                        f"Invalid {key}: {path_obj} (must be a subdirectory inside /Volumes/<volume>)"
                    )
        if "previous_data" in host and host["previous_data"] == host["data"]:
            raise ValueError(f"Invalid previous_data for {name}: matches data")
    if "canary_hosts" in value:
        canary_hosts = value["canary_hosts"]
        if not isinstance(canary_hosts, list) or not canary_hosts:
            raise ValueError("canary_hosts must be a non-empty list")
        seen_canary = set()
        for item in canary_hosts:
            if not isinstance(item, str) or item not in names or item in seen_canary:
                raise ValueError(f"Invalid or duplicate canary_hosts entry: {item!r}")
            seen_canary.add(item)
        if len(seen_canary) >= len(names):
            raise ValueError("canary_hosts must be a strict subset of static hosts")
    if "ephemeral_hosts" in value:
        ephemeral_hosts = value["ephemeral_hosts"]
        if not isinstance(ephemeral_hosts, list):
            raise ValueError("ephemeral_hosts must be a list")
        allowed_keys = {"name", "platform", "tier", "slots"}
        for ephemeral in ephemeral_hosts:
            if not isinstance(ephemeral, dict):
                raise ValueError("Each ephemeral_hosts entry must be a JSON object")
            extra_keys = set(ephemeral) - allowed_keys
            if extra_keys:
                raise ValueError(
                    f"Unsupported ephemeral_hosts key(s) on {ephemeral.get('name')!r}: "
                    f"{sorted(extra_keys)}"
                )
            name = ephemeral.get("name", "")
            if (
                not isinstance(name, str)
                or not _HOST_NAME.fullmatch(name)
                or name in names
                or name == hub_name
            ):
                raise ValueError(f"Invalid or colliding ephemeral host: {name!r}")
            names.add(name)
            if ephemeral.get("platform") not in ("darwin-arm64", "linux-x86_64"):
                raise ValueError(
                    f"Unsupported ephemeral platform for {name}: {ephemeral.get('platform')!r}"
                )
            if ephemeral.get("tier") != "spot":
                raise ValueError(
                    f"Ephemeral host {name} must declare tier 'spot', got {ephemeral.get('tier')!r}"
                )
            if "slots" in ephemeral:
                slots = ephemeral["slots"]
                if isinstance(slots, bool) or not isinstance(slots, int) or slots <= 0:
                    raise ValueError(f"Invalid ephemeral slots for {name}: {slots!r}")
    return value


def copy_json_dict(mapping):
    if not isinstance(mapping, dict):
        raise ValueError("Expected a JSON object")
    return json.loads(json.dumps(mapping))


def macos_config_env_refs(text):
    """Environment variables worker-macos.json5 expands as ${NL_...}."""
    return set(re.findall(r"\$\{(NL_[A-Z0-9_]+)\}", text))


def check_macos_plist_env(plist, required):
    env = plist.get("EnvironmentVariables") or {}
    missing = [key for key in sorted(required) if key not in env]
    if missing:
        raise ValueError(
            "Rendered macOS plist is missing required worker env keys: " + ", ".join(missing))


def check_rendered_macos_service(service, config_text):
    check_macos_plist_env(plistlib.loads(service), macos_config_env_refs(config_text))


def _replace_in_strings(value, token, replacement):
    """Rewrite token only in string values, never in dict keys."""
    if isinstance(value, dict):
        return {key: _replace_in_strings(item, token, replacement) for key, item in value.items()}
    if isinstance(value, list):
        return [_replace_in_strings(item, token, replacement) for item in value]
    if isinstance(value, str):
        return value.replace(token, replacement)
    return value


def _worker_tier(host):
    tier = host.get("tier", "local")
    if tier not in VALID_WORKER_TIERS:
        raise ValueError(f"{host['name']}: unknown worker tier {tier!r}")
    if tier == "spot" and not host["platform"].startswith("linux"):
        raise ValueError(f"{host['name']}: only a Linux worker can have tier 'spot'")
    return tier


def _make_linux_spot(text):
    """Replace the static template's tier labels with a Spot worker's."""
    text, n_tier = _LINUX_TIER_LINE.subn(r'\1"spot"\2', text)
    text, n_local_only = _LINUX_LOCAL_ONLY_LINE.subn("", text)
    if n_tier != 1 or n_local_only != 1:
        raise ValueError("Linux worker template must declare worker_tier=local and local_only=1 once each")
    return text


def render(host, source):
    """Return destination-relative files. Config settings come only from the host entry."""
    home = host["home"]
    tier = _worker_tier(host)
    if host["platform"].startswith("darwin"):
        # Parse first, then set per-host fields on the dict. Blind XML substring
        # replace rewrites keys such as NL_WORKER_NAME when the token is WORKER_NAME.
        plist = _replace_in_strings(
            plistlib.loads((source / "com.brianduff.nativelink.plist").read_bytes()),
            "USER_HOME", home)
        env = plist["EnvironmentVariables"]
        env.update(NL_WORKER_NAME=host["name"],
                   NL_HUB_CLIENT_ADDRESS=f"{host['hub_host']}:50051",
                   NL_HUB_WORKER_ADDRESS=f"{host['hub_host']}:50061",
                   NL_WORKER_HOME=f"{home}/nativelink",
                   NL_WORKER_DATA=host["data"], NL_WORKER_SLOTS=str(host["slots"]),
                   NL_WORKER_STORE_MAX_BYTES=str(host["store_cap"]))
        worker = source / "worker-macos.json5"
        check_macos_plist_env(plist, macos_config_env_refs(worker.read_text()))
        logging_files = log_service.render(host, source, plist)
        return {
            **logging_files,
            "worker-macos.json5": worker.read_bytes(),
            "action-env.sh": (source / "action-env.sh").read_bytes(),
            "service": plistlib.dumps(plist),
        }
    # The existing Linux config supplies the sandbox, timeouts, stores and
    # routing. Per-host differences (hub address, compression, slots, cap,
    # store path) are declared explicitly in hosts.json.
    text = (source / "headcrash-worker/worker.json5").read_text()
    text = text.replace("/mnt/ssd/nativelink-linux-worker/v1.8", host["data"])
    text = text.replace("headcrash", host["name"])
    text = _replace_linux_slots(text, host["slots"])
    if tier == "spot":
        text = _make_linux_spot(text)
    text = text.replace("max_bytes: 150000000000", f"max_bytes: {host['store_cap']}")
    text = text.replace("127.0.0.1", host["hub_host"])
    compression = "true" if host["remote_cache_compression"] else "false"
    text = text.replace("experimental_remote_cache_compression: false",
                        f"experimental_remote_cache_compression: {compression}")
    # A final drop-in changes only ExecStart, retaining every host's existing
    # resource limits and service settings intact.
    service = f"[Service]\nExecStart=\nExecStart={home}/nativelink/nativelink {home}/nativelink/worker.json5\n"
    return {"worker.json5": text.encode(), "service": service.encode()}


def capacity(host, config, service):
    """Read the live capacity/path before any drain; drift requires a repo edit."""
    if host["platform"].startswith("darwin"):
        env = plistlib.loads(service)["EnvironmentVariables"]
        return (int(env["NL_WORKER_SLOTS"]), int(env["NL_WORKER_STORE_MAX_BYTES"]),
                env["NL_WORKER_DATA"])
    text = re.sub(r"//[^\n]*", "", config.decode())
    slots = re.search(r'max_inflight_tasks\s*:\s*(\d+)', text)
    cap = re.search(r'max_bytes\s*:\s*(\d+)', text)
    data = re.search(r'content_path\s*:\s*"([^"\n]+)/content"', text)
    if not slots or not cap or not data:
        raise ValueError("Cannot read existing Linux worker capacity")
    return int(slots[1]), int(cap[1]), data[1]


def _parse_json5_subset(text):
    """Parse the comments + bare-keys + trailing-commas JSON5 subset used by hub.json5."""
    stripped = re.sub(r"//[^\n]*", "", text)
    quoted = re.sub(
        r'([\{,]\s*)([a-zA-Z_][a-zA-Z_0-9]*)(\s*:)',
        lambda m: m[1] + '"' + m[2] + '"' + m[3],
        stripped,
    )
    return json.loads(re.sub(r",\s*([}\]])", r"\1", quoted))


def spot_spillover(hub_json5_text):
    """MAIN_SCHEDULER's spot_spillover block, or None if hub.json5 has none."""
    for entry in _parse_json5_subset(hub_json5_text).get("schedulers", []):
        if entry.get("name") != "MAIN_SCHEDULER":
            continue
        # property_modifier wraps the scheduler that holds the block.
        while "property_modifier" in entry:
            entry = entry["property_modifier"]["scheduler"]
        return entry.get("simple", {}).get("spot_spillover")
    return None


def spot_spillover_refusal(spec, properties):
    """Why a hub with this spot_spillover block refuses a worker, or None.

    These are the registration rules of the pinned NativeLink fork
    (nativelink-config/examples/linux_test_spot_spillover.json5).
    """
    tier = properties.get("worker_tier")
    host = properties.get("worker-host")
    spot_hosts = spec.get("spot_hosts", [])
    if tier == "local":
        if properties.get("local_only") != "1":
            return "worker_tier=local without local_only=1"
        if not host or host in spot_hosts:
            return "a local worker needs a worker-host that is not in spot_hosts"
        return None
    if tier == "spot":
        if host not in spot_hosts:
            return "a spot worker needs a worker-host listed in spot_hosts"
        if properties.get("OSFamily") != "linux" or "local_only" in properties:
            return "a spot worker must be OSFamily=linux and declare no local_only"
        return None
    return f"worker_tier is {tier!r}, expected 'local' or 'spot'"


def _relative_hub_data_dir(template_path):
    prefix = "${NL_HUB_DATA}/"
    if not isinstance(template_path, str) or not template_path.startswith(prefix):
        raise ValueError(f"Expected hub store path under ${{NL_HUB_DATA}}/, got: {template_path!r}")
    rel = template_path[len(prefix):]
    return validate_retirement_path(rel)


def hub_config_env_refs(text):
    """Environment variables hub.json5 expands as ${NL_...}."""
    stripped = re.sub(r"//[^\n]*", "", text)
    return set(re.findall(r"\$\{(NL_[A-Z0-9_]+)\}", stripped))


def hub_store_layout(hub_json5_text):
    """Extract store caps and relative directory names directly from hub.json5."""
    parsed = _parse_json5_subset(hub_json5_text)
    stores = {store["name"]: store for store in parsed["stores"]}
    cas = stores["CAS_MAIN_STORE"]["size_partitioning"]
    lower = cas["lower_store"]["compression"]
    upper = cas["upper_store"]["compression"]
    def filesystem(backend):
        # Metrics wrappers preserve the underlying paths and capacity policy.
        # Accept old releases too: rollback preflight reads their unwrapped config.
        while "cache_metrics" in backend:
            backend = backend["cache_metrics"]["backend"]
        return backend["filesystem"]

    lower_fs = filesystem(lower["backend"])
    upper_fs = filesystem(upper["backend"])
    ac_fs = filesystem(stores["AC_MAIN_STORE"]["completeness_checking"]["backend"])

    small_content = _relative_hub_data_dir(lower_fs["content_path"])
    large_content = _relative_hub_data_dir(upper_fs["content_path"])
    ac_content = _relative_hub_data_dir(ac_fs["content_path"])

    small_dirs = frozenset((
        small_content,
        f"{small_content}.exec",
        _relative_hub_data_dir(lower_fs["temp_path"]),
        _relative_hub_data_dir(lower["compression_algorithm"]["zstd"]["temp_path"]),
    ))
    large_dirs = frozenset((
        large_content,
        f"{large_content}.exec",
        _relative_hub_data_dir(upper_fs["temp_path"]),
        _relative_hub_data_dir(upper["compression_algorithm"]["zstd"]["temp_path"]),
    ))
    ac_dirs = frozenset((
        ac_content,
        f"{ac_content}.exec",
        _relative_hub_data_dir(ac_fs["temp_path"]),
    ))
    return {
        "small_cap": int(lower_fs["eviction_policy"]["max_bytes"]),
        "ac_cap": int(ac_fs["eviction_policy"]["max_bytes"]),
        "small_dirs": small_dirs,
        "large_dirs": large_dirs,
        "ac_dirs": ac_dirs,
        "all_active_dirs": small_dirs | large_dirs | ac_dirs,
    }


def validate_retirement_path(rel):
    """Require a single safe relative directory name directly under NL_HUB_DATA."""
    if not isinstance(rel, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", rel):
        raise ValueError(f"Unsafe hub data retirement path: {rel!r}")
    if rel in (".", "..") or "/" in rel or "\\" in rel:
        raise ValueError(f"Unsafe hub data retirement path: {rel!r}")
    return rel


def _validate_listen(value, name, loopback_only=False):
    if not isinstance(value, str) or ":" not in value:
        raise ValueError(f"Invalid {name}: {value!r}")
    host, port_str = value.rsplit(":", 1)
    if not port_str.isdigit() or not (1 <= int(port_str) <= 65535):
        raise ValueError(f"Invalid port in {name}: {value!r}")
    if loopback_only:
        if host != "127.0.0.1":
            raise ValueError(f"{name} must bind loopback (127.0.0.1:<port>), got {value!r}")
    elif not re.fullmatch(r"[a-zA-Z0-9._-]+", host):
        raise ValueError(f"Invalid host in {name}: {value!r}")
    return value


def _require_pos_int(mapping, key, allow_zero=False):
    val = mapping.get(key)
    if isinstance(val, bool) or not isinstance(val, int) or (val < 0 if allow_zero else val <= 0):
        raise ValueError(f"Invalid hub {key}: {val!r}")
    return val


def _validate_worker_name_list(raw, label):
    if not isinstance(raw, list):
        raise ValueError(f"hub {label} must be a list")
    seen = set()
    names = []
    for item in raw:
        if not isinstance(item, str) or not _HOST_NAME.fullmatch(item) or item in seen:
            raise ValueError(f"Invalid or duplicate entry in hub {label}: {item!r}")
        seen.add(item)
        names.append(item)
    return names


def hub_config(path, hub_json5_text=None, fleet=None):
    """Load and validate the declared hub rollout configuration (hub.json)."""
    value = json.loads(Path(path).read_text()) if not isinstance(path, dict) else path
    if not isinstance(value, dict):
        raise ValueError("Hub config must be a JSON object")
    if not _HOST_NAME.fullmatch(str(value.get("host", ""))):
        raise ValueError(f"Invalid hub host: {value.get('host')!r}")
    if not re.fullmatch(r"[a-z][a-z0-9_-]*", str(value.get("user", ""))):
        raise ValueError(f"Invalid hub user: {value.get('user')!r}")
    for key in ("home", "install_dir", "data_dir"):
        raw = value.get(key)
        if not isinstance(raw, str) or not raw:
            raise ValueError(f"Missing hub {key}")
        p = Path(raw)
        if not p.is_absolute() or ".." in p.parts:
            raise ValueError(f"Invalid hub {key}: {raw!r}")
    for key in ("service", "exporter_service"):
        unit = value.get(key, "")
        if not isinstance(unit, str) or not re.fullmatch(r"[a-zA-Z0-9_.@-]+\.service", unit):
            raise ValueError(f"Invalid hub {key}: {unit!r}")
    _validate_listen(value.get("client_listen"), "client_listen")
    _validate_listen(value.get("worker_listen"), "worker_listen")
    _validate_listen(value.get("admin_listen"), "admin_listen", loopback_only=True)
    expected_workers = _require_pos_int(value, "expected_workers")
    _require_pos_int(value, "cas_small_max_bytes")
    _require_pos_int(value, "cas_large_max_bytes")
    _require_pos_int(value, "ac_max_bytes")
    _require_pos_int(value, "staging_reserve_bytes", allow_zero=True)
    disk_max = _require_pos_int(value, "disk_max_percent")
    if disk_max > 99:
        raise ValueError(f"Invalid hub disk_max_percent: {disk_max!r}")
    _require_pos_int(value, "watch_window_seconds", allow_zero=True)

    if not isinstance(value.get("require_ext4_large_dir", False), bool):
        raise ValueError(
            f"Invalid hub require_ext4_large_dir: {value.get('require_ext4_large_dir')!r}"
        )

    # Elastic identities come only from hosts.json and are rendered into
    # hub.env; these former hub.json keys are no longer a second source.
    for retired in ("static_workers", "ephemeral_workers"):
        if retired in value:
            raise ValueError(
                f"hub {retired} is no longer supported; declare elastic workers "
                "in hosts.json ephemeral_hosts"
            )

    if fleet is not None:
        fleet_static = [h["name"] for h in fleet["hosts"]]
        if expected_workers != len(fleet_static):
            raise ValueError(
                f"hub expected_workers ({expected_workers}) differs from "
                f"hosts.json static host count ({len(fleet_static)})"
            )

    alerts_dest = value.get("alerts_dest")
    if alerts_dest is not None:
        if not isinstance(alerts_dest, str) or not Path(alerts_dest).is_absolute() or ".." in Path(alerts_dest).parts:
            raise ValueError(f"Invalid hub alerts_dest: {alerts_dest!r}")

    health_env = value.get("health_env", {})
    if not isinstance(health_env, dict):
        raise ValueError("hub health_env must be a JSON object")
    for env_key, env_val in health_env.items():
        if (
            not isinstance(env_key, str)
            or not re.fullmatch(r"NL_HEALTH_[A-Z0-9_]+", env_key)
            or env_key in _RENDERED_HEALTH_ENV_KEYS
        ):
            raise ValueError(f"Invalid hub health_env key: {env_key!r}")
        if isinstance(env_val, bool) or not isinstance(env_val, (str, int)):
            raise ValueError(f"Invalid hub health_env value for {env_key}: {env_val!r}")
        val_str = str(env_val)
        if not val_str or any(ch in val_str for ch in ("\n", "\r", "\0")):
            raise ValueError(f"Invalid hub health_env value for {env_key}: {env_val!r}")
        if env_key == EPHEMERAL_ROLLBACK_ENV and val_str not in ("0", "1"):
            raise ValueError(
                f"Invalid hub health_env value for {EPHEMERAL_ROLLBACK_ENV}: {env_val!r}"
            )

    retirements = value.get("data_retirements", [])
    if not isinstance(retirements, list):
        raise ValueError("hub data_retirements must be a list")
    layout = hub_store_layout(hub_json5_text) if hub_json5_text is not None else None
    if layout is not None:
        if value["cas_small_max_bytes"] != layout["small_cap"]:
            raise ValueError(
                f"hub cas_small_max_bytes ({value['cas_small_max_bytes']}) differs from "
                f"hub.json5 ({layout['small_cap']})"
            )
        if value["ac_max_bytes"] != layout["ac_cap"]:
            raise ValueError(
                f"hub ac_max_bytes ({value['ac_max_bytes']}) differs from "
                f"hub.json5 ({layout['ac_cap']})"
            )
    seen_ids = set()
    for entry in retirements:
        if not isinstance(entry, dict):
            raise ValueError("Each data_retirements entry must be a JSON object")
        rid = entry.get("id", "")
        if not isinstance(rid, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", rid) or rid in seen_ids:
            raise ValueError(f"Invalid or duplicate hub retirement id: {rid!r}")
        seen_ids.add(rid)
        paths = entry.get("paths")
        if not isinstance(paths, list) or not paths:
            raise ValueError(f"Hub retirement {rid!r} must list at least one path")
        allow_active = entry.get("allow_active_reset", False)
        if not isinstance(allow_active, bool):
            raise ValueError(f"Hub retirement {rid!r} allow_active_reset must be bool")
        seen_paths = set()
        for rel in paths:
            validate_retirement_path(rel)
            if rel in seen_paths:
                raise ValueError(f"Duplicate path {rel!r} in hub retirement {rid!r}")
            seen_paths.add(rel)
            if layout is not None and not allow_active and rel in layout["all_active_dirs"]:
                raise ValueError(
                    f"Hub retirement {rid!r} targets active store directory {rel!r} "
                    "without allow_active_reset=true"
                )
    return value


def _format_ephemeral_spec(spec):
    name = spec["name"]
    platform = spec["platform"]
    if "slots" in spec:
        return f"{name}:{platform}:{spec['slots']}"
    return f"{name}:{platform}"


def render_hub_env(hub, hub_json5_text=None, fleet=None):
    """Render hub.env deterministically from validated hub.json (and optional hosts.json)."""
    expected_workers = int(hub["expected_workers"])
    ephemeral_spec_strs = []
    if fleet is not None:
        fleet_static = sorted(
            _validate_worker_name_list([h["name"] for h in fleet["hosts"]], "fleet.hosts")
        )
        fleet_ephemeral_hosts = sorted(
            fleet.get("ephemeral_hosts", []), key=lambda h: h["name"]
        )
        fleet_ephemeral = _validate_worker_name_list(
            [h["name"] for h in fleet_ephemeral_hosts], "fleet.ephemeral_hosts"
        )
        if expected_workers != len(fleet_static):
            raise ValueError(
                f"hub expected_workers ({expected_workers}) differs from "
                f"hosts.json static host count ({len(fleet_static)})"
            )
        ephemeral_names = fleet_ephemeral
        ephemeral_spec_strs = [_format_ephemeral_spec(h) for h in fleet_ephemeral_hosts]
        static_names = fleet_static if ephemeral_names else []
    else:
        ephemeral_names = []
        static_names = []
    if set(static_names) & set(ephemeral_names):
        raise ValueError("Static and ephemeral worker names must be disjoint")
    if ephemeral_names and not static_names:
        raise ValueError("ephemeral workers require a non-empty static worker list")
    if hub.get("host") in ephemeral_names:
        raise ValueError(f"Hub host {hub.get('host')!r} cannot be an ephemeral worker")

    entries = [
        ("NL_HUB_DATA", str(hub["data_dir"])),
        ("NL_HUB_CAS_LARGE_MAX_BYTES", str(hub["cas_large_max_bytes"])),
        ("NL_HUB_CLIENT_LISTEN", str(hub["client_listen"])),
        ("NL_HUB_WORKER_LISTEN", str(hub["worker_listen"])),
        ("NL_HUB_ADMIN_LISTEN", str(hub["admin_listen"])),
        ("NL_HEALTH_EXPECTED_WORKERS", str(expected_workers)),
    ]
    if static_names:
        entries.append(("NL_HEALTH_STATIC_WORKERS", ",".join(static_names)))
    if ephemeral_names:
        entries.append(("NL_HEALTH_EPHEMERAL_WORKERS", ",".join(ephemeral_names)))
    if ephemeral_spec_strs:
        entries.append(("NL_HEALTH_EPHEMERAL_SPECS", ",".join(ephemeral_spec_strs)))
    for key, val in sorted((hub.get("health_env") or {}).items()):
        if key in _RENDERED_HEALTH_ENV_KEYS:
            raise ValueError(f"Invalid hub health_env key: {key!r}")
        if key == EPHEMERAL_ROLLBACK_ENV and str(val) not in ("0", "1"):
            raise ValueError(
                f"Invalid hub health_env value for {EPHEMERAL_ROLLBACK_ENV}: {val!r}"
            )
        entries.append((key, str(val)))
    env_keys = set()
    lines = []
    for key, val in entries:
        if any(ch in val for ch in ("\n", "\r", "\0")):
            raise ValueError(f"Invalid control character in hub env value for {key}")
        env_keys.add(key)
        lines.append(f"{key}={val}")
    if hub_json5_text is not None:
        required = hub_config_env_refs(hub_json5_text)
        missing = sorted(required - env_keys)
        if missing:
            raise ValueError(
                "Rendered hub.env is missing required hub.json5 env keys: " + ", ".join(missing)
            )
    return ("\n".join(lines) + "\n").encode()


def parse_hub_env(text):
    """Parse KEY=VALUE lines from hub.env."""
    env = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        if "=" not in line:
            raise ValueError(f"Malformed hub.env line: {raw!r}")
        key, value = line.split("=", 1)
        env[key.strip()] = value.strip()
    return env
