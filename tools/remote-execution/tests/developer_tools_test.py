"""Decision logic of the Developer Tools grant check: granted, missing, unavailable."""

import io
import contextlib
import subprocess
import unittest
from unittest.mock import Mock

import developer_tools as dt

HOST = {"name": "anaplian", "home": "/Users/brianduff"}
N = dt.FRESH_EXECUTABLES
LIMIT_SECONDS = N * dt.MAX_CPU_SECONDS_PER_EXECUTABLE


def procs(syspolicyd=100.0, xprotect=50.0, pids=(525, 18210)):
    return {("syspolicyd", pids[0]): syspolicyd, ("XprotectService", pids[1]): xprotect}


class ParsingTests(unittest.TestCase):
    def test_cpu_time_formats(self):
        self.assertAlmostEqual(dt.cpu_seconds("0:00.04"), 0.04)
        self.assertAlmostEqual(dt.cpu_seconds("216:09.07"), 216 * 60 + 9.07)
        self.assertEqual(dt.cpu_seconds("1:02:03"), 3723)
        self.assertEqual(dt.cpu_seconds("2-01:00:00"), 2 * 86400 + 3600)

    def test_only_the_two_assessment_daemons_are_read(self):
        output = (
            "  464  77:03.65 /usr/libexec/trustd\n"
            "  525 216:09.07 /usr/libexec/syspolicyd\n"
            "18210   6:24.56 /System/Library/PrivateFrameworks/XprotectFramework.framework/Versions/A/"
            "XPCServices/XprotectService.xpc/Contents/MacOS/XprotectService\n"
            "  900   0:01.00 /Applications/Some App/syspolicyd-helper\n"
            "not a ps line\n")
        self.assertEqual(dt.parse_ps(output), {
            ("syspolicyd", 525): 216 * 60 + 9.07,
            ("XprotectService", 18210): 6 * 60 + 24.56,
        })

    def test_unparsable_daemon_line_is_unavailable_not_zero(self):
        with self.assertRaises(dt.MeasurementUnavailable):
            dt.parse_ps("525 soon /usr/libexec/syspolicyd\n")

    def test_ps_failure_is_unavailable(self):
        run = Mock(return_value=Mock(returncode=1, stderr="denied", stdout=""))
        with self.assertRaisesRegex(dt.MeasurementUnavailable, "ps failed .* denied"):
            dt.sample(run)
        run.return_value = Mock(returncode=0, stdout="525 1:00.00 /usr/libexec/syspolicyd\n")
        self.assertEqual(dt.sample(run), {("syspolicyd", 525): 60.0})


class JudgeTests(unittest.TestCase):
    def test_granted_when_the_daemons_barely_move(self):
        verdict = dt.judge(procs(), procs(100.8, 50.1), N)
        self.assertEqual(verdict.status, dt.GRANTED)
        self.assertAlmostEqual(verdict.cpu_seconds, 0.9)

    def test_missing_when_every_fresh_executable_is_assessed(self):
        # Measured without the grant: 200 executables cost 4.19 + 0.75 s.
        verdict = dt.judge(procs(), procs(104.19, 50.75), N)
        self.assertEqual(verdict.status, dt.MISSING)
        self.assertAlmostEqual(verdict.per_executable, 0.0247, places=4)

    def test_missing_on_syspolicyd_alone(self):
        self.assertEqual(dt.judge(procs(), procs(104.0, 50.0), N).status, dt.MISSING)

    def test_limit_is_per_executable_and_exclusive(self):
        self.assertEqual(dt.judge(procs(), procs(100 + LIMIT_SECONDS, 50), N).status, dt.GRANTED)
        self.assertEqual(dt.judge(procs(), procs(100 + LIMIT_SECONDS + 0.01, 50), N).status, dt.MISSING)
        self.assertEqual(dt.judge(procs(), procs(100 + LIMIT_SECONDS, 50), N // 2).status, dt.MISSING)

    def test_a_daemon_started_during_the_run_counts_from_zero(self):
        after = {("syspolicyd", 525): 100.0, ("XprotectService", 777): 4.0}
        before = {("syspolicyd", 525): 100.0}
        self.assertEqual(dt.judge(before, after, N).status, dt.MISSING)

    def test_a_reused_pid_with_less_cpu_time_counts_its_whole_time(self):
        before = procs(100.0, 50.0)
        after = procs(100.0, 4.0)
        self.assertEqual(dt.judge(before, after, N).status, dt.MISSING)

    def test_unavailable_when_syspolicyd_is_not_running(self):
        verdict = dt.judge({}, {("XprotectService", 1): 0.0}, N)
        self.assertEqual(verdict.status, dt.UNAVAILABLE)
        self.assertIn("syspolicyd", verdict.detail)

    def test_unavailable_when_a_daemon_exited_and_the_rest_looks_idle(self):
        before = procs()
        after = {("syspolicyd", 525): 100.1}
        verdict = dt.judge(before, after, N)
        self.assertEqual(verdict.status, dt.UNAVAILABLE)
        self.assertIn("XprotectService exited", verdict.detail)

    def test_a_daemon_exiting_cannot_hide_a_missing_grant(self):
        after = {("syspolicyd", 525): 110.0}
        self.assertEqual(dt.judge(procs(), after, N).status, dt.MISSING)


class MeasureTests(unittest.TestCase):
    def run_measure(self, samples, action=None, attempts=3):
        sampler = Mock(side_effect=samples)
        action = action or Mock()
        return dt.measure(action, sampler=sampler, attempts=attempts), sampler, action

    def test_granted_stops_at_the_first_granted_attempt(self):
        verdict, sampler, action = self.run_measure([procs(), procs(100.1, 50.0)])
        self.assertEqual(verdict.status, dt.GRANTED)
        self.assertEqual((action.call_count, sampler.call_count), (1, 2))

    def test_noise_on_one_attempt_does_not_fail_a_granted_host(self):
        verdict, _, action = self.run_measure([
            procs(), procs(105.0, 50.0), procs(), procs(100.2, 50.0)])
        self.assertEqual(verdict.status, dt.GRANTED)
        self.assertEqual(action.call_count, 2)

    def test_missing_needs_every_attempt_to_agree_and_reports_the_smallest(self):
        verdict, _, action = self.run_measure([
            procs(), procs(106.0, 50.0), procs(), procs(104.5, 50.0),
            procs(), procs(105.0, 50.0)])
        self.assertEqual(verdict.status, dt.MISSING)
        self.assertAlmostEqual(verdict.cpu_seconds, 4.5)
        self.assertEqual(action.call_count, 3)

    def test_unreadable_ps_is_unavailable_never_granted(self):
        sampler = Mock(side_effect=dt.MeasurementUnavailable("ps failed"))
        verdict = dt.measure(Mock(), sampler=sampler)
        self.assertEqual(verdict.status, dt.UNAVAILABLE)
        self.assertIn("ps failed", verdict.detail)
        self.assertEqual(sampler.call_count, dt.ATTEMPTS)

    def test_failed_action_is_unavailable_and_is_not_retried(self):
        action = Mock(side_effect=dt.ActionFailed("the fresh-executable action failed (exit 1)"))
        verdict, _, action = self.run_measure([procs()], action)
        self.assertEqual(verdict.status, dt.UNAVAILABLE)
        self.assertEqual(action.call_count, 1)

    def test_missing_outranks_unavailable_when_attempts_disagree(self):
        verdict, _, _ = self.run_measure([
            procs(), procs(106.0, 50.0), procs(), {("syspolicyd", 525): 100.1},
            procs(), procs(106.0, 50.0)])
        self.assertEqual(verdict.status, dt.MISSING)


class VerifyTests(unittest.TestCase):
    def scheduler(self):
        scheduler = Mock()
        scheduler.worker.return_value = {"id": "worker-7"}
        return scheduler

    def verify(self, samples, run_action=None, scheduler=None):
        run_action = run_action or Mock()
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            try:
                return dt.verify(HOST, scheduler or self.scheduler(), "/release/release-probe",
                                 run_action=run_action, sampler=Mock(side_effect=samples)), run_action, output
            except dt.GrantProblem as problem:
                return problem, run_action, output

    def test_granted_runs_the_probe_against_the_worker_it_just_found(self):
        verdict, run_action, output = self.verify([procs(), procs(100.3, 50.0)])
        self.assertEqual(verdict.status, dt.GRANTED)
        run_action.assert_called_once_with(
            ["/release/release-probe", "http://127.0.0.1:19782", "anaplian", "macos", "worker-7",
             "--fresh-executables", "200"], check=True)
        self.assertIn("Developer Tools grant confirmed on anaplian", output.getvalue())

    def test_missing_names_the_host_the_measurement_and_the_fix(self):
        problem, _, _ = self.verify([procs(), procs(104.5, 50.5)] * dt.ATTEMPTS)
        self.assertIsInstance(problem, dt.GrantProblem)
        self.assertEqual(problem.verdict.status, dt.MISSING)
        message = str(problem)
        self.assertIn("anaplian is MISSING the Developer Tools grant", message)
        self.assertIn("5.00 CPU-seconds", message)
        self.assertIn("/Users/brianduff/nativelink/nativelink", message)
        self.assertIn("Cmd-Shift-G", message)
        self.assertIn("launchctl kickstart -k gui/$(id -u)/com.brianduff.nativelink", message)
        self.assertIn("ci-worker-runbook.md", message)

    def test_unmeasurable_fails_by_name_with_the_same_fix(self):
        run_action = Mock(side_effect=subprocess.CalledProcessError(1, "release-probe"))
        problem, _, _ = self.verify([procs(), procs()], run_action=run_action)
        self.assertEqual(problem.verdict.status, dt.UNAVAILABLE)
        message = str(problem)
        self.assertIn("Could NOT verify the Developer Tools grant on anaplian", message)
        self.assertIn("fresh-executable action failed (exit 1)", message)
        self.assertIn("counts as a failure", message)
        self.assertIn("System Settings", message)

    def test_no_registered_worker_is_unmeasurable(self):
        scheduler = Mock()
        scheduler.worker.side_effect = RuntimeError("Expected one registered worker for anaplian, got 0")
        problem, run_action, _ = self.verify([], scheduler=scheduler)
        self.assertEqual(problem.verdict.status, dt.UNAVAILABLE)
        self.assertIn("no worker to measure", str(problem))
        run_action.assert_not_called()
