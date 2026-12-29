"""NativeLink dashboard format and publication boundary (stdlib only)."""

import json
from pathlib import Path
import sys

# The host helper that pre-dates repositories.json accepts only these four.
LEGACY_DASHBOARDS = (
    "buildkite-pipelines.json",
    "mac-fseventsd.json",
    "nativelink-overview.json",
    "nativelink-workers.json",
)
DASHBOARDS = LEGACY_DASHBOARDS + ("repositories.json",)
PROVIDER = "nativelink.yaml"
DIRECTORY = "/etc/grafana/nativelink-dashboards"
# This exact allowlisted provider is also the privileged installer's policy.
# Changing its scope requires updating the root-owned validator on headcrash.
PROVISIONING = """apiVersion: 1
providers:
  - name: "NativeLink Dashboards"
    orgId: 1
    folder: "NativeLink"
    type: file
    disableDeletion: false
    updateIntervalSeconds: 30
    allowUiUpdates: false
    options:
      path: /etc/grafana/nativelink-dashboards
"""


def canonical(value):
    return json.dumps(value, indent=2, sort_keys=True, allow_nan=False) + "\n"


def assert_sorted_keys(value, path):
    """Fail unless every JSON object under value has lexicographically sorted keys."""
    if isinstance(value, dict):
        keys = list(value.keys())
        if keys != sorted(keys):
            raise ValueError(f"{path}: object keys are not sorted: {keys}")
        for key, child in value.items():
            assert_sorted_keys(child, f"{path}.{key}")
    elif isinstance(value, list):
        for idx, child in enumerate(value):
            assert_sorted_keys(child, f"{path}[{idx}]")


def unique_keys(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def parse(text):
    return json.loads(text, object_pairs_hook=unique_keys)


def validate_dashboard(dashboard, uid):
    if dashboard.get("uid") != uid:
        raise ValueError(f"expected dashboard uid {uid}")
    if "id" in dashboard or "version" in dashboard:
        raise ValueError("remove volatile dashboard id/version")
    seen = set()

    def panels(items):
        occupied = []
        for panel in items:
            identity = panel["id"]
            if type(identity) is not int or identity in seen:
                raise ValueError(f"invalid or duplicate panel id: {identity}")
            seen.add(identity)
            source = panel.get("datasource")
            if not isinstance(source, dict) or not source.get("uid") or not source.get("type"):
                raise ValueError(f"panel {identity}: missing datasource")
            grid = panel["gridPos"]
            x, y, w, h = (grid[key] for key in ("x", "y", "w", "h"))
            if any(type(v) is not int for v in (x, y, w, h)) or min(x, y) < 0 or min(w, h) <= 0 or x + w > 24:
                raise ValueError(f"panel {identity}: invalid gridPos")
            for other, ox, oy, ow, oh in occupied:
                if x < ox + ow and ox < x + w and y < oy + oh and oy < y + h:
                    raise ValueError(f"panels {other} and {identity} overlap")
            occupied.append((identity, x, y, w, h))
            # Collapsed rows have their own layout; ids are dashboard-wide.
            panels(panel.get("panels", []))

    if not dashboard.get("panels"):
        raise ValueError("dashboard has no panels")
    panels(dashboard["panels"])


# Known-default keys that Grafana exports as empty strings, lists, or mappings.
# Only these keys (optionally scoped to their parent key) are pruned when empty
# so meaningful empty values like options.reduceOptions.calcs: [] or expr: ""
# are preserved.
_PRUNE_EMPTY_STR_KEYS = frozenset({"description", "legendFormat", "textFormat", "weekStart"})
_PRUNE_EMPTY_DICT_KEYS = frozenset({"fieldConfig", "options", "templating", "timepicker"})
_PRUNE_SCOPED_EMPTY = {
    ("fieldConfig", "defaults"): ({},),
    ("fieldConfig", "overrides"): ([],),
    ("defaults", "mappings"): ([],),
    ("legend", "calcs"): ([],),
    ("options", "fields"): ({},),
    ("reduceOptions", "fields"): ("",),
    ("templating", "list"): ([],),
}


def _should_prune_empty(parent_key, key, cleaned, container):
    if cleaned == "" and key in _PRUNE_EMPTY_STR_KEYS:
        return True
    if cleaned == {} and key in _PRUNE_EMPTY_DICT_KEYS:
        return True
    scoped = _PRUNE_SCOPED_EMPTY.get((parent_key, key))
    if scoped is not None and cleaned in scoped:
        return True
    if key == "panels" and cleaned == [] and container.get("type") == "row" and not container.get("collapsed"):
        return True
    return False


def _prune_empty(value, parent_key=None):
    """Drop allowlisted Grafana-export noise so normalised JSON stays reviewable and under file/size."""
    if isinstance(value, dict):
        pruned = {}
        for key, child in value.items():
            if key == "pluginVersion":
                continue
            cleaned = _prune_empty(child, parent_key=key)
            if key == "collapsed" and cleaned is False:
                continue
            if _should_prune_empty(parent_key, key, cleaned, value):
                continue
            pruned[key] = cleaned
        return pruned
    if isinstance(value, list):
        return [_prune_empty(item, parent_key=parent_key) for item in value]
    return value


def _fill_datasources(items):
    for panel in items:
        if not panel.get("datasource"):
            if panel.get("type") in ("row", "text"):
                panel["datasource"] = {"type": "grafana", "uid": "-- Grafana --"}
            else:
                target_ds = [
                    t["datasource"]
                    for t in panel.get("targets", [])
                    if isinstance(t, dict) and isinstance(t.get("datasource"), dict)
                ]
                if target_ds:
                    panel["datasource"] = target_ds[0]
        panel_ds = panel.get("datasource")
        for target in panel.get("targets") or []:
            if isinstance(target, dict) and target.get("datasource") == panel_ds:
                target.pop("datasource", None)
        _fill_datasources(panel.get("panels", []))


def normalize_dashboard(dashboard, uid):
    """Strip volatile fields, add missing datasources, and validate."""
    dashboard.pop("id", None)
    dashboard.pop("version", None)
    dashboard.pop("iteration", None)
    dashboard.pop("pluginVersion", None)
    _fill_datasources(dashboard.get("panels", []))
    pruned = _prune_empty(dashboard)
    dashboard.clear()
    dashboard.update(pruned)
    validate_dashboard(dashboard, uid)
    return canonical(dashboard)


def dashboard_names(bundle):
    return tuple(name for name in bundle if name != PROVIDER)


def validate_bundle(bundle):
    names = frozenset(dashboard_names(bundle))
    allowed = {frozenset(LEGACY_DASHBOARDS), frozenset(DASHBOARDS)}
    if PROVIDER not in bundle or names not in allowed:
        raise ValueError("publication must contain exactly the provisioned dashboards and provider")
    if bundle[PROVIDER] != PROVISIONING:
        raise ValueError("provider must be read-only and scoped to the NativeLink folder and directory")
    for name in names:
        validate_dashboard(bundle[name], Path(name).stem)
    canonical(bundle)  # Reject non-finite numbers anywhere in the export.


def load_bundle(directory, names=DASHBOARDS):
    bundle = {PROVIDER: (directory / "provisioning" / PROVIDER).read_text()}
    for name in names:
        text = (directory / "dashboards" / name).read_text()
        dashboard = parse(text)
        assert_sorted_keys(dashboard, name)
        # normalize_dashboard mutates its argument; parse a second copy.
        normalised = parse(normalize_dashboard(parse(text), Path(name).stem))
        if dashboard != normalised:
            raise ValueError(f"{name}: committed dashboard is not in normalised form")
        bundle[name] = dashboard
    validate_bundle(bundle)
    return bundle


def resolve_normalize_target(raw_arg, dashboards_dir=None):
    target = Path(raw_arg)
    if target.parent == Path("."):
        base = Path(__file__).resolve().parent / "dashboards" if dashboards_dir is None else Path(dashboards_dir)
        target = base / target.name
    target = target.resolve()
    if target.name not in DASHBOARDS:
        raise ValueError(f"target filename must be one of {', '.join(DASHBOARDS)}")
    return target


if __name__ == "__main__":
    if sys.argv[1:2] == ["--normalize"]:
        if len(sys.argv) != 3:
            sys.exit("usage: validate.py --normalize <target>")
        try:
            target = resolve_normalize_target(sys.argv[2])
        except ValueError as err:
            sys.exit(str(err))
        dashboard = parse(sys.stdin.read())
        target.write_text(normalize_dashboard(dashboard, target.stem))
        print(f"Normalized and validated {target}")
        print("Run bin/checkleft fix to format JSON before committing.")
    else:
        bundle = load_bundle(Path(__file__).resolve().parent)
        if sys.argv[1:] == ["--bundle"]:
            print(canonical({name: bundle[name] for name in (*LEGACY_DASHBOARDS, PROVIDER)}), end="")
        elif sys.argv[1:] == ["--bundle-all"]:
            print(canonical(bundle), end="")
        elif sys.argv[1:]:
            sys.exit("usage: validate.py [--bundle | --bundle-all | --normalize <target>]")
        else:
            print(f"Validated {len(DASHBOARDS)} dashboards and provisioning")
