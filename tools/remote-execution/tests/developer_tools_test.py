"""Developer Tools grant check: decision logic, installer wiring and rollout reporting."""

import contextlib
import io
import os
from pathlib import Path
import subprocess
import unittest
from unittest.mock import Mock, patch

import controller
import developer_tools as dt
import install


def snap(syspolicyd, xprotect=None, pid=100):
    found = {("syspolicyd", pid): syspolicyd}
    if xprotect is not None:
        found[("XprotectService", 200)] = xprotect
    return found


class Measurement:
    """Scripted ps samples and clock for dt.check: each reading takes three samples."""

    def __init__(self, readings):
        # readings: (background_cpu over 5 s, batch_cpu over 10 s) per attempt.
        self.samples = []
        used = 0.0
        for background, batch in readings:
            self.samples += [snap(used), snap(used + background), snap(used + background + batch)]
            used += background + batch
        self.ticks = iter(t for _ in readings for t in (0.0, 5.0, 5.0, 15.0))
        self.batches = 0
        self.log = []

    def sample(self):
        return self.samples.pop(0)

    def run_batch(self):
        self.batches += 1

    def run(self, host="rascal", **overrides):
        return dt.check(host, overrides.get("run_batch", self.run_batch), sample=self.sample,
                        sleep=lambda _seconds: None, clock=lambda: next(self.ticks),
                        log=self.log.append)


class ParsingTests(unittest.TestCase):
    def test_ps_cpu_times(self):
        self.assertEqual(dt.parse_cpu_time("0:00.00"), 0.0)
        self.assertAlmostEqual(dt.parse_cpu_time("218:03.38"), 13083.38)
        self.assertAlmostEqual(dt.parse_cpu_time("1:02:03.50"), 3723.5)
        self.assertAlmostEqual(dt.parse_cpu_time("2-01:00:00"), 2 * 86400 + 3600)
        for bad in ("", "12", "a:b", "1:2:3:4x"):
            with self.assertRaises(dt.MeasurementUnavailable, msg=bad):
                dt.parse_cpu_time(bad)

    def test_ps_output_keeps_only_the_assessment_daemons_by_basename(self):
        output = (
            "  PID      TIME COMM\n"
            "  525 218:03.38 /usr/libexec/syspolicyd\n"
            "18210   6:58.04 /System/Library/PrivateFrameworks/XprotectFramework.framework/Versions/A/"
            "XPCServices/XprotectService.xpc/Contents/MacOS/XprotectService\n"
            "  900   0:01.00 /Applications/Some App/Contents/MacOS/syspolicyd-helper\n"
            "  901   0:02.00 /usr/bin/true\n")
        self.assertEqual(dt.parse_ps(output), {("syspolicyd", 525): 13083.38,
                                               ("XprotectService", 18210): 418.04})

    def test_cpu_seconds_counts_daemons_started_inside_the_window(self):
        self.assertAlmostEqual(dt.cpu_seconds(snap(10.0), snap(10.5, 0.4)), 0.9)
        self.assertAlmostEqual(dt.cpu_seconds(snap(10.0, 1.0), snap(10.5, 1.5)), 1.0)

    def test_cpu_seconds_refuses_a_window_it_cannot_read(self):
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "not running"):
            dt.cpu_seconds(snap(1.0), {})
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "restarted"):
            dt.cpu_seconds(snap(1.0), snap(0.2, pid=101))
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "restarted"):
            dt.cpu_seconds({}, snap(1.0))
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "backwards"):
            dt.cpu_seconds(snap(2.0), snap(1.0))

    def test_each_counter_must_be_monotonic_even_when_the_total_increases(self):
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "backwards"):
            dt.cpu_seconds(snap(10.0, 2.0), snap(20.0, 1.0))

    def test_sample_ps_reports_a_ps_failure_as_unavailable(self):
        failed = subprocess.CompletedProcess([], 1, stdout="", stderr="ps: operation not permitted")
        with patch.object(dt.subprocess, "run", return_value=failed):
            with self.assertRaisesRegex(dt.MeasurementUnavailable, "ps failed"):
                dt.sample_ps()
        ok = subprocess.CompletedProcess([], 0, stdout="PID TIME COMM\n1 0:01.00 /usr/libexec/syspolicyd\n",
                                         stderr="")
        with patch.object(dt.subprocess, "run", return_value=ok) as run:
            self.assertEqual(dt.sample_ps(), {("syspolicyd", 1): 1.0})
        self.assertEqual(run.call_args.args[0], ["ps", "-axo", "pid,time,comm"])


class DecisionTests(unittest.TestCase):
    def test_background_cpu_cannot_reduce_the_raw_batch_reading(self):
        # A busy baseline must not subtract away the assessment signal.
        self.assertEqual(dt.ms_per_executable(0.5, 5.0, 1.0, 10.0), 10.0)
        # The same raw batch result applies regardless of baseline variation.
        self.assertAlmostEqual(dt.ms_per_executable(0.05, 5.0, 2.5, 10.0), 25.0)
        with self.assertRaises(dt.MeasurementUnavailable):
            dt.ms_per_executable(0.0, 0.0, 1.0, 10.0)

    def test_budget_is_inclusive_and_every_reading_must_pass(self):
        self.assertEqual(dt.judge([dt.MAX_MS_PER_EXECUTABLE]), dt.GRANTED)
        self.assertEqual(dt.judge([dt.MAX_MS_PER_EXECUTABLE + 0.1]), dt.MISSING)
        self.assertEqual(dt.judge([30.0, 4.0, 25.0]), dt.MISSING)
        self.assertEqual(dt.judge([30.0, 12.0, 25.0]), dt.MISSING)

    def test_no_reading_is_never_a_pass(self):
        with self.assertRaises(dt.MeasurementUnavailable):
            dt.judge([])
    def test_raw_budget_classifies_the_historical_samples(self):
        # README historical samples are not confirmed granted/denied controls.
        for cpu in (2.29, 2.37, 2.63):
            self.assertGreater(dt.ms_per_executable(0.05, 5.0, cpu, 10.0),
                               dt.MAX_MS_PER_EXECUTABLE)
        for cpu in (0.08, 0.20):
            self.assertLess(dt.ms_per_executable(0.05, 5.0, cpu, 10.0) * 3,
                            dt.MAX_MS_PER_EXECUTABLE)


class CheckTests(unittest.TestCase):
    def fleet_measurement(self, syspolicyd, xprotect, window):
        # Project each daemon's measured fleet rate onto a ten-second batch.
        world = Measurement([(0, 0)] * dt.ATTEMPTS)
        world.samples = [snap(syspolicyd * t / window, xprotect * t / window)
                         for attempt in range(dt.ATTEMPTS)
                         for t in (attempt * 15, attempt * 15 + 5, attempt * 15 + 15)]
        return world

    def test_granted_restarted_fleet_controls_pass_with_wide_margin(self):
        for syspolicyd, xprotect, window in ((0.3, 0, 134), (0.17, 0.07, 135),
                                           (0.15, 0.6, 135)):
            world = self.fleet_measurement(syspolicyd, xprotect, window)
            readings = world.run()
            self.assertEqual(world.batches, dt.ATTEMPTS)
            self.assertEqual(len(readings), dt.ATTEMPTS)
            self.assertLessEqual(max(readings), dt.MAX_MS_PER_EXECUTABLE / 18 + 1e-9)
            self.assertIn("rascal", world.log[0])

    def test_not_granted_fleet_controls_fail_with_wide_margin(self):
        for syspolicyd, xprotect, window in ((41, 76, 114), (62, 184, 186)):
            world = self.fleet_measurement(syspolicyd, xprotect, window)
            with self.assertRaises(dt.GrantMissing):
                world.run(host="gravitas")
            self.assertEqual(world.batches, dt.ATTEMPTS)
            reading = dt.ms_per_executable(0, 5, (syspolicyd + xprotect) * 10 / window, 10)
            self.assertGreater(reading, dt.MAX_MS_PER_EXECUTABLE * 10)

    def test_grant_without_restart_still_fails(self):
        world = self.fleet_measurement(36, 87, 114)
        with self.assertRaisesRegex(dt.GrantMissing, "requires a worker restart"):
            world.run(host="killingtime")

    def test_a_quiet_outlier_cannot_erase_a_high_reading(self):
        world = Measurement([(0.05, 2.5), (0.05, 0.2), (0.05, 0.2)])
        with self.assertRaises(dt.GrantMissing):
            world.run()

    def test_busy_and_varying_baselines_cannot_hide_an_ungranted_batch(self):
        for background in (1.5, 0.25, 0.01):
            world = Measurement([(background, 2.5)] * dt.ATTEMPTS)
            with self.assertRaises(dt.GrantMissing):
                world.run()

    def test_xprotect_disappearance_or_replacement_fails_the_check(self):
        for replacement in (None, 201):
            world = Measurement([(0.05, 0.25)])
            world.samples[1][("XprotectService", 200)] = 1.0
            if replacement:
                world.samples[2][("XprotectService", replacement)] = 0.1
            with self.assertRaisesRegex(dt.MeasurementUnavailable, "exited"):
                world.run()

    def test_ungranted_worker_is_named_with_the_fix_after_every_attempt(self):
        world = Measurement([(0.05, 2.5)] * dt.ATTEMPTS)
        with self.assertRaises(dt.GrantMissing) as raised:
            world.run(host="arbitrary")
        self.assertEqual(world.batches, dt.ATTEMPTS)
        message = str(raised.exception)
        self.assertIn("arbitrary is missing the Developer Tools grant", message)
        self.assertIn("/Users/brianduff/nativelink/nativelink", message)
        self.assertIn("launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink", message)
        self.assertIn("J5", message)

    def test_unreadable_measurement_fails_instead_of_passing(self):
        world = Measurement([(0.05, 0.25)])
        world.samples[1] = {}  # syspolicyd vanished between the two samples
        with self.assertRaises(dt.MeasurementUnavailable):
            world.run()

    def test_failed_measurement_action_fails_instead_of_passing(self):
        for error in (subprocess.CalledProcessError(1, "release-probe"),
                      subprocess.TimeoutExpired("release-probe", 330), OSError("no probe")):
            world = Measurement([(0.05, 0.25)])

            def broken(error=error):
                raise error

            with self.assertRaisesRegex(dt.MeasurementUnavailable, "rascal"):
                world.run(run_batch=broken)

    def test_an_unreadable_later_attempt_overrides_a_noisy_earlier_one(self):
        world = Measurement([(0.05, 2.5), (0.05, 0.2)])
        world.samples[4] = {}
        with self.assertRaises(dt.MeasurementUnavailable):
            world.run()


class InstallerTests(unittest.TestCase):
    def installation(self, platform="darwin-arm64"):
        instance = install.Installation.__new__(install.Installation)
        instance.host = {"name": "rascal", "platform": platform}
        instance.mac = platform.startswith("darwin")
        instance.release = Path("/Users/brianduff/nativelink/releases/1-" + "a" * 40)
        instance.scheduler = Mock()
        instance.scheduler.worker.return_value = {"id": "worker-new"}
        return instance

    def test_the_batch_runs_on_the_registered_worker_through_the_loopback_tunnel(self):
        instance = self.installation()
        with patch.object(install.developer_tools, "check") as check, \
                patch.object(install.subprocess, "run") as run:
            instance.verify_developer_tools()
            check.call_args.args[1]()
        self.assertEqual(check.call_args.args[0], "rascal")
        self.assertEqual(run.call_args.args[0], [
            str(instance.release / "release-probe"), "--fresh-executables", "100",
            "http://127.0.0.1:19782", "rascal", "macos", "worker-new"])
        self.assertTrue(run.call_args.kwargs["check"])

    def test_a_check_that_cannot_run_is_a_named_failure_not_a_pass(self):
        instance = self.installation()
        instance.scheduler.worker.side_effect = RuntimeError("Expected one registered worker")
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "could not run on rascal"):
            instance.verify_developer_tools()

    def test_grant_failures_propagate_unchanged(self):
        instance = self.installation()
        with patch.object(install.developer_tools, "check", side_effect=dt.GrantMissing("rascal gone")):
            with self.assertRaises(dt.GrantMissing):
                instance.verify_developer_tools()

    def test_linux_workers_have_no_such_grant(self):
        instance = self.installation("linux-x86_64")
        with patch.object(install.developer_tools, "check") as check:
            instance.verify_developer_tools()
        check.assert_not_called()


class RolloutTests(unittest.TestCase):
    def setUp(self):
        self.hosts = [{"name": name, "platform": "darwin-arm64", "slots": 10}
                      for name in ("anaplian", "rascal", "arbitrary")]
        self.paths = {h["name"]: Path("/release") for h in self.hosts}
        self.state = Path(os.environ["TEST_TMPDIR"]) / "developer-tools-pending.json"
        self.state.unlink(missing_ok=True)
        self.addCleanup(self.state.unlink, missing_ok=True)

    def test_exit_code_from_the_host_becomes_a_named_failure_only_for_deploys(self):
        transport = controller.Transport(Path("/key"), Path("/known"))
        host = self.hosts[1]
        error = subprocess.CalledProcessError(install.DEVELOPER_TOOLS_EXIT_CODE, "ssh")
        with patch.object(transport, "command", side_effect=error):
            with self.assertRaises(controller.DeveloperToolsFailed) as raised:
                transport.install(host, "deploy", Path("/release"), "team")
            self.assertEqual(str(raised.exception), "rascal")
            with self.assertRaises(subprocess.CalledProcessError):
                transport.install(host, "preflight", Path("/release"), "team")

    def test_missing_grant_finishes_the_rollout_then_fails_naming_each_host(self):
        events = []

        def command(host, phase, *_):
            events.append((host["name"], phase))
            if phase == "deploy" and host["name"] != "rascal":
                raise controller.DeveloperToolsFailed(host["name"])

        transport = Mock()
        transport.install.side_effect = command
        with patch.object(controller, "fleet_ready"), \
                patch.object(controller, "annotate_developer_tools") as annotate:
            with self.assertRaisesRegex(RuntimeError, "grant is missing or unverified on: anaplian, arbitrary"):
                controller.rollout(self.hosts, self.paths, transport, Mock(), "team", self.state)
        # Every host deployed, none fenced: the workers are healthy.
        self.assertEqual([e for e in events if e[1] == "deploy"],
                         [(h["name"], "deploy") for h in self.hosts])
        self.assertFalse(self.state.exists())
        annotate.assert_called_once_with(["anaplian", "arbitrary"])

    def test_granted_fleet_is_not_annotated(self):
        with patch.object(controller, "fleet_ready"), \
                patch.object(controller, "annotate_developer_tools") as annotate:
            controller.rollout(self.hosts, self.paths, Mock(), Mock(), "team", self.state)
        annotate.assert_not_called()

    def test_other_deploy_failures_still_fence_the_host(self):
        transport = Mock()
        transport.install.side_effect = lambda host, phase, *_: (
            (_ for _ in ()).throw(RuntimeError("health failed")) if phase == "deploy" else None)
        with patch.object(controller, "fleet_ready"):
            with self.assertRaisesRegex(RuntimeError, "health failed"):
                controller.rollout(self.hosts, self.paths, transport, Mock(), "team", self.state)
        self.assertTrue(self.state.exists())

    def test_annotation_names_hosts_and_the_fix_in_buildkite_only(self):
        with patch.dict(os.environ, {"BUILDKITE": "true"}), \
                patch.object(controller.subprocess, "run") as run:
            controller.annotate_developer_tools(["rascal", "arbitrary"])
        argv = run.call_args.args[0]
        self.assertEqual(argv[:4], ["buildkite-agent", "annotate", "--style", "error"])
        self.assertIn("`rascal`, `arbitrary`", argv[-1])
        self.assertIn("Developer Tools", argv[-1])
        self.assertIn("launchctl kickstart", argv[-1])
        with patch.dict(os.environ, {"BUILDKITE": ""}), \
                patch.object(controller.subprocess, "run") as run:
            controller.annotate_developer_tools(["rascal"])
        run.assert_not_called()

    def test_a_failed_annotation_does_not_hide_the_failure(self):
        output = io.StringIO()
        with patch.dict(os.environ, {"BUILDKITE": "true"}), \
                patch.object(controller.subprocess, "run", side_effect=OSError("no agent")), \
                contextlib.redirect_stdout(output):
            controller.annotate_developer_tools(["rascal"])
        self.assertIn("Could not write the build annotation", output.getvalue())

    def test_standalone_check_runs_the_installers_check_on_an_installed_release(self):
        fleet = {"hosts": [{"name": "rascal", "platform": "darwin-arm64", "home": "/Users/brianduff"},
                           {"name": "headcrash", "platform": "linux-x86_64", "home": "/home/bduff"}]}
        args = Mock(host="rascal", release="/Users/brianduff/nativelink/releases/1-x", team="team")
        transport = Mock()
        controller.check_developer_tools(fleet, args, transport)
        self.assertEqual(transport.install.call_args.args[:2], (fleet["hosts"][0], "check_developer_tools"))
        transport.install.side_effect = controller.DeveloperToolsFailed("rascal")
        with self.assertRaisesRegex(RuntimeError, "rascal is not shown to hold"):
            controller.check_developer_tools(fleet, args, transport)
        for host, release in (("headcrash", "/home/bduff/nativelink/releases/1-x"),
                              ("rascal", "/tmp/elsewhere"), ("missing", "/x")):
            with self.assertRaises(ValueError):
                controller.check_developer_tools(
                    fleet, Mock(host=host, release=release, team="team"), transport)


if __name__ == "__main__":
    unittest.main()
