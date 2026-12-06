#!/usr/bin/env python3
"""Profile a Bazel-built capture app against a private, synthetic engine.

Build //tools/boss/app-macos:Boss with --remote_download_outputs=toplevel,
extract its Boss.zip, then pass that Boss.app and an output PNG path here.
The capture writes the PNG, .sample.txt and .latency.json beside it. No window,
external worker, installed app, or production engine is used.
"""

import argparse
import json
import os
from pathlib import Path
import re
import socket
import sqlite3
import subprocess
import tempfile
import time


def seed(path, done_earlier_count=2673):
    with sqlite3.connect(path) as db:
        db.execute("INSERT INTO products(id,name,slug,status,created_at,updated_at,auto_pr_maintenance_enabled) "
                   "VALUES ('load','Board load','board-load','active','100','100',0)")
        for index in range(10):
            db.execute("INSERT INTO projects(id,product_id,name,slug,description,goal,status,priority,created_at,updated_at) "
                       "VALUES (?,'load',?,?,'','','active','medium','100','100')",
                       (f"project-{index}", f"Project {index}", f"project-{index}"))
        for index in range(500):
            db.execute("INSERT INTO tasks(id,product_id,project_id,kind,name,description,status,autostart,created_at,updated_at) "
                       "VALUES (?,'load',?,'project_task',?,'',?,0,'100','100')",
                       (f"task_card-{index}", f"project-{index % 10}", f"Card {index}", "active" if index < 50 else "todo"))
            if index < 50:
                db.execute("INSERT INTO work_executions(id,work_item_id,kind,status,repo_remote_url,created_at) "
                           "VALUES (?,?,'task_implementation','running','','100')", (f"worker-{index}", f"task_card-{index}"))
                db.execute("INSERT INTO work_runs(id,execution_id,agent_id,status,created_at) "
                           "VALUES (?,?,'fixture','active','100')", (f"run-{index}", f"worker-{index}"))
        if done_earlier_count > 0:
            db.executemany(
                "INSERT INTO tasks(id,product_id,project_id,kind,name,description,status,autostart,created_at,updated_at,completed_at) "
                "VALUES (?,'load',?,'project_task',?,'','done',0,'2025-01-01T00:00:00Z','2025-01-01T00:00:00Z','2025-01-01T00:00:00Z')",
                [(f"task_done-{index}", f"project-{index % 10}", f"Done Card {index}") for index in range(done_earlier_count)],
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--engine", type=Path, help="use the same isolated Bazel-built engine for both app revisions")
    parser.add_argument("--scroll", action="store_true", help="also scroll the chat transcript during typing")
    parser.add_argument("--done-earlier-count", type=int, default=2673, help="old done tasks seeded into Done > Earlier")
    parser.add_argument("--expand-done-earlier", action="store_true", help="expand Done > Earlier before measuring")
    args = parser.parse_args()
    bundle = args.bundle.resolve()
    if bundle == Path("/Applications/Boss.app"):
        parser.error("use an extracted Bazel capture bundle, never the installed app")
    engine_binary = (args.engine or bundle / "Contents/Resources/bin/engine").resolve()
    if Path("/Applications/Boss.app") in engine_binary.parents:
        parser.error("use a Bazel-built engine, never the installed app")
    root = Path(tempfile.mkdtemp(prefix="boss-board-load-"))
    env = {key: value for key, value in os.environ.items() if not key.startswith("BOSS_")}
    env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin"
    env["HOME"] = str(root / "home")
    Path(env["HOME"]).mkdir()
    env["CFFIXED_USER_HOME"] = env["HOME"]
    address = str(root / "engine.sock")
    with (root / "engine.log").open("w") as log:
        engine = subprocess.Popen([str(engine_binary), "--socket-path", address],
                                  env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + 60
            while not Path(address).exists():
                if engine.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError(f"engine did not bind; see {root / 'engine.log'}")
                time.sleep(0.1)
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(address)
                client.sendall(b'{"request_id":"ready","payload":{"type":"list_products"}}\n')
                with client.makefile("rb") as stream:
                    for line in stream:
                        if json.loads(line).get("request_id") == "ready":
                            break
                    else:
                        raise RuntimeError("engine disconnected before readiness reply")
            seed(root / "engine.db", done_earlier_count=args.done_earlier_count)
            env["BOSS_SOCKET_PATH"] = address
            env["BOSS_ENGINE_AUTOSTART"] = "0"
            command = [str(bundle / "Contents/MacOS/Boss"), "--capture-reveal-state=board-load", "--capture-to", str(args.output)]
            if args.scroll:
                command.append("--board-load-scroll")
            if args.expand_done_earlier:
                command.append("--board-load-expand-done-earlier")
            with Path(str(args.output) + ".log").open("w") as app_log:
                subprocess.run(command, env=env, stdout=app_log, stderr=app_log, check=True)
        finally:
            engine.terminate()
            engine.wait()
    sample = Path(str(args.output) + ".sample.txt").read_text()
    main_thread = re.search(r"^    (\d+) Thread_[^\n]*(?:Main Thread|main-thread)[^\n]*\n(.*?)(?=^    \d+ Thread_|\Z)",
                            sample, re.MULTILINE | re.DOTALL)
    if main_thread is None:
        raise RuntimeError("sample contains no main-thread stack")
    total = int(main_thread[1])
    idle = sum(int(count) for count in re.findall(r"^.*?\b(\d+) __CFRunLoopServiceMachPort ", main_thread[2], re.MULTILINE))
    result = json.loads(Path(str(args.output) + ".latency.json").read_text())
    result.update(samples=total, idle_samples=idle, main_busy_percent=100 * (total - idle) / total, fixture=str(root))
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
