"""Automatic worker release selection and durable consecutive-failure stop."""

import fcntl
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from install import save

SKIPPED = 10
FAILURE_LIMIT = 2


def build_number(version):
    if version == "imported":
        return 0
    if not re.fullmatch(r"[0-9]+-[a-f0-9]{40}", version):
        raise ValueError(f"Invalid worker release version: {version!r}")
    return int(version.split("-", 1)[0])


def newer_release_reason(version, builds):
    number = build_number(version)
    newer = [b["number"] for b in builds if b["number"] > number
             and any(j.get("step_key") == "nativelink-build-linux" for j in b.get("jobs", []))]
    if newer:
        return f"newer NativeLink release build {max(newer)} exists"
    if not any(b["number"] == number for b in builds):
        raise RuntimeError("Current build absent from Buildkite snapshot; refusing an uncertain rollout")
    return None


def skip_reason(version, builds, installed):
    if reason := newer_release_reason(version, builds):
        return reason
    number = build_number(version)
    versions = [build_number(v) for v in installed]
    if not versions:
        raise RuntimeError("Cannot select a rollout for an empty fleet")
    if max(versions) > number:
        return f"a worker already runs newer release {max(versions)}; refusing downgrade"
    if min(versions) >= number:
        return f"fleet is already at or past release {number}"
    return None


def parse_auto_rollout(value):
    if value not in ("0", "1"):
        raise ValueError("NATIVELINK_WORKER_AUTO_ROLLOUT must be 0 or 1")
    return value == "1"


def run(state_dir, automatic, command, runner=subprocess.run):
    state_dir.mkdir(exist_ok=True)
    path = state_dir / "automatic-workers.json"
    with (state_dir / "automatic-workers.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        if command == ["clear-failures"]:
            with (state_dir / "fleet.lock").open("a") as fleet_lock:
                fcntl.flock(fleet_lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                if (state_dir / "pending.json").exists() or (state_dir / "hub-pending.json").exists():
                    raise RuntimeError("Recover the pending rollout before clearing automatic failures")
                save(path, {"failures": 0})
            print("Automatic worker failure stop cleared; the next release may roll out", flush=True)
            return 0
        previous = json.loads(path.read_text()) if path.exists() else {"failures": 0}
        failures = previous["failures"]
        if automatic and failures >= FAILURE_LIMIT:
            raise RuntimeError(
                f"Automatic worker rollouts stopped after {failures} failed/interrupted attempts. "
                "Repair the failure and recover any pending.json host first. Set "
                "NATIVELINK_WORKER_AUTO_ROLLOUT=0 and approve a fresh release; a successful "
                "manual rollout clears the stop. Then restore the setting to 1. Alternatively, "
                "after repair run python3 worker_policy.py clear-failures as "
                "nativelink-publisher on headcrash.")
        # Wait for any active hub rollout to release fleet.lock before counting
        # an automatic failure attempt against this worker deploy.
        with (state_dir / "fleet.lock").open("a") as fleet_lock:
            fcntl.flock(fleet_lock, fcntl.LOCK_EX)
        # Persist before launching: even SIGKILL or agent loss counts as failure.
        save(path, {"failures": failures + int(automatic)})
        with tempfile.TemporaryDirectory(dir=state_dir) as temp:
            skipped = Path(temp) / "skipped"
            result = runner(command, env={**os.environ,
                            "NATIVELINK_WORKER_SKIP_FILE": str(skipped)}).returncode
            if result == SKIPPED and skipped.is_file():
                save(path, previous)
                return 0
        if result == 0:
            save(path, {"failures": 0})
        return result


def render_pipeline(template, automatic):
    auto = parse_auto_rollout(automatic)
    if not auto:
        gate = """  - block: "Roll out NativeLink ${NATIVELINK_RELEASE_VERSION}?"
    key: "nativelink-approve"
    prompt: "Deploy this signed release to every worker, one host at a time; restore and stop on failure."
    depends_on:
      - "nativelink-build-darwin"
      - "nativelink-build-linux"

"""
        template = template.replace('  - label: ":rocket: roll out NativeLink workers"',
                                    gate + '  - label: ":rocket: roll out NativeLink workers"')
        marker = '    command: "bash .buildkite/steps/nativelink-release.sh deploy"'
        before, after = template.split(marker)
        after = after.replace('    depends_on:\n',
                              '    depends_on:\n      - "nativelink-approve"\n', 1)
        template = before + marker + after
    return template.replace('    key: "nativelink-deploy"\n',
                            '    key: "nativelink-deploy"\n    env:\n'
                            f'      NATIVELINK_WORKER_AUTO_ROLLOUT: "{automatic}"\n')


if __name__ == "__main__":
    raw_auto = os.environ.get("NATIVELINK_WORKER_AUTO_ROLLOUT", "1")
    if sys.argv[1] == "pipeline":
        print(render_pipeline(Path(sys.argv[2]).read_text(), raw_auto), end="")
    else:
        automatic = parse_auto_rollout(raw_auto)
        # Import lazily so pipeline selection never checks the controller account.
        from config import inventory
        from controller import controller_state_dir
        fleet = inventory(Path(__file__).with_name("hosts.json"))
        sys.exit(run(controller_state_dir(fleet), automatic, sys.argv[1:]))
