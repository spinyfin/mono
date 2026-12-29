"""Synthetic Prometheus data for a Grafana dashboard, derived from its queries.

Every metric a dashboard selects gets series whose labels satisfy the matchers,
grouping clauses and legends that read it, so a new panel usually renders with
no fixture work. Values are a deterministic function of the series identity and
the offset from the anchor time, so two captures show the same shapes.
"""

import hashlib
import itertools
import math
import random
import re

GIB = 1024**3

# Values are correlated across these labels: one series per machine.
MACHINE_LABELS = ("host", "instance", "execution_worker_id")
HOSTS = ("headcrash", "anaplian", "rascal", "zakalwe")
LINUX_HOSTS = frozenset({"headcrash"})

LABEL_VALUES = {
    "os": ["linux", "macos"],
    "platform": ["linux", "macos"],
    "cpu": [str(n) for n in range(8)],
    "cache_type": ["cas_small", "cas_large", "ac"],
    "result": ["hit", "miss"],
    "outcome": ["ok", "timeout"],
    "execution_outcome": ["COMPLETED", "KILLED_TIMEOUT", "KILLED_EXTERNAL"],
    "execution_stage": ["queued", "executing", "completed"],
    "execution_action_mnemonic": ["Rustc", "CppCompile", "TestRunner", "SwiftCompile", "Genrule"],
    "group": ["Rustc", "CppCompile", "TestRunner", "SwiftCompile", "Genrule"],
    "pipeline": ["mono", "cube", "docs"],
    "queue": ["default", "linux", "macos"],
    "state": ["passed", "failed"],
    "branch": ["main", "pull-request"],
    "source": ["webhook", "api", "ui"],
    "step": ["build", "test", "lint"],
    "retry_type": ["manual", "automatic"],
    "event": ["inserted", "removed"],
    "reason": ["lru", "replaced", "explicit"],
    "representation": ["identity", "zstd"],
    "since": ["insert", "access"],
    "path": ["/Volumes/build", "/Volumes/cache"],
    "mode": ["idle", "user", "system"],
    "prefix": ["/Users/builder", "/private/var"],
    "kind": ["created", "modified"],
    "process": ["bazel", "jj"],
    "command": ["bazel", "jj"],
    "repo": ["appoint", "flunge", "mono"],
    "language": ["Python", "Rust", "Swift"],
    "commit": ["abc1234"],
}

# Labels a metric has that queries count over without ever naming them.
IMPLICIT_LABELS = {"node_cpu_seconds_total": ("cpu", "mode")}

# Label values that only make sense for metrics matching a pattern.
METRIC_LABEL_VALUES = [
    (r"workload_.*", {"outcome": ["cache_hit", "executed"]}),
    (r"workload_package_", {"group": ["//tools/boss", "//tools/cube", "//tools/checkleft", "//lib/rust"]}),
    (r"workload_target_", {"group": ["//tools/boss/engine:core", "//tools/cube:cube", "//tools/checkleft:checkleft"]}),
    (r"workload_source_", {"group": ["buildkite", "agent", "developer"]}),
]

NOT_SELECTORS = frozenset(
    "sum min max avg count stddev stdvar topk bottomk quantile count_values group "
    "by without on ignoring group_left group_right bool offset and or unless atan2 inf nan".split()
)
COUNTER_FUNCTIONS = frozenset({"rate", "irate", "increase", "resets"})
GROUPING = frozenset({"by", "on", "group_left", "group_right", "without", "ignoring"})

TOKEN = re.compile(
    r"""(?P<string>"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`[^`]*`)
    |(?P<number>\d+(?:\.\d+)?(?:ms|[smhdwy])?(?:\d+(?:ms|[smhdwy]))*)
    |(?P<name>[A-Za-z_:][A-Za-z0-9_:]*)
    |(?P<op>=~|!~|!=|==|<=|>=|[{}()\[\],=<>+\-*/%^@])""",
    re.VERBOSE,
)

SERIES_CAP = 600
# Year-scale dashboards (Repositories) need more than 72h of samples.
MAX_HISTORY = 400 * 86400


def parse_duration(text):
    """Seconds in a PromQL or Grafana duration such as `90s` or `1h30m`."""
    units = {"ms": 0.001, "s": 1, "m": 60, "h": 3600, "d": 86400, "w": 604800, "M": 2592000, "y": 31536000}
    parts = re.findall(r"(\d+(?:\.\d+)?)(ms|[smhdwMy])", text)
    return int(sum(float(number) * units[unit] for number, unit in parts))


def all_panels(panels):
    for panel in panels:
        yield panel
        yield from all_panels(panel.get("panels", []))


def dashboard_range(dashboard):
    """Seconds covered by the dashboard's default time range."""
    start = str(dashboard.get("time", {}).get("from", "now-6h"))
    return parse_duration(start) or 6 * 3600


def dashboard_queries(dashboard):
    """Yield (expr, legend) for panel targets, annotations and variables."""
    for panel in all_panels(dashboard.get("panels", [])):
        for target in panel.get("targets", []):
            if target.get("expr"):
                yield target["expr"], target.get("legendFormat", "")
    for annotation in dashboard.get("annotations", {}).get("list", []):
        if annotation.get("expr"):
            yield annotation["expr"], ""
    for variable in dashboard.get("templating", {}).get("list", []):
        if variable.get("type") != "query":
            continue
        query = variable.get("query")
        if isinstance(query, dict):
            query = query.get("query", "")
        match = re.fullmatch(r"\s*label_values\((?:(.*),\s*)?(\w+)\)\s*", str(query))
        if match and match.group(1):
            yield match.group(1), "{{%s}}" % match.group(2)
        elif not match and query:
            yield str(query), ""


def variable_options(dashboard):
    """Possible values of the dashboard's custom variables."""
    options = {}
    for variable in dashboard.get("templating", {}).get("list", []):
        if variable.get("type") == "custom":
            values = [v.strip() for v in str(variable.get("query", "")).split(",") if v.strip()]
            options[variable["name"]] = values
    return options


def expand_variables(expr, options):
    """Substitute variables, once per value of any that form part of a name."""
    expr = re.sub(r"\$\{?__rate_interval\}?|\$\{?__interval\}?", "5m", expr)
    expr = re.sub(r"\$\{?__range_s\}?", "3600", expr)
    expr = re.sub(r"\$\{?__range\}?", "1h", expr)
    in_name = [
        name
        for name in options
        if re.search(r"[A-Za-z0-9_]\$\{%s\}|\$\{%s\}[A-Za-z0-9_]" % (name, name), expr)
    ]
    expanded = []
    for values in itertools.product(*(options[name] for name in in_name)):
        text = expr
        for name, value in zip(in_name, values):
            text = text.replace("${%s}" % name, value)
        # Elsewhere a variable stands for a matcher value or a number.
        text = re.sub(r'"\$\{?\w+\}?"', '".*"', text)
        text = re.sub(r"\$\{?\w+\}?", "5", text)
        expanded.append(text)
    return expanded


def analyse_expr(expr):
    """Return the selectors in `expr` and the labels its grouping clauses name.

    A selector is (metric, [(label, operator, value)], counter_function_used,
    labels read by an enclosing label_replace, labels that one creates).
    """
    tokens = [(m.lastgroup, m.group()) for m in TOKEN.finditer(expr)]
    selectors, grouping = [], set()
    calls = []  # per open parenthesis: (function name, labels read, label created)
    i = 0

    def text(index):
        return tokens[index][1] if index < len(tokens) else ""

    def matchers(index):
        found = []
        while index < len(tokens) and text(index) != "}":
            if text(index + 1) in ("=", "!=", "=~", "!~"):
                found.append((text(index).strip("\"'"), text(index + 1), text(index + 2)[1:-1]))
                index += 3
            else:
                index += 1
        return found, index + 1

    while i < len(tokens):
        kind, value = tokens[i]
        if kind == "name" and value in GROUPING and text(i + 1) == "(":
            i += 2
            while i < len(tokens) and text(i) != ")":
                if tokens[i][0] == "name" and value not in ("without", "ignoring"):
                    grouping.add(text(i))
                i += 1
            i += 1
            continue
        if value == "(":
            previous = text(i - 1) if i and tokens[i - 1][0] == "name" else ""
            read, created = set(), set()
            if previous in ("label_replace", "label_join"):
                depth, strings, j = 0, [], i
                while j < len(tokens):
                    depth += {"(": 1, "{": 1, ")": -1, "}": -1}.get(text(j), 0)
                    if depth == 0:
                        break
                    if depth == 1 and tokens[j][0] == "string":
                        strings.append(text(j)[1:-1])
                    j += 1
                if strings:
                    created.add(strings[0])
                    read.update(filter(None, strings[2:3] if previous == "label_replace" else strings[2:]))
            calls.append((previous, read, created))
        elif value == ")" and calls:
            calls.pop()
        elif value == "{":
            found, i = matchers(i + 1)
            names = [v for label, op, v in found if label == "__name__" and op == "="]
            if names:
                selectors.append((names[0], [f for f in found if f[0] != "__name__"], False, *enclosing(calls)))
            continue
        elif kind == "name" and value.lower() not in NOT_SELECTORS and text(i + 1) != "(":
            counter = bool(calls) and calls[-1][0] in COUNTER_FUNCTIONS
            found = []
            i += 1
            if text(i) == "{":
                found, i = matchers(i + 1)
            selectors.append((value, found, counter, *enclosing(calls)))
            continue
        i += 1
    return selectors, grouping


def enclosing(calls):
    """Labels read and created by the label_replace calls around a selector."""
    read = set().union(*(call[1] for call in calls))
    return read, set().union(*(call[2] for call in calls))


class Metric:
    def __init__(self, name):
        self.name = name
        self.labels = set()
        self.values = {}
        self.counter = False


def literal_values(operator, value):
    """Label values that satisfy an `=` or a plain `a|b` regex matcher."""
    if not value or operator not in ("=", "=~"):
        return []
    if operator == "=":
        return [value]
    parts = value.split("|")
    return parts if all(re.fullmatch(r"[\w/:\- ]+", p) for p in parts) else []


def collect_metrics(dashboard):
    """Map of metric name to the labels its series need."""
    metrics = {}
    options = variable_options(dashboard)
    for expr, legend in dashboard_queries(dashboard):
        for text in expand_variables(expr, options):
            selectors, grouping = analyse_expr(text)
            query_labels = grouping | set(re.findall(r"\{\{\s*(\w+)\s*\}\}", legend))
            for name, matchers, counter, read, created in selectors:
                metric = metrics.setdefault(name, Metric(name))
                metric.counter |= counter
                metric.labels |= (query_labels | read) - created
                for label, operator, value in matchers:
                    metric.labels.add(label)
                    for literal in literal_values(operator, value):
                        values = metric.values.setdefault(label, [])
                        if literal not in values:
                            values.append(literal)
    for metric in metrics.values():
        metric.labels.discard("le")
        if metric.name.endswith("_total"):
            metric.counter = True
        elif metric.name.endswith("_bucket"):
            metric.counter = True
        elif metric.name.endswith(("_sum", "_count")):
            base = metric.name.rsplit("_", 1)[0]
            metric.counter |= base + "_bucket" in metrics
    return metrics


def merged(first, second):
    return list(dict.fromkeys(list(first) + list(second)))


def override_rows(rows, explicit):
    """Apply overridden values to labels whose values are correlated by row.

    Each overridden label cycles through its values. `os` and `platform` follow
    each other when only one is overridden.
    """
    explicit = dict(explicit)
    for label, other in (("os", "platform"), ("platform", "os")):
        if other in explicit:
            explicit.setdefault(label, explicit[other])
    replaced = {label: values for label, values in explicit.items() if rows and label in rows[0]}
    if not rows or not all(replaced.values()):
        return [] if replaced else rows
    result = {}
    for index in range(max([len(rows), *map(len, replaced.values())])):
        row = dict(rows[index % len(rows)])
        row.update({label: values[index % len(values)] for label, values in replaced.items()})
        result[tuple(sorted(row.items()))] = row
    return list(result.values())


def label_sets(metric, overrides):
    """One label dictionary per series of a metric, without `le`."""
    spec = overrides.get("metrics", {}).get(metric.name, {})
    defaults = dict(LABEL_VALUES)
    for pattern, values in METRIC_LABEL_VALUES:
        if re.search(pattern, metric.name):
            defaults.update(values)
    # Explicit overrides replace a label's values; per-metric beats global.
    shared, own = overrides.get("labels", {}), spec.get("labels", {})
    explicit = {**shared, **own}

    def values_for(label):
        if label in explicit:
            return explicit[label]
        fallback = defaults.get(label, [])
        found = merged(metric.values.get(label, []), fallback)
        return found or [f"{label}-a", f"{label}-b"]

    labels = metric.labels | set(own) | set(IMPLICIT_LABELS.get(metric.name, ()))
    dimensions = []
    machine = [label for label in MACHINE_LABELS if label in labels]
    if machine:
        chosen = [source[label] for source in (own, shared) for label in ("host", "instance") if label in source]
        hosts = chosen[0] if chosen else merged(metric.values.get("host", []) + metric.values.get("instance", []), HOSTS)
        rows = []
        for host in hosts:
            row = {label: host for label in machine}
            if "execution_worker_id" in row:
                row["execution_worker_id"] = f"{host}-worker"
            for label in ("os", "platform"):
                if label in labels:
                    row[label] = "linux" if host in LINUX_HOSTS else "macos"
            rows.append(row)
        labels -= set(machine) | {"os", "platform"}
        dimensions.append(override_rows(rows, explicit))
    elif {"os", "platform"} <= labels:
        rows = [{"os": v, "platform": v} for v in values_for("platform")]
        dimensions.append(override_rows(rows, explicit))
        labels -= {"os", "platform"}
    for label in sorted(labels):
        dimensions.append([{label: value} for value in values_for(label)])
    while math.prod(len(d) for d in dimensions) > SERIES_CAP:
        max(dimensions, key=len).pop()
    result = []
    for combination in itertools.product(*dimensions):
        row = {}
        for part in combination:
            row.update(part)
        result.append(row)
    return result


def history_seconds(dashboard):
    """How far back samples must go: the range plus the longest lookback."""
    span = dashboard_range(dashboard)
    lookback = 0
    for expr, _ in dashboard_queries(dashboard):
        if re.search(r"\$\{?__range", expr):
            lookback = max(lookback, span)
        for window in re.findall(r"(?:\[|offset\s+)((?:\d+(?:ms|[smhdwy]))+)", expr):
            lookback = max(lookback, parse_duration(window))
    return min(max(span + lookback + 600, 3 * 3600), MAX_HISTORY)


def sample_offsets(history, span):
    """Seconds relative to the anchor: dense near it, sparser beyond 72h."""
    dense = min(history, max(2 * 3600, min(span + 1800, 6 * 3600)))
    recent = min(history, 72 * 3600)
    week = min(history, 7 * 86400)
    offsets = []
    if history > week:
        offsets += list(range(-history, -week, 86400))
    if week > recent:
        offsets += list(range(-week, -recent, 3600))
    if recent > dense:
        offsets += list(range(-recent, -dense, 120))
    offsets += list(range(-dense, 1, 30))
    return offsets


class Wave:
    """A repeatable wobble around 1.0, seeded by a series identity."""

    def __init__(self, seed):
        self.random = random.Random(hashlib.sha256(seed.encode()).digest())
        self.slow = self.random.uniform(900, 4000), self.random.uniform(0, math.tau)
        self.fast = self.random.uniform(150, 500), self.random.uniform(0, math.tau)

    def __call__(self, offset):
        return (
            1
            + 0.35 * math.sin(math.tau * offset / self.slow[0] + self.slow[1])
            + 0.15 * math.sin(math.tau * offset / self.fast[0] + self.fast[1])
        )


def rarity(labels):
    """Failure-like series happen far less often than successful ones."""
    if labels.get("lookup") == "read" and labels.get("result") == "miss":
        # A blob is normally read only once it is known to be there. An action
        # is looked up to find out, and often has no stored result.
        cache = labels.get("cache_type", "")
        if cache.startswith("cas"):
            return 0.005
        if cache == "ac":
            return 1.5
    if labels.get("rpc_grpc_status_code", "0") != "0" or labels.get("result") == "miss":
        return 0.2
    bad = re.compile(r"KILLED|timeout|fail|cancel|rejected")
    return 0.05 if any(bad.search(v) for v in labels.values()) else 1.0


def observation_rate(labels, wave, name):
    """Typical events per second, of anything that is counted one at a time."""
    rate = wave.random.uniform(0.03, 0.4) * rarity(labels)
    return rate * 0.02 if name.startswith("buildkite_") else rate


def counter_rate(name, labels, wave):
    """Typical increase per second."""
    base = observation_rate(labels, wave, name)
    if name == "node_cpu_seconds_total":
        return {"idle": 0.6, "user": 0.28, "system": 0.1}.get(labels.get("mode"), 0.01) * wave.random.uniform(0.8, 1.2)
    if re.search(r"node_disk_\w+_completed_total", name):
        return base * 300
    if name.startswith(("node_disk_", "node_pressure_")):
        return base * 0.2
    if re.search(r"error|timeout|kill|retr|restart|connections|suppress|rate_limit|lost|dropped|evictions|oom|enospc|full|fail", name):
        return 0.00012 * wave.random.uniform(0.5, 2)
    if re.search(r"bytes|swapped", name):
        return base * 4e6
    if "seconds" in name and name.endswith("_total"):
        return base * 6
    return base


def gauge_function(name, labels, index, count, anchor):
    """A function of the offset giving a plausible value for one gauge series."""
    wave = Wave(name + repr(sorted(labels.items())))
    pick = wave.random.uniform
    odd_one_out = count > 1 and index == count - 1

    def constant(value):
        return lambda offset: value

    def around(base, low=0.0, high=math.inf, whole=False, swing=1.0):
        def value(offset):
            result = min(max(base * (1 + swing * (wave(offset) - 1)), low), high)
            return round(result) if whole else result

        return value

    if name == "repo_code_lines":
        # Made-up totals so captures never show private-repository counts.
        bases = {"appoint": 18000, "flunge": 52000, "mono": 310000}
        share = {"Python": 0.45, "Rust": 0.40, "Swift": 0.15}.get(labels.get("language"), 1.0)
        base = bases.get(labels.get("repo"), 10000) * share

        def value(offset):
            year = 365 * 86400
            progress = max(0.0, min(1.0, 1.0 + offset / year))
            grown = base * (0.82 + 0.18 * progress)
            return round(grown * (0.99 + 0.02 * (wave(offset) - 1)))

        return value
    if re.search(r"start_time_seconds", name):
        return constant(anchor - 3 * 86400)
    if re.search(r"since_timestamp", name):
        return constant(0)
    if "success_timestamp" in name:
        return constant(anchor - 20)
    if "timestamp_seconds" in name:
        return constant(anchor - int(pick(60, 5400)))
    if re.search(r"build_number", name):
        return constant(1400 + int(pick(0, 4)))
    if re.search(r"(^|_)up$|_info$", name):
        return constant(1)
    if re.search(r"_passed$", name):
        return constant(0 if odd_one_out else 1)
    if re.search(r"draining|paused|behind|unsatisfiable|probe_error", name):
        return constant(1 if odd_one_out else 0)
    if re.search(r"slots$", name):
        return constant(8)
    if re.search(r"total_agent_count|expected_workers", name):
        return constant(6)
    if re.search(r"connected", name):
        return around(5, 1, 6, whole=True)
    if re.search(r"running|busy", name):
        return around(pick(2, 5), 0, 6, whole=True)
    if "bytes" in name:
        swap = "swap" in name.lower()
        if re.search(r"_cap_bytes", name):
            return constant(200 * GIB)
        if "filesystem" in name:
            return constant(1000 * GIB)
        if re.search(r"Total_bytes|total_bytes", name):
            return constant((16 if swap else 64) * GIB)
        if name.startswith("node_memory") or "memory" in name:
            scale = 16 if swap else 64
            share = pick(0.03, 0.12) if re.search(r"purgeable|wired|compressed|Cached", name) else pick(0.25, 0.55)
            return around(share * scale * GIB, 0, scale * GIB, swing=0.3)
        if "cache_size" in name:
            return around(pick(0.3, 0.7) * 200 * GIB, 0, 200 * GIB, swing=0.2)
        if "cache" in name:
            return around(pick(0.3, 0.55) * 1000 * GIB, swing=0.05)
        return around(pick(0.2, 3) * GIB, swing=0.3)
    if name.startswith("node_load"):
        return around(pick(2, 10), 0)
    if re.search(r"(^|_)(age|duration|since|latency)(_|$)", name):
        return around(pick(0.05, 0.4) if "duration" in name else pick(5, 90), 0)
    if re.search(r"count|depth|queued|jobs|builds|entries|remaining", name):
        return around(pick(1, 12), 0, whole=True)
    return around(pick(5, 60), 0)


def is_age(name):
    return re.search(r"(^|_)age(_|$)", name) is not None


# The NativeLink output size histograms' own bounds: dashboards select them by `le`.
OUTPUT_SIZE_BUCKETS = [1024, 10240, 102400, 1048576, 10485760, 104857600, 1073741824, 10737418240]


def buckets_for(name):
    if name.endswith("output_size_bytes"):
        return OUTPUT_SIZE_BUCKETS
    if "bytes" in name:
        return [2.0**n for n in range(20, 36)]
    if is_age(name):
        return [60, 300, 900, 3600, 14400, 43200, 86400, 259200, 604800]
    return [0.1, 0.25, 0.5, 1, 2.5, 5, 10, 30, 60, 120, 300, 600, 1800]


def typical_observation(base, seed):
    """Median observed value of the histogram or summary called `base`."""
    value = random.Random(hashlib.sha256(seed.encode()).digest()).uniform
    if base.endswith("output_size_bytes"):
        return value(2e5, 8e5)
    if "bytes" in base:
        return value(5e7, 8e8)
    if is_age(base):
        return value(3600, 86400)
    if re.search(r"rpc|keepalive|status", base):
        return value(0.05, 2)
    return value(3, 45)


def format_bound(bound):
    """An `le` value as a Go exporter writes it, so that exact matchers hit it."""
    if bound < 1e6:
        return f"{bound:g}"
    mantissa, _, exponent = f"{bound:.16e}".partition("e")
    return f"{mantissa.rstrip('0').rstrip('.')}e{exponent}"


def format_value(value):
    return str(value) if isinstance(value, int) else f"{value:.6g}"


def series_line(name, labels):
    def escape(value):
        return value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")

    if not labels:
        return name
    return name + "{" + ",".join(f'{k}="{escape(v)}"' for k, v in sorted(labels.items())) + "}"


def write_openmetrics(out, dashboard, anchor, overrides=None):
    """Write fixture samples for `dashboard` ending at `anchor`.

    Returns the number of series written.
    """
    overrides = overrides or {}
    offsets = sample_offsets(history_seconds(dashboard), dashboard_range(dashboard))
    times = [anchor + offset for offset in offsets]
    written = 0

    def emit(name, labels, values):
        nonlocal written
        prefix = series_line(name, labels)
        out.write("".join(f"{prefix} {format_value(v)} {t}\n" for v, t in zip(values, times)))
        written += 1

    for name, metric in sorted(collect_metrics(dashboard).items()):
        spec = overrides.get("metrics", {}).get(name, {})
        rows = label_sets(metric, overrides)
        for index, labels in enumerate(rows):
            if "value" in spec:
                emit(name, labels, [spec["value"]] * len(times))
                continue
            if not metric.counter:
                function = gauge_function(name, labels, index, len(rows), anchor)
                emit(name, labels, [function(offset) for offset in offsets])
                continue
            # A histogram's _bucket, _sum and _count share one observation rate.
            base = re.sub(r"_(bucket|sum|count)$", "", name)
            seed = base + repr(sorted(labels.items()))
            wave = Wave(seed)
            if base != name and not name.endswith("_total"):
                rate = spec.get("rate", observation_rate(labels, wave, name))
            else:
                rate = spec.get("rate", counter_rate(name, labels, wave))
            total, previous, totals = rate * 86400, offsets[0], []
            for offset in offsets:
                total += rate * max(wave(offset), 0) * (offset - previous)
                previous = offset
                totals.append(total)
            if name.endswith("_bucket"):
                median = typical_observation(base, seed)
                # Output sizes have a long tail: a wider spread than durations.
                spread = 2.0 if base.endswith("output_size_bytes") else 0.8
                for bound in buckets_for(base):
                    share = 1 / (1 + math.exp(-math.log(bound / median) / spread))
                    emit(name, {**labels, "le": format_bound(bound)}, [int(t * share) for t in totals])
                emit(name, {**labels, "le": "+Inf"}, [int(t) for t in totals])
            elif name.endswith("_sum"):
                mean = typical_observation(base, seed) * 1.4
                emit(name, labels, [t * mean for t in totals])
            elif name.endswith("_seconds_total"):
                emit(name, labels, totals)
            else:
                emit(name, labels, [int(t) for t in totals])
    out.write("# EOF\n")
    return written
