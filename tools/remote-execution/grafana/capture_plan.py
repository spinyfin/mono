"""The parts of the capture tool that need none of its downloaded programs."""

import argparse
import contextlib
import json
import re
import signal
import urllib.parse

import capture_fixtures

ROW_PIXELS = 38  # Grafana's grid: 30px rows with 8px gaps.


def time_range(text):
    """Validate a --range value against what the fixtures can fill."""
    if not re.fullmatch(r"(\d+(ms|[smhdwMy]))+", text) or not capture_fixtures.parse_duration(text):
        raise argparse.ArgumentTypeError(f"{text!r} is not a duration such as 6h or 1h30m")
    if capture_fixtures.parse_duration(text) > capture_fixtures.MAX_HISTORY:
        hours = capture_fixtures.MAX_HISTORY // 3600
        raise argparse.ArgumentTypeError(f"{text!r} is longer than the {hours}h of synthetic data")
    return text


@contextlib.contextmanager
def exit_on_signals(signals=(signal.SIGTERM, signal.SIGHUP)):
    """Turn termination signals into SystemExit, so that `finally` blocks run."""

    def stop(number, _frame):
        for other in signals:  # a second signal must not interrupt the cleanup
            signal.signal(other, signal.SIG_IGN)
        raise SystemExit(128 + number)

    previous = {number: signal.getsignal(number) for number in signals}
    try:
        for number, handler in previous.items():
            if handler != signal.SIG_IGN:  # such as SIGHUP under nohup
                signal.signal(number, stop)
        yield
    finally:
        for number, handler in previous.items():
            signal.signal(number, handler)


def parse_args(argv, description=None):
    parser = argparse.ArgumentParser(description=description, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--dashboard", required=True, help="dashboard JSON path, or the name of one in dashboards/")
    parser.add_argument("--panel", action="append", default=[], help="panel id, title or row title; repeatable. Default: the whole dashboard")
    parser.add_argument("--out-dir", help="where to write PNGs (default: a new temporary directory)")
    parser.add_argument("--var", action="append", default=[], metavar="NAME=VALUE", help="dashboard variable; repeatable")
    parser.add_argument("--range", type=time_range, help="time range to show, such as 6h (default: the dashboard's)")
    parser.add_argument("--width", type=int, default=1600, help="width of the dashboard in pixels")
    parser.add_argument("--theme", choices=["dark", "light"], default="dark")
    parser.add_argument("--fixtures", help="JSON overriding label values and metric values; see README.md")
    parser.add_argument("--attach", action="store_true", help="attach each PNG with `boss attach`")
    parser.add_argument("--caption", help="caption prefix; needs --attach (default: the dashboard title)")
    args = parser.parse_args(argv)
    if args.caption is not None and not args.attach:
        parser.error("--caption needs --attach")
    return args


def select_panels(dashboard, wanted):
    """The panels named by `wanted`; a row stands for every panel under it."""
    panels = list(capture_fixtures.all_panels(dashboard.get("panels", [])))
    selected = []
    for name in wanted:
        matches = [p for p in panels if str(p.get("id")) == name]
        matches = matches or [p for p in panels if p.get("title", "").lower() == name.lower()]
        matches = matches or [p for p in panels if name.lower() in p.get("title", "").lower()]
        if len(matches) != 1:
            titles = "\n".join(f"  {p.get('id'):>4}  {p.get('title', '')}" for p in panels)
            raise SystemExit(f"--panel {name!r} matches {len(matches)} panels. Panels:\n{titles}")
        panel = matches[0]
        if panel.get("type") != "row":
            selected.append(panel)
            continue
        children = panel.get("panels") or []
        if not children:
            for later in panels[panels.index(panel) + 1 :]:
                if later.get("type") == "row":
                    break
                children.append(later)
        selected.extend(children)
    return selected


def page_url(base, dashboard, panel, window, variables, theme):
    start, end = window
    query = {"orgId": "1", "from": str(start * 1000), "to": str(end * 1000), "theme": theme}
    query.update({f"var-{k}": v for k, v in variables.items()})
    if panel is None:
        return f"{base}/d/{dashboard['uid']}/capture?{urllib.parse.urlencode(query)}&kiosk"
    repeat = panel.get("repeat")
    if repeat:
        query.setdefault(f"var-{repeat}", capture_fixtures.HOSTS[0])
    query["panelId"] = str(panel["id"])
    query["hideLogo"] = "true"  # the watermark covers the panel's top right corner
    return f"{base}/d-solo/{dashboard['uid']}/capture?{urllib.parse.urlencode(query)}"


def panel_size(panel, width):
    grid = panel.get("gridPos", {})
    return max(400, round(width * grid.get("w", 12) / 24)), max(200, grid.get("h", 8) * ROW_PIXELS)


def dashboard_height(dashboard):
    bottoms = [p["gridPos"]["y"] + p["gridPos"]["h"] for p in capture_fixtures.all_panels(dashboard.get("panels", [])) if "gridPos" in p]
    return min(16000, max(bottoms, default=20) * ROW_PIXELS + 100)


def summarize_queries(responses):
    """Return (errors by panel id, ids of panels whose queries returned nothing)."""
    errors, rows = {}, {}
    for panel, body in responses:
        digits = re.search(r"\d+$", panel or "")
        panel = int(digits.group()) if digits else None
        if "results" not in body:
            errors.setdefault(panel, set()).add(body.get("message", "query failed"))
            continue
        for result in body["results"].values():
            if result.get("error"):
                errors.setdefault(panel, set()).add(result["error"])
            found = any(len(column) for frame in result.get("frames", []) for column in frame.get("data", {}).get("values", []))
            rows[panel] = rows.get(panel, False) or found
    return errors, sorted(p for p, found in rows.items() if not found and p is not None and p not in errors)


def slug(text):
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-")[:60]
