"""Render reviewed host settings; never size a worker from hardware guesses."""

import json
from pathlib import Path
import plistlib
import re

import log_service


# Linux worker.json5 is the shared template for every Linux host. Slot counts
# come from hosts.json; the template's literals are not part of the contract.
_LINUX_SLOT_TASKS = re.compile(r"max_inflight_tasks: \d+")
_LINUX_SLOT_CPU = re.compile(r'cpu_count: \{ values: \["\d+"\] \}')


def _replace_linux_slots(text, slots):
    text, n_tasks = _LINUX_SLOT_TASKS.subn(f"max_inflight_tasks: {slots}", text)
    text, n_cpu = _LINUX_SLOT_CPU.subn(
        f'cpu_count: {{ values: ["{slots}"] }}', text)
    if n_tasks != 1 or n_cpu != 1:
        raise ValueError("Linux worker template must set max_inflight_tasks and cpu_count once")
    return text


def inventory(path):
    value = json.loads(Path(path).read_text())
    if not re.fullmatch(r"[a-z][a-z0-9_-]*", value.get("controller_user", "")):
        raise ValueError("Invalid or missing controller_user")
    names = set()
    for host in value["hosts"]:
        name = host["name"]
        if not re.fullmatch(r"[a-z][a-z0-9-]*", name) or name in names:
            raise ValueError(f"Invalid or duplicate host: {name}")
        names.add(name)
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
        for key in ("home", "data"):
            path = Path(host[key])
            if not path.is_absolute() or ".." in path.parts:
                raise ValueError(f"Invalid {key}: {path}")
    return value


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


def render(host, source):
    """Return destination-relative files. Config settings come only from hosts.json."""
    home = host["home"]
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


def hub_config(path, hub_json5_text=None):
    """Load and validate the declared hub rollout configuration (hub.json)."""
    value = json.loads(Path(path).read_text()) if not isinstance(path, dict) else path
    if not isinstance(value, dict):
        raise ValueError("Hub config must be a JSON object")
    if not re.fullmatch(r"[a-z][a-z0-9-]*", str(value.get("host", ""))):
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
    _require_pos_int(value, "expected_workers")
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
            or env_key == "NL_HEALTH_EXPECTED_WORKERS"
        ):
            raise ValueError(f"Invalid hub health_env key: {env_key!r}")
        if isinstance(env_val, bool) or not isinstance(env_val, (str, int)):
            raise ValueError(f"Invalid hub health_env value for {env_key}: {env_val!r}")
        val_str = str(env_val)
        if not val_str or any(ch in val_str for ch in ("\n", "\r", "\0")):
            raise ValueError(f"Invalid hub health_env value for {env_key}: {env_val!r}")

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


def render_hub_env(hub, hub_json5_text=None):
    """Render hub.env deterministically from validated hub.json settings."""
    entries = [
        ("NL_HUB_DATA", str(hub["data_dir"])),
        ("NL_HUB_CAS_LARGE_MAX_BYTES", str(hub["cas_large_max_bytes"])),
        ("NL_HUB_CLIENT_LISTEN", str(hub["client_listen"])),
        ("NL_HUB_WORKER_LISTEN", str(hub["worker_listen"])),
        ("NL_HUB_ADMIN_LISTEN", str(hub["admin_listen"])),
        ("NL_HEALTH_EXPECTED_WORKERS", str(hub["expected_workers"])),
    ]
    for key, val in sorted((hub.get("health_env") or {}).items()):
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
