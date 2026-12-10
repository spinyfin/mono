#!/usr/bin/env python3
"""Fail before checkout/command and disconnect an agent on an unhealthy Mac."""

import json
import os
import socket
import sys
import urllib.request

from volume_probe import Probe, sweep


def request_check(config):
    request = urllib.request.Request(
        f"http://127.0.0.1:{config['port']}/check", data=b"", method="POST")
    with urllib.request.urlopen(request, timeout=7) as response:
        return json.load(response)


def fresh_stall(result):
    """True only when a fresh sweep observed a timeout; stale rows do not count."""
    return bool(result.get("fresh") and result.get("stalled", not result.get("ok")))


def check(config):
    """Return 0 to run the job; 1 to fail it, disabling agents only for a sustained stall."""
    try:
        result = request_check(config)
    except (OSError, ValueError) as error:
        # An exporter that is down or restarting is not evidence of a stall:
        # fail this job, but leave the agents enabled.
        print(f"VOLUME PROBE UNAVAILABLE: host={socket.gethostname()} {error}; failing "
              f"this job without disabling agents; configured paths={config['paths']}",
              file=sys.stderr, flush=True)
        return 1
    if not result.get("fresh") or (result.get("unavailable") and not result.get("stalled")):
        # The exporter could not check the volumes (no fresh sweep, no
        # configured paths, or a probe that failed to launch). Cached timeout
        # rows are not a stall. Fail the job and keep the agents.
        print(f"VOLUME PROBE UNAVAILABLE: host={socket.gethostname()} the exporter did "
              f"not check the volumes: {json.dumps(result)}; failing this job without "
              "disabling agents", file=sys.stderr, flush=True)
        return 1
    if not fresh_stall(result):
        if not result.get("ok"):
            print(f"VOLUME WARNING: host={socket.gethostname()} a path answered with an "
                  f"error but did not stall: {json.dumps(result)}", file=sys.stderr, flush=True)
        return 0
    reason = json.dumps(result)
    # One slow sweep fails this job; agents are disabled only when a second
    # fresh sweep also stalls. If the second request fails, is stale, or is
    # unavailable, the stall is unconfirmed and the agents stay enabled.
    try:
        confirmation = request_check(config)
        confirm_error = None
    except (OSError, ValueError) as error:
        confirmation = None
        confirm_error = error
    if confirm_error is not None:
        print(f"VOLUME STALL UNCONFIRMED: host={socket.gethostname()} {reason}; second "
              f"check failed: {confirm_error}. Failing this job; agents stay enabled.",
              file=sys.stderr, flush=True)
        return 1
    if confirmation.get("unavailable") or not confirmation.get("fresh"):
        print(f"VOLUME STALL UNCONFIRMED: host={socket.gethostname()} {reason}; second "
              f"check was not a fresh sweep: {json.dumps(confirmation)}. Failing this "
              "job; agents stay enabled.", file=sys.stderr, flush=True)
        return 1
    if not confirmation.get("stalled"):
        print(f"VOLUME SLOW: host={socket.gethostname()} {reason}; recovered on a second "
              "sweep. Failing this job; agents stay enabled.", file=sys.stderr, flush=True)
        return 1
    print(f"VOLUME STALL: host={socket.gethostname()} {reason}", file=sys.stderr, flush=True)
    print("Failing this job and disconnecting this agent. After resolving the privacy "
          "prompt, re-enable launchd labels listed in volume-health.json; see the "
          "remote-execution runbook.", file=sys.stderr, flush=True)
    # Disable launchd respawn before the graceful Agent API disconnect. This
    # leaves the failing job free to finish, and never kills another job.
    commands = [Probe(label, command=["/bin/launchctl", "disable",
                 f"gui/{os.getuid()}/{label}"]) for label in config["agent_labels"]]
    sweep(commands)
    stop = Probe("Buildkite disconnect", timeout=10,
                 command=[config["agent_binary"], "stop"])
    sweep([stop])
    if not all(command.up for command in commands) or not stop.up:
        print("Agent disconnect/disable failed; manually pause this host's agents "
              "in Buildkite. The hook will continue rejecting jobs.", file=sys.stderr)
    return 1


if __name__ == "__main__":
    with open(sys.argv[1]) as config_file:
        sys.exit(check(json.load(config_file)))
