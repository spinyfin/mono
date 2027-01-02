"""Single source of truth for Linux NativeLink worker systemd memory limits."""

from pathlib import Path
import re

GIB = 1024 * 1024 * 1024
OOM_SCORE_ADJUST = 300
DROPIN_NAME = "memory.conf"
SYSTEMD_UNIT = "nativelink-worker"
DEFAULT_MEMINFO = Path("/proc/meminfo")


def _require_int(value, label, *, minimum=1):
    if isinstance(value, bool) or not isinstance(value, int) or value < minimum:
        raise ValueError(f"Invalid {label}: {value!r}")
    return value


def derived_limits_gib(slots):
    """Per-slot rule: MemoryHigh = 2*slots GiB, MemoryMax = high + min(4, max(2, slots//4)) GiB."""
    slots = _require_int(slots, "slots", minimum=1)
    high = 2 * slots
    hard = high + min(4, max(2, slots // 4))
    return high, hard


def ram_reserve_gib(host_name, agents):
    """RAM reserved outside the worker cgroup: 3 GiB OS + 2 GiB/agent (+ 8 GiB on headcrash)."""
    agents = _require_int(agents, f"agents for {host_name}", minimum=0)
    return 3 + 2 * agents + (8 if host_name == "headcrash" else 0)


def check_ram_guard(host_name, max_gib, ram_gib, agents, *, slots=None, source="declared"):
    """Fail loudly if MemoryMax exceeds the host's RAM budget."""
    max_gib = _require_int(max_gib, f"memory_max_gib for {host_name}", minimum=1)
    ram_gib = _require_int(ram_gib, f"ram_gib for {host_name}", minimum=1)
    reserve = ram_reserve_gib(host_name, agents)
    budget = ram_gib - reserve
    if max_gib > budget:
        slot_detail = f", slots={slots}" if slots is not None else ""
        raise ValueError(
            f"{host_name}: MemoryMax={max_gib}G exceeds {source} RAM budget {budget}G "
            f"(ram={ram_gib}G, reserve={reserve}G{slot_detail}, agents={agents})"
        )
    return budget


def validate_host_fields(host):
    """Validate Linux host memory-limit inventory fields (ram_gib, agents, optional override)."""
    name = host["name"]
    ram_gib = _require_int(host.get("ram_gib"), f"ram_gib for {name}", minimum=1)
    agents = _require_int(host.get("agents"), f"agents for {name}", minimum=0)
    has_high = "memory_high_gib" in host
    has_max = "memory_max_gib" in host
    has_reason = "memory_override_reason" in host
    if has_high or has_max:
        if not (has_high and has_max):
            raise ValueError(
                f"{name}: set both memory_high_gib and memory_max_gib, or neither"
            )
        high = _require_int(host["memory_high_gib"], f"memory_high_gib for {name}", minimum=1)
        hard = _require_int(host["memory_max_gib"], f"memory_max_gib for {name}", minimum=1)
        if high >= hard:
            raise ValueError(
                f"{name}: memory_high_gib ({high}) must be less than memory_max_gib ({hard})"
            )
        reason = host.get("memory_override_reason")
        if not isinstance(reason, str) or not reason.strip():
            raise ValueError(
                f"{name}: memory_override_reason is required when overriding memory limits"
            )
    elif has_reason:
        raise ValueError(
            f"{name}: memory_override_reason requires memory_high_gib and memory_max_gib"
        )
    return ram_gib, agents


def compute_limits(host, *, ram_gib=None):
    """Return (memory_high_gib, memory_max_gib) for a static Linux host after RAM-guard check."""
    name = host["name"]
    slots = _require_int(host.get("slots"), f"slots for {name}", minimum=1)
    declared_ram, agents = validate_host_fields(host)
    if "memory_high_gib" in host:
        high, hard = host["memory_high_gib"], host["memory_max_gib"]
    else:
        high, hard = derived_limits_gib(slots)
    check_ram_guard(name, hard, declared_ram, agents, slots=slots, source="declared")
    if ram_gib is not None:
        check_ram_guard(name, hard, ram_gib, agents, slots=slots, source="live")
    return high, hard


def read_meminfo_ram_gib(path=DEFAULT_MEMINFO):
    """Read usable MemTotal in whole GiB (floor division) from /proc/meminfo."""
    text = Path(path).read_text()
    match = re.search(r"^MemTotal:\s+(\d+)\s+kB$", text, re.M)
    if not match:
        raise ValueError(f"Cannot parse MemTotal from {path}")
    mem_kb = int(match.group(1))
    ram_gib = mem_kb // (1024 * 1024)
    if ram_gib <= 0:
        raise ValueError(f"Invalid MemTotal ({mem_kb} kB) in {path}")
    return ram_gib


def check_live_ram(host, meminfo_path=DEFAULT_MEMINFO):
    """Validate host's computed limits against both declared RAM and live /proc/meminfo."""
    live_ram_gib = read_meminfo_ram_gib(meminfo_path)
    return compute_limits(host, ram_gib=live_ram_gib)


def render_dropin(high_gib, max_gib):
    """Render nativelink-worker.service.d/memory.conf with OOMScoreAdjust=300."""
    high_gib = _require_int(high_gib, "memory_high_gib", minimum=1)
    max_gib = _require_int(max_gib, "memory_max_gib", minimum=1)
    if high_gib >= max_gib:
        raise ValueError(
            f"memory_high_gib ({high_gib}) must be less than memory_max_gib ({max_gib})"
        )
    return (
        "[Service]\n"
        f"MemoryHigh={high_gib}G\n"
        f"MemoryMax={max_gib}G\n"
        f"OOMScoreAdjust={OOM_SCORE_ADJUST}\n"
    )


def parse_dropin(text):
    """Parse (memory_high_gib, memory_max_gib) from a rendered memory.conf drop-in."""
    high = re.search(r"^MemoryHigh=(\d+)G$", text, re.M)
    hard = re.search(r"^MemoryMax=(\d+)G$", text, re.M)
    if not high or not hard:
        raise ValueError("Cannot parse MemoryHigh/MemoryMax from memory.conf")
    return int(high.group(1)), int(hard.group(1))


def parse_systemctl_memory(output):
    """Parse `systemctl --user show nativelink-worker -p MemoryHigh -p MemoryMax` output."""
    values = {}
    for raw in output.splitlines():
        line = raw.strip()
        if not line:
            continue
        if "=" not in line:
            raise ValueError(f"Malformed systemctl show line: {raw!r}")
        key, value = line.split("=", 1)
        if key in ("MemoryHigh", "MemoryMax"):
            if key in values:
                raise ValueError(f"Duplicate {key} in systemctl show output")
            values[key] = value
    missing = [key for key in ("MemoryHigh", "MemoryMax") if key not in values]
    if missing:
        raise ValueError(
            f"systemctl show output missing required property: {', '.join(missing)}"
        )
    return values


def verify_live_memory(output, expected_high_gib, expected_max_gib):
    """Fail loudly unless live systemd MemoryHigh/MemoryMax match the expected GiB values."""
    actual = parse_systemctl_memory(output)
    expected = {
        "MemoryHigh": str(expected_high_gib * GIB),
        "MemoryMax": str(expected_max_gib * GIB),
    }
    if actual != expected:
        raise RuntimeError(
            f"Live {SYSTEMD_UNIT} memory limits mismatch: "
            f"actual={actual}, expected={expected} "
            f"({expected_high_gib}G/{expected_max_gib}G)"
        )
