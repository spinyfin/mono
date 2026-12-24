"""Flushed case timings and a one-shot diagnostic before Bazel's small-test deadline."""

import faulthandler
import os
import sys
import threading
from time import monotonic
import unittest


class Diagnostics:
    def __init__(self, stream, dump_after=50):
        self.stream = stream
        self.started = monotonic()
        self.active = None
        self.timer = threading.Timer(dump_after, self.dump)
        self.timer.daemon = True

    def emit(self, message):
        print(f"RELEASE_TEST_TIMING {message}", file=self.stream, flush=True)

    def dump(self):
        active = self.active
        try:
            load = ",".join(f"{value:.2f}" for value in os.getloadavg())
        except OSError:
            load = "unavailable"
        self.emit(f"stacks_begin elapsed_seconds={monotonic() - self.started:.6f} "
                  f"load_average={load} cpus={os.cpu_count()} "
                  f"test={active[0] if active else '<between-cases-or-importing>'} "
                  f"case_elapsed_seconds={monotonic() - active[1] if active else 0:.6f}")
        faulthandler.dump_traceback(file=self.stream, all_threads=True)
        self.emit("stacks_end")

    def __enter__(self):
        self.timer.start()
        return self

    def __exit__(self, *_exception):
        self.timer.cancel()
        self.timer.join()


class TimingResult(unittest.TextTestResult):
    def __init__(self, *args, diagnostics, **kwargs):
        super().__init__(*args, **kwargs)
        self.diagnostics = diagnostics

    def startTest(self, test):
        self.diagnostics.active = (test.id(), monotonic())
        self.diagnostics.emit(f"start test={test.id()} elapsed_seconds=0.000000 "
                              f"suite_elapsed_seconds={monotonic() - self.diagnostics.started:.6f}")
        super().startTest(test)

    def stopTest(self, test):
        elapsed = monotonic() - self.diagnostics.active[1]
        self.diagnostics.emit(f"finish test={test.id()} elapsed_seconds={elapsed:.6f}")
        self.diagnostics.active = None
        super().stopTest(test)


def main(module="release_test", *, dump_after=50):
    # Keep the original stream and clock: release tests redirect stderr and
    # patch time.monotonic in process-wide modules while exercising fake clocks.
    with Diagnostics(sys.stderr, dump_after) as diagnostics:
        runner = unittest.TextTestRunner(
            verbosity=0,
            resultclass=lambda *args, **kwargs: TimingResult(
                *args, diagnostics=diagnostics, **kwargs),
        )
        unittest.main(module=module, testRunner=runner)


if __name__ == "__main__":
    main()
