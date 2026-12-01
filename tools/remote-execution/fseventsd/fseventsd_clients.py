#!/usr/bin/env python3
"""ROOT ONLY: which processes have Mach connections to fseventsd.

An FSEvents client registers a port with fseventsd, and fseventsd delivers
events to it as Mach messages. So the processes that hold event streams are
the ones on the other end of fseventsd's ports. Reading another process's
port space needs its task port, which for a root-owned system daemon only
root gets: `lsmp -p <fseventsd pid>` fails for any other user. That is why
this is a separate program and not part of fseventsd_exporter.py, which
runs unprivileged.

Run as root (the launchd daemon com.brianduff.fseventsd-clients runs it every
five minutes; ../README.md lists the sudo commands that install it). It runs
`lsmp` once, counts the ports by the process on the other end, and writes the
result to a root-owned file that the unprivileged exporter reads and serves
as fseventsd_client_processes, fseventsd_client_ports and
fseventsd_client_queued_messages. It only reads fseventsd; it never signals
or restarts it.

The census is of Mach connections, so it also lists the daemons every process
talks to (launchd, logd, notifyd). The ones to look at are a process with
many ports, one whose count keeps growing, and above all one with messages
queued: fseventsd delivers events as messages, so a queue that stays full
belongs to a client that has stopped reading its stream.

  --print   write the census to standard output instead of the file
"""

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time

OUTPUT = "/private/var/run/fseventsd-clients.json"
MAX_NAMES = 200

# lsmp ends a line with "(<pid>) <process name>" where it could name the task
# on the other end of a right. "->" is a send right fseventsd holds: it can
# send to that process, and the two numbers after the arrow are the queue
# limit of that process's port and the messages waiting on it. "<-" is
# another task's send right to a port fseventsd receives on.
_PEER = re.compile(r"(->|<-)(?:\s+(\d+)\s+(\d+)\s)?.*\((\d+)\)\s+(\S.*?)\s*$")


def census(lsmp_output, own_pid):
    """Per process name: distinct pids, port rights, and messages queued to it."""
    pids, ports, queued = {}, {}, {}
    for line in lsmp_output.splitlines():
        match = _PEER.search(line)
        if not match or int(match.group(4)) == own_pid:
            continue
        name = match.group(5)
        pids.setdefault(name, set()).add(int(match.group(4)))
        ports[name] = ports.get(name, 0) + 1
        if match.group(1) == "->" and match.group(3) is not None:
            queued[name] = queued.get(name, 0) + int(match.group(3))
    ranked = sorted(ports, key=lambda name: (-queued.get(name, 0), -ports[name], name))[:MAX_NAMES]
    return {name: {"processes": len(pids[name]), "ports": ports[name],
                   "queued": queued.get(name, 0)} for name in ranked}


def collect():
    pid = subprocess.run(["/usr/bin/pgrep", "-x", "fseventsd"], capture_output=True,
                         text=True, timeout=30).stdout.split()
    if not pid:
        raise SystemExit("fseventsd is not running")
    lsmp = subprocess.run(["/usr/bin/lsmp", "-p", pid[0]], capture_output=True, text=True,
                          timeout=120)
    if lsmp.returncode != 0:
        raise SystemExit(f"lsmp -p {pid[0]} failed: {lsmp.stderr.strip() or lsmp.stdout.strip()}")
    clients = census(lsmp.stdout, int(pid[0]))
    if not clients:
        # No peer could be named: the output is not in the form this expects.
        raise SystemExit("lsmp named no process on the other end of fseventsd's ports; "
                         f"inspect `lsmp -p {pid[0]}` by hand")
    return {"timestamp": time.time(), "fseventsd_pid": int(pid[0]), "clients": clients}


def write(result, path):
    # /private/var/run is root-owned, so the temporary file cannot be raced.
    handle, temporary = tempfile.mkstemp(dir=os.path.dirname(path))
    with os.fdopen(handle, "w") as output:
        json.dump(result, output)
    os.chmod(temporary, 0o644)
    os.replace(temporary, path)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--print", action="store_true", dest="show",
                        help="write the census to standard output instead of the file")
    arguments = parser.parse_args()
    if os.geteuid() != 0:
        sys.exit("this must run as root: lsmp cannot read fseventsd's ports otherwise")
    found = collect()
    if arguments.show:
        json.dump(found, sys.stdout, indent=2)
        print()
    else:
        write(found, OUTPUT)
