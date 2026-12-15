#!/usr/bin/env python3
"""Run a quiet, real coordinator conversation against a fresh isolated engine.

Pass an extracted Bazel-built Boss.app and an output PNG. Uses the normal
Claude login (or CLAUDE_CODE_OAUTH_TOKEN), never the installed Boss app/state.
The app sends through its production composer binding and writes a geometry
trace beside the captures. Private engine/adapter journals remain in the
printed temporary directory; do not publish them without redaction.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import tempfile
import time


def request(address, payload):
    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(30)
        client.connect(str(address))
        client.sendall(json.dumps({"request_id": "capture", "payload": payload}).encode() + b"\n")
        with client.makefile("rb") as stream:
            for line in stream:
                reply = json.loads(line)
                if reply.get("request_id") == "capture":
                    result = reply["payload"]
                    if result["type"] == "error":
                        raise RuntimeError(result)
                    return result
    raise RuntimeError("engine disconnected before replying")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--claude", type=Path, default=shutil.which("claude"))
    parser.add_argument("--model", default="sonnet")
    parser.add_argument("--prompts", type=Path, help="JSON array of messages; defaults to three harmless scrolling checks")
    parser.add_argument("--plan", type=Path, help="Batch capture plan, including both driver selections in one app launch")
    parser.add_argument("--codex-auth", type=Path, help="Explicit auth.json source; copied into disposable state, never modified")
    args = parser.parse_args()
    bundle = args.bundle.resolve()
    if bundle == Path("/Applications/Boss.app") or Path("/Applications/Boss.app") in bundle.parents:
        parser.error("use an extracted Bazel bundle, never the installed Boss app")
    if not args.claude:
        parser.error("Claude executable missing; pass --claude")
    binary_dir = bundle / "Contents/Resources/bin"
    app = bundle / "Contents/MacOS/Boss"
    for binary in [app, binary_dir / "engine", binary_dir / "boss-agent-host", args.claude]:
        if not os.access(binary, os.X_OK):
            parser.error(f"missing executable: {binary}")
    output = args.output.resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    root = Path(tempfile.mkdtemp(prefix="boss-chat-", dir="/tmp"))
    address = root / "engine.sock"
    # Whitelist the login and executable search environment. In particular,
    # never inherit a worker's production socket, control token, or run id.
    env = {key: os.environ[key] for key in ["HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "CLAUDE_CODE_OAUTH_TOKEN"]
           if key in os.environ}
    env.update(
        PATH=f"{binary_dir}:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        BOSS_BIN_DIR=str(binary_dir),
        BOSS_SOCKET_PATH=str(address),
        BOSS_EVENTS_SOCKET=str(root / "engine.events.sock"),
        BOSS_ENGINE_AUTOSTART="0",
        BOSS_COORDINATOR_MODEL=args.model,
        BOSS_AGENT_HOST_BIN=str(binary_dir / "boss-agent-host"),
        CLAUDE_CODE_EXECUTABLE=str(args.claude.resolve()),
        CFFIXED_USER_HOME=str(root / "preferences"),
    )
    Path(env["CFFIXED_USER_HOME"]).mkdir()
    if args.codex_auth:
        if not env.get("CLAUDE_CODE_OAUTH_TOKEN"):
            parser.error("two-driver acceptance requires an explicit CLAUDE_CODE_OAUTH_TOKEN")
        private_home = root / "home"
        private_home.mkdir(mode=0o700)
        env["HOME"] = str(private_home)
        env["CLAUDE_CONFIG_DIR"] = str(private_home / ".claude")
        auth_home = root / "operator-codex"
        auth_home.mkdir(mode=0o700)
        shutil.copyfile(args.codex_auth.resolve(), auth_home / "auth.json")
        (auth_home / "auth.json").chmod(0o600)
        env["CODEX_HOME"] = str(auth_home)
    print(f"LIVE_CHAT_CAPTURE: private state and logs: {root}", flush=True)
    with (root / "engine.log").open("w") as engine_log:
        engine = subprocess.Popen([str(binary_dir / "engine"), "--socket-path", str(address)],
                                  cwd=root, env=env, stdout=engine_log, stderr=engine_log)
        try:
            deadline = time.monotonic() + 60
            while not address.exists():
                if engine.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f"engine failed to bind; see {root / 'engine.log'}")
                time.sleep(0.1)
            reply = request(address, {"type": "set_feature_flag", "name": "coordinator_native_chat", "enabled": True})
            if reply["type"] != "feature_flag_set":
                raise RuntimeError(f"unexpected feature flag response: {reply}")
            if args.codex_auth:
                reply = request(address, {"type": "set_feature_flag", "name": "coordinator_codex", "enabled": True})
                if reply["type"] != "feature_flag_set":
                    raise RuntimeError(f"unexpected Codex feature flag response: {reply}")
            command = ([str(app), "--capture-plan", str(args.plan.resolve())] if args.plan else
                       [str(app), "--capture-reveal-state=coordinator-chat-live", "--capture-to", str(output)])
            if args.prompts:
                command.append(f"--capture-chat-prompts={args.prompts.resolve()}")
            with (root / "app.log").open("w") as app_log:
                result = subprocess.run(command, cwd=root, env=env, stdout=app_log, stderr=app_log, check=False)
            print(f"LIVE_CHAT_CAPTURE: app exit={result.returncode}; log={root / 'app.log'}", flush=True)
            if result.returncode:
                raise RuntimeError("live conversation capture failed; inspect the app log and geometry trace")
        finally:
            try:
                if engine.poll() is None:
                    token = json.loads((root / "engine.control-token").read_text())["token"]
                    reply = request(address, {"type": "shutdown", "token": token})
                    if reply["type"] != "shutdown_accepted":
                        raise RuntimeError(f"shutdown refused: {reply}")
                    if engine.wait(timeout=30) != 0:
                        raise RuntimeError(f"engine shutdown failed; see {root / 'engine.log'}")
            finally:
                if engine.poll() is None:
                    engine.terminate()
                    engine.wait()
                # Only the server whose explicit socket belongs to this run.
                subprocess.run(["tmux", "-S", str(root / "engine.tmux.sock"), "kill-server"],
                               env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
