#!/usr/bin/env python3
"""Prepare Prometheus config using its existing Mac node-exporter inventory.

Run on the Prometheus host (Python 3 + PyYAML). Validate the output with
promtool before installing it and reloading Prometheus; this script does
not install files or signal services.
"""

import argparse
from pathlib import Path

import yaml


def configure(config):
    targets = []
    for job in config["scrape_configs"]:
        if job["job_name"] != "node":
            continue
        for group in job.get("static_configs", []):
            labels = group.get("labels", {})
            if labels.get("platform") != "macos":
                continue
            targets.append(dict(
                targets=[address.rsplit(":", 1)[0] + ":9111"
                         for address in group["targets"]],
                labels=dict(instance=labels["instance"])))
    if not targets:
        raise ValueError("No Mac targets in the existing node scrape job")
    jobs = [job for job in config["scrape_configs"]
            if job["job_name"] != "nativelink-volume"]
    jobs.append(dict(job_name="nativelink-volume", scrape_interval="15s",
                     scrape_timeout="5s", static_configs=targets))
    return dict(config, scrape_configs=jobs)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source")
    parser.add_argument("destination")
    args = parser.parse_args()
    config = yaml.safe_load(Path(args.source).read_text())
    Path(args.destination).write_text(yaml.safe_dump(configure(config), sort_keys=False))
