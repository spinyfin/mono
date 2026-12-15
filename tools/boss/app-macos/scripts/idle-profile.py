#!/usr/bin/env python3
"""Profile all four app surfaces without LaunchServices or a production engine.

Pass an extracted Bazel-built Boss.app and an absolute output prefix. The app
writes per-phase counters and screenshots; Instruments records SwiftUI layouts,
Time Profiler samples (including waiting threads), and the phase signposts.
"""

import argparse
import json
import os
from pathlib import Path
import subprocess
import uuid


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    bundle = args.bundle.resolve()
    if bundle == Path("/Applications/Boss.app"):
        parser.error("use an extracted Bazel bundle, never the installed app")
    executable = bundle / "Contents/MacOS/Boss"
    prefix = args.output.resolve()
    prefix.parent.mkdir(parents=True, exist_ok=True)
    options = Path(str(prefix) + ".options.json")
    options.write_text(json.dumps({
        "Hangs": {"detectPriorityInversions": False, "hangsThreshold": 250},
        "Points of Interest": {"excludeOSLogs": False},
        "SwiftUI": {"enableLayoutTracing": True},
        "Time Profiler": {"contextSwitchSampling": False, "highFrequencySampling": True,
                          "recordKernelStacks": False, "recordWaitingThreads": True},
    }))
    env = {key: value for key, value in os.environ.items() if not key.startswith("BOSS_")}
    env.update(BOSS_SOCKET_PATH=f"/tmp/boss-idle-{uuid.uuid4()}.sock", BOSS_ENGINE_AUTOSTART="0")
    with Path(str(prefix) + ".log").open("w") as log:
        # xctrace --launch resolves by bundle identity and can run the installed
        # app even given an executable path. Direct exec + PID attach cannot.
        app = subprocess.Popen([str(executable), "--capture-reveal-state=idle-performance",
                                "--capture-after=15", "--capture-to", str(prefix)],
                               env=env, stdout=log, stderr=log)
        try:
            command = subprocess.check_output(["/bin/ps", "-p", str(app.pid), "-o", "comm="], text=True).strip()
            if command != str(executable):
                raise RuntimeError(f"unexpected executable for capture PID {app.pid}: {command}")
            print(f"Profiling PID {app.pid}: {command}", flush=True)
            subprocess.run(["xcrun", "xctrace", "record", "--template", "SwiftUI",
                            "--instrument", "Time Profiler", "--recording-options", str(options),
                            "--no-prompt", "--time-limit", "300s", "--output", str(prefix) + ".trace",
                            "--attach", str(app.pid)], check=True)
            status = app.wait()
            if status != 0:
                raise RuntimeError(f"capture exited {status}; see {prefix}.log")
            results = json.loads(Path(str(prefix) + ".json").read_text())
            for phase, metrics in sorted(results.items()):
                print(phase, {key: round(value, 2) for key, value in metrics.items()
                              if key in {"main_cpu_percent", "main_awake_percent", "engine_events",
                                         "window_layout", "chat_body", "inputs", "p95_ms", "max_ms"}})
        finally:
            if app.poll() is None:
                app.terminate()
                app.wait()


if __name__ == "__main__":
    main()
