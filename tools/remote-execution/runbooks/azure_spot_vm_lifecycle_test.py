"""Run the Azure Spot VM create, verify, pause and teardown snippets.

The snippets come directly from ``ci-worker-runbook.md`` and run against a fake
Azure CLI inside ``TEST_TMPDIR``. Nothing here contacts Azure.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import shlex
import subprocess
import sys
import tempfile
import unittest

from fake_commands import write_fake_command
from runbook_snippets import extract_python_heredocs, python_heredocs
import serve


# A stateful stand-in for the Azure CLI. It keeps the fake subscription in a JSON
# file, so a snippet sees the effects of its own earlier commands.
_FAKE_AZ = r'''
args = sys.argv[1:]
opts, words = {}, []
i = 0
while i < len(args):
    if args[i].startswith("-"):
        values = []
        i += 1
        while i < len(args) and not args[i].startswith("-") or (values == [] and i < len(args) and args[i] == "-1"):
            values.append(args[i])
            i += 1
        opts[args[i - len(values) - 1]] = values
    else:
        words.append(args[i])
        i += 1
with open(os.environ["AZ_LOG"], "a") as f:
    f.write(json.dumps(args) + "\n")
if opts.get("--subscription") != ["Boss"]:
    sys.exit("command does not name the Boss subscription")
path = os.environ["AZ_WORLD"]
world = json.load(open(path))
command = " ".join(words)
if command == world.get("fail"):
    sys.exit(1)

def one(name):
    return opts[name][0]

def reply(value):
    json.dump(world, open(path, "w"))
    if value is not None:
        print(value if opts.get("-o") == ["tsv"] else json.dumps(value))
    sys.exit(0)

def add(kind, name, group):
    tags = dict(t.split("=", 1) for t in opts.get("--tags", []))
    world["resources"].append({"type": kind, "name": name, "resourceGroup": group, "tags": tags,
                               "id": f"/{group}/{kind}/{name}"})

def missing():
    sys.exit(3)

group = opts.get("--resource-group", [None])[0]
if command == "account show":
    reply(world["account"])
elif command == "vm list-usage":
    reply([{"name": {"value": "lowPriorityCores"}, "limit": str(world["limit"]), "currentValue": world["used"]}])
elif command == "vm list-skus":
    reply([{"name": one("--size"), "restrictions": world["restrictions"]}])
elif command == "vm image show":
    reply({"id": "/x/Publishers/Canonical/image", "architecture": world["architecture"]})
elif command == "group exists":
    reply(one("--name") in world["groups"])
elif command == "group show":
    reply({"tags": world["groups"][one("--name")]})
elif command == "group create":
    world["groups"][one("--name")] = dict(t.split("=", 1) for t in opts["--tags"])
    reply({})
elif command == "group delete":
    del world["groups"][one("--name")]
    survivors = world.get("survives", [])
    world["resources"] = [r for r in world["resources"] if r["resourceGroup"] != one("--name") or r["name"] in survivors]
    reply(None)
elif command == "consumption budget show-with-rg":
    reply(world["budgets"][group]) if group in world["budgets"] else missing()
elif command == "consumption budget create-with-rg":
    alerts = json.loads(one("--notifications"))
    world["budgets"][group] = {"amount": float(one("--amount")), "notifications": {
        name: {"enabled": a["enabled"], "contactEmails": a["contact-emails"]} for name, a in alerts.items()}}
    reply({})
elif command == "consumption budget delete-with-rg":
    del world["budgets"][group]
    reply(None)
elif command == "vm list":
    reply([r for r in world["resources"] if r["type"] == "vm" and group in (None, r["resourceGroup"])])
elif command == "resource list":
    reply([r for r in world["resources"] if group in (None, r["resourceGroup"])])
elif command == "vm create":
    add("vm", one("--name"), group)
    add("disk", one("--os-disk-name"), group)
    reply({})
elif command in ("network nsg create", "network vnet create", "network public-ip create", "network nic create"):
    add(words[1], one("--name"), group)
    reply({})
elif command == "network vnet subnet create":
    reply({})
elif command == "vm run-command invoke":
    import subprocess
    guest = subprocess.run(["/bin/sh", "-c", one("--scripts")], capture_output=True, text=True)
    reply({"value": [{"message": f"Enable succeeded: \n[stdout]\n{guest.stdout}\n[stderr]\n{guest.stderr}"}]})
elif command in ("vm deallocate", "vm start"):
    world["power"] = world.get("stuck") or {"deallocate": "VM deallocated", "start": "VM running"}[words[1]]
    reply(None)
elif command == "vm show" and "--show-details" in opts:
    reply(world["power"])
elif command in world.get("show", {}):
    reply(world["show"][command])
sys.exit(f"unexpected az command: {args}")
'''

_MUTATING_AZ = re.compile(r"\b(create|delete|update|start|deallocate|invoke|create-with-rg|delete-with-rg)\b")


class AzureVmLifecycleTest(unittest.TestCase):
    """Run the VM create, verify, pause and teardown snippets against a fake Azure CLI."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.rb = serve.load_runbook(Path(serve.__file__).resolve().parent / "ci-worker-runbook.md")

    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)
        (self.tmp / ".ssh").mkdir()
        (self.tmp / ".ssh/home_id_ed25519.pub").write_text("ssh-ed25519 AAAAFIXTURE laptop\n")
        self.log = self.tmp / "az.log"
        self.world_path = self.tmp / "world.json"
        self._fake("az", _FAKE_AZ)
        self._world()

    def _fake(self, name: str, body: str) -> None:
        write_fake_command(self.tmp, name, body)

    def _world(self, **changes: object) -> None:
        self.world_path.write_text(json.dumps({
            "account": {"name": "Boss", "id": "fixture", "state": "Enabled"},
            "limit": 32, "used": 0, "restrictions": [], "architecture": "x64",
            "groups": {}, "budgets": {}, "resources": [], "power": "VM running", **changes,
        }))

    def _state(self) -> dict:
        return json.loads(self.world_path.read_text())

    def _snippets(self, step_id: str) -> list[str]:
        step = self.rb.step(step_id)
        assert step is not None
        return extract_python_heredocs(step)

    def _teardown_snippet(self) -> str:
        codes = [b.text for b in self.rb.blocks if isinstance(b, serve.Code) and "AZURE_TEARDOWN_OK" in b.text]
        (snippet,) = python_heredocs(codes)
        return snippet

    def _run(self, source: str, host: str = "horza", **env: str) -> subprocess.CompletedProcess[str]:
        self.log.write_text("")
        return subprocess.run(
            # Polling waits are irrelevant to the outcome, so they take no time here.
            [sys.executable, "-c", "import time; time.sleep = lambda _seconds: None\n" + source],
            env={**os.environ, "HOME": str(self.tmp), "PATH": f"{self.tmp}{os.pathsep}{os.environ['PATH']}",
                 "AZ_LOG": str(self.log), "AZ_WORLD": str(self.world_path), "HOST": host, "CONFIRM": "", **env},
            capture_output=True, text=True, check=False,
        )

    def _mutations(self) -> list[str]:
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        commands = [" ".join(call[:next(i for i, a in enumerate(call) if a.startswith("-"))]) for call in calls]
        return [command for command in commands if _MUTATING_AZ.search(command)]

    def _create(self, host: str) -> None:
        (budget,), (create,) = self._snippets("a17"), self._snippets("a18")
        done = self._run(budget, host, BUDGET_AMOUNT="50", BUDGET_EMAIL="alerts@example.com")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("does not stop spending", done.stdout)
        confirm = re.search(r"CONFIRM='([^']+)'", self._run(create, host).stderr)
        assert confirm is not None
        done = self._run(create, host, CONFIRM=confirm.group(1))
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_preflight_is_read_only_and_stops_on_anything_unexpected(self) -> None:
        (code,) = self._snippets("a16")
        ok = self._run(code)
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("AZURE_PREFLIGHT_OK horza", ok.stdout)
        self.assertIn("0 used of 32", ok.stdout)
        vm = {"type": "vm", "name": "horza", "resourceGroup": "elsewhere"}
        for changes, reason in (
            ({"account": {"name": "Other", "id": "x", "state": "Enabled"}}, "expected the enabled subscription"),
            ({"account": {"name": "Boss", "id": "x", "state": "Disabled"}}, "expected the enabled subscription"),
            ({"limit": 3}, "limit is 3"),
            ({"used": 16}, "only 16 Spot vCPUs free, one VM needs 32"),
            ({"restrictions": [{"type": "Location"}]}, "not available"),
            ({"architecture": "Arm64"}, "not x86_64"),
            ({"groups": {"ci-spot-horza": {}}}, "already exists"),
            ({"resources": [vm]}, "a VM named horza already exists"),
        ):
            with self.subTest(reason):
                self._world(**changes)
                result = self._run(code)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(reason, result.stdout)
                self.assertNotIn("AZURE_PREFLIGHT_OK", result.stdout)
                self.assertEqual(self._mutations(), [])
        self._world(fail="vm list-usage")
        self.assertNotEqual(self._run(code).returncode, 0)

    def test_budget_needs_real_inputs_and_rejects_a_mismatched_existing_budget(self) -> None:
        (code,) = self._snippets("a17")
        for amount, email in (("", ""), ("50", ""), ("", "a@example.com"), ("lots", "a@example.com"), ("50", "nobody")):
            result = self._run(code, BUDGET_AMOUNT=amount, BUDGET_EMAIL=email)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(self._mutations(), [])
        inputs = {"BUDGET_AMOUNT": "50", "BUDGET_EMAIL": "a@example.com"}
        self.assertEqual(self._run(code, **inputs).returncode, 0)
        self.assertEqual(self._run(code, **inputs).returncode, 0, "running it again is harmless")
        self.assertEqual(self._mutations(), [])
        self.assertNotEqual(self._run(code, **{**inputs, "BUDGET_AMOUNT": "60"}).returncode, 0)
        self.assertNotEqual(self._run(code, **{**inputs, "BUDGET_EMAIL": "b@example.com"}).returncode, 0)
        self._world(groups={"ci-spot-horza": {"ci-host": "someone-else"}})
        self.assertNotEqual(self._run(code, **inputs).returncode, 0)
        self.assertEqual(self._mutations(), [])

    def test_nothing_billable_is_created_without_the_exact_confirmation(self) -> None:
        (create,) = self._snippets("a18")
        self._world(groups={"ci-spot-horza": {"ci-host": "horza"}, "ci-spot-balveda": {"ci-host": "balveda"}},
                    budgets={"ci-spot-horza": {}, "ci-spot-balveda": {}})
        for host, wrong in (("horza", ""), ("horza", "yes"), ("horza", "create balveda"), ("balveda", "create balveda")):
            result = self._run(create, host, CONFIRM=wrong)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("NOT CONFIRMED", result.stderr)
            self.assertIn("az vm create", result.stdout)
            self.assertIn("https://azure.microsoft.com/en-us/pricing/", result.stdout)
            self.assertEqual(self.log.read_text(), "", "the unconfirmed run must not call Azure at all")
        self.assertIn("horza passed L10", self._run(create, "balveda").stderr)

        # Confirmed, but A17 has not been done, or the VM is already there.
        vm = {"type": "vm", "name": "horza", "resourceGroup": "ci-spot-horza"}
        ready = {"groups": {"ci-spot-horza": {"ci-host": "horza"}}, "budgets": {"ci-spot-horza": {}}}
        for changes in ({}, {**ready, "budgets": {}}, {**ready, "groups": {"ci-spot-horza": {}}}, {**ready, "resources": [vm]}):
            self._world(**changes)
            self.assertNotEqual(self._run(create, CONFIRM="create horza").returncode, 0)
            self.assertEqual(self._mutations(), [])

    def test_create_runs_what_it_printed_and_can_resume_after_a_failure(self) -> None:
        (create,) = self._snippets("a18")
        ready = {"groups": {"ci-spot-horza": {"ci-host": "horza"}}, "budgets": {"ci-spot-horza": {}}}
        self._world(**ready, fail="vm create")
        failed = self._run(create, CONFIRM="create horza")
        self.assertNotEqual(failed.returncode, 0)
        self.assertNotIn("AZURE_VM_CREATED", failed.stdout)
        self._world(**{**self._state(), "fail": None})
        done = self._run(create, CONFIRM="create horza")
        self.assertEqual(done.returncode, 0, done.stderr)
        printed = [shlex.split(line)[1:] for line in done.stdout.splitlines() if line.startswith("  az ")]
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        creates = [call[:call.index("--only-show-errors")] for call in calls if "create" in call]
        self.assertEqual(creates, printed)

        (vm,) = [call for call in creates if call[:2] == ["vm", "create"]]
        for option, value in (("--priority", "Spot"), ("--eviction-policy", "Deallocate"), ("--computer-name", "horza"),
                              ("--size", "Standard_F32ads_v7"), ("--admin-username", "bduff"),
                              ("--disk-controller-type", "NVMe")):
            self.assertEqual(vm[vm.index(option) + 1], value)
        self.assertNotIn("--assign-identity", vm)
        self.assertNotIn("--custom-data", vm)
        self.assertFalse([call for call in creates if "rule" in call], "no security rule may be added")

    def _login(self, status: dict, **env: str) -> subprocess.CompletedProcess[str]:
        (code,) = self._snippets("a19")
        for name in ("cloud-init", "systemctl", "sleep"):
            self._fake(name, "")
        self._fake("ssh-keygen", 'print("256 SHA256:fixture root@horza (ED25519)")')
        self._fake("tailscale", f"print(json.dumps({status!r}))")
        self._fake("systemd-run", 'open(os.environ["UP_LOG"], "w").write(" ".join(sys.argv[1:]))')
        return self._run(code, UP_LOG=str(self.tmp / "up.log"), **env)

    def test_first_login_prints_a_link_and_uses_no_auth_key(self) -> None:
        link = "https://login.tailscale.com/a/fixture"
        result = self._login({"BackendState": "NeedsLogin", "AuthURL": link})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(link, result.stdout)
        self.assertIn("SHA256:fixture", result.stdout)
        up = (self.tmp / "up.log").read_text()
        self.assertIn("tailscale up --hostname=horza", up)
        self.assertNotRegex(up, r"auth-?key")

        no_link = self._login({"BackendState": "NeedsLogin", "AuthURL": ""})
        self.assertNotEqual(no_link.returncode, 0)
        self.assertIn("NO_LOGIN_URL", no_link.stderr)

        (self.tmp / "up.log").unlink()
        joined = self._login({"BackendState": "Running", "AuthURL": ""})
        self.assertEqual(joined.returncode, 0, joined.stderr)
        self.assertIn("TAILNET_ALREADY_JOINED", joined.stdout)
        self.assertFalse((self.tmp / "up.log").exists())

    def test_verification_fails_on_each_contract_mismatch(self) -> None:
        (code,) = self._snippets("a20")
        self._fake("tailscale", 'print(os.environ["PEERS"])')
        self._fake("ssh", 'print(os.environ["SSH_HOSTNAME"])')

        def fixture() -> dict:
            ref = lambda name: {"id": f"/x/{name}"}
            return {
                "vm show": {
                    "location": "eastus", "hardwareProfile": {"vmSize": "Standard_F32ads_v7"},
                    "priority": "Spot", "evictionPolicy": "Deallocate", "identity": None,
                    "storageProfile": {"diskControllerType": "NVMe",
                                       "imageReference": {"publisher": "Canonical", "offer": "ubuntu-26_04-lts", "sku": "server"}},
                    "osProfile": {"computerName": "horza", "adminUsername": "bduff", "linuxConfiguration": {
                        "disablePasswordAuthentication": True, "ssh": {"publicKeys": [{"keyData": "ssh-ed25519 AAAAFIXTURE laptop"}]}}},
                    "networkProfile": {"networkInterfaces": [ref("horza-nic")]},
                },
                "network nic show": {"networkSecurityGroup": ref("horza-nsg"), "ipConfigurations": [{"publicIPAddress": ref("horza-ip")}]},
                "network vnet subnet show": {"networkSecurityGroup": ref("horza-nsg"), "defaultOutboundAccess": False},
                "network nsg show": {"securityRules": [], "defaultSecurityRules": [{"name": "DenyAllInBound", "access": "Deny"}]},
                "network public-ip show": {"sku": {"name": "Standard"}, "publicIPAllocationMethod": "Static", "ipAddress": "192.0.2.1"},
            }

        def verify(show: dict, peers: tuple[bool, ...] = (True,), hostname: str = "horza", socket_result: str = "raise TimeoutError()"):
            self._world(show=show)
            peer = {str(i): {"DNSName": "horza.example.ts.net.", "Online": online} for i, online in enumerate(peers)}
            # Replaces only the probe of the public address; the sandbox has no network.
            patch = ("import socket, types\ndef _connect(address, timeout):\n    assert address == ('192.0.2.1', 22)\n"
                     f"    {socket_result}\nsocket.create_connection = _connect\n")
            return self._run(patch + code, PEERS=json.dumps({"Peer": peer}), SSH_HOSTNAME=hostname)

        ok = verify(fixture())
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
        self.assertIn("AZURE_VM_CONTRACT_OK horza", ok.stdout)
        self.assertEqual(self._mutations(), [])

        open_ssh = {"name": "ssh", "direction": "Inbound", "access": "Allow", "sourceAddressPrefix": "*"}
        for command, path, value in (
            ("vm show", ("hardwareProfile", "vmSize"), "Standard_D16ads_v5"),
            ("vm show", ("storageProfile", "diskControllerType"), "SCSI"),
            ("vm show", ("priority",), None),
            ("vm show", ("evictionPolicy",), "Delete"),
            ("vm show", ("storageProfile", "imageReference", "offer"), "ubuntu-24_04-lts"),
            ("vm show", ("identity",), {"type": "SystemAssigned"}),
            ("vm show", ("osProfile", "computerName"), "other"),
            ("vm show", ("osProfile", "linuxConfiguration", "disablePasswordAuthentication"), False),
            ("vm show", ("osProfile", "linuxConfiguration", "ssh", "publicKeys"), []),
            ("network nic show", ("networkSecurityGroup",), None),
            ("network vnet subnet show", ("networkSecurityGroup",), None),
            ("network vnet subnet show", ("defaultOutboundAccess",), None),
            ("network nsg show", ("securityRules",), [open_ssh]),
            ("network public-ip show", ("publicIPAllocationMethod",), "Dynamic"),
        ):
            with self.subTest(command=command, path=path):
                show = fixture()
                target = show[command]
                for part in path[:-1]:
                    target = target[part]
                target[path[-1]] = value
                result = verify(show)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("MISMATCH", result.stdout)
        for changes in ({"peers": ()}, {"peers": (False,)}, {"peers": (True, True)}, {"hostname": ""},
                        {"socket_result": "return types.SimpleNamespace(close=lambda: None)"},
                        {"socket_result": "raise ConnectionRefusedError()"}):
            with self.subTest(changes):
                result = verify(fixture(), **changes)
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn("MISMATCH", result.stdout)

    def test_pause_and_start_check_the_resulting_power_state(self) -> None:
        pause, start = self._snippets("e10")
        self._fake("ssh", 'sys.exit(int(os.environ.get("SSH_EXIT", "0")))')
        paused = self._run(pause)
        self.assertIn("VM_DEALLOCATED_OK horza", paused.stdout, paused.stderr)
        started = self._run(start)
        self.assertIn("VM_STARTED_OK horza", started.stdout, started.stderr)
        self.assertNotEqual(self._run(start, SSH_EXIT="255").returncode, 0)
        self._world(stuck="VM stopped")
        self.assertNotEqual(self._run(pause).returncode, 0)
        self.assertNotEqual(self._run(start).returncode, 0)
        self._world(fail="vm start")
        self.assertNotEqual(self._run(start).returncode, 0)

    def test_teardown_lists_confirms_and_deletes_only_the_selected_host(self) -> None:
        code = self._teardown_snippet()
        self._create("horza")
        self._create("balveda")
        before = self._state()

        listed = self._run(code)
        self.assertNotEqual(listed.returncode, 0)
        self.assertEqual(self._mutations(), [])
        for resource in before["resources"]:
            shown = f"{resource['type']}  {resource['name']}" in listed.stdout
            self.assertEqual(shown, resource["resourceGroup"] == "ci-spot-horza", resource)
        self.assertIn("ci-spot-horza-monthly", listed.stdout)
        confirm = re.search(r"CONFIRM='([^']+)'", listed.stderr)
        assert confirm is not None

        # The phrase is for this host and this listing only.
        self.assertNotEqual(self._run(code, "balveda", CONFIRM=confirm.group(1)).returncode, 0)
        self.assertEqual(self._mutations(), [])
        extra = {"type": "disk", "name": "horza-data", "resourceGroup": "ci-spot-horza", "id": "/extra", "tags": None}
        self._world(**{**before, "resources": [*before["resources"], extra]})
        self.assertNotEqual(self._run(code, CONFIRM=confirm.group(1)).returncode, 0)
        self.assertEqual(self._mutations(), [])

        self._world(**before)
        done = self._run(code, CONFIRM=confirm.group(1))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("AZURE_TEARDOWN_OK horza", done.stdout)
        after = self._state()
        self.assertEqual(after["resources"], [r for r in before["resources"] if r["resourceGroup"] == "ci-spot-balveda"])
        self.assertEqual(list(after["groups"]), ["ci-spot-balveda"])
        self.assertEqual(list(after["budgets"]), ["ci-spot-balveda"])
        self.assertIn("AZURE_TEARDOWN_OK", self._run(code).stdout, "a second run only confirms that nothing is left")

    def test_teardown_refuses_foreign_resources_and_reports_leftovers(self) -> None:
        code = self._teardown_snippet()
        self._create("horza")
        before = self._state()
        foreign = {"type": "disk", "name": "horzadata", "resourceGroup": "ci-spot-horza", "id": "/foreign", "tags": None}
        for changes in ({"resources": [*before["resources"], foreign]}, {"groups": {"ci-spot-horza": {}}}):
            self._world(**{**before, **changes})
            result = self._run(code)
            self.assertIn("STOP", result.stderr)
            self.assertNotIn("CONFIRM=", result.stderr)
            self.assertEqual(self._mutations(), [])

        self._world(**{**before, "survives": ["horza-ip"]})
        confirm = re.search(r"CONFIRM='([^']+)'", self._run(code).stderr)
        assert confirm is not None
        result = self._run(code, CONFIRM=confirm.group(1))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("horza-ip", result.stderr)
        self.assertNotIn("AZURE_TEARDOWN_OK", result.stdout)


if __name__ == "__main__":
    unittest.main()
