"""Isolated fixtures and regression tests for ephemeral Spot worker fleet isolation."""

import contextlib
import copy
import io
import json
import os
from pathlib import Path
import tempfile
import types
import unittest
from unittest.mock import Mock, patch

REPO = Path(os.environ["TEST_SRCDIR"]) / os.environ["TEST_WORKSPACE"]
SOURCE = REPO / "tools/remote-execution/nativelink"

import bundle
import config
import controller
import health
import hub_install
import install
from hub_release_test import FakeHubRuntime


def _fake_statvfs(total_bytes, used_bytes):
    block_size = 4096
    blocks = total_bytes // block_size
    used_blocks = used_bytes // block_size
    bfree = max(0, blocks - used_blocks)
    return types.SimpleNamespace(f_blocks=blocks, f_bfree=bfree, f_frsize=block_size)


def _uuid_for(index):
    return f"{index:08x}-5c8d-6b6c-929e-f6eb2520d280"


class EphemeralWorkerFleetTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=os.environ["TEST_TMPDIR"])
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.hub_json5_text = (SOURCE / "hub.json5").read_text()
        self.prod_fleet = config.inventory(SOURCE / "release/hosts.json")
        self.prod_hub = config.hub_config(
            SOURCE / "release/hub.json",
            hub_json5_text=self.hub_json5_text,
            fleet=self.prod_fleet,
        )
        self.ephemeral_specs = [
            {"name": "az-spot-1", "platform": "linux-x86_64", "tier": "spot", "slots": 16},
            {"name": "az-spot-2", "platform": "linux-x86_64", "tier": "spot", "slots": 16},
        ]

    def _static_row(self, host, idx=1, tier=None, draining=False, paused=False, wid=None):
        os_family = "macos" if host["platform"].startswith("darwin") else "linux"
        props = {
            "cpu_count": str(host["slots"]),
            "OSFamily": os_family,
            "worker-host": host["name"],
        }
        if tier is not None:
            props["worker_tier"] = tier
        return {
            "id": wid if wid is not None else f"{host['name']}-{_uuid_for(idx)}",
            "max_inflight_tasks": host["slots"],
            "running_actions": 0,
            "is_paused": paused,
            "is_draining": draining,
            "platform_properties": props,
        }

    def _spot_row(
        self,
        name="az-spot-1",
        slots=16,
        idx=101,
        tier="spot",
        os_family="linux",
        draining=False,
        paused=False,
        wid=None,
        include_worker_host=True,
    ):
        props = {
            "cpu_count": str(slots),
            "OSFamily": os_family,
        }
        if include_worker_host:
            props["worker-host"] = name
        if tier is not None:
            props["worker_tier"] = tier
        return {
            "id": wid if wid is not None else f"{name}-{_uuid_for(idx)}",
            "max_inflight_tasks": slots,
            "running_actions": 2,
            "is_paused": paused,
            "is_draining": draining,
            "platform_properties": props,
        }

    def _scheduler(self, rows):
        sched = health.Scheduler("http://127.0.0.1:50071")
        sched.workers = lambda: [copy.deepcopy(r) for r in rows]
        return sched

    def test_production_manifest_approves_horza_and_renders_identity_lists(self):
        static_hosts = self.prod_fleet["hosts"]
        ephemeral_hosts = self.prod_fleet["ephemeral_hosts"]
        static_names = {h["name"] for h in static_hosts}
        ephemeral_names = {h["name"] for h in ephemeral_hosts}
        self.assertTrue(ephemeral_names.isdisjoint(static_names))
        self.assertIn("horza", ephemeral_names)
        self.assertNotIn("ephemeral_workers", self.prod_hub)
        self.assertEqual(self.prod_hub["expected_workers"], len(static_hosts))
        rendered = config.render_hub_env(
            self.prod_hub, hub_json5_text=self.hub_json5_text, fleet=self.prod_fleet
        ).decode()
        env_map = config.parse_hub_env(rendered)
        self.assertEqual(
            env_map["NL_HEALTH_STATIC_WORKERS"],
            ",".join(sorted(static_names)),
        )
        expected_ephemeral_csv = ",".join(sorted(ephemeral_names))
        expected_specs_csv = ",".join(
            f"{h['name']}:{h['platform']}:{h['slots']}" if "slots" in h else f"{h['name']}:{h['platform']}"
            for h in sorted(ephemeral_hosts, key=lambda item: item["name"])
        )
        self.assertEqual(env_map["NL_HEALTH_EPHEMERAL_WORKERS"], expected_ephemeral_csv)
        horza_spec = next(h for h in ephemeral_hosts if h["name"] == "horza")
        horza_slots = horza_spec["slots"]
        self.assertEqual(env_map["NL_HEALTH_EPHEMERAL_SPECS"], expected_specs_csv)
        self.assertIn(
            f"horza:{horza_spec['platform']}:{horza_slots}",
            env_map["NL_HEALTH_EPHEMERAL_SPECS"].split(","),
        )
        self.assertIn(f"NL_HEALTH_EXPECTED_WORKERS={len(static_hosts)}\n", rendered)

        # Render the bootstrap worker with the same inventory declaration as hub.env.
        host = dict(horza_spec, user="bduff", home="/home/bduff", hub_host="rbe.dubh.org",
                    remote_cache_compression=True, store_cap=257698037760,
                    data="/mnt/ephemeral/nativelink-linux-worker/v1.8")
        worker = config.render(host, SOURCE)["worker.json5"].decode()
        self.assertIn(f"max_inflight_tasks: {horza_slots},", worker)
        self.assertIn(f'cpu_count: {{ values: ["{horza_slots}"] }}', worker)

    def test_real_horza_fleet_health_and_rollout_preflight(self):
        hosts = copy.deepcopy(self.prod_fleet["hosts"])
        ephemeral = copy.deepcopy(self.prod_fleet["ephemeral_hosts"])
        horza_spec = next(h for h in ephemeral if h["name"] == "horza")
        static_rows = [
            self._static_row(h, idx=i + 1, tier="local") for i, h in enumerate(hosts)
        ]
        horza = self._spot_row("horza", slots=horza_spec["slots"], idx=601)

        partitioned = health.partition_fleet_workers(
            static_rows + [horza], hosts, ephemeral_hosts=ephemeral, allow_ephemeral=True
        )
        self.assertEqual(set(partitioned["static"]), {h["name"] for h in hosts})
        self.assertEqual(set(partitioned["ephemeral"]), {"horza"})
        controller.fleet_ready(
            self._scheduler(static_rows + [horza]),
            hosts,
            ephemeral_hosts=ephemeral,
            hub=self.prod_hub,
        )

        # Horza is optional: its absence leaves the required fleet healthy.
        partitioned = health.partition_fleet_workers(
            static_rows, hosts, ephemeral_hosts=ephemeral, allow_ephemeral=True
        )
        self.assertEqual(set(partitioned["static"]), {h["name"] for h in hosts})
        self.assertEqual(partitioned["ephemeral"], {})
        controller.fleet_ready(
            self._scheduler(static_rows),
            hosts,
            ephemeral_hosts=ephemeral,
            hub=self.prod_hub,
        )

        # A connected Spot worker never masks a missing required static host.
        missing_static = [row for row in static_rows if row["platform_properties"]["worker-host"] != "empiricist"]
        self.assertEqual(len(missing_static), len(hosts) - 1)
        with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
            controller.fleet_ready(
                self._scheduler(missing_static + [horza]),
                hosts,
                ephemeral_hosts=ephemeral,
                hub=self.prod_hub,
            )

        # An unlisted Spot VM is still unexpected and refuses rollout preflight.
        ephemeral_names = {h["name"] for h in ephemeral}
        unlisted_names = [n for n in ("balveda", "az-spot-3") if n not in ephemeral_names]
        self.assertTrue(unlisted_names)
        for name in unlisted_names:
            with self.subTest(unlisted_spot=name):
                with self.assertRaisesRegex(
                    RuntimeError, f"unapproved spot worker connected: {name}"
                ):
                    controller.fleet_ready(
                        self._scheduler(static_rows + [self._spot_row(name, slots=16, idx=602)]),
                        hosts,
                        ephemeral_hosts=ephemeral,
                        hub=self.prod_hub,
                    )

    def test_inventory_and_hub_config_validate_ephemeral_hosts_and_render_env(self):
        configured_fleet = copy.deepcopy(self.prod_fleet)
        configured_fleet["ephemeral_hosts"] = copy.deepcopy(self.ephemeral_specs)
        validated = config.inventory(configured_fleet)
        self.assertEqual(
            [h["name"] for h in validated["ephemeral_hosts"]],
            ["az-spot-1", "az-spot-2"],
        )

        # Single-word onboarding hostnames (e.g. azurespotalpha/azurespotbravo) also validate.
        single_word_fleet = copy.deepcopy(self.prod_fleet)
        single_word_fleet["ephemeral_hosts"] = [
            {"name": "azurespotalpha", "platform": "linux-x86_64", "tier": "spot", "slots": 16},
            {"name": "azurespotbravo", "platform": "linux-x86_64", "tier": "spot"},
        ]
        config.inventory(single_word_fleet)

        rendered = config.render_hub_env(
            self.prod_hub, hub_json5_text=self.hub_json5_text, fleet=validated
        )
        env_map = config.parse_hub_env(rendered.decode())
        expected_static_csv = ",".join(sorted(h["name"] for h in self.prod_fleet["hosts"]))
        self.assertEqual(env_map["NL_HEALTH_STATIC_WORKERS"], expected_static_csv)
        self.assertEqual(env_map["NL_HEALTH_EPHEMERAL_WORKERS"], "az-spot-1,az-spot-2")
        self.assertEqual(
            env_map["NL_HEALTH_EPHEMERAL_SPECS"],
            "az-spot-1:linux-x86_64:16,az-spot-2:linux-x86_64:16",
        )
        self.assertEqual(int(env_map["NL_HEALTH_EXPECTED_WORKERS"]), len(self.prod_fleet["hosts"]))

        # Optional slots field is omitted from NL_HEALTH_EPHEMERAL_SPECS when absent.
        single_word_env = config.parse_hub_env(
            config.render_hub_env(
                self.prod_hub, hub_json5_text=self.hub_json5_text, fleet=single_word_fleet
            ).decode()
        )
        self.assertEqual(
            single_word_env["NL_HEALTH_EPHEMERAL_SPECS"],
            "azurespotalpha:linux-x86_64:16,azurespotbravo:linux-x86_64",
        )

        # Invalid ephemeral_hosts definitions fail closed.
        static_collision = self.prod_fleet["hosts"][0]["name"]
        bad_inventories = [
            ("not a list", {"ephemeral_hosts": "az-spot-1"}, "must be a list"),
            (
                "collides with static host",
                {"ephemeral_hosts": [{"name": static_collision, "platform": "linux-x86_64", "tier": "spot"}]},
                "Invalid or colliding ephemeral host",
            ),
            (
                "collides with hub host",
                {"ephemeral_hosts": [{"name": self.prod_fleet["hub"], "platform": "linux-x86_64", "tier": "spot"}]},
                "Invalid or colliding ephemeral host",
            ),
            (
                "duplicate ephemeral host",
                {
                    "ephemeral_hosts": [
                        {"name": "az-spot-1", "platform": "linux-x86_64", "tier": "spot"},
                        {"name": "az-spot-1", "platform": "linux-x86_64", "tier": "spot"},
                    ]
                },
                "Invalid or colliding ephemeral host",
            ),
            (
                "missing spot tier",
                {"ephemeral_hosts": [{"name": "az-spot-1", "platform": "linux-x86_64"}]},
                "tier 'spot'",
            ),
            (
                "wrong local tier",
                {"ephemeral_hosts": [{"name": "az-spot-1", "platform": "linux-x86_64", "tier": "local"}]},
                "tier 'spot'",
            ),
            (
                "bad platform",
                {"ephemeral_hosts": [{"name": "az-spot-1", "platform": "linux-arm64", "tier": "spot"}]},
                "Unsupported ephemeral platform",
            ),
            (
                "boolean slots",
                {"ephemeral_hosts": [{"name": "az-spot-1", "platform": "linux-x86_64", "tier": "spot", "slots": True}]},
                "Invalid ephemeral slots",
            ),
            (
                "unknown key",
                {"ephemeral_hosts": [{"name": "az-spot-1", "platform": "linux-x86_64", "tier": "spot", "os": "linux"}]},
                "Unsupported ephemeral_hosts key",
            ),
        ]
        for label, patch_map, pattern in bad_inventories:
            with self.subTest(bad_inventory=label):
                candidate = copy.deepcopy(self.prod_fleet)
                candidate.update(patch_map)
                with self.assertRaisesRegex(ValueError, pattern):
                    config.inventory(candidate)

        # Static host claiming spot tier fails closed.
        bad_static = copy.deepcopy(self.prod_fleet)
        bad_static["hosts"][0]["tier"] = "spot"
        with self.assertRaisesRegex(ValueError, "tier 'local'"):
            config.inventory(bad_static)

        # hub.json expected_workers drift against hosts.json fails closed.
        bad_hub = copy.deepcopy(self.prod_hub)
        bad_hub["expected_workers"] = len(self.prod_fleet["hosts"]) + 2
        with self.assertRaisesRegex(ValueError, "differs from hosts.json static host count"):
            config.hub_config(bad_hub, hub_json5_text=self.hub_json5_text, fleet=validated)

        # Manual overrides of rendered identity lists or invalid rollback values fail closed.
        for key, val in (
            ("NL_HEALTH_STATIC_WORKERS", "anaplian"),
            ("NL_HEALTH_EPHEMERAL_WORKERS", "az-spot-1"),
            ("NL_HEALTH_EPHEMERAL_SPECS", "az-spot-1:linux-x86_64:16"),
            ("NL_HEALTH_EPHEMERAL_WORKERS_ENABLED", "yes"),
        ):
            bad_env_hub = copy.deepcopy(self.prod_hub)
            bad_env_hub["health_env"] = {key: val}
            with self.assertRaises(ValueError):
                config.hub_config(bad_env_hub, hub_json5_text=self.hub_json5_text, fleet=validated)

        # Explicit runtime rollback switch NL_HEALTH_EPHEMERAL_WORKERS_ENABLED=0 is valid in health_env.
        rollback_hub = copy.deepcopy(self.prod_hub)
        rollback_hub["health_env"] = {"NL_HEALTH_EPHEMERAL_WORKERS_ENABLED": 0}
        config.hub_config(rollback_hub, hub_json5_text=self.hub_json5_text, fleet=validated)
        self.assertFalse(config.ephemeral_workers_enabled(env={}, hub=rollback_hub))

        # Retired hub.json identity keys are rejected: hosts.json is the single
        # source for static and elastic worker identities.
        for key in ("static_workers", "ephemeral_workers"):
            legacy = copy.deepcopy(self.prod_hub)
            legacy[key] = ["az-spot-1"]
            with self.assertRaisesRegex(ValueError, "no longer supported"):
                config.hub_config(legacy, hub_json5_text=self.hub_json5_text)

    def test_fleet_ready_across_static_optional_scale_in_and_static_loss(self):
        hosts = copy.deepcopy(self.prod_fleet["hosts"])
        ephemeral = copy.deepcopy(self.ephemeral_specs)

        # 1. Full static fleet alone: legacy payloads (no worker_tier), fork payloads
        #    (worker_tier='local'), and rolling mixed payloads.
        legacy_static = [self._static_row(h, idx=i + 1, tier=None) for i, h in enumerate(hosts)]
        fork_static = [self._static_row(h, idx=i + 1, tier="local") for i, h in enumerate(hosts)]
        mixed_static = [
            self._static_row(h, idx=i + 1, tier=("local" if i % 2 == 0 else None))
            for i, h in enumerate(hosts)
        ]
        for rows in (legacy_static, fork_static, mixed_static):
            controller.fleet_ready(self._scheduler(rows), hosts, ephemeral_hosts=ephemeral)

        # 2. Full static fleet + 1 or 2 approved Spot workers (active, draining, or paused),
        #    then scale-in back to 1 and 0 Spot workers.
        spot1 = self._spot_row("az-spot-1", slots=16, idx=101)
        spot2_draining = self._spot_row("az-spot-2", slots=16, idx=102, draining=True)
        spot1_paused = self._spot_row("az-spot-1", slots=16, idx=103, paused=True)
        for extra in ([spot1], [spot1, spot2_draining], [spot1_paused], []):
            controller.fleet_ready(
                self._scheduler(mixed_static + extra), hosts, ephemeral_hosts=ephemeral
            )

        # 3. Loss of a static worker while 1 or 2 Spot workers keep total connected count
        #    equal to or above the static baseline count must fail closed.
        missing_empiricist = [
            row for row in fork_static
            if row["platform_properties"]["worker-host"] != "empiricist"
        ]
        spot2_active = self._spot_row("az-spot-2", slots=16, idx=104)
        self.assertEqual(len(missing_empiricist) + 1, len(hosts))
        self.assertEqual(len(missing_empiricist) + 2, len(hosts) + 1)
        for masked_rows in (
            missing_empiricist + [spot1],
            missing_empiricist + [spot1, spot2_active],
        ):
            with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
                controller.fleet_ready(
                    self._scheduler(masked_rows), hosts, ephemeral_hosts=ephemeral
                )

    def test_fleet_ready_rejects_unapproved_mismatched_duplicate_and_rollback_disabled_workers(self):
        hosts = copy.deepcopy(self.prod_fleet["hosts"])
        ephemeral = copy.deepcopy(self.ephemeral_specs)
        static_rows = [self._static_row(h, idx=i + 1, tier=None) for i, h in enumerate(hosts)]
        spot1 = self._spot_row("az-spot-1", slots=16, idx=101)

        # Inert default (ephemeral_hosts empty): even az-spot-1 with worker_tier='spot' is rejected.
        with self.assertRaisesRegex(RuntimeError, "unapproved spot worker connected: az-spot-1"):
            controller.fleet_ready(self._scheduler(static_rows + [spot1]), hosts)

        # Runtime rollback switch NL_HEALTH_EPHEMERAL_WORKERS_ENABLED=0 restores static-only check
        # including duplicate static registration rejection.
        with patch.dict(os.environ, {"NL_HEALTH_EPHEMERAL_WORKERS_ENABLED": "0"}):
            controller.fleet_ready(self._scheduler(static_rows), hosts, ephemeral_hosts=ephemeral)
            with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
                controller.fleet_ready(
                    self._scheduler(static_rows + [spot1]), hosts, ephemeral_hosts=ephemeral
                )
            with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
                controller.fleet_ready(
                    self._scheduler(static_rows + [self._static_row(hosts[0], idx=215)]),
                    hosts,
                    ephemeral_hosts=ephemeral,
                )

        # Controller resolves the same switch from loaded hub.json health_env
        # without requiring the env var in the controller process.
        rollback_hub = copy.deepcopy(self.prod_hub)
        rollback_hub["health_env"] = {"NL_HEALTH_EPHEMERAL_WORKERS_ENABLED": 0}
        controller.fleet_ready(
            self._scheduler(static_rows),
            hosts,
            ephemeral_hosts=ephemeral,
            hub=rollback_hub,
        )
        with self.assertRaisesRegex(RuntimeError, "Fleet inventory mismatch"):
            controller.fleet_ready(
                self._scheduler(static_rows + [spot1]),
                hosts,
                ephemeral_hosts=ephemeral,
                hub=rollback_hub,
            )

        rejections = [
            (
                "prefix-only unapproved spot worker",
                static_rows + [self._spot_row("az-spot-3", slots=16, idx=201, tier="spot")],
                "unapproved spot worker connected: az-spot-3",
            ),
            (
                "unknown older-payload worker without worker_tier",
                static_rows + [self._spot_row("rogue-linux", slots=16, idx=202, tier=None)],
                "unexpected worker connected: rogue-linux",
            ),
            (
                "approved spot identity missing worker_tier (older static payload shape)",
                static_rows + [self._spot_row("az-spot-1", slots=16, idx=203, tier=None)],
                "invalid worker_tier None",
            ),
            (
                "approved spot identity advertising worker_tier=local",
                static_rows + [self._spot_row("az-spot-1", slots=16, idx=204, tier="local")],
                "invalid worker_tier 'local'",
            ),
            (
                "approved spot identity with wrong OSFamily",
                static_rows + [self._spot_row("az-spot-1", slots=16, idx=205, os_family="macos")],
                "mismatched OSFamily",
            ),
            (
                "approved spot identity with drifted slot count",
                static_rows + [self._spot_row("az-spot-1", slots=8, idx=206)],
                "Slot drift on ephemeral worker az-spot-1",
            ),
            (
                "approved spot identity with mismatched worker id prefix",
                static_rows
                + [self._spot_row("az-spot-1", slots=16, wid=f"rogue-{_uuid_for(207)}")],
                "mismatched worker id",
            ),
            (
                "approved spot identity missing worker-host property",
                static_rows
                + [self._spot_row("az-spot-1", slots=16, idx=208, include_worker_host=False)],
                "unapproved spot worker connected: az-spot-1",
            ),
            (
                "duplicate approved spot registration",
                static_rows
                + [
                    self._spot_row("az-spot-1", slots=16, idx=209),
                    self._spot_row("az-spot-1", slots=16, idx=210),
                ],
                "Duplicate ephemeral worker registration: az-spot-1",
            ),
            (
                "duplicate static worker registration",
                static_rows + [self._static_row(hosts[0], idx=211)],
                f"duplicate worker registration for {hosts[0]['name']}",
            ),
            (
                "duplicate static worker masking missing static worker",
                static_rows[1:] + [self._static_row(hosts[1], idx=212)],
                f"duplicate worker registration for {hosts[1]['name']}",
            ),
            (
                "static worker claiming worker_tier=spot",
                static_rows[:-1] + [self._static_row(hosts[-1], idx=213, tier="spot")],
                f"Static worker {hosts[-1]['name']} has mismatched worker_tier 'spot'",
            ),
            (
                "static worker with mismatched UUID worker id",
                static_rows[:-1]
                + [
                    self._static_row(
                        hosts[-1], idx=214, wid=f"{hosts[0]['name']}-{_uuid_for(214)}"
                    )
                ],
                "mismatched worker id",
            ),
        ]
        for label, rows, pattern in rejections:
            with self.subTest(rejection=label):
                with self.assertRaisesRegex(RuntimeError, pattern):
                    controller.fleet_ready(
                        self._scheduler(rows), hosts, ephemeral_hosts=ephemeral
                    )

    def test_rollout_tolerates_spot_scale_in_between_hosts_and_never_touches_spot_hosts(self):
        hosts = copy.deepcopy(self.prod_fleet["hosts"][:3])
        ephemeral = copy.deepcopy(self.ephemeral_specs)
        static_rows = [self._static_row(h, idx=i + 1) for i, h in enumerate(hosts)]
        spot1 = self._spot_row("az-spot-1", slots=16, idx=301)
        spot2 = self._spot_row("az-spot-2", slots=16, idx=302, draining=True)
        live_rows = static_rows + [spot1, spot2]

        touched = []

        def fake_install(host, command, *_args, **_kwargs):
            touched.append((host["name"], command))
            # Simulate az-spot-2 finishing scale-in after first deploy, and az-spot-1
            # being evicted after second deploy while static hosts stay healthy.
            if command == "deploy" and host["name"] == hosts[0]["name"]:
                live_rows[:] = static_rows + [spot1]
            elif command == "deploy" and host["name"] == hosts[1]["name"]:
                live_rows[:] = list(static_rows)

        transport = Mock()
        transport.install.side_effect = fake_install
        releases = {h["name"]: Path(f"/releases/{h['name']}") for h in hosts}
        state_path = self.root / "pending.json"
        controller.rollout(
            hosts,
            releases,
            transport,
            self._scheduler(live_rows),
            "6ZYE3S7J62",
            state_path,
            ephemeral_hosts=ephemeral,
        )
        self.assertFalse(state_path.exists())
        self.assertEqual(
            touched,
            [(h["name"], "preflight") for h in hosts] + [(h["name"], "deploy") for h in hosts],
        )

    def test_hub_rollout_tolerates_spot_eviction_never_probes_spot_and_allows_env_retirement(self):
        fleet = copy.deepcopy(self.prod_fleet)
        # The hub admits only Spot workers that hub.json5 names in spot_hosts.
        fleet["ephemeral_hosts"] = [
            {"name": name, "platform": "linux-x86_64", "tier": "spot", "slots": 8}
            for name in ("horza", "balveda")
        ]

        version = "39001-" + "e" * 40
        binaries = self.root / "bins"
        binaries.mkdir()
        for name in ("nativelink", "release-probe", "LICENSE"):
            (binaries / name).write_text("worker-bin")
        (binaries / "hub").mkdir()
        (binaries / "hub/nativelink").write_text("hub-bin-v2")
        output = self.root / "out"
        bundle.pack(REPO, binaries, output, version, "linux-x86_64")
        archive = output / "linux-x86_64.tar.gz"
        release = self.root / "releases" / version
        bundle.unpack(archive, bundle.digest(archive), release)
        (release / "release-probe").chmod(0o755)

        install_dir = self.root / "installed-hub"
        install_dir.mkdir()
        data_dir = self.root / "hub-data"
        data_dir.mkdir()
        (data_dir / "ac-content").mkdir()

        hub_cfg = copy.deepcopy(self.prod_hub)
        hub_cfg["install_dir"] = str(install_dir)
        hub_cfg["data_dir"] = str(data_dir)
        hub_cfg["watch_window_seconds"] = 0
        alerts_file = self.root / "grafana/nativelink-hub.yaml"
        alerts_file.parent.mkdir(parents=True)
        alerts_file.write_text("apiVersion: 1\nold: true\n")
        hub_cfg["alerts_dest"] = str(alerts_file)

        # Rewrite staged bundle with ephemeral_hosts enabled in hosts.json and matching hub.env.
        for path, payload in ((release / "hosts.json", fleet), (release / "hub.json", hub_cfg)):
            path.chmod(0o644)
            path.write_text(json.dumps(payload, indent=2) + "\n")
        (release / "hub/hub.env").chmod(0o644)
        (release / "hub/hub.env").write_bytes(
            config.render_hub_env(hub_cfg, hub_json5_text=self.hub_json5_text, fleet=fleet)
        )
        manifest = json.loads((release / "manifest.json").read_text())
        manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
        (release / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")

        # Install baseline hub files (inert hub.env without NL_HEALTH_STATIC/EPHEMERAL_WORKERS).
        (install_dir / "nativelink").write_text("hub-bin-v1")
        (install_dir / "nativelink").chmod(0o755)
        (install_dir / "hub.json5").write_bytes((SOURCE / "hub.json5").read_bytes())
        (install_dir / "hub.env").write_bytes(
            config.render_hub_env(hub_cfg, hub_json5_text=self.hub_json5_text)
        )
        (install_dir / "worker-slots-exporter.py").write_bytes(
            (SOURCE / "worker-slots-exporter.py").read_bytes()
        )
        (install_dir / "worker-slots-exporter.py").chmod(0o755)
        (install_dir / "worker_identity.py").write_bytes(
            (SOURCE / "worker_identity.py").read_bytes()
        )

        # Put horza FIRST in workers list before non-headcrash static Linux worker
        # to prove _run_health_probes skips horza and picks a static Linux worker,
        # and drop horza after hub restart to prove Spot eviction does not fail hub deploy.
        empiricist = next(h for h in fleet["hosts"] if h["name"] == "empiricist")
        anaplian = next(h for h in fleet["hosts"] if h["name"] == "anaplian")
        spot1 = self._spot_row("horza", slots=8, idx=401)
        static_subset = [
            self._static_row(empiricist, idx=1, tier="local"),
            self._static_row(anaplian, idx=2, tier="local"),
        ]
        for row in static_subset:
            row["platform_properties"]["local_only"] = "1"
        current_workers = [spot1, *static_subset]

        runtime = FakeHubRuntime(install_dir, alerts_file=alerts_file)
        # Keep horza connected immediately after start for probe selection, then
        # simulate Spot eviction before watch-window completion check.
        scheduler = Mock()
        call_count = {"n": 0}

        def workers_after_restart():
            call_count["n"] += 1
            # Preflight (1), post-start re-registration (2) see horza + static;
            # post-watch check (3+) sees only static workers (horza evicted).
            if call_count["n"] <= 2:
                return copy.deepcopy(current_workers)
            return copy.deepcopy(static_subset)

        scheduler.workers.side_effect = workers_after_restart
        probed = []

        def record_probe(cmd, check=True):
            probed.append(cmd)
            return types.SimpleNamespace(returncode=0)

        inst = hub_install.HubInstallation(
            release,
            hub_cfg,
            fleet,
            runtime,
            scheduler=scheduler,
            watch_seconds=0,
            run_probe=True,
            status_get_fn=lambda _url, timeout=10: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(5_000_000_000_000, 10_000_000_000),
            du_fn=lambda _: 0,
            st_dev_fn=lambda p: 1 if Path(p) == data_dir else 2,
            version_fn=lambda _: "nativelink 1.8.6+zstd",
            sleep_fn=lambda _: None,
        )
        with patch.object(hub_install.subprocess, "run", side_effect=record_probe), \
             contextlib.redirect_stdout(io.StringIO()) as deploy_stdout:
            inst.deploy()

        # An unapproved name is also skipped by probes, so require the approved path.
        self.assertNotIn("unapproved spot worker connected", deploy_stdout.getvalue())
        probed_hosts = {cmd[2] for cmd in probed}
        self.assertEqual(probed_hosts, {"empiricist", "anaplian"})
        self.assertNotIn("horza", probed_hosts)

        # Now retire ephemeral_hosts back to inert production fleet and confirm preflight
        # allows dropping NL_HEALTH_STATIC_WORKERS, NL_HEALTH_EPHEMERAL_WORKERS, and
        # NL_HEALTH_EPHEMERAL_WORKERS_ENABLED from hub.env.
        inert_fleet = copy.deepcopy(self.prod_fleet)
        (release / "hosts.json").write_text(json.dumps(inert_fleet, indent=2) + "\n")
        (release / "hub/hub.env").write_bytes(
            config.render_hub_env(hub_cfg, hub_json5_text=self.hub_json5_text, fleet=inert_fleet)
        )
        manifest["files"] = {name: bundle.digest(release / name) for name in manifest["files"]}
        (release / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        (install_dir / "hub.env").write_bytes(
            (install_dir / "hub.env").read_bytes() + b"NL_HEALTH_EPHEMERAL_WORKERS_ENABLED=0\n"
        )
        retire_inst = hub_install.HubInstallation(
            release,
            hub_cfg,
            inert_fleet,
            runtime,
            scheduler=self._scheduler(static_subset),
            watch_seconds=0,
            run_probe=False,
            status_get_fn=lambda _url, timeout=10: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(5_000_000_000_000, 10_000_000_000),
            du_fn=lambda _: 0,
            st_dev_fn=lambda p: 1 if Path(p) == data_dir else 2,
            version_fn=lambda _: "nativelink 1.8.6+zstd",
            sleep_fn=lambda _: None,
        )
        with contextlib.redirect_stdout(io.StringIO()):
            retire_inst.preflight()

    def test_recover_excludes_invalid_spot_workers_and_keeps_static_wait(self):
        fleet = copy.deepcopy(self.prod_fleet)
        fleet["ephemeral_hosts"] = copy.deepcopy(self.ephemeral_specs)

        version = "39002-" + "f" * 40
        binaries = self.root / "bins-recover"
        binaries.mkdir()
        for name in ("nativelink", "release-probe", "LICENSE"):
            (binaries / name).write_text("worker-bin")
        (binaries / "hub").mkdir()
        (binaries / "hub/nativelink").write_text("hub-bin-v2")
        output = self.root / "out-recover"
        bundle.pack(REPO, binaries, output, version, "linux-x86_64")
        archive = output / "linux-x86_64.tar.gz"
        release = self.root / "releases" / version
        bundle.unpack(archive, bundle.digest(archive), release)

        install_dir = self.root / "installed-hub-recover"
        install_dir.mkdir()
        data_dir = self.root / "hub-data-recover"
        data_dir.mkdir()
        (data_dir / "ac-content").mkdir()
        hub_cfg = copy.deepcopy(self.prod_hub)
        hub_cfg["install_dir"] = str(install_dir)
        hub_cfg["data_dir"] = str(data_dir)
        hub_cfg["watch_window_seconds"] = 0
        (install_dir / "nativelink").write_text("hub-bin-v1")
        (install_dir / "nativelink").chmod(0o755)
        (install_dir / "hub.json5").write_bytes((SOURCE / "hub.json5").read_bytes())
        (install_dir / "hub.env").write_bytes(
            config.render_hub_env(hub_cfg, hub_json5_text=self.hub_json5_text)
        )
        (install_dir / "worker-slots-exporter.py").write_bytes(
            (SOURCE / "worker-slots-exporter.py").read_bytes()
        )
        (install_dir / "worker-slots-exporter.py").chmod(0o755)
        (install_dir / "worker_identity.py").write_bytes(
            (SOURCE / "worker_identity.py").read_bytes()
        )

        empiricist = next(h for h in fleet["hosts"] if h["name"] == "empiricist")
        anaplian = next(h for h in fleet["hosts"] if h["name"] == "anaplian")
        static_subset = [self._static_row(empiricist, idx=1), self._static_row(anaplian, idx=2)]
        invalid_spot = self._spot_row("az-spot-1", slots=16, idx=501, tier=None)
        duplicate_spot = [
            self._spot_row("az-spot-2", slots=16, idx=502),
            self._spot_row("az-spot-2", slots=16, idx=503),
        ]
        runtime = FakeHubRuntime(install_dir)
        inst = hub_install.HubInstallation(
            release,
            hub_cfg,
            fleet,
            runtime,
            scheduler=self._scheduler(static_subset + [invalid_spot] + duplicate_spot),
            watch_seconds=0,
            run_probe=False,
            status_get_fn=lambda _url, timeout=10: (200, "ok"),
            statvfs_fn=lambda _: _fake_statvfs(5_000_000_000_000, 10_000_000_000),
            du_fn=lambda _: 0,
            st_dev_fn=lambda p: 1 if Path(p) == data_dir else 2,
            version_fn=lambda _: "nativelink 1.8.6+zstd",
            sleep_fn=lambda _: None,
        )
        snapshot = inst.snapshot()
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            inst.recover(
                snapshot, expected_hosts={empiricist["name"], anaplian["name"]}
            )
        logged = stdout.getvalue()
        self.assertIn("WARNING: ignoring optional/invalid worker", logged)
        self.assertIn("invalid worker_tier None", logged)
        self.assertIn("Duplicate ephemeral worker registration: az-spot-2", logged)
