"""Dry walkthrough and fixture validation for the Azure Spot Linux runbook path.

Extracts executable Python snippets directly from ``ci-worker-runbook.md`` (no
duplicated logic) and exercises every normal branch and fail-closed refusal
against synthetic fixtures inside ``TEST_TMPDIR``, with no network or host
access.
"""

from __future__ import annotations

import http.client
import importlib.util
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import types
import unittest

import serve

GIB = 1024 ** 3
RUNBOOK_DIR = Path(serve.__file__).resolve().parent
NATIVELINK_DIR = RUNBOOK_DIR.parent / "nativelink"

_HEREDOC_PY_RE = re.compile(
    r"<<'PY'\n(.*?)\n[ \t]*PY(?:\"|'|\s|$)",
    re.DOTALL,
)


def _step_code_texts(step: serve.Step) -> list[str]:
    return [block.text for block in step.body if isinstance(block, serve.Code)]


def _extract_python_heredocs(step: serve.Step) -> list[str]:
    snippets: list[str] = []
    for code in _step_code_texts(step):
        for match in _HEREDOC_PY_RE.finditer(code):
            lines = match.group(1).splitlines()
            non_empty = [line for line in lines if line.strip()]
            indent = min((len(line) - len(line.lstrip(" "))) for line in non_empty) if non_empty else 0
            snippets.append("\n".join(line[indent:] if line.strip() else "" for line in lines) + "\n")
    return snippets


def _load_module_from_source(name: str, source: str, temp_dir: Path) -> types.ModuleType:
    script_path = temp_dir / f"{name}.py"
    script_path.write_text(source, encoding="utf-8")
    spec = importlib.util.spec_from_file_location(name, script_path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _parse_audit_tables(audit_text: str) -> dict[str, list[str]]:
    by_class: dict[str, list[str]] = {}
    current: str | None = None
    for raw in audit_text.splitlines():
        line = raw.strip()
        if line.startswith("## "):
            current = line[3:].strip()
            by_class[current] = []
            continue
        if current is None or not line.startswith("|"):
            continue
        cells = [cell.strip() for cell in line.strip("|").split("|")]
        if not cells or cells[0] in ("Step", "") or set(cells[0]) == {"-"}:
            continue
        by_class[current].append(cells[0].lower())
    return by_class


class RunbookAuditAndInteractiveWalkthroughTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.runbook_path = RUNBOOK_DIR / "ci-worker-runbook.md"
        cls.audit_path = RUNBOOK_DIR / "ci-worker-order-audit.md"
        cls.rb = serve.load_runbook(cls.runbook_path)

    def test_dependency_audit_matches_runbook_for_every_class(self) -> None:
        audit = _parse_audit_tables(self.audit_path.read_text(encoding="utf-8"))
        self.assertEqual(set(audit), set(self.rb.classes))
        for cls_name, expected_steps in audit.items():
            members = [h for h in self.rb.hosts.values() if h.cls == cls_name]
            self.assertTrue(members, f"class {cls_name!r} has no hosts in front matter")
            applicable = [
                step.id
                for step in self.rb.steps
                if any(serve.applies_to_host(step.hosts, member) for member in members)
            ]
            self.assertEqual(
                applicable,
                expected_steps,
                f"audit table drift for class {cls_name!r}",
            )

    def test_azure_spot_targets_two_hosts_with_single_vm_gate_and_no_agent_or_prod_mutations(self) -> None:
        spot_hosts = [h for h in self.rb.hosts.values() if h.cls == "azure-spot"]
        self.assertEqual(len(spot_hosts), 2)
        first, second = spot_hosts

        exporter_path = NATIVELINK_DIR / "worker-slots-exporter.py"
        exporter_spec = importlib.util.spec_from_file_location("worker_slots_exporter", exporter_path)
        assert exporter_spec is not None and exporter_spec.loader is not None
        exporter_mod = importlib.util.module_from_spec(exporter_spec)
        exporter_spec.loader.exec_module(exporter_mod)
        metrics = exporter_mod.render_workers([
            {"id": f"{first.name}-1111", "max_inflight_tasks": 16, "running_actions": 1,
             "is_paused": False, "is_draining": False, "platform_properties": {"OSFamily": "linux"}},
            {"id": f"{second.name}-2222", "max_inflight_tasks": 16, "running_actions": 0,
             "is_paused": False, "is_draining": False, "platform_properties": {"OSFamily": "linux"}},
        ])
        self.assertIn(f'nativelink_pool_worker_slots{{host="{first.name}",os="linux"}} 16', metrics)
        self.assertIn(f'nativelink_pool_worker_slots{{host="{second.name}",os="linux"}} 16', metrics)
        self.assertNotIn('host="unknown"', metrics)

        first_ids = [s.id for s in self.rb.steps_for(first)]
        second_ids = [s.id for s in self.rb.steps_for(second)]
        only_first = [sid for sid in first_ids if sid not in second_ids]
        self.assertEqual(len(only_first), 1, "expected exactly one single-VM soak gate on first Spot host")
        self.assertEqual([sid for sid in first_ids if sid != only_first[0]], second_ids)

        forbidden_snippets = (
            "apt-get install -y buildkite-agent",
            "/etc/buildkite-agent/buildkite-agent.cfg",
            "gh ssh-key add",
            "NATIVELINK_DEPLOY_KNOWN_HOSTS",
            "NL_HEALTH_EXPECTED_WORKERS=",
            "doc['hosts'].append(host)",
        )
        for host_obj in spot_hosts:
            for step in self.rb.steps_for(host_obj):
                for code in _step_code_texts(step):
                    for bad in forbidden_snippets:
                        self.assertNotIn(
                            bad,
                            code,
                            f"Spot host {host_obj.name} step {step.id} contains forbidden mutation {bad!r}",
                        )

    def test_interactive_http_walkthrough_for_spot_and_local_hosts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            app = serve.App(self.runbook_path, serve.StateStore(Path(tmp) / "state"))
            server = serve.make_server(app, 0)
            port = server.server_address[1]
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            self.addCleanup(thread.join, 5)
            self.addCleanup(server.server_close)
            self.addCleanup(server.shutdown)

            def req(method: str, path: str, body: dict | None = None) -> tuple[int, str]:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                try:
                    payload = json.dumps(body) if body is not None else None
                    headers = {"Content-Type": "application/json"} if payload else {}
                    conn.request(method, path, body=payload, headers=headers)
                    resp = conn.getresponse()
                    return resp.status, resp.read().decode("utf-8")
                finally:
                    conn.close()

            spot_hosts = [h for h in self.rb.hosts.values() if h.cls == "azure-spot"]
            local_linux = next(h for h in self.rb.hosts.values() if h.cls == "beelink-ser")
            first, second = spot_hosts

            status, raw = req("GET", "/api/hosts")
            self.assertEqual(status, 200)
            listed = {entry["name"]: entry for entry in json.loads(raw)["hosts"]}
            self.assertEqual(listed[first.name]["class"], "azure-spot")
            self.assertEqual(listed[second.name]["class"], "azure-spot")

            # Spot HTML page hides macOS and Buildkite agent sections while keeping Section N9 reference.
            status, page = req("GET", f"/?host={first.name}")
            self.assertEqual(status, 200)
            self.assertNotIn('<h3 id="macos">macOS</h3>', page)
            self.assertNotIn('id="h-github-access"', page)
            self.assertNotIn('id="i-buildkite-agents"', page)
            self.assertIn("N9.", page)
            self.assertNotIn("&lt;host&gt;", page)

            # Local Linux HTML page never shows any Azure Spot step.
            status, local_page = req("GET", f"/?host={local_linux.name}")
            self.assertEqual(status, 200)
            spot_only = [
                s.id for s in self.rb.steps_for(first)
                if not serve.applies_to_host(s.hosts, local_linux)
            ]
            self.assertTrue(spot_only)
            for sid in spot_only:
                self.assertNotIn(f'data-id="{sid}"', local_page)

            # Local-only Buildkite agent steps return 404 on Azure Spot hosts.
            local_only = next(
                s.id for s in self.rb.steps_for(local_linux)
                if not serve.applies_to_host(s.hosts, first)
            )
            status, err_raw = req("POST", f"/api/tick/{first.name}/{local_only}", {"by": "agent"})
            self.assertEqual(status, 404)
            self.assertIn("does not apply", json.loads(err_raw)["error"])

            # Single-VM soak gate ticks on first Spot host and 404s on second Spot host.
            first_ids = {s.id for s in self.rb.steps_for(first)}
            second_ids = {s.id for s in self.rb.steps_for(second)}
            gate_id = next(iter(first_ids - second_ids))
            status, ok_raw = req("POST", f"/api/tick/{first.name}/{gate_id}", {"by": "human"})
            self.assertEqual(status, 200)
            self.assertTrue(json.loads(ok_raw)["done"])
            status, err2_raw = req("POST", f"/api/tick/{second.name}/{gate_id}", {"by": "human"})
            self.assertEqual(status, 404)
            self.assertIn("does not apply", json.loads(err2_raw)["error"])


class AzureSpotScriptFixturesTest(unittest.TestCase):
    """Execute the actual Python snippets from ci-worker-runbook.md against fixtures."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.rb = serve.load_runbook(RUNBOOK_DIR / "ci-worker-runbook.md")

    def setUp(self) -> None:
        self.tmp_obj = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp_obj.cleanup)
        self.tmp = Path(self.tmp_obj.name)

    def _step_by_marker(self, marker: str) -> serve.Step:
        matches = [
            step for step in self.rb.steps
            if any(marker in code for code in _step_code_texts(step))
        ]
        self.assertEqual(len(matches), 1, f"expected 1 step containing {marker!r}, got {len(matches)}")
        return matches[0]

    def test_vm_imds_preflight_branches(self) -> None:
        step = self._step_by_marker("AZURE_SPOT_VM_OK")
        snippet = _extract_python_heredocs(step)[0]
        # Adapt host probes (/etc/os-release, /proc/meminfo, platform.machine, os.cpu_count) via a tiny prelude
        # while running the runbook's unmodified IMDS assertions.
        os_rel = self.tmp / "os-release"
        os_rel.write_text('ID=ubuntu\nVERSION_ID="26.04"\n', encoding="utf-8")
        meminfo = self.tmp / "meminfo"
        meminfo.write_text(f"MemTotal:       {64 * 1024 * 1024} kB\n", encoding="utf-8")
        adapted = (
            "import platform as _p, os as _o\n"
            "_p.machine = lambda: 'x86_64'\n"
            "_o.cpu_count = lambda: 16\n"
            + snippet.replace("'/etc/os-release'", repr(str(os_rel))).replace("'/proc/meminfo'", repr(str(meminfo)))
        )
        script = self.tmp / "vm_preflight.py"
        script.write_text(adapted, encoding="utf-8")

        def run_imds(payload: dict) -> subprocess.CompletedProcess[str]:
            fx = self.tmp / "imds.json"
            fx.write_text(json.dumps(payload), encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(script)],
                env={**os.environ, "IMDS_FIXTURE_JSON": str(fx)},
                capture_output=True,
                text=True,
                check=False,
            )

        ok = run_imds({"vmSize": "Standard_D16ads_v5", "priority": "Spot", "evictionPolicy": "Deallocate"})
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("AZURE_SPOT_VM_OK", ok.stdout)

        # Eviction policy Delete would wipe persistent OS disk config; must fail closed.
        bad_evict = run_imds({"vmSize": "Standard_D16ads_v5", "priority": "Spot", "evictionPolicy": "Delete"})
        self.assertNotEqual(bad_evict.returncode, 0)
        self.assertIn("evictionPolicy=Deallocate", bad_evict.stderr)

        # SKU without local disposable SSD (D16as_v5 vs D16ads_v5) must fail closed.
        bad_sku = run_imds({"vmSize": "Standard_D16as_v5", "priority": "Spot", "evictionPolicy": "Deallocate"})
        self.assertNotEqual(bad_sku.returncode, 0)
        self.assertIn("Standard_D16ads_v5", bad_sku.stderr)

        # Non-Spot VM fails closed on the Spot path.
        bad_pri = run_imds({"vmSize": "Standard_D16ads_v5", "priority": "Regular", "evictionPolicy": "Deallocate"})
        self.assertNotEqual(bad_pri.returncode, 0)
        self.assertIn("priority=Spot", bad_pri.stderr)

    def test_private_connectivity_prerequisite_branches(self) -> None:
        step = self._step_by_marker("PRIVATE_HUB_OK")
        script = self.tmp / "connectivity.py"
        script.write_text(_extract_python_heredocs(step)[0], encoding="utf-8")
        cfg_dir = self.tmp / "nl_cfg"

        def run_conn(hub: str, iface: str, fixture: dict) -> subprocess.CompletedProcess[str]:
            fx = self.tmp / "conn.json"
            fx.write_text(json.dumps(fixture), encoding="utf-8")
            return subprocess.run(
                [sys.executable, str(script)],
                env={
                    **os.environ,
                    "HUB_HOST": hub,
                    "PRIVATE_IFACE": iface,
                    "CONNECTIVITY_FIXTURE_JSON": str(fx),
                    "NL_CONFIG_DIR": str(cfg_dir),
                },
                capture_output=True,
                text=True,
                check=False,
            )

        good_fx = {
            "addrs": ["100.125.86.125"],
            "route": "100.125.86.125 dev tailscale0 src 100.90.1.2 uid 1000",
            "status_code": 200,
            "worker_port_ok": True,
        }
        ok = run_conn("rbe.dubh.org", "tailscale0", good_fx)
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertIn("PRIVATE_HUB_OK", ok.stdout)
        self.assertIn("NL_SPOT_HUB_HOST=rbe.dubh.org", (cfg_dir / "hub-endpoint.env").read_text())

        # LAN .local mDNS does not cross Azure VNet and must fail closed immediately.
        self.assertNotEqual(run_conn("rbe.local", "tailscale0", good_fx).returncode, 0)
        # Public IPv4 exposure of unauthenticated hub ports must fail closed.
        pub_fx = {**good_fx, "addrs": ["20.55.10.9"], "route": "20.55.10.9 via 10.0.0.1 dev eth0 src 10.0.0.4"}
        bad_pub = run_conn("rbe.example.com", "tailscale0", pub_fx)
        self.assertNotEqual(bad_pub.returncode, 0)
        self.assertIn("non-private IPv4", bad_pub.stderr)
        # Private IP routed over unexpected eth0 instead of tailscale0 fails closed.
        wrong_dev = {**good_fx, "route": "100.125.86.125 via 10.0.0.1 dev eth0 src 10.0.0.4"}
        self.assertNotEqual(run_conn("rbe.dubh.org", "tailscale0", wrong_dev).returncode, 0)
        # Unhealthy hub /status (503), unreachable worker port (50061), or exposed loopback admin port (50071) fails closed.
        self.assertNotEqual(run_conn("rbe.dubh.org", "tailscale0", {**good_fx, "status_code": 503}).returncode, 0)
        self.assertNotEqual(run_conn("rbe.dubh.org", "tailscale0", {**good_fx, "worker_port_ok": False}).returncode, 0)
        exposed_admin = run_conn("rbe.dubh.org", "tailscale0", {**good_fx, "admin_port_reachable": True})
        self.assertNotEqual(exposed_admin.returncode, 0)
        self.assertIn("50071", exposed_admin.stderr)

    def test_ephemeral_ssd_identification_and_reallocation_branches(self) -> None:
        step = self._step_by_marker("def plan_ephemeral(")
        mod = _load_module_from_source("ephemeral_init", _extract_python_heredocs(step)[0], self.tmp)
        cfg = {
            "mountpoint": "/mnt/ephemeral",
            "min_bytes": 550 * GIB,
            "min_fs_bytes": 530 * GIB,
            "owner": "bduff",
            "fs_label": "nl_ephemeral",
            "worker_rel": "nativelink-linux-worker/v1.8",
            "ready_rel": "nativelink-linux-worker/.ready",
        }

        os_nvme0 = [
            {"name": "nvme0n1", "path": "/dev/nvme0n1", "pkname": None, "size": 128 * GIB,
             "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Managed Disk"},
            {"name": "nvme0n1p1", "path": "/dev/nvme0n1p1", "pkname": "nvme0n1", "size": 127 * GIB,
             "type": "part", "fstype": "ext4", "label": "cloudimg-rootfs", "mountpoints": ["/"], "model": None},
            {"name": "nvme0n1p15", "path": "/dev/nvme0n1p15", "pkname": "nvme0n1", "size": 1 * GIB,
             "type": "part", "fstype": "vfat", "label": "UEFI", "mountpoints": ["/boot/efi"], "model": None},
        ]

        # 1. Fresh post-provisioning disk with stock Azure "Temporary Storage" partition -> format_and_mount.
        fresh_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 600 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Direct Disk"},
                {"name": "nvme1n1p1", "path": "/dev/nvme1n1p1", "pkname": "nvme1n1", "size": 600 * GIB,
                 "type": "part", "fstype": "ntfs", "label": "Temporary Storage", "mountpoints": [], "model": None},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        plan = mod.plan_ephemeral(fresh_inv, cfg)
        self.assertEqual(plan["action"], "format_and_mount")
        self.assertEqual(plan["device"], "/dev/nvme1n1")

        # 2. Post-eviction reallocated completely blank 600 GiB NVMe + swapped nvme0/nvme1 order!
        swapped_inv = {
            "blockdevices": [
                {"name": "nvme0n1", "path": "/dev/nvme0n1", "pkname": None, "size": 600 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Direct Disk v2"},
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 128 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Managed Disk"},
                {"name": "nvme1n1p1", "path": "/dev/nvme1n1p1", "pkname": "nvme1n1", "size": 128 * GIB,
                 "type": "part", "fstype": "ext4", "label": "cloudimg-rootfs", "mountpoints": ["/"], "model": None},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        swapped_plan = mod.plan_ephemeral(swapped_inv, cfg)
        self.assertEqual((swapped_plan["action"], swapped_plan["device"]), ("format_and_mount", "/dev/nvme0n1"))

        # 3. Warm in-place reboot: existing ext4 nl_ephemeral unmounted -> fsck_and_mount (warm CAS kept).
        warm_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 600 * GIB,
                 "type": "disk", "fstype": "ext4", "label": "nl_ephemeral", "mountpoints": [],
                 "model": "Microsoft NVMe Direct Disk"},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        self.assertEqual(mod.plan_ephemeral(warm_inv, cfg)["action"], "fsck_and_mount")

        # 4. Already mounted at /mnt/ephemeral -> verify_mounted (idempotent).
        mounted_inv = json.loads(json.dumps(warm_inv))
        mounted_inv["blockdevices"][-1]["mountpoints"] = ["/mnt/ephemeral"]
        self.assertEqual(mod.plan_ephemeral(mounted_inv, cfg)["action"], "verify_mounted")

        # 5. Azure resource symlink target fallback (/dev/sdb) works when SCSI resource disk is presented.
        scsi_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "sdb", "path": "/dev/sdb", "pkname": None, "size": 600 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Virtual Disk"},
            ],
            "swaps": [],
            "resource_targets": ["/dev/sdb"],
        }
        self.assertEqual(mod.plan_ephemeral(scsi_inv, cfg)["device"], "/dev/sdb")

        # 6. Failure cases: missing disk, ambiguous disks, undersized disk, /mnt conflict, unknown label/fstype, swap holder.
        with self.assertRaisesRegex(RuntimeError, "No Azure ephemeral local SSD candidate"):
            mod.plan_ephemeral({"blockdevices": os_nvme0, "swaps": [], "resource_targets": []}, cfg)

        ambiguous_inv = {
            "blockdevices": os_nvme0 + [
                {"name": "nvme1n1", "path": "/dev/nvme1n1", "pkname": None, "size": 600 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Direct Disk"},
                {"name": "nvme2n1", "path": "/dev/nvme2n1", "pkname": None, "size": 600 * GIB,
                 "type": "disk", "fstype": None, "label": None, "mountpoints": [], "model": "Microsoft NVMe Direct Disk"},
            ],
            "swaps": [],
            "resource_targets": [],
        }
        with self.assertRaisesRegex(RuntimeError, "Ambiguous ephemeral SSD candidates"):
            mod.plan_ephemeral(ambiguous_inv, cfg)

        small_inv = json.loads(json.dumps(swapped_inv))
        small_inv["blockdevices"][0]["size"] = 150 * GIB
        with self.assertRaisesRegex(RuntimeError, "below required"):
            mod.plan_ephemeral(small_inv, cfg)

        mnt_conflict = json.loads(json.dumps(fresh_inv))
        mnt_conflict["blockdevices"][-1]["mountpoints"] = ["/mnt"]
        with self.assertRaisesRegex(RuntimeError, "mounted at '/mnt'"):
            mod.plan_ephemeral(mnt_conflict, cfg)

        unknown_label = json.loads(json.dumps(swapped_inv))
        unknown_label["blockdevices"][0]["fstype"] = "xfs"
        unknown_label["blockdevices"][0]["label"] = "persistent_data"
        with self.assertRaisesRegex(RuntimeError, "Refusing to overwrite unexpected filesystem"):
            mod.plan_ephemeral(unknown_label, cfg)

        swap_protected = json.loads(json.dumps(swapped_inv))
        swap_protected["swaps"] = ["/dev/nvme0n1"]
        with self.assertRaisesRegex(RuntimeError, "No Azure ephemeral local SSD candidate"):
            mod.plan_ephemeral(swap_protected, cfg)

    def test_worker_identity_render_ephemeral_guard_and_test_only_routing_gate(self) -> None:
        render_step = self._step_by_marker("SPOT_WORKER_CONFIG_OK")
        render_script = self.tmp / "render_spot.py"
        render_script.write_text(_extract_python_heredocs(render_step)[0], encoding="utf-8")

        guard_step = self._step_by_marker("check-ephemeral-ready: REFUSED")
        guard_source = _extract_python_heredocs(guard_step)[0]
        guard_mod = _load_module_from_source("check_ephemeral_ready", guard_source, self.tmp)

        admit_step = self._step_by_marker("SPOT_TEST_ONLY_ADMISSION_OK")
        admit_source = _extract_python_heredocs(admit_step)[0]

        spot_hosts = [h.name for h in self.rb.hosts.values() if h.cls == "azure-spot"]
        vm1, vm2 = spot_hosts[0], spot_hosts[1]

        home1 = self.tmp / "home1"
        (home1 / "nativelink").mkdir(parents=True)
        (home1 / "nativelink/hub-endpoint.env").write_text("NL_SPOT_HUB_HOST=rbe.dubh.org\n")
        mid1 = self.tmp / "mid1"
        mid1.write_text("11111111111111111111111111111111\n")
        ssh1 = self.tmp / "ssh1.pub"
        ssh1.write_text("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIFirstVmKey vm1\n")

        def run_render(
            host_name: str,
            home_dir: Path,
            mid: Path,
            ssh_pub: Path,
            ts_ip: str,
            peer_json: str = "",
            cap: str = "257698037760",
            allow_provisional: str = "0",
        ) -> subprocess.CompletedProcess[str]:
            return subprocess.run(
                [sys.executable, str(render_script)],
                env={
                    **os.environ,
                    "HOST": host_name,
                    "SLOTS": "16",
                    "CAP": cap,
                    "ALLOW_PROVISIONAL_CAS_CAP": allow_provisional,
                    "DATA": "/mnt/ephemeral/nativelink-linux-worker/v1.8",
                    "PEER_IDENTITY_JSON": peer_json,
                    "NL_TEST_HOME": str(home_dir),
                    "NL_REPO_NATIVELINK": str(NATIVELINK_DIR),
                    "NL_TEST_HOSTNAME": host_name,
                    "NL_TEST_MACHINE_ID": str(mid),
                    "NL_TEST_SSH_PUB": str(ssh_pub),
                    "NL_TEST_TAILSCALE_IP": ts_ip,
                },
                capture_output=True,
                text=True,
                check=False,
            )

        r1 = run_render(vm1, home1, mid1, ssh1, "100.90.0.11")
        self.assertEqual(r1.returncode, 0, r1.stderr)
        worker_json5 = (home1 / "nativelink/worker.json5").read_text(encoding="utf-8")
        self.assertIn("max_inflight_tasks: 16,", worker_json5)
        self.assertIn('cpu_count: { values: ["16"] }', worker_json5)
        self.assertIn("max_bytes: 257698037760", worker_json5)
        self.assertIn("grpc://rbe.dubh.org:50051", worker_json5)
        self.assertIn("grpc://rbe.dubh.org:50061", worker_json5)
        self.assertIn("experimental_remote_cache_compression: true", worker_json5)
        self.assertIn("/mnt/ephemeral/nativelink-linux-worker/v1.8/content", worker_json5)
        self.assertIn(f'name: "{vm1}-"', worker_json5)
        self.assertIn(f'"worker-host": {{ values: ["{vm1}"] }}', worker_json5)

        # Provisional 450 GiB cap on non-reflink ext4 is refused by default due to uncounted <content_path>.exec copies,
        # and accepted only when ALLOW_PROVISIONAL_CAS_CAP=1 is explicitly set (while >450 GiB still fails closed).
        unacked_provisional = run_render(vm1, home1, mid1, ssh1, "100.90.0.11", cap="483183820800")
        self.assertNotEqual(unacked_provisional.returncode, 0)
        self.assertIn("<content_path>.exec", unacked_provisional.stderr)
        acked_provisional = run_render(
            vm1, home1, mid1, ssh1, "100.90.0.11", cap="483183820800", allow_provisional="1"
        )
        self.assertEqual(acked_provisional.returncode, 0, acked_provisional.stderr)
        self.assertIn(
            "max_bytes: 483183820800",
            (home1 / "nativelink/worker.json5").read_text(encoding="utf-8"),
        )
        over_ceiling = run_render(
            vm1, home1, mid1, ssh1, "100.90.0.11", cap="500000000000", allow_provisional="1"
        )
        self.assertNotEqual(over_ceiling.returncode, 0)
        # Restore conservative 240 GiB default config for subsequent admission checks.
        self.assertEqual(run_render(vm1, home1, mid1, ssh1, "100.90.0.11").returncode, 0)
        worker_json5 = (home1 / "nativelink/worker.json5").read_text(encoding="utf-8")

        # Reject hyphenated/digit hostnames and collisions with release/hosts.json.
        self.assertNotEqual(run_render("az-spot-1", home1, mid1, ssh1, "100.90.0.11").returncode, 0)
        self.assertNotEqual(run_render("empiricist", home1, mid1, ssh1, "100.90.0.11").returncode, 0)

        # Second VM: cloned machine-id fails closed; distinct identity succeeds.
        home2 = self.tmp / "home2"
        (home2 / "nativelink").mkdir(parents=True)
        (home2 / "nativelink/hub-endpoint.env").write_text("NL_SPOT_HUB_HOST=rbe.dubh.org\n")
        mid2 = self.tmp / "mid2"
        mid2.write_text("22222222222222222222222222222222\n")
        ssh2 = self.tmp / "ssh2.pub"
        ssh2.write_text("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISecondVmKey vm2\n")
        peer_file = str(home1 / "nativelink/spot-identity.json")
        cloned = run_render(vm2, home2, mid1, ssh2, "100.90.0.12", peer_json=peer_file)
        self.assertNotEqual(cloned.returncode, 0)
        self.assertIn("Cloned VM collision with peer on machine_id", cloned.stderr)
        r2 = run_render(vm2, home2, mid2, ssh2, "100.90.0.12", peer_json=peer_file)
        self.assertEqual(r2.returncode, 0, r2.stderr)

        # Admission gate MUST refuse (exit 78) the default general-pool OSFamily=linux config!
        admit_script = home1 / "nativelink/check-spot-admission.py"
        admit_script.write_text(admit_source, encoding="utf-8")
        admit_script.chmod(0o755)
        blocked = subprocess.run(
            [sys.executable, str(admit_script)],
            env={**os.environ, "NL_CHECK_HOME": str(home1), "NL_CHECK_HOST": vm1},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(blocked.returncode, 78)
        self.assertIn("general OSFamily=linux pool", blocked.stderr)

        # Ephemeral prestart guard MUST refuse (exit 78) when /mnt/ephemeral shares st_dev with /.
        fake_root = self.tmp / "root_fs"
        fake_mp = self.tmp / "unmounted_ephemeral"
        fake_root.mkdir()
        fake_mp.mkdir()
        guard_script = home1 / "nativelink/check-ephemeral-ready.py"
        guard_script.write_text(guard_source, encoding="utf-8")
        guard_script.chmod(0o755)
        unmounted = subprocess.run(
            [sys.executable, str(guard_script)],
            env={
                **os.environ,
                "NL_CHECK_ROOT": str(fake_root),
                "NL_CHECK_MOUNTPOINT": str(fake_mp),
                "NL_CHECK_HOME": str(home1),
            },
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(unmounted.returncode, 78)
        self.assertIn("not a separate mounted filesystem", unmounted.stderr)

        # Simulate distinct st_dev for mounted /mnt/ephemeral and verify missing .ready / missing sandbox / valid pass.
        store_v18 = fake_mp / "nativelink-linux-worker/v1.8"
        for sub in ("content", "tmp", "work"):
            (store_v18 / sub).mkdir(parents=True)
        real_stat = os.stat

        def fake_stat(path_arg, *args, **kwargs):
            st = real_stat(path_arg, *args, **kwargs)
            p = Path(path_arg)
            dev = 9999 if (p == fake_mp or fake_mp in p.parents) else 1111
            return os.stat_result((
                st.st_mode, st.st_ino, dev, st.st_nlink, st.st_uid,
                st.st_gid, st.st_size, st.st_atime, st.st_mtime, st.st_ctime,
            ))

        orig_stat = guard_mod.os.stat
        guard_mod.os.stat = fake_stat
        try:
            with self.assertRaisesRegex(RuntimeError, "missing or unverified ephemeral readiness marker"):
                guard_mod.check(root=fake_root, mountpoint=fake_mp, home=home1)
            (fake_mp / "nativelink-linux-worker/.ready").write_text("{}\n")
            with self.assertRaisesRegex(RuntimeError, "missing or non-executable action sandbox"):
                guard_mod.check(root=fake_root, mountpoint=fake_mp, home=home1)
            sandbox = home1 / "nativelink/action-sandbox.sh"
            sandbox.write_text("#!/bin/bash\nexit 0\n")
            sandbox.chmod(0o755)
            guard_mod.check(root=fake_root, mountpoint=fake_mp, home=home1)
        finally:
            guard_mod.os.stat = orig_stat

        # Once test-only routing is configured and attested from a reviewed main commit, admission passes (exit 0).
        test_only_cfg = worker_json5.replace("grpc://rbe.dubh.org:50061", "grpc://rbe.dubh.org:50062")
        (home1 / "nativelink/worker.json5").write_text(test_only_cfg, encoding="utf-8")
        (home1 / "nativelink/test-only-routing.json").write_text(
            json.dumps({"main_commit": "a" * 40, "test_only_verified": True}) + "\n",
            encoding="utf-8",
        )
        admitted = subprocess.run(
            [sys.executable, str(admit_script)],
            env={**os.environ, "NL_CHECK_HOME": str(home1), "NL_CHECK_HOST": vm1},
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(admitted.returncode, 0, admitted.stderr)
        self.assertIn("SPOT_TEST_ONLY_ADMISSION_OK", admitted.stdout)

    def test_interruptible_host_in_hosts_json_blocks_rollout_and_trips_failure_limit(self) -> None:
        release_dir = NATIVELINK_DIR / "release"
        sys.path.insert(0, str(release_dir))
        try:
            import controller
            import health
            import worker_policy
        finally:
            sys.path.remove(str(release_dir))

        fleet = json.loads((release_dir / "hosts.json").read_text(encoding="utf-8"))
        spot_host = {
            "name": "azurespotalpha",
            "platform": "linux-x86_64",
            "user": "bduff",
            "home": "/home/bduff",
            "hub_host": "rbe.dubh.org",
            "remote_cache_compression": True,
            "slots": 16,
            "store_cap": 257698037760,
            "data": "/mnt/ephemeral/nativelink-linux-worker/v1.8",
        }
        online_workers = [
            {
                "id": f"{h['name']}-online",
                "is_paused": False,
                "is_draining": False,
                "max_inflight_tasks": h["slots"],
                "platform_properties": {
                    "worker-host": h["name"],
                    "cpu_count": str(h["slots"]),
                },
            }
            for h in fleet["hosts"]
        ]

        class _FakeScheduler(health.Scheduler):
            def __init__(self, connected: list[dict]) -> None:
                super().__init__("http://127.0.0.1:50071")
                self._connected = connected

            def workers(self) -> list[dict]:
                return list(self._connected)

        # Healthy baseline fleet without the offline Spot host passes fleet_ready.
        controller.fleet_ready(_FakeScheduler(online_workers), fleet["hosts"])

        # Enrolling an offline/deallocated Spot host in hosts.json immediately blocks fleet_ready.
        with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
            controller.fleet_ready(_FakeScheduler(online_workers), [*fleet["hosts"], spot_host])

        # Two consecutive automatic rollout failures against an offline host trip FAILURE_LIMIT=2 and stop rollouts.
        state_dir = self.tmp / "release_state"

        def _failing_runner(_cmd, **_kwargs):
            return types.SimpleNamespace(returncode=1)

        self.assertEqual(worker_policy.run(state_dir, True, ["deploy"], runner=_failing_runner), 1)
        self.assertEqual(worker_policy.run(state_dir, True, ["deploy"], runner=_failing_runner), 1)
        with self.assertRaisesRegex(RuntimeError, "Automatic worker rollouts stopped after 2 failed"):
            worker_policy.run(state_dir, True, ["deploy"], runner=_failing_runner)


if __name__ == "__main__":
    unittest.main()
