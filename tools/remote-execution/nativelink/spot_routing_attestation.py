#!/usr/bin/env python3
"""Verify deployed NativeLink Spot test-only routing and emit a J24 attestation.

Read-only tool implementing the J24 contract in
``tools/remote-execution/runbooks/ci-worker-runbook.md``. Runs on the hub host
from a clean checkout of ``main``. Never enables Spot spillover, never releases
quarantine, and accepts no override flags.

This producer intentionally stays self-contained: producer_sha256 covers this
entire file, while the admission verifier does not hash imported local modules.
Importing release.config, release.health, or release.hub_install would allow
unattested helper changes to alter validation. The JSON5/env parsing, worker
registration checks, proxy-free workers GET, and process inspection therefore
remain here despite their release-helper counterparts. Sharing them requires
a versioned attestation contract that covers every imported source file.

On success: prints one ``nativelink-spot-routing/v1`` JSON object on stdout
and exits 0. On any failure: prints an error on stderr, nothing on stdout, and
exits non-zero.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import urllib.error
import urllib.request

SCHEMA = "nativelink-spot-routing/v1"
SCHEDULER = "MAIN_SCHEDULER"
EXACT_KEYS = ("OSFamily", "local_only", "worker_tier", "worker-host")
HUB_SERVICE = "nativelink-macos-hub.service"
UNIT_OWNED_NL_ENV_VARS = frozenset(("NL_LOG",))

HOST_RE = re.compile(r"[a-z]+")
HEX40_RE = re.compile(r"[0-9a-f]{40}")
FORK_VERSION_RE = re.compile(r"nativelink \S+\+spinyfin\.[0-9a-f]{12}")
ENV_REF_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")

# Matches either a double-quoted string (preserved), a // line comment, or a
# /* ... */ block comment (both stripped).
_COMMENT_OR_STRING_RE = re.compile(
    r'"(?:\\.|[^"\\])*"|(//[^\n]*|/\*[\s\S]*?\*/)'
)
# Matches either a double-quoted string (preserved) or an unquoted object key.
_BARE_KEY_OR_STRING_RE = re.compile(
    r'"(?:\\.|[^"\\])*"|([\{,]\s*)([A-Za-z_][A-Za-z0-9_]*)(\s*:)'
)
# Matches either a double-quoted string (preserved) or a trailing comma.
_TRAILING_COMMA_OR_STRING_RE = re.compile(
    r'"(?:\\.|[^"\\])*"|,\s*([}\]])'
)

_ALLOWED_SPOT_SPILLOVER_KEYS = frozenset((
    "enabled",
    "spot_hosts",
    "quarantined_hosts",
    "quarantine_on_connect",
))


class AttestationError(RuntimeError):
    """Fail-closed validation error."""


def _need(condition: object, message: str) -> None:
    if not condition:
        raise AttestationError(message)


def _no_duplicate_keys(pairs: list[tuple[str, object]]) -> dict[str, object]:
    obj: dict[str, object] = {}
    for key, value in pairs:
        if key in obj:
            raise AttestationError(f"duplicate JSON key {key!r}")
        obj[key] = value
    return obj


def parse_json5(text: str) -> object:
    """Parse the comments, bare-keys, and trailing-commas JSON5 subset safely."""
    stripped = _COMMENT_OR_STRING_RE.sub(
        lambda m: "" if m.group(1) else m.group(0),
        text,
    )
    quoted = _BARE_KEY_OR_STRING_RE.sub(
        lambda m: f'{m.group(1)}"{m.group(2)}"{m.group(3)}' if m.group(2) else m.group(0),
        stripped,
    )
    cleaned = _TRAILING_COMMA_OR_STRING_RE.sub(
        lambda m: m.group(1) if m.group(1) else m.group(0),
        quoted,
    )
    try:
        return json.loads(cleaned, object_pairs_hook=_no_duplicate_keys)
    except json.JSONDecodeError as exc:
        raise AttestationError(f"invalid JSON5 config: {exc}") from exc


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def read_regular_file(path: Path, label: str) -> bytes:
    _need(not path.is_symlink(), f"{label} must not be a symlink: {path}")
    _need(path.is_file(), f"{label} is missing or not a regular file: {path}")
    try:
        return path.read_bytes()
    except OSError as exc:
        raise AttestationError(f"cannot read {label} ({path}): {exc}") from exc


def parse_hub_env(text: str) -> dict[str, str]:
    """Parse KEY=VALUE lines from hub.env, rejecting malformed or duplicate keys."""
    env: dict[str, str] = {}
    for lineno, raw in enumerate(text.splitlines(), start=1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        _need("=" in line, f"malformed hub.env line {lineno}: {raw!r}")
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip()
        _need(bool(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", key)), f"invalid hub.env key on line {lineno}: {key!r}")
        _need(key not in env, f"duplicate hub.env key {key!r} on line {lineno}")
        _need(all(ch not in value for ch in ("\n", "\r", "\0")), f"control character in hub.env value for {key!r}")
        env[key] = value
    return env


def validate_admin_listen(value: object) -> str:
    _need(isinstance(value, str) and ":" in value, f"invalid NL_HUB_ADMIN_LISTEN: {value!r}")
    assert isinstance(value, str)
    host, port_str = value.rsplit(":", 1)
    _need(host == "127.0.0.1", f"NL_HUB_ADMIN_LISTEN must bind loopback 127.0.0.1:<port>, got {value!r}")
    _need(port_str.isdigit() and 1 <= int(port_str) <= 65535, f"invalid port in NL_HUB_ADMIN_LISTEN: {value!r}")
    return value


def resolve_env_refs(value: object, env: dict[str, str]) -> object:
    """Recursively resolve ${VAR} references in parsed JSON5 string values."""
    if isinstance(value, dict):
        return {k: resolve_env_refs(v, env) for k, v in value.items()}
    if isinstance(value, list):
        return [resolve_env_refs(item, env) for item in value]
    if isinstance(value, str):
        def _sub(match: re.Match[str]) -> str:
            var = match.group(1)
            _need(var in env, f"hub config references undefined hub.env variable {var!r}")
            resolved = env[var]
            _need(resolved != "", f"hub config references empty hub.env variable {var!r}")
            return resolved

        result = ENV_REF_RE.sub(_sub, value)
        _need("${" not in result, f"unresolved or malformed env reference in hub config string: {value!r}")
        return result
    return value


def _strict_bool(value: object, field: str) -> bool:
    if isinstance(value, bool):
        return value
    if value == "true":
        return True
    if value == "false":
        return False
    raise AttestationError(f"spot_spillover.{field} must be a boolean, got {value!r}")


def _validate_host_list(raw: object, field: str, *, allow_empty: bool) -> list[str]:
    _need(isinstance(raw, list), f"spot_spillover.{field} must be a list, got {type(raw).__name__}")
    assert isinstance(raw, list)
    _need(allow_empty or bool(raw), f"spot_spillover.{field} must not be empty")
    seen: set[str] = set()
    result: list[str] = []
    for entry in raw:
        _need(isinstance(entry, str) and bool(HOST_RE.fullmatch(entry)), f"invalid entry {entry!r} in spot_spillover.{field}")
        assert isinstance(entry, str)
        _need(entry not in seen, f"duplicate entry {entry!r} in spot_spillover.{field}")
        seen.add(entry)
        result.append(entry)
    return result


def validate_host(host: str) -> str:
    _need(isinstance(host, str) and bool(HOST_RE.fullmatch(host)), f"invalid Spot hostname {host!r}; expected ^[a-z]+$")
    return host


def validate_worker_config(raw_bytes: bytes, host: str) -> dict[str, str]:
    validate_host(host)
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AttestationError(f"worker.json5 is not valid UTF-8: {exc}") from exc
    cfg = parse_json5(text)
    _need(isinstance(cfg, dict), "worker.json5 root must be an object")
    assert isinstance(cfg, dict)
    workers = cfg.get("workers")
    _need(isinstance(workers, list) and len(workers) == 1, "expected exactly one worker entry in worker.json5")
    assert isinstance(workers, list)
    first = workers[0]
    _need(isinstance(first, dict) and "local" in first and isinstance(first["local"], dict), "worker.json5 entry must be a local worker")
    local = first["local"]
    _need(local.get("name") == f"{host}-", f"worker name prefix {local.get('name')!r} must be '{host}-'")
    entrypoint = local.get("entrypoint")
    _need(
        isinstance(entrypoint, str) and entrypoint.endswith("/nativelink/action-sandbox.sh"),
        "worker entrypoint must end with '/nativelink/action-sandbox.sh'",
    )
    endpoint = local.get("worker_api_endpoint")
    uri = endpoint.get("uri") if isinstance(endpoint, dict) else None
    _need(
        isinstance(uri, str)
        and uri.startswith(("grpc://", "grpcs://"))
        and ".local:" not in uri
        and "127.0.0.1" not in uri,
        f"worker_api_endpoint {uri!r} must use the private non-LAN hub endpoint",
    )
    assert isinstance(uri, str)
    props = local.get("platform_properties")
    _need(isinstance(props, dict), "worker.json5 platform_properties must be an object")
    assert isinstance(props, dict)
    for key, want in (("worker-host", host), ("OSFamily", "linux"), ("worker_tier", "spot")):
        entry = props.get(key)
        got = entry.get("values") if isinstance(entry, dict) else None
        _need(got == [want], f"{key} property {got!r} must equal [{want!r}]; worker would not be confined to Linux tests")
    _need("local_only" not in props, "a Spot worker must not declare local_only")
    return {
        "worker_api_uri": uri,
        "worker_config_sha256": sha256_bytes(raw_bytes),
    }


def validate_hub_config(raw_bytes: bytes, env: dict[str, str], host: str) -> dict[str, object]:
    validate_host(host)
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AttestationError(f"hub.json5 is not valid UTF-8: {exc}") from exc
    parsed = parse_json5(text)
    resolved = resolve_env_refs(parsed, env)
    _need(isinstance(resolved, dict), "hub.json5 root must be an object")
    assert isinstance(resolved, dict)
    schedulers = resolved.get("schedulers")
    _need(isinstance(schedulers, list), "hub.json5 schedulers must be a list")
    assert isinstance(schedulers, list)
    matches = [s for s in schedulers if isinstance(s, dict) and s.get("name") == SCHEDULER]
    _need(len(matches) == 1, f"expected exactly one {SCHEDULER} entry in hub.json5, found {len(matches)}")
    entry = matches[0]
    seen_ids: set[int] = set()
    while "property_modifier" in entry:
        _need(id(entry) not in seen_ids, "cycle detected in property_modifier wrappers")
        seen_ids.add(id(entry))
        pm = entry["property_modifier"]
        _need(isinstance(pm, dict) and isinstance(pm.get("scheduler"), dict), "malformed property_modifier wrapper in hub.json5")
        entry = pm["scheduler"]
    simple = entry.get("simple")
    _need(isinstance(simple, dict), f"{SCHEDULER} must configure a simple scheduler")
    assert isinstance(simple, dict)

    prop_types = simple.get("supported_platform_properties")
    _need(isinstance(prop_types, dict), f"{SCHEDULER} supported_platform_properties must be an object")
    assert isinstance(prop_types, dict)
    recorded_types: dict[str, str] = {}
    for key in EXACT_KEYS:
        got = prop_types.get(key)
        _need(got == "exact", f"hub property {key!r} match type is {got!r}, expected 'exact'")
        recorded_types[key] = "exact"

    spot = simple.get("spot_spillover")
    _need(isinstance(spot, dict), f"{SCHEDULER} is missing spot_spillover configuration")
    assert isinstance(spot, dict)
    unexpected = sorted(set(spot) - _ALLOWED_SPOT_SPILLOVER_KEYS)
    _need(not unexpected, f"unexpected spot_spillover field(s): {unexpected}")
    _need("enabled" in spot, "spot_spillover.enabled is missing")
    _need("spot_hosts" in spot, "spot_spillover.spot_hosts is missing")
    _need("quarantine_on_connect" in spot, "spot_spillover.quarantine_on_connect is missing")

    enabled = _strict_bool(spot["enabled"], "enabled")
    spot_hosts = _validate_host_list(spot["spot_hosts"], "spot_hosts", allow_empty=False)
    _need(host in spot_hosts, f"{host!r} is not an exact entry in spot_hosts {spot_hosts!r}")
    if "quarantined_hosts" in spot:
        quarantined_hosts = _validate_host_list(spot["quarantined_hosts"], "quarantined_hosts", allow_empty=True)
    else:
        quarantined_hosts = []
    _need(
        set(quarantined_hosts) <= set(spot_hosts),
        f"spot_spillover.quarantined_hosts {quarantined_hosts!r} must be a subset of spot_hosts {spot_hosts!r}",
    )
    quarantine_on_connect = _strict_bool(spot["quarantine_on_connect"], "quarantine_on_connect")
    _need(quarantine_on_connect is True, "spot_spillover.quarantine_on_connect must be true")

    return {
        "hub_config_sha256": sha256_bytes(raw_bytes),
        "property_types": recorded_types,
        "spot_spillover": {
            "enabled": enabled,
            "spot_hosts": spot_hosts,
            "quarantined_hosts": quarantined_hosts,
            "quarantine_on_connect": quarantine_on_connect,
        },
    }


def check_hub_binary_version(hub_binary: Path) -> str:
    read_regular_file(hub_binary, "hub binary")
    try:
        proc = subprocess.run(
            [str(hub_binary), "--version"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise AttestationError(f"failed to run hub binary --version ({hub_binary}): {exc}") from exc
    _need(proc.returncode == 0, f"hub binary --version exited {proc.returncode}: {proc.stderr.strip()}")
    version = proc.stdout.strip()
    _need(
        bool(FORK_VERSION_RE.fullmatch(version)),
        f"hub binary version {version!r} is not a spinyfin fork build (expected 'nativelink <ver>+spinyfin.<12-hex>')",
    )
    return version


def _default_systemctl_show(service: str) -> dict[str, str]:
    try:
        proc = subprocess.run(
            ["systemctl", "show", service, "-p", "ActiveState,MainPID"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise AttestationError(f"failed to query {service} via systemctl: {exc}") from exc
    _need(proc.returncode == 0, f"systemctl show {service} failed (exit {proc.returncode}): {proc.stderr.strip()}")
    props: dict[str, str] = {}
    for line in proc.stdout.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            props[k.strip()] = v.strip()
    return props


def _read_proc_start_ns(proc_root: Path, pid: int) -> int:
    stat_path = proc_root / str(pid) / "stat"
    global_stat_path = proc_root / "stat"
    try:
        proc_stat = stat_path.read_text(encoding="utf-8")
        global_stat = global_stat_path.read_text(encoding="utf-8")
    except OSError as exc:
        raise AttestationError(f"cannot read process start time for hub PID {pid}: {exc}") from exc
    rparen = proc_stat.rfind(")")
    _need(rparen != -1, f"malformed {stat_path}")
    fields = proc_stat[rparen + 2 :].split()
    # Field 22 (1-indexed) in /proc/<pid>/stat is starttime, which is index 19
    # after state (field 3).
    _need(len(fields) > 19 and fields[19].isdigit(), f"missing starttime in {stat_path}")
    starttime_ticks = int(fields[19])
    btime: int | None = None
    for line in global_stat.splitlines():
        if line.startswith("btime "):
            parts = line.split()
            if len(parts) == 2 and parts[1].isdigit():
                btime = int(parts[1])
                break
    _need(btime is not None, f"missing btime in {global_stat_path}")
    assert btime is not None
    clk_tck = os.sysconf("SC_CLK_TCK")
    return btime * 1_000_000_000 + (starttime_ticks * 1_000_000_000) // clk_tck


def check_running_hub(
    hub_binary: Path,
    hub_config: Path,
    hub_env: dict[str, str],
    *,
    service: str = HUB_SERVICE,
    proc_root: Path = Path("/proc"),
    systemctl_show_fn=None,
) -> int:
    """Verify the running hub loaded this exact binary, config file, and env."""
    show_fn = systemctl_show_fn or _default_systemctl_show
    props = show_fn(service)
    _need(props.get("ActiveState") == "active", f"{service} is not active (ActiveState={props.get('ActiveState')!r})")
    raw_pid = props.get("MainPID", "")
    _need(raw_pid.isdigit() and int(raw_pid) > 0, f"{service} has invalid MainPID={raw_pid!r}")
    pid = int(raw_pid)

    pid_dir = proc_root / str(pid)
    try:
        running_exe_sha = sha256_bytes((pid_dir / "exe").read_bytes())
    except OSError as exc:
        raise AttestationError(f"cannot read running hub executable ({pid_dir / 'exe'}): {exc}") from exc
    expected_exe_sha = sha256_bytes(read_regular_file(hub_binary, "hub binary"))
    _need(
        running_exe_sha == expected_exe_sha,
        f"running hub binary sha256 ({running_exe_sha}) does not match {hub_binary} ({expected_exe_sha})",
    )

    try:
        raw_cmdline = (pid_dir / "cmdline").read_bytes()
    except OSError as exc:
        raise AttestationError(f"cannot read running hub cmdline ({pid_dir / 'cmdline'}): {exc}") from exc
    argv = [part.decode("utf-8", "replace") for part in raw_cmdline.split(b"\0") if part]
    resolved_cfg = hub_config.resolve()
    cfg_matches = any(
        arg == str(resolved_cfg) or (arg.startswith("/") and Path(arg).resolve() == resolved_cfg)
        for arg in argv[1:]
    )
    _need(
        cfg_matches,
        f"running hub cmdline {argv!r} does not load hub config {resolved_cfg}",
    )

    start_ns = _read_proc_start_ns(proc_root, pid)
    cfg_stat = hub_config.stat()
    cfg_changed_ns = max(cfg_stat.st_mtime_ns, cfg_stat.st_ctime_ns)
    # Allow 2s slack for /proc/stat btime integer-second truncation.
    _need(
        cfg_changed_ns <= start_ns + 2_000_000_000,
        f"hub config {hub_config} was modified after the running hub (PID {pid}) started; restart or roll out the hub first",
    )

    try:
        raw_env = (pid_dir / "environ").read_bytes()
    except OSError as exc:
        raise AttestationError(f"cannot read running hub environ ({pid_dir / 'environ'}): {exc}") from exc
    running_env: dict[str, str] = {}
    for item in raw_env.split(b"\0"):
        if b"=" in item:
            k, v = item.split(b"=", 1)
            running_env[k.decode("utf-8", "replace")] = v.decode("utf-8", "replace")
    live_nl_env = {
        k: v for k, v in running_env.items()
        if k.startswith("NL_") and k not in UNIT_OWNED_NL_ENV_VARS
    }
    _need(
        live_nl_env == hub_env,
        "running hub NL_* environment does not match the supplied hub.env",
    )
    return pid


def fetch_workers(admin_listen: str, *, timeout: float = 10.0) -> list[dict[str, object]]:
    url = f"http://{admin_listen}/admin/scheduler/{SCHEDULER}/workers"
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(url, timeout=timeout) as response:
            status = getattr(response, "status", 200) or 200
            body = response.read().decode("utf-8")
    except urllib.error.HTTPError as exc:
        raise AttestationError(f"admin API {url} returned HTTP {exc.code}") from exc
    except (OSError, urllib.error.URLError, UnicodeDecodeError) as exc:
        raise AttestationError(f"failed to fetch {url}: {exc}") from exc
    _need(status == 200, f"admin API {url} returned HTTP {status}")
    try:
        data = json.loads(body)
    except json.JSONDecodeError as exc:
        raise AttestationError(f"admin API {url} returned invalid JSON: {exc}") from exc
    _need(isinstance(data, list), f"admin API {url} returned {type(data).__name__}, expected list")
    return data


def validate_workers(
    workers: list[dict[str, object]],
    spot_hosts: list[str],
    target_host: str,
) -> list[dict[str, str]]:
    spot_host_set = set(spot_hosts)
    seen_hosts: dict[str, str] = {}
    static_workers: list[dict[str, str]] = []

    for row in workers:
        _need(isinstance(row, dict), f"malformed worker entry: {row!r}")
        wid = row.get("id")
        _need(isinstance(wid, str) and bool(wid), f"worker entry missing string id: {row!r}")
        assert isinstance(wid, str)
        props = row.get("platform_properties")
        _need(isinstance(props, dict), f"worker {wid!r} missing platform_properties object")
        assert isinstance(props, dict)
        name = props.get("worker-host")
        _need(isinstance(name, str) and bool(name), f"worker {wid!r} missing non-empty worker-host property")
        assert isinstance(name, str)
        _need(name not in seen_hosts, f"duplicate connected workers for worker-host {name!r}: {seen_hosts.get(name)!r} and {wid!r}")
        seen_hosts[name] = wid

        tier = props.get("worker_tier")
        if tier == "spot":
            _need(name in spot_host_set, f"Spot worker {wid!r} has worker-host {name!r} not in spot_hosts {spot_hosts!r}")
            _need(props.get("OSFamily") == "linux", f"Spot worker {wid!r} must advertise OSFamily='linux'")
            _need("local_only" not in props, f"Spot worker {wid!r} must not advertise local_only")
            if name == target_host:
                _need(
                    row.get("is_quarantined") is True,
                    f"target Spot worker {name!r} ({wid}) is connected but not quarantined",
                )
        else:
            _need(
                name not in spot_host_set,
                f"worker {wid!r} uses Spot host {name!r} without worker_tier='spot' (got {tier!r})",
            )
            _need(tier == "local", f"static worker {name!r} ({wid}) has worker_tier={tier!r}, expected 'local'")
            _need(
                props.get("local_only") == "1",
                f"static worker {name!r} ({wid}) has local_only={props.get('local_only')!r}, expected '1'",
            )
            static_workers.append({
                "worker-host": name,
                "worker_tier": "local",
                "local_only": "1",
            })

    _need(bool(static_workers), "no connected static workers reported by the hub")
    return sorted(static_workers, key=lambda r: r["worker-host"])


def get_clean_mono_commit(repo_root: Path) -> str:
    try:
        head_proc = subprocess.run(
            ["git", "-C", str(repo_root), "rev-parse", "HEAD"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
        status_proc = subprocess.run(
            ["git", "-C", str(repo_root), "status", "--porcelain", "--untracked-files=all"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise AttestationError(f"failed to inspect git checkout at {repo_root}: {exc}") from exc
    _need(head_proc.returncode == 0, f"git rev-parse HEAD failed: {head_proc.stderr.strip()}")
    _need(status_proc.returncode == 0, f"git status failed: {status_proc.stderr.strip()}")
    _need(
        not status_proc.stdout.strip(),
        f"checkout at {repo_root} is not clean; run from a clean checkout of main",
    )
    commit = head_proc.stdout.strip()
    _need(bool(HEX40_RE.fullmatch(commit)), f"HEAD commit {commit!r} is not a 40-hex SHA")
    try:
        ancestor_proc = subprocess.run(
            ["git", "-C", str(repo_root), "merge-base", "--is-ancestor",
             commit, "refs/remotes/origin/main"],
            capture_output=True,
            text=True,
            timeout=10,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise AttestationError(f"failed to verify origin/main ancestry: {exc}") from exc
    _need(
        ancestor_proc.returncode == 0,
        "HEAD is not contained in origin/main or origin/main is unavailable; "
        "fetch origin and run from a clean checkout of main",
    )
    return commit


def attest(
    *,
    host: str,
    worker_config: Path,
    hub_config: Path,
    hub_env_path: Path,
    hub_binary: Path,
    producer_path: Path | None = None,
    mono_commit_fn=None,
    proc_root: Path = Path("/proc"),
    systemctl_show_fn=None,
    fetch_workers_fn=None,
) -> dict[str, object]:
    validate_host(host)
    producer = producer_path or Path(__file__).resolve()
    producer_sha256 = sha256_bytes(read_regular_file(producer, "producer script"))
    repo_root = producer.resolve().parents[3]
    mono_commit = mono_commit_fn() if mono_commit_fn is not None else get_clean_mono_commit(repo_root)
    _need(isinstance(mono_commit, str) and bool(HEX40_RE.fullmatch(mono_commit)), f"invalid mono_commit: {mono_commit!r}")

    worker_bytes = read_regular_file(worker_config, "worker config")
    hub_bytes = read_regular_file(hub_config, "hub config")
    hub_env_bytes = read_regular_file(hub_env_path, "hub env")
    try:
        hub_env = parse_hub_env(hub_env_bytes.decode("utf-8"))
    except UnicodeDecodeError as exc:
        raise AttestationError(f"hub.env is not valid UTF-8: {exc}") from exc
    admin_listen = validate_admin_listen(hub_env.get("NL_HUB_ADMIN_LISTEN"))

    worker_info = validate_worker_config(worker_bytes, host)
    hub_info = validate_hub_config(hub_bytes, hub_env, host)
    hub_version = check_hub_binary_version(hub_binary)
    check_running_hub(
        hub_binary,
        hub_config,
        hub_env,
        proc_root=proc_root,
        systemctl_show_fn=systemctl_show_fn,
    )

    workers = fetch_workers_fn(admin_listen) if fetch_workers_fn is not None else fetch_workers(admin_listen)
    spot_cfg = hub_info["spot_spillover"]
    assert isinstance(spot_cfg, dict)
    static_workers = validate_workers(workers, spot_cfg["spot_hosts"], host)

    return {
        "schema": SCHEMA,
        "mono_commit": mono_commit,
        "producer_sha256": producer_sha256,
        "host": host,
        "scheduler": SCHEDULER,
        "worker_api_uri": worker_info["worker_api_uri"],
        "worker_config_sha256": worker_info["worker_config_sha256"],
        "hub_config_sha256": hub_info["hub_config_sha256"],
        "hub_version": hub_version,
        "property_types": hub_info["property_types"],
        "spot_spillover": spot_cfg,
        "static_workers": static_workers,
    }


def _parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=(
            "Read-only verifier for NativeLink Spot test-only routing. "
            "Prints a nativelink-spot-routing/v1 JSON attestation on stdout."
        ),
    )
    parser.add_argument("--host", required=True, help="Exact Spot worker-host being admitted.")
    parser.add_argument("--worker-config", required=True, type=Path, help="Copy of the Spot host's worker.json5.")
    parser.add_argument("--hub-config", required=True, type=Path, help="Deployed hub.json5.")
    parser.add_argument("--hub-env", required=True, type=Path, help="Deployed hub.env.")
    parser.add_argument("--hub-binary", required=True, type=Path, help="Running hub executable.")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    try:
        args = _parse_args(argv)
        result = attest(
            host=args.host,
            worker_config=args.worker_config,
            hub_config=args.hub_config,
            hub_env_path=args.hub_env,
            hub_binary=args.hub_binary,
        )
    except AttestationError as exc:
        print(f"spot-routing-attestation: ERROR: {exc}", file=sys.stderr)
        return 1
    except Exception as exc:  # fail closed with nothing on stdout
        print(f"spot-routing-attestation: ERROR: {exc}", file=sys.stderr)
        return 1
    sys.stdout.write(json.dumps(result, indent=2) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
