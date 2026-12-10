"""Check that a Mac worker's own children skip macOS's first-run security assessment.

macOS assesses (syspolicyd, then XprotectService) every executable the first
time it runs. NativeLink actions run thousands of freshly built binaries, so a
worker without the Developer Tools privacy grant pays that cost on every one
of them (measured on the CI Macs at 12 to 47 CPU-hours of XprotectService per
host). The grant is a manual System Settings step that cannot be scripted
without MDM, so the release flow measures it instead of trusting that it was
done: the worker runs an action that writes and executes a batch of new
executables, and this module compares the syspolicyd + XprotectService CPU time
spent across that action with a fixed per-executable budget.
"""

import re
import subprocess
import time

# Executables written and run by one measurement action.
BATCH = 100
# Raw combined daemon CPU budget; fleet control margins and duration limits
# are documented in release/README.md, Developer Tools grant check.
MAX_MS_PER_EXECUTABLE = 10.0
# Every reading must meet the budget; a quiet outlier cannot erase a failure.
ATTEMPTS = 3
# Window used to measure the host's background rate before each batch.
BACKGROUND_SECONDS = 5
# syspolicyd is a permanent daemon; XprotectService is started on demand, so
# only syspolicyd's presence is required.
REQUIRED = "syspolicyd"
WATCHED = (REQUIRED, "XprotectService")

GRANTED = "granted"
MISSING = "missing"

FIX = ("add /Users/brianduff/nativelink/nativelink under System Settings > Privacy & Security > "
       "Developer Tools on the Mac's screen; the grant requires a worker restart, using "
       "`launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink` "
       "(ci-worker-runbook.md, step J5 and section N8)")


class DeveloperToolsError(RuntimeError):
    """The worker could not be shown to hold the Developer Tools grant."""


class GrantMissing(DeveloperToolsError):
    """Assessments still run for processes the worker launches."""


class MeasurementUnavailable(DeveloperToolsError):
    """The CPU-time measurement could not be taken, so the grant is unproven."""


def parse_cpu_time(text):
    """Seconds from `ps` accumulated CPU time: [d-][h:]m:ss[.cc]."""
    # Kept local because the release bundle ships only release/*.py, unlike fseventsd_exporter.
    match = re.fullmatch(r"(?:(\d+)-)?(\d+(?::\d+)*):(\d+(?:\.\d+)?)", text)
    if not match:
        raise MeasurementUnavailable(f"Unparseable ps CPU time: {text!r}")
    days = int(match.group(1) or 0)
    parts = [int(p) for p in match.group(2).split(":")]
    seconds = float(match.group(3))
    for value, unit in zip(reversed(parts), (60, 3600)):
        seconds += value * unit
    return seconds + days * 86400


def parse_ps(output):
    """{(process name, pid): cpu seconds} for the watched daemons in `ps -axo pid,time,comm`."""
    found = {}
    for line in output.splitlines():
        match = re.match(r"\s*(\d+)\s+(\S+)\s+(.+?)\s*$", line)
        if not match:
            continue
        name = match.group(3).rsplit("/", 1)[-1]
        if name in WATCHED:
            found[(name, int(match.group(1)))] = parse_cpu_time(match.group(2))
    return found


def cpu_seconds(before, after):
    """CPU seconds the watched daemons spent between two samples.

    A daemon that appears only in `after` started inside the window, so all of
    its time counts. A daemon that exited inside the window invalidates it.
    syspolicyd must be the same process at both ends: a restart means the
    window's assessments were not (all) measured.
    """
    required_before = {pid for name, pid in before if name == REQUIRED}
    required_after = {pid for name, pid in after if name == REQUIRED}
    if not required_after:
        raise MeasurementUnavailable(f"{REQUIRED} is not running")
    if required_before != required_after:
        raise MeasurementUnavailable(f"{REQUIRED} restarted during the measurement")
    if before.keys() - after.keys():
        raise MeasurementUnavailable("A watched daemon exited during the measurement")
    total = 0.0
    for key, used in after.items():
        delta = used - before.get(key, 0.0)
        if delta < 0:
            raise MeasurementUnavailable("CPU time went backwards during the measurement")
        total += delta
    return total


def ms_per_executable(background_cpu, background_wall, batch_cpu, batch_wall, launched=BATCH):
    """Raw assessment CPU per executable; background can never reduce the result."""
    if background_wall <= 0 or batch_wall <= 0 or launched <= 0:
        raise MeasurementUnavailable("Measurement windows have no duration")
    if background_cpu < 0 or batch_cpu < 0:
        raise MeasurementUnavailable("CPU time went backwards during the measurement")
    return batch_cpu * 1000.0 / launched


def judge(readings):
    """GRANTED if every reading is within budget, MISSING if any exceeds it.

    Anything else, including no reading at all, is MeasurementUnavailable: the
    check never passes without a measurement.
    """
    if not readings:
        raise MeasurementUnavailable("No measurement was taken")
    return GRANTED if max(readings) <= MAX_MS_PER_EXECUTABLE else MISSING


def sample_ps():
    result = subprocess.run(["ps", "-axo", "pid,time,comm"], capture_output=True, text=True)
    if result.returncode != 0:
        raise MeasurementUnavailable(f"ps failed (exit {result.returncode}): {result.stderr.strip()}")
    return parse_ps(result.stdout)


def read_once(sample, run_batch, sleep, clock):
    """One reading: background rate over a quiet window, then the batch."""
    first = sample()
    started = clock()
    sleep(BACKGROUND_SECONDS)
    before = sample()
    background_wall = clock() - started
    started = clock()
    run_batch()
    after = sample()
    batch_wall = clock() - started
    return ms_per_executable(cpu_seconds(first, before), background_wall,
                             cpu_seconds(before, after), batch_wall)


def check(host_name, run_batch, sample=sample_ps, sleep=time.sleep, clock=time.monotonic,
          log=lambda message: print(message, flush=True)):
    """Raise unless the named worker is shown to skip first-run assessments.

    `run_batch` makes the worker write and run BATCH fresh executables and must
    raise if it cannot (a failed action leaves the grant unproven).
    """
    readings = []
    for attempt in range(1, ATTEMPTS + 1):
        try:
            readings.append(read_once(sample, run_batch, sleep, clock))
        except DeveloperToolsError:
            raise
        except (OSError, subprocess.SubprocessError) as error:
            raise MeasurementUnavailable(
                f"Measurement action failed on {host_name}: {error}") from error
        log(f"developer tools check on {host_name}: attempt {attempt}: "
            f"{readings[-1]:.1f} ms of syspolicyd+XprotectService CPU per fresh executable "
            f"(limit {MAX_MS_PER_EXECUTABLE:.1f})")
    if judge(readings) == GRANTED:
        return readings
    raise GrantMissing(
        f"{host_name} is missing the Developer Tools grant: macOS still assesses every fresh "
        f"executable its worker launches ({max(readings):.1f} ms of CPU each at worst of "
        f"{len(readings)} readings, limit {MAX_MS_PER_EXECUTABLE:.1f}). Fix: {FIX}.")
