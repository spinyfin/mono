"""Cheap store forecasts from NativeLink's metrics already held by Prometheus.

The native cache-sizing patch owns counts, bytes, read outcomes and LRU ages.
This module only forecasts time to the running cap from the last 30 minutes
of block-rounded resident bytes. It never lists or stats individual blobs.
"""

import json
import math
import os
import threading
import time
import urllib.parse
import urllib.request


STORES = 'cache_type=~"cas_small|cas_large|ac"'
GROUP = "cache_type,service_instance_id"
SIZE = f"max by ({GROUP}) (nativelink_cache_size_bytes{{{STORES}}})"
CAP = f"max by ({GROUP}) (nativelink_hub_store_cap_bytes{{{STORES}}})"
GROWTH = f"max by ({GROUP}) (deriv(nativelink_cache_size_bytes{{{STORES}}}[30m]))"
# A non-growing store has infinite time to cap, not a negative forecast. At
# or above cap it has zero remaining time, including the 0/0 steady state.
QUERY = (f"((clamp_min({CAP} - {SIZE}, 0) / clamp_min({GROWTH}, 0)) "
         f"unless ({CAP} <= {SIZE})) or (0 * ({CAP} <= {SIZE}))")


def forecasts(document):
    """Validate the API response; retain the native process identity on restart."""
    if not isinstance(document, dict) or document.get("status") != "success":
        raise ValueError("Prometheus sizing query failed")
    data = document.get("data")
    if not isinstance(data, dict) or data.get("resultType") != "vector" or not isinstance(data.get("result"), list):
        raise ValueError("Prometheus did not return a sizing vector")
    rows = []
    for sample in data["result"]:
        if not isinstance(sample, dict) or not isinstance(sample.get("metric"), dict):
            raise ValueError("Sizing sample lacks labels")
        labels = sample["metric"]
        pair = sample.get("value")
        if not isinstance(pair, list) or len(pair) != 2:
            raise ValueError("Sizing sample lacks a timestamp/value pair")
        store = labels.get("cache_type")
        instance = labels.get("service_instance_id", "")
        value = float(pair[1])
        if store not in ("cas_small", "cas_large", "ac") or not isinstance(instance, str) or not instance:
            raise ValueError("Sizing sample lacks a known store or process identity")
        if math.isnan(value) or value < 0:
            raise ValueError("Sizing forecast is invalid")
        rows.append((store, instance, value))
    return rows


class StoreSizing:
    def __init__(self):
        self.lock = threading.Lock()
        self.rows = []
        self.up = 0
        self.timestamp = 0.0
        self.duration = 0.0
        self.url = os.environ.get("NL_HUB_PROMETHEUS", "http://127.0.0.1:9090") + "/api/v1/query?" + urllib.parse.urlencode({"query": QUERY})

    def poll(self):
        start = time.monotonic()
        try:
            with urllib.request.urlopen(self.url, timeout=5) as response:
                rows = forecasts(json.load(response))
            up = 1
        except (OSError, ValueError, KeyError, TypeError):
            rows, up = [], 0
        with self.lock:
            # Do not serve an old forecast after a failed poll.
            self.rows, self.up = rows, up
            self.timestamp = time.time()
            self.duration = time.monotonic() - start

    def run(self):
        while True:
            self.poll()
            time.sleep(30)

    def render(self):
        with self.lock:
            rows, up, timestamp, duration = list(self.rows), self.up, self.timestamp, self.duration
        out = []
        for suffix, help_, value in (
            ("forecast_up", "1 if the last Prometheus sizing query succeeded; no forecast until native metrics have enough history.", up),
            ("forecast_timestamp_seconds", "Unix time of the last sizing query attempt.", timestamp),
            ("forecast_duration_seconds", "Wall time of the sizing query; no filesystem walk is performed.", duration),
        ):
            name = "nativelink_hub_store_" + suffix
            out += [f"# HELP {name} {help_}", f"# TYPE {name} gauge", f"{name} {value}"]
        name = "nativelink_hub_store_time_to_cap_seconds"
        out += [f"# HELP {name} Seconds until the running block-rounded cap at the 30-minute net fill trend; +Inf when not growing, 0 at cap. This is a forecast, not retention.", f"# TYPE {name} gauge"]
        for store, instance, value in rows:
            value = "+Inf" if math.isinf(value) else value
            out.append(f'{name}{{cache_type={json.dumps(store)},service_instance_id={json.dumps(instance)}}} {value}')
        return out
