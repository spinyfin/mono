"""Render a Grafana dashboard against synthetic data and screenshot it.

Starts Prometheus (loaded with generated fixtures), Grafana and headless Chrome
on loopback, all from pinned Bazel downloads, and tears them down on exit.

    bazel run //tools/remote-execution/grafana:capture -- \\
        --dashboard nativelink-overview --panel "Queue time"
"""

import contextlib
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request

import capture_browser
import capture_fixtures
import capture_plan

DATASOURCE_UID = "PBFA97CFB590B2093"
REPO_METRICS_UID = "repo-metrics"
DASHBOARD_DIR = "tools/remote-execution/grafana/dashboards"


def user_path(path):
    """Resolve a path as typed, not relative to the runfiles directory."""
    return os.path.join(os.environ.get("BUILD_WORKING_DIRECTORY", os.getcwd()), os.path.expanduser(path))


def load_dashboard(argument):
    path = user_path(argument)
    if not os.path.isfile(path):
        workspace = os.environ.get("BUILD_WORKSPACE_DIRECTORY", os.getcwd())
        path = os.path.join(workspace, DASHBOARD_DIR, argument.removesuffix(".json") + ".json")
    with open(path) as handle:
        return os.path.splitext(os.path.basename(path))[0], json.load(handle)


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def http_get(url):
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(url, timeout=10) as response:
        return response.read()


@contextlib.contextmanager
def server(name, arguments, ready_url, log_path):
    """Run a server until the block exits, after waiting for it to answer."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("GF_")}
    with open(log_path, "ab") as log:
        process = subprocess.Popen(arguments, stdout=log, stderr=log, env=env)
    try:
        deadline = time.monotonic() + 180
        while True:
            try:
                http_get(ready_url)
                break
            except OSError:
                if process.poll() is not None or time.monotonic() > deadline:
                    with open(log_path, errors="replace") as log:
                        sys.stderr.write("".join(log.readlines()[-30:]))
                    raise SystemExit(f"{name} did not become ready")
                time.sleep(0.2)
        yield
    finally:
        process.terminate()
        try:
            process.wait(timeout=20)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def prometheus(workdir, dashboard, anchor, overrides):
    """Load fixtures into a TSDB and return a context serving it, and its URL."""
    metrics = os.path.join(workdir, "fixtures.om")
    with open(metrics, "w") as out:
        series = capture_fixtures.write_openmetrics(out, dashboard, anchor, overrides)
    print(f"Loading {series} synthetic series into Prometheus", flush=True)
    data = os.path.join(workdir, "tsdb")
    subprocess.run(
        [os.environ["PROMTOOL_BIN"], "tsdb", "create-blocks-from", "openmetrics", "--max-block-duration=8760h", metrics, data],
        check=True,
        stdout=subprocess.DEVNULL,
    )
    config = os.path.join(workdir, "prometheus.yml")
    with open(config, "w") as out:
        out.write("global: {}\n")
    address = f"127.0.0.1:{free_port()}"
    arguments = [
        os.environ["PROMETHEUS_BIN"],
        f"--config.file={config}",
        f"--storage.tsdb.path={data}",
        "--storage.tsdb.retention.time=100y",
        f"--web.listen-address={address}",
        "--log.level=warn",
    ]
    url = f"http://{address}"
    return server("Prometheus", arguments, url + "/-/ready", os.path.join(workdir, "prometheus.log")), url


def grafana(workdir, dashboard, datasource_url, theme):
    """Provision a private Grafana and return a context serving it, and its URL."""
    binary = os.path.realpath(os.environ["GRAFANA_BIN"])
    port = free_port()
    paths = {name: os.path.join(workdir, "grafana", name) for name in ("data", "logs", "plugins", "provisioning", "dashboards")}
    for path in [*paths.values(), *(os.path.join(paths["provisioning"], n) for n in ("datasources", "dashboards"))]:
        os.makedirs(path, exist_ok=True)

    def write(path, content):
        with open(path, "w") as out:
            out.write(content)

    # JSON is valid YAML. Both UIDs point at the same fixture Prometheus so
    # NativeLink dashboards and Repositories render without a second TSDB.
    datasources = [
        {"name": "prometheus", "type": "prometheus", "uid": DATASOURCE_UID, "access": "proxy", "url": datasource_url, "isDefault": True, "jsonData": {"timeInterval": "30s"}},
        {"name": "repo-metrics", "type": "prometheus", "uid": REPO_METRICS_UID, "access": "proxy", "url": datasource_url, "isDefault": False, "jsonData": {"timeInterval": "1m"}},
    ]
    write(os.path.join(paths["provisioning"], "datasources", "capture.yaml"), json.dumps({"apiVersion": 1, "datasources": datasources}))
    provider = {"name": "capture", "type": "file", "options": {"path": paths["dashboards"]}}
    write(os.path.join(paths["provisioning"], "dashboards", "capture.yaml"), json.dumps({"apiVersion": 1, "providers": [provider]}))
    write(os.path.join(paths["dashboards"], "dashboard.json"), json.dumps({**dashboard, "id": None, "refresh": ""}))
    settings = {
        "paths": {k: v for k, v in paths.items() if k != "dashboards"},
        "server": {"http_addr": "127.0.0.1", "http_port": port},
        "auth": {"disable_login_form": "true"},
        "auth.anonymous": {"enabled": "true", "org_role": "Admin"},
        "analytics": {"enabled": "false", "reporting_enabled": "false", "check_for_updates": "false", "check_for_plugin_updates": "false"},
        "plugins": {"preinstall_disabled": "true", "plugin_admin_enabled": "false"},
        "news": {"news_feed_enabled": "false"},
        "security": {"disable_gravatar": "true"},
        "snapshots": {"external_enabled": "false"},
        "unified_alerting": {"enabled": "false"},
        "users": {"default_theme": theme},
        "log": {"mode": "console", "level": "warn"},
    }
    config = os.path.join(workdir, "grafana", "grafana.ini")
    write(config, "".join(f"[{section}]\n" + "".join(f"{k} = {v}\n" for k, v in keys.items()) for section, keys in settings.items()))
    arguments = [binary, "server", "--homepath", os.path.dirname(os.path.dirname(binary)), "--config", config]
    url = f"http://127.0.0.1:{port}"
    ready = f"{url}/api/dashboards/uid/{dashboard['uid']}"
    return server("Grafana", arguments, ready, os.path.join(workdir, "grafana.log")), url


def main(argv):
    args = capture_plan.parse_args(argv, __doc__)
    boss = os.environ.get("BOSS_BIN")
    if args.attach and not boss:
        raise SystemExit("--attach needs BOSS_BIN to point at the boss CLI")
    name, dashboard = load_dashboard(args.dashboard)
    panels = capture_plan.select_panels(dashboard, args.panel)
    variables = dict(item.split("=", 1) for item in args.var)
    overrides = {}
    if args.fixtures:
        with open(user_path(args.fixtures)) as handle:
            overrides = json.load(handle)
    if args.range:
        dashboard = {**dashboard, "time": {"from": f"now-{args.range}", "to": "now"}}
    out_dir = user_path(args.out_dir) if args.out_dir else tempfile.mkdtemp(prefix="grafana-capture-")
    os.makedirs(out_dir, exist_ok=True)
    if capture_fixtures.dashboard_range(dashboard) > capture_fixtures.MAX_HISTORY:
        hours = capture_fixtures.MAX_HISTORY // 3600
        print(f"warning: synthetic data covers only the last {hours}h of this dashboard's range", file=sys.stderr)
    anchor = int(time.time()) // 30 * 30
    window = anchor - capture_fixtures.dashboard_range(dashboard), anchor

    shots = []  # (panel or None, width, height, file name)
    for panel in panels:
        shots.append((panel, *capture_plan.panel_size(panel, args.width), f"{name}-{panel['id']}-{capture_plan.slug(panel.get('title', ''))}.png"))
    if not args.panel:
        shots.append((None, args.width, capture_plan.dashboard_height(dashboard), f"{name}.png"))

    titles = {p.get("id"): p.get("title", "") for p in capture_fixtures.all_panels(dashboard.get("panels", []))}
    errors, empty, written = {}, set(), []
    with tempfile.TemporaryDirectory(prefix="grafana-capture-work-", ignore_cleanup_errors=True) as workdir:
        prometheus_server, prometheus_url = prometheus(workdir, dashboard, anchor, overrides)
        with prometheus_server:
            grafana_server, grafana_url = grafana(workdir, dashboard, prometheus_url, args.theme)
            with grafana_server:
                chrome = os.path.realpath(os.environ["CHROME_BIN"])
                browser = capture_browser.Browser(chrome, os.path.join(workdir, "chrome"), os.path.join(workdir, "chrome.log"))
                try:
                    for panel, width, height, filename in shots:
                        path = os.path.join(out_dir, filename)
                        url = capture_plan.page_url(grafana_url, dashboard, panel, window, variables, args.theme)
                        shot_errors, shot_empty = capture_plan.summarize_queries(browser.capture(url, width, height, path, fit=panel is None))
                        errors.update(shot_errors)
                        empty.update(shot_empty)
                        written.append((panel, path))
                        print(path, flush=True)
                finally:
                    browser.close()

    for panel in sorted(empty):
        print(f"warning: no data in panel {panel} ({titles.get(panel)}); see --fixtures", file=sys.stderr)
    for panel, messages in errors.items():
        for message in sorted(messages):
            print(f"error: panel {panel} ({titles.get(panel)}): {message}", file=sys.stderr)
    if args.attach:
        prefix = args.caption or dashboard.get("title", name)
        for panel, path in written:
            caption = f"{prefix}: {panel.get('title', '')}" if panel else prefix
            subprocess.run([boss, "attach", path, "--caption", caption], check=True, cwd=os.environ.get("BUILD_WORKSPACE_DIRECTORY"))
    return 1 if errors else 0


if __name__ == "__main__":
    with capture_plan.exit_on_signals():
        sys.exit(main(sys.argv[1:]))
