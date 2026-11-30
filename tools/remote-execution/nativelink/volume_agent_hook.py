#!/usr/bin/env python3
"""Fail before checkout/command and disconnect an agent on an unhealthy Mac."""

import json
import os
import socket
import sys
import urllib.request

from volume_probe import Probe, sweep


def check(config):
    try:
        request = urllib.request.Request(
            f"http://127.0.0.1:{config['port']}/check", data=b"", method="POST")
        with urllib.request.urlopen(request, timeout=7) as response:
            result = json.load(response)
        if result["ok"]:
            return 0
        reason = json.dumps(result)
    except (OSError, ValueError, KeyError) as error:
        reason = f"volume probe unavailable: {error}; configured paths={config['paths']}"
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
