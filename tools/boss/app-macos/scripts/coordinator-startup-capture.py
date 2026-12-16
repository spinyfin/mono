#!/usr/bin/env python3
"""Capture live coordinator attachment while an isolated history read is stalled.

Pass a Bazel-built, extracted Boss.app and an output directory. Two isolated
engines use the same surviving idle tmux terminal fixture, with the attach kill
switch off/on. A FIFO holds history input open until both captures complete;
this models slow archival deterministically without touching production data.
The app renders both states in one quiet capture-plan launch.
"""

import argparse
import json
import os
from pathlib import Path
import runpy
import shutil
import sqlite3
import subprocess
import tempfile
import time


request = runpy.run_path(str(Path(__file__).with_name("coordinator-chat-live-capture.py")))["request"]


def wait_for_socket(engine, address):
    deadline = time.monotonic() + 60
    while not address.exists():
        if engine.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(f"engine failed to bind {address}; inspect engine.log")
        time.sleep(0.05)


def stop_engine(engine, root):
    if engine.poll() is None:
        token = json.loads((root / "engine.control-token").read_text())["token"]
        request(root / "engine.sock", {"type": "shutdown", "token": token})
        if engine.wait(timeout=30) != 0:
            raise RuntimeError(f"engine shutdown failed: {root}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    bundle = args.bundle.resolve()
    if bundle == Path("/Applications/Boss.app") or Path("/Applications/Boss.app") in bundle.parents:
        parser.error("use an extracted Bazel bundle, never the installed Boss app")
    binary_dir = bundle / "Contents/Resources/bin"
    engine_bin = binary_dir / "engine"
    app = bundle / "Contents/MacOS/Boss"
    tmux = shutil.which("tmux")
    if not tmux or not engine_bin.is_file() or not app.is_file():
        parser.error("Bazel app bundle and tmux are required")
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="boss-startup-", dir="/tmp"))
    print(f"STARTUP_CAPTURE: private fixture state and logs: {root}", flush=True)
    env = {key: os.environ[key] for key in ["HOME", "USER", "LOGNAME", "TMPDIR", "LANG"] if key in os.environ}
    env.update(PATH=f"{binary_dir}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
               BOSS_BIN_DIR=str(binary_dir), BOSS_ENGINE_AUTOSTART="0",
               BOSS_SOCKET_PATH=str(root / "unused.sock"),
               CFFIXED_USER_HOME=str(root / "preferences"), ZDOTDIR=str(root / "shell"))
    Path(env["CFFIXED_USER_HOME"]).mkdir()
    Path(env["ZDOTDIR"]).mkdir()
    engines = []
    pipes = []
    logs = []
    cases = []
    try:
        for enabled, label in [(False, "before"), (True, "after")]:
            case = root / label
            case.mkdir()
            cases.append(case)
            address = case / "engine.sock"
            case_env = dict(env, BOSS_SOCKET_PATH=str(address))
            log = (case / "engine.log").open("w")
            logs.append(log)
            engine = subprocess.Popen([str(engine_bin), "--socket-path", str(address)],
                                      cwd=case, env=case_env, stdout=log, stderr=log)
            engines.append((engine, case))
            wait_for_socket(engine, address)
            request(address, {"type": "set_feature_flag", "name": "coordinator_native_chat", "enabled": False})
            request(address, {"type": "set_feature_flag", "name": "coordinator_attach_during_history_import",
                              "enabled": enabled})
            stop_engine(engine, case)
            # Only this fixture database is opened, with its engine stopped.
            db = case / "engine.db"
            if not db.is_file():
                raise RuntimeError(f"expected isolated database {db}")
            token = "startup-capture-existing-terminal"
            with sqlite3.connect(db) as connection:
                connection.executemany("INSERT OR REPLACE INTO metadata(key, value) VALUES (?, ?)", [
                    ("coordinator.tmux_session_name", "boss-coordinator"),
                    ("coordinator.tmux_spawn_token", token),
                    ("coordinator.tmux_spawn_state", "created"),
                    ("coordinator.tmux_model", "opus"),
                    ("coordinator.tmux_claude_version", ""),
                    ("coordinator.handoff_authorization_delivered_to", token),
                    ("coordinator.backend", "terminal"),
                ])
            subprocess.run([tmux, "-S", str(case / "engine.tmux.sock"), "new-session", "-d",
                            "-s", "boss-coordinator", "-x", "80", "-y", "30",
                            "printf '\033[2J\033[HCoordinator conversation restored\n\n"
                            "Existing session: ready for your next message.\n'; exec /bin/cat"],
                           env=env, check=True)
            subprocess.run([tmux, "-S", str(case / "engine.tmux.sock"), "set-environment", "-t",
                            "boss-coordinator", "BOSS_SPAWN_TOKEN", token], env=env, check=True)
            generation = case / "engine.coordinator-chat/1797292800000-a-00000001"
            generation.mkdir(parents=True)
            (generation / "intent.jsonl").write_text("")
            os.mkfifo(generation / "wire.jsonl")
            # O_RDWR opens immediately and keeps the reader from seeing EOF.
            pipes.append(os.open(generation / "wire.jsonl", os.O_RDWR | os.O_NONBLOCK))
            engine = subprocess.Popen([str(engine_bin), "--socket-path", str(address)],
                                      cwd=case, env=case_env, stdout=log, stderr=log)
            engines.append((engine, case))
            wait_for_socket(engine, address)
        plan = {"timeoutSeconds": 180, "captures": [
            {"output": str(output / f"{label}.png"), "revealState": "coordinator-startup",
             "appearance": "dark", "after": 65 if label == "before" else 0.6,
             "arguments": [f"--capture-startup-socket={root / label / 'engine.sock'}",
                           f"--capture-startup-expect={expected}"]}
            for label, expected in [("before", "waiting"), ("after", "visible")]
        ]}
        plan_path = root / "captures.json"
        plan_path.write_text(json.dumps(plan, indent=2))
        with (root / "app.log").open("w") as app_log:
            result = subprocess.run([str(app), "--capture-plan", str(plan_path)], cwd=root, env=env,
                                    stdout=app_log, stderr=app_log, check=False)
        if result.returncode:
            raise RuntimeError(f"capture exited {result.returncode}; inspect {root / 'app.log'}")
        print(f"STARTUP_CAPTURE: screenshots and timing traces in {output}", flush=True)
    finally:
        for pipe in pipes:
            os.close(pipe)
        for engine, case in reversed(engines):
            if engine.poll() is None:
                try:
                    stop_engine(engine, case)
                finally:
                    if engine.poll() is None:
                        engine.terminate()
                        engine.wait()
        for case in cases:
            subprocess.run([tmux, "-S", str(case / "engine.tmux.sock"), "kill-server"], env=env,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)
        for log in logs:
            log.close()


if __name__ == "__main__":
    main()
