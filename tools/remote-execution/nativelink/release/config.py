"""Render reviewed host settings; never size a worker from hardware guesses."""

import json
from pathlib import Path
import plistlib
import re

import log_service


CAS_CONFIG = "cas.json5"
CAS_SERVICE = "nativelink-cas.service"
CAS_ROOT = "nativelink-cas"
CAS_MEMORY_HIGH = "4G"
CAS_MEMORY_MAX = "6G"

# Linux worker.json5 is the shared template for every Linux host. Slot counts
# come from hosts.json; the template's literals are not part of the contract.
_LINUX_SLOT_TASKS = re.compile(r"max_inflight_tasks: \d+")
_LINUX_SLOT_CPU = re.compile(r'cpu_count: \{ values: \["\d+"\] \}')
_CAS_MEMORY = re.compile(r"[1-9][0-9]*[KMGT]")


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
    _validate_cas_servers(value, {h["name"]: h for h in value["hosts"]})
    return value


def _memory_bytes(text):
    units = {"K": 1 << 10, "M": 1 << 20, "G": 1 << 30, "T": 1 << 40}
    return int(text[:-1]) * units[text[-1]]


def _cas_role_field(role, field):
    if field == "host":
        return role.get("host", role.get("name"))
    if field == "data":
        return role.get("data", role.get("data_dir"))
    if field == "port":
        return role.get("port", role.get("listen_port"))
    if field == "memory_high":
        return role.get("memory_high", CAS_MEMORY_HIGH)
    if field == "memory_max":
        return role.get("memory_max", CAS_MEMORY_MAX)
    return role.get(field)


def _validate_cas_servers(value, hosts):
    """CAS-only roles are separate processes, never extra workers.

    Each role names an inventoried Linux host and owns one dedicated data
    directory and listening port. Keeping the role out of `hosts` is what
    keeps worker rollouts from restarting it.
    """
    roles = value.get("cas_servers", [])
    if not isinstance(roles, list):
        raise ValueError("cas_servers must be a list")
    seen = set()
    for role in roles:
        name = _cas_role_field(role, "host")
        if name not in hosts:
            raise ValueError(f"CAS server names unknown host: {name}")
        if name in seen:
            raise ValueError(f"Duplicate CAS server role for {name}")
        seen.add(name)
        host = hosts[name]
        if host["platform"] != "linux-x86_64":
            raise ValueError(f"CAS server role requires Linux: {name}")
        data = Path(_cas_role_field(role, "data") or "")
        ssd = Path("/mnt/ssd")
        if not data.is_absolute() or ".." in data.parts or not (
                data == ssd or ssd in data.parents):
            raise ValueError(f"Invalid CAS data directory for {name}: {data}")
        worker_data = Path(host["data"])
        if data == worker_data or data in worker_data.parents or worker_data in data.parents:
            raise ValueError(f"CAS data directory overlaps worker data for {name}")
        cap = role.get("max_bytes")
        if isinstance(cap, bool) or not isinstance(cap, int) or cap <= 0:
            raise ValueError(f"Invalid CAS max_bytes for {name}")
        port = _cas_role_field(role, "port")
        if isinstance(port, bool) or not isinstance(port, int) or not 1 <= port <= 65535:
            raise ValueError(f"Invalid CAS listen port for {name}")
        high = _cas_role_field(role, "memory_high")
        maximum = _cas_role_field(role, "memory_max")
        if not _CAS_MEMORY.fullmatch(str(high)) or not _CAS_MEMORY.fullmatch(str(maximum)):
            raise ValueError(f"Invalid CAS memory limits for {name}")
        if _memory_bytes(high) > _memory_bytes(maximum):
            raise ValueError(f"CAS MemoryHigh exceeds MemoryMax for {name}")
        # Normalize the accepted aliases so rendering and installation use one
        # spelling. The checked-in inventory already uses these canonical keys.
        role.update(host=name, data=str(data), port=port)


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


def _replace_cas_token(text, token, value):
    if token not in text:
        raise ValueError(f"CAS template is missing {token}")
    return text.replace(token, str(value))


def render_cas_server(role, source):
    """Render the CAS-only role from hosts.json; no worker/scheduler settings.

    The binary for this role is the hub-patched artifact. It carries the zstd
    at-rest store the hub uses, so a compressed blob keeps its frame from the
    client through the hub's big-blob shard and back.
    """
    text = (source / "cas-server/cas.json5").read_text()
    text = _replace_cas_token(text, "@@CAS_DATA@@", _cas_role_field(role, "data"))
    text = _replace_cas_token(text, "max_bytes: 0", f"max_bytes: {role['max_bytes']}")
    text = _replace_cas_token(text, "@@CAS_PORT@@", _cas_role_field(role, "port"))
    service = (source / "cas-server" / CAS_SERVICE).read_text()
    service = _replace_cas_token(service, "@@CAS_ROOT@@", CAS_ROOT)
    service = _replace_cas_token(service, "@@CAS_MEMORY_HIGH@@",
                                 _cas_role_field(role, "memory_high"))
    service = _replace_cas_token(service, "@@CAS_MEMORY_MAX@@",
                                 _cas_role_field(role, "memory_max"))
    return {CAS_CONFIG: text.encode(), "service": service.encode()}


def cas_capacity(role, config):
    """Read (max_bytes, data) from an installed CAS-only config."""
    text = re.sub(r"//[^\n]*", "", config.decode())
    cap = re.search(r'max_bytes\s*:\s*(\d+)', text)
    data = re.search(r'content_path\s*:\s*"([^"\n]+)/cas-zstd-content-v1"', text)
    if not cap or not data:
        raise ValueError(f"Cannot read CAS capacity for {_cas_role_field(role, 'host')}")
    return int(cap[1]), data[1]


def cas_port(role, config):
    """Read the CAS listener port from an installed config."""
    text = re.sub(r"//[^\n]*", "", config.decode())
    port = re.search(r'socket_address\s*:\s*"[^"]*:(\d+)"', text)
    if not port:
        raise ValueError(f"Cannot read CAS listen port for {_cas_role_field(role, 'host')}")
    return int(port[1])
