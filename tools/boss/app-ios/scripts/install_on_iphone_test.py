"""Exercise the install flow with local command fixtures and no signing secrets."""

import json
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile

SCRIPT = Path(sys.argv.pop(1)).resolve()
TEAM = "ABCDEFGHIJ"
APP_ID = TEAM + ".dev.spinyfin.bossios"

# One executable supplies the external commands; actual staging and extraction
# still run through the install script.
COMMAND = r'''#!/usr/bin/env python3
import json, os, plistlib, sys
from pathlib import Path
name = Path(sys.argv[0]).name
args = sys.argv[1:]
root = Path(os.environ["FIXTURE_ROOT"])
with (root / "commands.jsonl").open("a") as log:
    log.write(json.dumps([name, *args]) + "\n")
if name == "bazel":
    if args[0] == "cquery":
        print((root / "cquery-output").read_text(), end="")
elif name == "security":
    sys.stdout.buffer.write((root / "profile.plist").read_bytes())
elif name == "plutil":
    value = plistlib.loads(Path(args[-1]).read_bytes())
    for key in args[1].split("."):
        value = value[int(key)] if isinstance(value, list) else value[key]
    print(value)
elif name == "codesign":
    if "--entitlements" in args:
        source = Path(args[args.index("--entitlements") + 1])
        (root / "claimed.plist").write_bytes(source.read_bytes())
    else:
        print("TeamIdentifier=ABCDEFGHIJ\nAuthority=Apple Development: Fixture")
elif name == "xcrun":
    if "--json-output" in args:
        Path(args[args.index("--json-output") + 1]).write_text(json.dumps({
            "result": {"devices": [{
                "identifier": "phone-1",
                "hardwareProperties": {"productType": "iPhone17,1", "udid": "00008140-FIXTURE"},
                "connectionProperties": {"tunnelState": "disconnected"},
                "deviceProperties": {"name": "Fixture iPhone"}
            }]}
        }))
    elif args[:4] != ["devicectl", "device", "install", "app"]:
        sys.exit("unexpected devicectl command")
'''


class InstallOnIPhoneTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ.get("TEST_TMPDIR"))
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.script = self.root / "tools/boss/app-ios/scripts/install-on-iphone.sh"
        self.script.parent.mkdir(parents=True)
        shutil.copyfile(SCRIPT, self.script)
        shutil.copyfile(SCRIPT.with_name("ipa-signing.sh"),
                        self.script.with_name("ipa-signing.sh"))
        (self.root / "MODULE.bazel").touch()
        binaries = self.root / "bin"
        binaries.mkdir()
        for name in ("bazel", "security", "plutil", "codesign", "xcrun"):
            binary = binaries / name
            binary.write_text(COMMAND)
            binary.chmod(0o755)
        entitlements = self.root / "tools/boss/app-ios/entitlements/BossIOS.entitlements"
        entitlements.parent.mkdir(parents=True)
        entitlements.write_bytes(plistlib.dumps({
            "com.apple.developer.fixture": True,
            "keychain-access-groups": ["$(AppIdentifierPrefix)shared"],
        }))
        ipa = self.root / "bazel-bin/tools/boss/app-ios/BossIOS.ipa"
        ipa.parent.mkdir(parents=True)
        with zipfile.ZipFile(ipa, "w") as archive:
            archive.writestr("Payload/Boss.app/Boss", "fixture executable")
        self.profile = self.root / "profile.plist"
        self.profile.write_bytes(plistlib.dumps({"Entitlements": {
            "application-identifier": APP_ID,
            "com.apple.developer.team-identifier": TEAM,
            "get-task-allow": True,
            "keychain-access-groups": [TEAM + ".*"],
        }, "TeamIdentifier": [TEAM]}))
        self.env = dict(os.environ, PATH=str(binaries) + os.pathsep + os.environ["PATH"],
                        FIXTURE_ROOT=str(self.root), TMPDIR=str(self.root))

    def run_script(self, *args):
        return subprocess.run(["bash", str(self.script), *args], env=self.env,
                              text=True, capture_output=True, check=False)

    def signed(self, *args):
        result = self.run_script("--team", TEAM, "--identity", "Apple Development: Fixture",
                                 "--profile", str(self.profile), *args)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def test_missing_values_have_clear_errors(self):
        for flag in ("--team", "--identity", "--profile", "--device"):
            with self.subTest(flag=flag):
                result = self.run_script(flag)
                self.assertEqual(result.returncode, 1)
                self.assertIn(flag + " requires a value", result.stderr)

    def test_external_signing_and_disconnected_device_install(self):
        self.signed()
        commands = [json.loads(line) for line in
                    (self.root / "commands.jsonl").read_text().splitlines()]
        build = next(command for command in commands if command[:2] == ["bazel", "build"])
        self.assertIn("--features=disable_legacy_signing", build)
        self.assertIn("--ios_multi_cpus=arm64", build)
        install = next(command for command in commands if command[:5] ==
                       ["xcrun", "devicectl", "device", "install", "app"])
        self.assertEqual(install[install.index("--device") + 1], "phone-1")
        claimed = plistlib.loads((self.root / "claimed.plist").read_bytes())
        self.assertEqual(claimed["keychain-access-groups"], [APP_ID, TEAM + ".shared"])
        self.assertTrue(claimed["com.apple.developer.fixture"])
        self.assertEqual(claimed["application-identifier"], APP_ID)
        self.assertTrue(claimed["get-task-allow"])

    def test_device_can_be_chosen_by_any_of_its_names(self):
        for wanted in ("phone-1", "00008140-FIXTURE", "Fixture iPhone"):
            with self.subTest(wanted=wanted):
                self.signed("--device", wanted)
                last = json.loads((self.root / "commands.jsonl").read_text().splitlines()[-1])
                self.assertEqual(last[last.index("--device") + 1], "phone-1")

    def bazel_commands(self):
        commands = [json.loads(line) for line in
                    (self.root / "commands.jsonl").read_text().splitlines()]
        (self.root / "commands.jsonl").unlink()
        return [command for command in commands if command[0] == "bazel"]

    def test_requested_applies_to_every_bazel_command_only_when_asked(self):
        # Without the ipa at its usual path the script also runs cquery.
        ipa = self.root / "bazel-bin/tools/boss/app-ios/BossIOS.ipa"
        moved = self.root / "BossIOS.ipa"
        ipa.rename(moved)
        (self.root / "cquery-output").write_text(str(moved) + "\n")
        for extra in ((), ("--requested",)):
            with self.subTest(extra=extra):
                self.signed("--skip-install", *extra)
                commands = self.bazel_commands()
                self.assertEqual([command[1] for command in commands], ["build", "cquery"])
                for command in commands:
                    self.assertEqual("--config=requested" in command, bool(extra))

    def test_help_documents_requested(self):
        result = self.run_script("--help")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--config=requested", result.stdout)

    def test_skip_install_keeps_separate_staged_apps(self):
        self.signed("--skip-install")
        self.signed("--skip-install")
        staged = list(self.root.glob("boss-ios-signed.*/Boss.app"))
        self.assertEqual(len(staged), 2)
        self.assertTrue(all((app / "Boss").is_file() for app in staged))


if __name__ == "__main__":
    unittest.main()
