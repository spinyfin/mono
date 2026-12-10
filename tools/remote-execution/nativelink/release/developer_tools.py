"""Check that the signed worker's children skip macOS's first-run security assessment.

macOS runs a security assessment (syspolicyd plus XprotectService) the first
time any new executable runs. NativeLink actions run thousands of freshly
built binaries, so a Mac whose worker lacks the System Settings > Privacy &
Security > Developer Tools grant spends hours of CPU on it. The grant is a TCC
entry that cannot be set from a command line, so the only evidence it is in
place (and still applies to the binary a release just installed) is behaviour:
have the worker write and execute fresh executables, and see whether those two
daemons burn CPU on them.

The measurement runs on the Mac, around one host-pinned release-probe action:

    ps CPU time of syspolicyd + XprotectService
    -> worker runs FRESH_EXECUTABLES never-seen executables
    -> ps CPU time again

Threshold (measured 2026-12-10 on a Mac without the grant for the measuring
shell; the Macs that hold it could not be touched from the test):

    100 fresh executables, no grant   2.7-2.9 s syspolicyd + 0.4-4.3 s XprotectService
    200 fresh executables, no grant   4.2 s syspolicyd + 0.8 s XprotectService (25 ms each)
    100 runs of ONE executable        0.04 s total (the cost is per fresh executable)
    20 s idle on a busy build Mac     0.9 s total (about 5% of a core, the noise floor)

The cheapest un-granted case is about 25 ms per fresh executable. The noise
floor over the check's window is under 9 ms per executable. The limit sits
between them at 15 ms (3.0 s of CPU for 200 executables).
"""

import os
import subprocess

from health import PROBE_ENDPOINT

WATCHED = frozenset({"syspolicyd", "XprotectService"})
FRESH_EXECUTABLES = 200
MAX_CPU_SECONDS_PER_EXECUTABLE = 0.015
# CPU time only ever rises, so noise from other work on the Mac can make a
# granted host look missing but never the reverse. A granted verdict from any
# attempt is therefore conclusive; "missing" needs every attempt to agree.
ATTEMPTS = 3

GRANTED = "granted"
MISSING = "missing"
UNAVAILABLE = "unavailable"

RUNBOOK = "tools/remote-execution/runbooks/ci-worker-runbook.md"


class ActionFailed(RuntimeError):
    """The worker did not run the fresh-executable action to completion."""


class MeasurementUnavailable(RuntimeError):
    """The CPU time of the assessment daemons could not be read or compared."""


class GrantProblem(RuntimeError):
    """The grant is missing, or its presence could not be established."""

    def __init__(self, verdict, message):
        super().__init__(message)
        self.verdict = verdict


class Verdict:
    def __init__(self, status, cpu_seconds=None, executables=None, detail=""):
        self.status = status
        self.cpu_seconds = cpu_seconds
        self.executables = executables
        self.detail = detail

    @property
    def per_executable(self):
        if self.cpu_seconds is None or not self.executables:
            return None
        return self.cpu_seconds / self.executables

    def __repr__(self):
        return f"Verdict({self.status!r}, cpu_seconds={self.cpu_seconds!r}, detail={self.detail!r})"


def cpu_seconds(text):
    """Parse ps's cumulative CPU time: [[dd-]hh:]mm:ss[.ff]."""
    days = 0
    value = text.strip()
    if "-" in value:
        day_text, value = value.split("-", 1)
        days = int(day_text)
    total = 0.0
    for part in value.split(":"):
        total = total * 60 + float(part)
    return days * 86400 + total


def parse_ps(output):
    """Map (name, pid) to CPU seconds for each watched daemon in `ps -axo pid=,time=,comm=`."""
    found = {}
    for line in output.splitlines():
        fields = line.split(None, 2)
        if len(fields) != 3 or os.path.basename(fields[2].strip()) not in WATCHED:
            continue
        try:
            found[(os.path.basename(fields[2].strip()), int(fields[0]))] = cpu_seconds(fields[1])
        except ValueError as error:
            raise MeasurementUnavailable(f"Cannot parse ps line {line.strip()!r}") from error
    return found


def sample(run=subprocess.run):
    result = run(["ps", "-axo", "pid=,time=,comm="], text=True, capture_output=True)
    if result.returncode:
        raise MeasurementUnavailable(f"ps failed (exit {result.returncode}): {result.stderr.strip()}")
    return parse_ps(result.stdout)


def judge(before, after, executables, limit=MAX_CPU_SECONDS_PER_EXECUTABLE):
    """Decide from two samples whether the worker's fresh executables were assessed."""
    if not any(name == "syspolicyd" for name, _ in after):
        return Verdict(UNAVAILABLE, executables=executables,
                       detail="syspolicyd is not running, so there is nothing to measure")
    used = 0.0
    for key, after_time in after.items():
        # A pid first seen after the run started its whole CPU time is in the window.
        before_time = before.get(key, 0.0)
        used += after_time - before_time if after_time >= before_time else after_time
    exited = sorted(name for name, pid in before if (name, pid) not in after)
    over_limit = used / executables > limit
    if over_limit:
        # CPU time lost to an exited daemon can only add to this, so it stands.
        return Verdict(MISSING, used, executables)
    if exited:
        return Verdict(UNAVAILABLE, used, executables,
                       f"{', '.join(exited)} exited during the measurement, so its CPU time is unknown")
    return Verdict(GRANTED, used, executables)


def measure(run_action, sampler=sample, executables=FRESH_EXECUTABLES, attempts=ATTEMPTS,
            limit=MAX_CPU_SECONDS_PER_EXECUTABLE):
    """Run the fresh-executable action up to `attempts` times; one granted run settles it."""
    outcomes = []
    for _ in range(attempts):
        try:
            before = sampler()
            run_action()
            after = sampler()
            outcome = judge(before, after, executables, limit)
        except ActionFailed as error:
            # A failing action is a worker problem, not measurement noise.
            return Verdict(UNAVAILABLE, executables=executables, detail=str(error))
        except (MeasurementUnavailable, OSError) as error:
            outcome = Verdict(UNAVAILABLE, executables=executables, detail=str(error))
        if outcome.status == GRANTED:
            return outcome
        outcomes.append(outcome)
    missing = [o for o in outcomes if o.status == MISSING]
    if missing:
        return min(missing, key=lambda o: o.cpu_seconds)
    return outcomes[-1]


def binary_path(host):
    return f"{host['home']}/nativelink/nativelink"


def fix_text(host):
    return (
        f"Fix on {host['name']}, at the Mac's screen: System Settings > Privacy & Security > "
        f"Developer Tools > + , press Cmd-Shift-G, enter {binary_path(host)}, switch it on, then "
        "restart the worker with: launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink "
        f"(the grant applies only after a restart). See {RUNBOOK}, step J5 and N8.")


def describe(host, verdict, limit=MAX_CPU_SECONDS_PER_EXECUTABLE):
    if verdict.status == GRANTED:
        return (f"Developer Tools grant confirmed on {host['name']}: {verdict.executables} fresh "
                f"executables cost {verdict.cpu_seconds:.2f} CPU-seconds of syspolicyd and "
                f"XprotectService ({verdict.per_executable * 1000:.1f} ms each, limit {limit * 1000:.0f} ms).")
    if verdict.status == MISSING:
        return (f"{host['name']} is MISSING the Developer Tools grant for its worker: "
                f"{verdict.executables} fresh executables cost {verdict.cpu_seconds:.2f} CPU-seconds of "
                f"syspolicyd and XprotectService ({verdict.per_executable * 1000:.1f} ms each, limit "
                f"{limit * 1000:.0f} ms), so macOS is still assessing everything the worker runs. "
                + fix_text(host))
    return (f"Could NOT verify the Developer Tools grant on {host['name']}: {verdict.detail}. "
            "A check that cannot be measured counts as a failure. Re-run it with "
            f"`controller.py check-developer-tools --host {host['name']} ...` from headcrash; if it keeps "
            "failing, apply the grant per the runbook anyway. " + fix_text(host))


def verify(host, scheduler, probe, expected_slots=None, run_action=None, sampler=sample):
    """Raise GrantProblem unless the host's worker skips assessment of its children."""
    try:
        worker = scheduler.worker(host, expected_slots=expected_slots)
    except (RuntimeError, OSError) as error:
        verdict = Verdict(UNAVAILABLE, executables=FRESH_EXECUTABLES, detail=f"no worker to measure: {error}")
    else:
        def action():
            try:
                (run_action or subprocess.run)(
                    [str(probe), PROBE_ENDPOINT, host["name"], "macos", worker["id"],
                     "--fresh-executables", str(FRESH_EXECUTABLES)], check=True)
            except subprocess.CalledProcessError as error:
                raise ActionFailed(f"the fresh-executable action failed (exit {error.returncode})") from error
        verdict = measure(action, sampler=sampler)
    message = describe(host, verdict)
    if verdict.status != GRANTED:
        raise GrantProblem(verdict, message)
    print(message, flush=True)
    return verdict
