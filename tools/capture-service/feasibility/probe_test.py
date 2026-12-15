"""Unit tests for the fleet capture feasibility probe, driver, and CI pipeline."""

from __future__ import annotations

import json
import os
from pathlib import Path
import plistlib
import struct
import subprocess
import tempfile
import unittest
from unittest import mock
import zipfile
import zlib

import probe
import run_probe


def _repo_root() -> Path:
    srcdir = os.environ.get("TEST_SRCDIR")
    workspace = os.environ.get("TEST_WORKSPACE")
    if srcdir and workspace:
        return Path(srcdir) / workspace
    return Path(__file__).resolve().parents[3]


def _make_minimal_png(width: int = 320, height: int = 200) -> bytes:
    def chunk(chunk_type: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    raw_rows = b"".join(b"\x00" + (b"\x20\x40\x60" * width) for _ in range(height))
    idat = zlib.compress(raw_rows)
    return probe.PNG_SIGNATURE + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def _make_boss_zip(dest: Path, bundle_id: str = "dev.spinyfin.bossmacapp") -> Path:
    info_plist = plistlib.dumps({
        "CFBundleIdentifier": bundle_id,
        "CFBundleExecutable": "Boss",
        "CFBundleName": "Boss",
    })
    with zipfile.ZipFile(dest, "w") as zf:
        plist_info = zipfile.ZipInfo("Boss.app/Contents/Info.plist")
        plist_info.external_attr = 0o100644 << 16
        zf.writestr(plist_info, info_plist)

        exec_info = zipfile.ZipInfo("Boss.app/Contents/MacOS/Boss")
        exec_info.external_attr = 0o100755 << 16
        zf.writestr(exec_info, b"#!/bin/sh\nexit 0\n")
    return dest


SAMPLE_LAUNCHCTL_GUI = """\
gui/501 = {
\ttype = login
\thandle = 100020
\tactive count = 412
\tservice count = 409
\tactive service count = 198
\tcreator = loginwindow[433]
\tcreator euid = 0
\tsession = Aqua
\tsecurity context = {
\t\tuid = 501
\t\tasid = 100020
\t}
}
"""

SAMPLE_PMSET = """\
System-wide power settings:
Currently in use:
 standby              0
 Sleep On Power Button 1
 disksleep            0
 sleep                0
 hibernatemode        0
 ttyskeepawake        1
 displaysleep         0
 womp                 1
"""

SAMPLE_DISPLAYS_JSON = json.dumps({
    "SPDisplaysDataType": [
        {
            "_name": "Apple M2 Studio",
            "spdisplays_ndrvs": [
                {
                    "_name": "HDMI Emulator",
                    "_spdisplays_displayID": "2",
                    "_spdisplays_pixels": "3840 x 2160",
                    "_spdisplays_resolution": "1920 x 1080 @ 60.00Hz",
                    "spdisplays_main": "spdisplays_yes",
                    "spdisplays_mirror": "spdisplays_off",
                    "spdisplays_online": "spdisplays_yes",
                    "spdisplays_connection_type": "spdisplays_hdmi",
                },
                {
                    "_name": "Side Panel",
                    "_spdisplays_displayID": "3",
                    "_spdisplays_pixels": "1920 x 1080",
                    "_spdisplays_resolution": "1920 x 1080 @ 60.00Hz",
                    "spdisplays_main": "spdisplays_no",
                    "spdisplays_mirror": "spdisplays_off",
                    "spdisplays_online": "spdisplays_yes",
                },
            ],
        }
    ]
})


def _make_ioreg_plist(locked: bool = False) -> str:
    payload = {
        "IOConsoleUsers": [
            {
                "CGSSessionUserNameKey": "brianduff",
                "CGSSessionUserIDKey": 501,
                "kCGSSessionOnConsoleKey": True,
                "kCGSessionLoginDoneKey": True,
                "CGSSessionScreenIsLocked": locked,
            }
        ]
    }
    return plistlib.dumps(payload, fmt=plistlib.FMT_XML).decode("utf-8")


def _render_lsregister_dump(entries: list[tuple[str, str]]) -> str:
    blocks = []
    for idx, (path, bundle_id) in enumerate(entries, start=1):
        blocks.append(
            f"bundle id:                  Boss (0x{idx:x})\n"
            f"path:                       {path} (0x{idx + 100:x})\n"
            f"identifier:                 {bundle_id}\n"
        )
    return ("\n" + "-" * 80 + "\n").join(blocks)


class FakeHostCommandRunner:
    """Simulates macOS commands invoked by probe.py."""

    def __init__(
        self,
        *,
        aqua_active: bool = True,
        screen_locked: bool = False,
        capture_exit_code: int = 0,
        capture_hangs: bool = False,
        never_exited_polls: int = 0,
        register_on_capture: bool = False,
        unregister_leaves_entry: bool = False,
        preexisting_boss_paths: Optional[list[str]] = None,
    ):
        self.aqua_active = aqua_active
        self.screen_locked = screen_locked
        self.capture_exit_code = capture_exit_code
        self.capture_hangs = capture_hangs
        self.never_exited_polls = never_exited_polls
        self._service_polls = 0
        self.register_on_capture = register_on_capture
        self.unregister_leaves_entry = unregister_leaves_entry
        self.commands: list[list[str]] = []
        self.bootstrapped_plists: list[dict] = []
        self.ls_entries: list[tuple[str, str]] = [
            (p, "dev.spinyfin.bossmacapp") for p in (preexisting_boss_paths or [])
        ]
        self._active_jobs: dict[str, dict] = {}

    def __call__(self, argv: list[str], *, env=None, timeout=None) -> probe.CommandResult:
        self.commands.append(list(argv))
        cmd = argv[0]

        if argv[:3] == ["stat", "-f", "%Su"]:
            return probe.CommandResult(0, "brianduff\n", "")
        if argv[:2] == ["id", "-u"]:
            return probe.CommandResult(0, "501\n", "")
        if cmd == "launchctl":
            return self._handle_launchctl(argv)
        if argv[:2] == ["ioreg", "-n"]:
            return probe.CommandResult(0, _make_ioreg_plist(self.screen_locked), "")
        if argv == ["pmset", "-g"]:
            return probe.CommandResult(0, SAMPLE_PMSET, "")
        if argv[:2] == ["system_profiler", "SPDisplaysDataType"]:
            return probe.CommandResult(0, SAMPLE_DISPLAYS_JSON, "")
        if argv == ["sw_vers"]:
            return probe.CommandResult(
                0,
                "ProductName:\t\tmacOS\nProductVersion:\t\t15.4\nBuildVersion:\t\t24E248\n",
                "",
            )
        if argv == ["xcodebuild", "-version"]:
            return probe.CommandResult(0, "Xcode 16.2\nBuild version 16C5032a\n", "")
        if argv == ["xcode-select", "-p"]:
            return probe.CommandResult(0, "/Applications/Xcode.app/Contents/Developer\n", "")
        if cmd.endswith("bazel"):
            return probe.CommandResult(0, "bazel 9.1.0\n", "")
        if cmd.endswith("cube"):
            return probe.CommandResult(0, "cube 0.4.2\n", "")
        if cmd.endswith("jj"):
            return probe.CommandResult(0, "jj 0.28.0\n", "")
        if argv == ["readlink", "/etc/localtime"]:
            return probe.CommandResult(0, "/var/db/timezone/zoneinfo/America/Chicago\n", "")
        if argv[:3] == ["defaults", "read", "-g"]:
            key = argv[3]
            if key == "AppleLocale":
                return probe.CommandResult(0, "en_US\n", "")
            if key == "AppleLanguages":
                return probe.CommandResult(0, '(\n    "en-US"\n)\n', "")
            if key == "AppleInterfaceStyle":
                return probe.CommandResult(0, "Dark\n", "")
            if key == "AppleInterfaceStyleSwitchesAutomatically":
                return probe.CommandResult(0, "0\n", "")
        if cmd == "defaults" and "com.apple.screensaver" in argv:
            return probe.CommandResult(0, "0\n", "")
        if cmd == probe.LSREGISTER_PATH:
            return self._handle_lsregister(argv)

        return probe.CommandResult(1, "", f"unexpected command: {argv}")

    def _handle_launchctl(self, argv: list[str]) -> probe.CommandResult:
        sub = argv[1]
        if sub == "print":
            target = argv[2]
            if target.count("/") == 1:
                if not self.aqua_active:
                    return probe.CommandResult(0, "gui/501 = {\n\tsession = Background\n}\n", "")
                return probe.CommandResult(0, SAMPLE_LAUNCHCTL_GUI, "")
            # Service print: gui/<uid>/<label>
            job = self._active_jobs.get(target)
            if not job:
                return probe.CommandResult(113, "", "Could not find service")
            if self.capture_hangs:
                return probe.CommandResult(0, f"{target} = {{\n\tstate = running\n\tpid = 4242\n}}\n", "")
            self._service_polls += 1
            if self._service_polls <= self.never_exited_polls:
                return probe.CommandResult(
                    0,
                    f"{target} = {{\n\tstate = not running\n\tlast exit code = (never exited)\n}}\n",
                    "",
                )
            return probe.CommandResult(
                0,
                f"{target} = {{\n\tstate = not running\n\tlast exit code = {self.capture_exit_code}\n}}\n",
                "",
            )
        if sub == "bootstrap":
            domain, plist_file = argv[2], Path(argv[3])
            plist = plistlib.loads(plist_file.read_bytes())
            self.bootstrapped_plists.append(plist)
            label = plist["Label"]
            target = f"{domain}/{label}"
            self._active_jobs[target] = plist
            if not self.capture_hangs and self.capture_exit_code == 0:
                prog = plist["ProgramArguments"]
                out_idx = prog.index("--capture-to") + 1
                Path(prog[out_idx]).write_bytes(_make_minimal_png(1600, 900))
                Path(plist["StandardOutPath"]).write_text("capture ok\n", encoding="utf-8")
                if self.register_on_capture:
                    bundle_path = str(Path(prog[0]).parents[2])
                    self.ls_entries.append((bundle_path, "dev.spinyfin.bossmacapp"))
            return probe.CommandResult(0, "", "")
        if sub == "bootout":
            self._active_jobs.pop(argv[2], None)
            return probe.CommandResult(0, "", "")
        return probe.CommandResult(1, "", f"unexpected launchctl subcommand: {sub}")

    def _handle_lsregister(self, argv: list[str]) -> probe.CommandResult:
        flag = argv[1]
        if flag == "-dump":
            return probe.CommandResult(0, _render_lsregister_dump(self.ls_entries), "")
        if flag == "-f":
            path = os.path.realpath(argv[2]).rstrip("/")
            if not any(os.path.realpath(p).rstrip("/") == path for p, _ in self.ls_entries):
                self.ls_entries.append((path, "dev.spinyfin.bossmacapp"))
            return probe.CommandResult(0, "", "")
        if flag == "-u":
            path = os.path.realpath(argv[2]).rstrip("/")
            if not self.unregister_leaves_entry:
                self.ls_entries = [
                    (p, bid) for p, bid in self.ls_entries
                    if os.path.realpath(p).rstrip("/") != path
                ]
            return probe.CommandResult(0, "", "")
        return probe.CommandResult(1, "", f"unexpected lsregister args: {argv}")


class HostProbeTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.boss_zip = _make_boss_zip(self.root / "Boss.zip")

    def _which(self, cmd: str, _path: str) -> str | None:
        return {
            "bazel": "/opt/homebrew/bin/bazel",
            "cube": "/Users/brianduff/bin/cube",
            "jj": "/opt/homebrew/bin/jj",
        }.get(cmd)

    def collect(self, runner, **options):
        return probe.collect_report(
            boss_zip=self.boss_zip, run_cmd=runner, which_fn=self._which,
            color_profiles_fn=lambda: {}, temp_root=self.root,
            poll_interval_seconds=0, sleep_fn=lambda _: None, **options,
        )

    def test_skip_and_staging_failure_preserve_host_facts_and_schema(self):
        self.boss_zip.write_bytes(b"invalid archive")
        for skipped in (True, False):
            with self.subTest(skipped=skipped):
                report = self.collect(FakeHostCommandRunner(), skip_capture=skipped)
                self.assertEqual(run_probe.validate_report_schema(report), [])
                self.assertEqual(report["console_session"]["console_user"], "brianduff")
                self.assertEqual(report["power_and_lock"]["pmset"]["sleep"], "0")
                self.assertTrue(report["displays"]["items"])
                self.assertEqual(report["versions"]["macos"]["product_version"], "15.4")
                self.assertEqual(report["render_profile"]["locale"], "en_US")
                self.assertIn("skipped" if skipped else "File is not a zip file", report["boss_capture"]["error"])

    def test_ls_dump_and_register_failures_still_unregister_and_read_back(self):
        for fail_at in ("initial", "register", "post-register"):
            with self.subTest(fail_at=fail_at):
                runner = FakeHostCommandRunner()
                original = runner._handle_lsregister
                dumps = 0
                def ls(argv):
                    nonlocal dumps
                    if argv[1] == "-dump":
                        dumps += 1
                        if (fail_at == "initial" and dumps == 1) or (fail_at == "post-register" and dumps == 2):
                            return probe.CommandResult(1, "", "dump unavailable")
                    if argv[1] == "-f" and fail_at == "register":
                        return probe.CommandResult(1, "", "registration failed")
                    return original(argv)
                runner._handle_lsregister = ls
                report = self.collect(runner)
                self.assertTrue(report["boss_capture"]["ok"])
                self.assertFalse(report["launch_services"]["ok"])
                self.assertIn("failed" if fail_at == "register" else "dump unavailable", report["launch_services"]["error"])
                commands = [cmd for cmd in runner.commands if cmd[0] == probe.LSREGISTER_PATH]
                unreg = next(i for i, cmd in enumerate(commands) if cmd[1] == "-u")
                self.assertEqual(commands[unreg + 1][1], "-dump")
                self.assertTrue(report["launch_services"]["absent_after_unregister"])
                self.assertTrue(report["cleanup"]["temp_dir_absent"])
                self.assertEqual(run_probe.validate_report_schema(report), [])

    def test_cleanup_error_retains_original_error_and_attempts_readback(self):
        runner = FakeHostCommandRunner()
        original = runner._handle_lsregister
        dumps = 0
        def ls(argv):
            nonlocal dumps
            if argv[1] == "-dump":
                dumps += 1
                if dumps == 1:
                    return probe.CommandResult(1, "", "original dump failure")
            if argv[1] == "-u":
                raise RuntimeError("unregister unavailable")
            return original(argv)
        runner._handle_lsregister = ls
        report = self.collect(runner)
        self.assertEqual(dumps, 2)
        self.assertIn("original dump failure", report["launch_services"]["error"])
        self.assertIn("unregister unavailable", report["launch_services"]["cleanup_error"])
        self.assertFalse(report["launch_services"]["ok"])

    def test_capture_exception_still_cleans_registration(self):
        runner = FakeHostCommandRunner(register_on_capture=True)
        original = runner._handle_launchctl
        def launchctl(argv):
            if argv[1] == "print" and argv[2].count("/") == 2:
                raise RuntimeError("inspection interrupted")
            return original(argv)
        runner._handle_launchctl = launchctl
        report = self.collect(runner)
        self.assertIn("inspection interrupted", report["boss_capture"]["error"])
        self.assertTrue(report["launch_services"]["absent_after_unregister"])
        self.assertEqual(runner.ls_entries, [])
        self.assertEqual(run_probe.validate_report_schema(report), [])

    def test_launch_services_exception_preserves_completed_capture(self):
        with mock.patch.object(probe, "run_launch_services_check", side_effect=RuntimeError("ls unavailable")):
            report = self.collect(FakeHostCommandRunner())
        self.assertTrue(report["boss_capture"]["ok"])
        self.assertIn("ls unavailable", report["launch_services"]["error"])
        self.assertEqual(run_probe.validate_report_schema(report), [])

    def test_png_does_not_make_unknown_termination_successful(self):
        for failed_print in (True, False):
            runner = FakeHostCommandRunner()
            original = runner._handle_launchctl
            def launchctl(argv):
                if argv[1] == "print" and argv[2].count("/") == 2:
                    if failed_print:
                        return probe.CommandResult(113, "", "Could not find service")
                    return probe.CommandResult(0, "state = not running\nlast terminating signal = 9\n", "")
                return original(argv)
            runner._handle_launchctl = launchctl
            report = self.collect(runner)["boss_capture"]
            self.assertTrue(report["png_exists"])
            self.assertFalse(report["ok"])
            self.assertIsNotNone(report["error"])
            self.assertIn("Could not find service" if failed_print else "signal = 9", report["termination_text"])

    def test_full_probe_report_schema_isolation_and_lsregister_cleanup(self):
        runner = FakeHostCommandRunner(
            preexisting_boss_paths=["/Applications/Boss.app"],
            register_on_capture=False,
        )
        # Verify BOSS_EVENTS_SOCKET in the parent environment is never forwarded.
        with mock.patch.dict(os.environ, {"BOSS_EVENTS_SOCKET": "/tmp/prod-events.sock"}):
            report = probe.collect_report(
                boss_zip=self.boss_zip,
                host_name="anaplian",
                run_cmd=runner,
                color_profiles_fn=lambda: {"2": "Display P3", "3": "sRGB IEC61966-2.1"},
                which_fn=self._which,
                temp_root=self.root,
                poll_interval_seconds=0.0,
                sleep_fn=lambda _: None,
            )

        self.assertEqual(run_probe.validate_report_schema(report), [])
        self.assertEqual(report["hostname"], "anaplian")
        self.assertTrue(report["console_session"]["aqua_session_active"])
        self.assertEqual(report["console_session"]["console_user"], "brianduff")
        self.assertFalse(report["console_session"]["screen_locked"])
        self.assertEqual(report["power_and_lock"]["pmset"]["sleep"], "0")
        self.assertEqual(report["power_and_lock"]["pmset"]["displaysleep"], "0")

        self.assertEqual(report["displays"]["count"], 2)
        primary = report["displays"]["items"][0]
        self.assertEqual(primary["pixel_width"], 3840)
        self.assertEqual(primary["pixel_height"], 2160)
        self.assertEqual(primary["scale"], 2.0)
        self.assertEqual(primary["color_profile"], "Display P3")
        self.assertEqual(report["displays"]["items"][1]["scale"], 1.0)

        self.assertEqual(report["versions"]["macos"]["product_version"], "15.4")
        self.assertEqual(report["versions"]["xcode"]["version"], "16.2")
        self.assertEqual(report["versions"]["bazel"]["version"], "bazel 9.1.0")
        self.assertEqual(report["versions"]["cube"]["version"], "cube 0.4.2")
        self.assertEqual(report["versions"]["jj"]["version"], "jj 0.28.0")
        self.assertEqual(report["render_profile"]["locale"], "en_US")
        self.assertEqual(report["render_profile"]["timezone"], "America/Chicago")
        self.assertEqual(report["render_profile"]["appearance"], "Dark")

        # Isolated capture checks.
        capture = report["boss_capture"]
        self.assertTrue(capture["attempted"])
        self.assertTrue(capture["ok"])
        self.assertEqual(capture["exit_code"], 0)
        self.assertEqual(capture["png_width"], 1600)
        self.assertEqual(capture["png_height"], 900)
        self.assertGreater(capture["png_bytes"], 0)
        self.assertIsNotNone(capture["timings_ms"]["capture_ms"])

        self.assertEqual(len(runner.bootstrapped_plists), 1)
        plist = runner.bootstrapped_plists[0]
        self.assertEqual(plist["LimitLoadToSessionType"], "Aqua")
        env = plist["EnvironmentVariables"]
        self.assertEqual(env["BOSS_ENGINE_AUTOSTART"], "0")
        self.assertNotIn("BOSS_EVENTS_SOCKET", env)
        self.assertIn("boss-capture-probe-", env["BOSS_SOCKET_PATH"])

        # Path-specific LaunchServices register -> unregister -> readback checks.
        ls = report["launch_services"]
        self.assertTrue(ls["ok"])
        self.assertTrue(ls["explicit_register_ran"])
        self.assertTrue(ls["registered_before_unregister"])
        self.assertEqual(ls["unregister_rc"], 0)
        self.assertTrue(ls["absent_after_unregister"])
        self.assertEqual(ls["other_bundle_id_paths_before"], ["/Applications/Boss.app"])
        self.assertEqual(ls["other_bundle_id_paths_after"], ["/Applications/Boss.app"])
        self.assertTrue(ls["other_bundle_id_paths_preserved"])

        # Assert lsregister never received destructive global flags or bundle ids.
        ls_calls = [c for c in runner.commands if c[0] == probe.LSREGISTER_PATH]
        self.assertTrue(any(c[1] == "-u" and c[2].endswith("/Boss.app") for c in ls_calls))
        for call in ls_calls:
            for forbidden in ("-kill", "-delete", "-all", "-r", "-R", "dev.spinyfin.bossmacapp"):
                self.assertNotIn(forbidden, call)

        # Assert cleanup removed the probe temp directory and booted out the job.
        self.assertTrue(report["cleanup"]["bootout_ran"])
        self.assertTrue(report["cleanup"]["temp_dir_removed"])
        self.assertTrue(report["cleanup"]["temp_dir_absent"])
        self.assertFalse(Path(capture["staged_bundle_path"]).exists())

        # Assert no host-mutating commands were ever invoked.
        for call in runner.commands:
            self.assertNotIn(call[0], ("reboot", "shutdown", "tccutil", "caffeinate", "pkill", "killall"))
            if call[0] == "pmset":
                self.assertEqual(call, ["pmset", "-g"])
            self.assertFalse(any("nativelink" in arg for arg in call))

    def test_lsregister_readback_failure_is_detected(self):
        runner = FakeHostCommandRunner(unregister_leaves_entry=True)
        report = probe.collect_report(
            boss_zip=self.boss_zip,
            host_name="skaffen",
            run_cmd=runner,
            color_profiles_fn=lambda: {},
            which_fn=self._which,
            temp_root=self.root,
            poll_interval_seconds=0.0,
            sleep_fn=lambda _: None,
        )
        self.assertFalse(report["launch_services"]["ok"])
        self.assertFalse(report["launch_services"]["absent_after_unregister"])
        self.assertIn("remained in LaunchServices database", report["launch_services"]["error"])
        self.assertTrue(report["cleanup"]["temp_dir_absent"])

    def test_inactive_aqua_skips_capture_but_runs_lsregister_and_cleans_up(self):
        runner = FakeHostCommandRunner(aqua_active=False)
        report = probe.collect_report(
            boss_zip=self.boss_zip,
            host_name="rascal",
            run_cmd=runner,
            color_profiles_fn=lambda: {},
            which_fn=self._which,
            temp_root=self.root,
            poll_interval_seconds=0.0,
            sleep_fn=lambda _: None,
        )
        self.assertFalse(report["console_session"]["aqua_session_active"])
        self.assertFalse(report["boss_capture"]["attempted"])
        self.assertFalse(report["boss_capture"]["ok"])
        self.assertTrue(report["launch_services"]["ok"])
        self.assertTrue(report["cleanup"]["temp_dir_absent"])

    def test_capture_timeout_boots_out_job_and_cleans_temp_dir(self):
        runner = FakeHostCommandRunner(capture_hangs=True)
        report = probe.collect_report(
            boss_zip=self.boss_zip,
            host_name="zakalwe",
            capture_timeout=0.01,
            run_cmd=runner,
            color_profiles_fn=lambda: {},
            which_fn=self._which,
            temp_root=self.root,
            poll_interval_seconds=0.005,
            sleep_fn=lambda _: None,
        )
        self.assertTrue(report["boss_capture"]["timed_out"])
        self.assertFalse(report["boss_capture"]["ok"])
        self.assertTrue(report["cleanup"]["bootout_ran"])
        self.assertTrue(report["cleanup"]["temp_dir_absent"])

    def test_capture_waits_past_initial_never_exited_launchd_state(self):
        runner = FakeHostCommandRunner(never_exited_polls=2)
        report = probe.collect_report(
            boss_zip=self.boss_zip,
            host_name="gravitas",
            run_cmd=runner,
            color_profiles_fn=lambda: {},
            which_fn=self._which,
            temp_root=self.root,
            poll_interval_seconds=0.0,
            sleep_fn=lambda _: None,
        )
        self.assertTrue(report["boss_capture"]["ok"])
        self.assertEqual(report["boss_capture"]["exit_code"], 0)
        self.assertEqual(runner._service_polls, 3)

    def test_stage_boss_bundle_preserves_safe_symlinks_and_rejects_escapes(self):
        good_zip = self.root / "Boss-symlink.zip"
        with zipfile.ZipFile(good_zip, "w") as zf:
            info = zipfile.ZipInfo("Boss.app/Contents/MacOS/Boss")
            info.external_attr = 0o100755 << 16
            zf.writestr(info, b"#!/bin/sh\nexit 0\n")
            link = zipfile.ZipInfo("Boss.app/Contents/Current")
            link.external_attr = 0o120777 << 16
            zf.writestr(link, "MacOS")

        staged = probe.stage_boss_bundle(self.root / "stage-ok", boss_zip=good_zip)
        current_link = staged / "Contents" / "Current"
        self.assertTrue(current_link.is_symlink())
        self.assertEqual(os.readlink(current_link), "MacOS")

        bad_zip = self.root / "Boss-escape.zip"
        with zipfile.ZipFile(bad_zip, "w") as zf:
            link = zipfile.ZipInfo("Boss.app/Contents/Escape")
            link.external_attr = 0o120777 << 16
            zf.writestr(link, "../../../../etc/passwd")
        with self.assertRaisesRegex(ValueError, "Escaping symlink"):
            probe.stage_boss_bundle(self.root / "stage-bad", boss_zip=bad_zip)


class FakeTransport:
    """Fake hub->Mac SSH/SCP transport for testing run_probe.py."""

    def __init__(self, host_reports: dict[str, dict | Exception]):
        self.host_reports = host_reports
        self.run_calls: list[tuple[str, list[str]]] = []
        self.copy_calls: list[tuple[str, str, str]] = []
        self.cleaned_dirs: list[tuple[str, str]] = []

    def run(self, host: dict, args: list[str], *, timeout=None) -> run_probe.RemoteCommandResult:
        name = host["name"]
        self.run_calls.append((name, list(args)))
        if args[:2] == ["mktemp", "-d"]:
            outcome = self.host_reports.get(name)
            if isinstance(outcome, ConnectionError):
                return run_probe.RemoteCommandResult(255, "", f"ssh: connect to host {name}: Connection refused")
            return run_probe.RemoteCommandResult(0, f"/tmp/capture-feasibility-probe.{name}\n", "")
        if args[:3] == ["rm", "-rf", "--"]:
            self.cleaned_dirs.append((name, args[3]))
            return run_probe.RemoteCommandResult(0, "", "")
        if args[:2] == ["python3", "-B"]:
            outcome = self.host_reports.get(name)
            if isinstance(outcome, Exception):
                raise outcome
            if isinstance(outcome, str):
                return run_probe.RemoteCommandResult(0, outcome, "")
            return run_probe.RemoteCommandResult(0, json.dumps(outcome), "")
        return run_probe.RemoteCommandResult(1, "", f"unexpected remote args: {args}")

    def copy(self, host: dict, source: Path, remote_destination: str, *, timeout=None) -> None:
        self.copy_calls.append((host["name"], source.name, remote_destination))


class DriverTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.hosts_json = self.root / "hosts.json"
        self.hosts_json.write_text(json.dumps({
            "hub": "headcrash",
            "controller_user": "nativelink-publisher",
            "hosts": [
                {"name": "anaplian", "platform": "darwin-arm64", "user": "brianduff", "home": "/Users/brianduff"},
                {"name": "skaffen", "platform": "darwin-arm64", "user": "brianduff", "home": "/Users/brianduff"},
                {"name": "empiricist", "platform": "linux-x86_64", "user": "bduff", "home": "/home/bduff"},
            ],
        }), encoding="utf-8")
        self.boss_zip = _make_boss_zip(self.root / "Boss.zip")
        self.probe_script = self.root / "probe.py"
        self.probe_script.write_text("# probe\n", encoding="utf-8")

    def _valid_report(self, hostname: str, capture_ok: bool = True) -> dict:
        return {
            "schema_version": 1,
            "collected_at_utc": "2026-12-14T20:00:00Z",
            "hostname": hostname,
            "current_user": {"username": "brianduff", "uid": 501, "home": "/Users/brianduff"},
            "console_session": {
                "console_user": "brianduff",
                "aqua_session_active": True,
                "screen_locked": False,
                "error": None,
            },
            "power_and_lock": {"pmset_ok": True, "pmset": {"sleep": "0"}, "error": None},
            "displays": {"ok": True, "count": 1, "items": [{"name": "Emulator"}], "error": None},
            "versions": {
                "macos": {"product_version": "15.4"},
                "xcode": {"version": "16.2", "ok": True},
            },
            "render_profile": {"locale": "en_US", "timezone": "America/Chicago", "appearance": "Dark"},
            "boss_capture": {
                "attempted": True,
                "ok": capture_ok,
                "timings_ms": {"capture_ms": 1450},
                "png_bytes": 12345 if capture_ok else None,
                "png_width": 1600 if capture_ok else None,
                "png_height": 900 if capture_ok else None,
                "error": None if capture_ok else "noWindow",
            },
            "launch_services": {
                "attempted": True,
                "ok": True,
                "absent_after_unregister": True,
                "error": None,
            },
            "cleanup": {"temp_dir_absent": True, "error": None},
        }

    def test_ssh_and_scp_enforce_pinned_host_and_identity(self):
        transport = run_probe.SshTransport(Path("/priv/id"), Path("/priv/known_hosts"))
        host = {"name": "anaplian", "user": "brianduff"}
        with mock.patch.object(run_probe.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, "", "")) as run:
            transport.run(host, ["echo", "hello world"])
            transport.copy(host, Path("/tmp/input"), "/tmp/output")
        commands = {call.args[0][0]: call.args[0] for call in run.call_args_list}
        for tool in ("ssh", "scp"):
            argv = commands[tool]
            options = [argv[i + 1] for i, arg in enumerate(argv) if arg == "-o"]
            self.assertIn("StrictHostKeyChecking=yes", options)
            self.assertIn("UserKnownHostsFile=/priv/known_hosts", options)
            self.assertIn("IdentitiesOnly=yes", options)
            self.assertIn("BatchMode=yes", options)
            self.assertEqual(argv[argv.index("-i") + 1], "/priv/id")
            self.assertTrue(any("brianduff@anaplian" in arg for arg in argv))
        self.assertEqual(commands["ssh"][-1], "echo 'hello world'")
        self.assertEqual(commands["scp"][-1], "brianduff@anaplian:/tmp/output")

    def test_cleanup_failure_is_visible_in_summary(self):
        report = self._valid_report("anaplian")
        report["launch_services"].update(ok=False, cleanup_error="unregister failed")
        summary, _ = run_probe.run_fleet_probe(
            hosts_json=self.hosts_json, boss_zip=self.boss_zip,
            output_dir=self.root / "cleanup-failure",
            transport=FakeTransport({"anaplian": report, "skaffen": self._valid_report("skaffen")}),
            probe_script=self.probe_script,
        )
        self.assertIn("unregister failed", run_probe.render_summary_markdown(summary))

    def test_load_darwin_hosts_filters_linux_and_validates(self):
        hosts = run_probe.load_darwin_hosts(self.hosts_json)
        self.assertEqual([h["name"] for h in hosts], ["anaplian", "skaffen"])

        subset = run_probe.load_darwin_hosts(self.hosts_json, selected_names=["skaffen"])
        self.assertEqual([h["name"] for h in subset], ["skaffen"])

        with self.assertRaisesRegex(ValueError, "Unknown or non-darwin"):
            run_probe.load_darwin_hosts(self.hosts_json, selected_names=["empiricist"])

    def test_run_fleet_probe_writes_per_host_and_summary_artifacts(self):
        transport = FakeTransport({
            "anaplian": self._valid_report("anaplian", capture_ok=True),
            "skaffen": self._valid_report("skaffen", capture_ok=False),
        })
        out_dir = self.root / "artifacts"
        summary, exit_code = run_probe.run_fleet_probe(
            hosts_json=self.hosts_json,
            boss_zip=self.boss_zip,
            output_dir=out_dir,
            transport=transport,
            probe_script=self.probe_script,
        )
        self.assertEqual(exit_code, 0)
        self.assertEqual(summary["counts"]["total"], 2)
        self.assertEqual(summary["counts"]["driver_ok"], 2)
        self.assertEqual(summary["counts"]["driver_errors"], 0)
        self.assertEqual(summary["counts"]["capture_ok"], 1)
        self.assertEqual(summary["counts"]["lsregister_ok"], 2)

        # Linux host was never touched.
        self.assertEqual({h for h, _ in transport.run_calls}, {"anaplian", "skaffen"})
        self.assertEqual(
            transport.cleaned_dirs,
            [
                ("anaplian", "/tmp/capture-feasibility-probe.anaplian"),
                ("skaffen", "/tmp/capture-feasibility-probe.skaffen"),
            ],
        )
        self.assertTrue((out_dir / "hosts" / "anaplian.json").is_file())
        self.assertTrue((out_dir / "hosts" / "skaffen.json").is_file())
        self.assertTrue((out_dir / "summary.json").is_file())
        self.assertTrue((out_dir / "summary.md").is_file())
        self.assertIn("anaplian", (out_dir / "summary.md").read_text(encoding="utf-8"))
        self.assertIn("noWindow", (out_dir / "summary.md").read_text(encoding="utf-8"))

    def test_run_fleet_probe_continues_after_host_error_and_cleans_remote_staging(self):
        transport = FakeTransport({
            "anaplian": RuntimeError("probe crashed"),
            "skaffen": self._valid_report("skaffen", capture_ok=True),
        })
        out_dir = self.root / "artifacts-mixed"
        summary, exit_code = run_probe.run_fleet_probe(
            hosts_json=self.hosts_json,
            boss_zip=self.boss_zip,
            output_dir=out_dir,
            transport=transport,
            probe_script=self.probe_script,
        )
        self.assertEqual(exit_code, 1)
        self.assertEqual(summary["counts"]["driver_ok"], 1)
        self.assertEqual(summary["counts"]["driver_errors"], 1)
        # Remote staging dir was still cleaned up on the crashed host.
        self.assertIn(("anaplian", "/tmp/capture-feasibility-probe.anaplian"), transport.cleaned_dirs)
        anaplian_env = json.loads((out_dir / "hosts" / "anaplian.json").read_text(encoding="utf-8"))
        self.assertEqual(anaplian_env["driver_status"], "error")
        self.assertTrue(anaplian_env["remote_staging_cleaned"])
        self.assertIn("probe crashed", anaplian_env["driver_error"])


def _extract_steps(yaml_path: Path) -> list[list[str]]:
    found: list[list[str]] = []
    current: list[str] | None = None
    for line in yaml_path.read_text(encoding="utf-8").splitlines():
        if line.startswith("  - "):
            current = []
            found.append(current)
        if current is not None and line.strip() and not line.lstrip().startswith("#"):
            current.append(line)
    return found


class PipelineWiringTest(unittest.TestCase):
    def setUp(self):
        self.repo = _repo_root()
        self.buildkite = self.repo / ".buildkite"

    def test_feasibility_fragment_gates_with_block_and_nativelink_concurrency(self):
        frag_steps = _extract_steps(self.buildkite / "pipeline-capture-feasibility.yml")
        by_key = {
            next(line.strip().split('"')[1] for line in lines if line.startswith("    key: ")): lines
            for lines in frag_steps
        }
        build_text = "\n".join(by_key["capture-feasibility-build-boss"])
        block_text = "\n".join(by_key["capture-feasibility-approve"])
        run_text = "\n".join(by_key["capture-feasibility-run"])
        for lines in frag_steps:
            if any('queue: "nativelink-grafana"' in line or 'capture-feasibility.sh run' in line for line in lines):
                self.assertIn('      - "capture-feasibility-approve"', lines)

        self.assertIn('key: "capture-feasibility-build-boss"', build_text)
        self.assertIn('queue: "${BUILDKITE_MACOS_QUEUE:-macos-arm64}"', build_text)
        self.assertIn('bazel-execlogs/**/*', build_text)

        self.assertTrue(by_key["capture-feasibility-approve"][0].startswith("  - block: "))
        self.assertIn('key: "capture-feasibility-approve"', block_text)
        self.assertIn('- "capture-feasibility-build-boss"', block_text)

        self.assertIn('key: "capture-feasibility-run"', run_text)
        self.assertIn('- "capture-feasibility-approve"', run_text)
        self.assertIn('- "capture-feasibility-build-boss"', run_text)
        self.assertIn('queue: "nativelink-grafana"', run_text)
        self.assertIn("concurrency: 1", run_text)
        self.assertIn('concurrency_group: "mono-nativelink-workers"', run_text)
        self.assertIn("capture-feasibility-artifacts/*/reports/**/*", run_text)

    def test_step_script_select_enforces_main_and_env_and_uploads_fragment(self):
        script = self.buildkite / "steps" / "capture-feasibility.sh"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            bins = root / "bin"
            bins.mkdir()
            upload_log = root / "uploaded.txt"
            (bins / "git").write_text('#!/bin/bash\nprintf "%040d\\n" 1\n', encoding="utf-8")
            (bins / "git").chmod(0o755)
            (bins / "buildkite-agent").write_text(
                '#!/bin/bash\nprintf "%s|%s\\n" "$CAPTURE_FEASIBILITY_VERSION" "$*" > "$UPLOAD_LOG"\n',
                encoding="utf-8",
            )
            (bins / "buildkite-agent").chmod(0o755)

            base_env = {
                **os.environ,
                "PATH": f"{bins}:{os.environ.get('PATH', '')}",
                "TMPDIR": str(root),
                "BUILDKITE": "true",
                "BUILDKITE_BRANCH": "main",
                "BUILDKITE_PULL_REQUEST": "false",
                "BUILDKITE_BUILD_NUMBER": "77",
                "BUILDKITE_BUILD_CHECKOUT_PATH": str(self.repo),
                "CAPTURE_FEASIBILITY": "1",
                "UPLOAD_LOG": str(upload_log),
            }

            # Rejects non-main, PR, and missing flag.
            for overrides in (
                {"BUILDKITE_BRANCH": "feature"},
                {"BUILDKITE_PULL_REQUEST": "42"},
                {"CAPTURE_FEASIBILITY": "0"},
            ):
                res = subprocess.run(
                    ["bash", str(script), "select"],
                    env={**base_env, **overrides},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertNotEqual(res.returncode, 0, overrides)
                self.assertFalse(upload_log.exists(), overrides)

            # Succeeds on main with CAPTURE_FEASIBILITY=1.
            res = subprocess.run(
                ["bash", str(script), "select"],
                env=base_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            recorded = upload_log.read_text(encoding="utf-8").strip()
            self.assertIn("pipeline-capture-feasibility.yml", recorded)
            self.assertTrue(recorded.startswith("77-"))

    def test_step_script_run_enforces_headcrash_checksum_and_secrets(self):
        script = self.buildkite / "steps" / "capture-feasibility.sh"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fake_repo = root / "repo"
            (fake_repo / ".buildkite" / "steps").mkdir(parents=True)
            (fake_repo / "tools" / "capture-service" / "feasibility").mkdir(parents=True)
            (fake_repo / "tools" / "remote-execution" / "nativelink" / "release").mkdir(parents=True)
            (fake_repo / ".buildkite" / "steps" / "boss-signing-env.sh").write_text(
                (self.buildkite / "steps" / "boss-signing-env.sh").read_text(encoding="utf-8"),
                encoding="utf-8",
            )
            (fake_repo / "tools" / "remote-execution" / "nativelink" / "release" / "hosts.json").write_text(
                '{"hosts": []}\n', encoding="utf-8"
            )
            driver_log = root / "driver.json"
            (fake_repo / "tools" / "capture-service" / "feasibility" / "run_probe.py").write_text(
                "import json, os, sys\n"
                "from pathlib import Path\n"
                "args = sys.argv[1:]\n"
                "id_path = Path(args[args.index('--identity') + 1])\n"
                "kh_path = Path(args[args.index('--known-hosts') + 1])\n"
                "Path(os.environ['DRIVER_LOG']).write_text(json.dumps({\n"
                "  'args': args,\n"
                "  'identity': id_path.read_text().strip(),\n"
                "  'known_hosts': kh_path.read_text().strip(),\n"
                "  'cred_dir': str(id_path.parent),\n"
                "  'key_in_env': 'NATIVELINK_DEPLOY_SSH_KEY' in os.environ,\n"
                "  'kh_in_env': 'NATIVELINK_DEPLOY_KNOWN_HOSTS' in os.environ,\n"
                "}))\n",
                encoding="utf-8",
            )

            commit = "0" * 40
            version = f"77-{commit}"
            artifacts_dir = fake_repo / "capture-feasibility-artifacts" / version
            artifacts_dir.mkdir(parents=True)
            boss_zip = _make_boss_zip(artifacts_dir / "Boss.zip")
            import hashlib
            digest = hashlib.sha256(boss_zip.read_bytes()).hexdigest()
            (artifacts_dir / "Boss.zip.sha256").write_text(f"{digest}  Boss.zip\n", encoding="utf-8")

            bins = root / "bin"
            bins.mkdir()
            (bins / "git").write_text(f'#!/bin/bash\nprintf "{commit}\\n"\n', encoding="utf-8")
            (bins / "git").chmod(0o755)
            (bins / "hostname").write_text('#!/bin/bash\nprintf "%s\\n" "$FAKE_HOSTNAME"\n', encoding="utf-8")
            (bins / "hostname").chmod(0o755)
            (bins / "buildkite-agent").write_text(
                '#!/bin/bash\n'
                'if [[ "$1" == "secret" && "$2" == "get" ]]; then\n'
                '  case "$3" in\n'
                '    NATIVELINK_DEPLOY_SSH_KEY) printf "%s" "$FAKE_SECRET_KEY" ;;\n'
                '    NATIVELINK_DEPLOY_KNOWN_HOSTS) printf "%s" "$FAKE_SECRET_KH" ;;\n'
                '  esac\n'
                '  exit 0\n'
                'fi\n'
                'exit 0\n',
                encoding="utf-8",
            )
            (bins / "buildkite-agent").chmod(0o755)

            base_env = {
                **os.environ,
                "PATH": f"{bins}:{os.environ.get('PATH', '')}",
                "TMPDIR": str(root),
                "BUILDKITE": "true",
                "BUILDKITE_BRANCH": "main",
                "BUILDKITE_PULL_REQUEST": "false",
                "BUILDKITE_BUILD_NUMBER": "77",
                "BUILDKITE_BUILD_CHECKOUT_PATH": str(fake_repo),
                "CAPTURE_FEASIBILITY": "1",
                "FAKE_HOSTNAME": "headcrash",
                "FAKE_SECRET_KEY": "FAKE-KEY-DATA",
                "FAKE_SECRET_KH": "anaplian ssh-ed25519 AAAA",
                "DRIVER_LOG": str(driver_log),
            }
            base_env.pop("NATIVELINK_DEPLOY_SSH_KEY", None)
            base_env.pop("NATIVELINK_DEPLOY_KNOWN_HOSTS", None)

            # Rejects non-headcrash host.
            wrong_host = subprocess.run(
                ["bash", str(script), "run"],
                env={**base_env, "FAKE_HOSTNAME": "anaplian"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(wrong_host.returncode, 0)
            self.assertIn("headcrash", wrong_host.stderr)

            # Rejects missing secrets.
            no_secret = subprocess.run(
                ["bash", str(script), "run"],
                env={**base_env, "FAKE_SECRET_KEY": ""},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(no_secret.returncode, 0)
            self.assertIn("Missing NativeLink deployment SSH key", no_secret.stderr)

            # Runs driver with secrets materialized, unsets secret env vars, and removes cred dir on exit.
            ok = subprocess.run(
                ["bash", str(script), "run"],
                env=base_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(ok.returncode, 0, ok.stderr)
            info = json.loads(driver_log.read_text(encoding="utf-8"))
            self.assertEqual(info["identity"], "FAKE-KEY-DATA")
            self.assertEqual(info["known_hosts"], "anaplian ssh-ed25519 AAAA")
            self.assertFalse(info["key_in_env"])
            self.assertFalse(info["kh_in_env"])
            self.assertFalse(Path(info["cred_dir"]).exists())

            # Rejects checksum mismatch.
            (artifacts_dir / "Boss.zip.sha256").write_text("0" * 64 + "  Boss.zip\n", encoding="utf-8")
            bad_sum = subprocess.run(
                ["bash", str(script), "run"],
                env=base_env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(bad_sum.returncode, 0)
            self.assertIn("checksum mismatch", bad_sum.stderr)


if __name__ == "__main__":
    unittest.main()
