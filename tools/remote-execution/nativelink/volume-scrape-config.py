#!/usr/bin/env python3
"""Prepare a Prometheus scrape job using the existing Mac node-exporter inventory.

This is a local review helper. Add the resulting job to prometheus/prometheus.yml
and merge; Buildkite publishes. Do not install the output onto headcrash: the
publisher overwrites /etc/prometheus/prometheus.yml from the versioned file.

Without options it prepares the volume probe's job. --job and --port prepare
the job of another exporter that runs on every Mac (the fseventsd exporter:
--job fseventsd --port 9112).
"""

import argparse
from pathlib import Path

import yaml


def configure(config, job="nativelink-volume", port=9111, scrape_interval="15s",
              scrape_timeout="5s"):
    targets = []
    for existing in config["scrape_configs"]:
        if existing["job_name"] != "node":
            continue
        for group in existing.get("static_configs", []):
            labels = group.get("labels", {})
            if labels.get("platform") != "macos":
                continue
            targets.append(dict(
                targets=[f"{address.rsplit(':', 1)[0]}:{port}"
                         for address in group["targets"]],
                labels=dict(instance=labels["instance"])))
    if not targets:
        raise ValueError("No Mac targets in the existing node scrape job")
    jobs = [existing for existing in config["scrape_configs"]
            if existing["job_name"] != job]
    jobs.append(dict(job_name=job, scrape_interval=scrape_interval,
                     scrape_timeout=scrape_timeout, static_configs=targets))
    return dict(config, scrape_configs=jobs)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source")
    parser.add_argument("destination")
    parser.add_argument("--job", default="nativelink-volume")
    parser.add_argument("--port", type=int, default=9111)
    parser.add_argument("--scrape-interval", default="15s")
    parser.add_argument("--scrape-timeout", default="5s")
    args = parser.parse_args()
    config = yaml.safe_load(Path(args.source).read_text())
    configured = configure(config, args.job, args.port, args.scrape_interval, args.scrape_timeout)
    Path(args.destination).write_text(yaml.safe_dump(configured, sort_keys=False))
