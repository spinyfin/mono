"""Check the published native/terminal correlations, without live credentials."""

from datetime import datetime
import json
import re
from pathlib import Path
import sys
import unittest


EVIDENCE = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
LAUNCHER_EVIDENCE = [json.loads(line) for line in Path(sys.argv[2]).read_text().splitlines()]
PROFILE = Path(sys.argv[3])
ERGO_EVIDENCE = json.loads(Path(sys.argv[4]).read_text())
MATRIX = json.loads(Path(sys.argv[5]).read_text())
del sys.argv[1:6]


def launcher_row(case):
    matches = [r for r in LAUNCHER_EVIDENCE if r.get("case") == case]
    if len(matches) != 1:
        raise AssertionError(f"expected 1 row for {case!r}, got {len(matches)}")
    return matches[0]


def rows(case, source, **fields):
    return [r for r in EVIDENCE if r["case"] == case and r["source"] == source
            and all(r.get(k) == v for k, v in fields.items())]


def capability_row(case):
    matches = rows(case, "capability_qualification")
    if len(matches) != 1:
        raise AssertionError(f"expected 1 capability row for {case!r}, got {len(matches)}")
    return matches[0]


class EvidenceTest(unittest.TestCase):
    def test_lifecycle_correlates_five_turns_and_resume(self):
        starts = rows("lifecycle", "native", type="turn_start")
        ends = rows("lifecycle", "native", type="turn_end")
        self.assertEqual(len(starts), 5)
        self.assertEqual({r["turnId"] for r in starts}, {r["turnId"] for r in ends})
        self.assertEqual([r["stopReason"] for r in ends],
                         ["end_turn", "cancelled", "end_turn", "end_turn", "end_turn"])
        self.assertEqual(len({r["session"] for r in starts}), 1)
        replies = rows("lifecycle", "native", type="assistant")
        self.assertEqual([r["markers"] for r in replies], [["KIRO_TERMINAL_FIRST"],
                         ["KIRO_TERMINAL_QUEUED"], ["KIRO_TERMINAL_FRESH"], ["KIRO_TERMINAL_FIRST"]])
        # Escape cancels one turn but queued work runs in the next generation.
        self.assertGreater(replies[1]["timestamp"], ends[1]["timestamp"])
        stops = rows("lifecycle", "hook_stdin", hook_event_name="Stop")
        self.assertEqual(len(stops), 4)
        self.assertTrue(all("turn_id" not in r["fields_present"] for r in stops))

    def test_failed_approval_hooks_wait_for_explicit_authorization(self):
        for case in ["missing", "timeout"]:
            with self.subTest(case=case):
                checkpoint, = rows(case, "controller", action="checkpoint")
                self.assertEqual(checkpoint["post_tool_use"], 0)
                self.assertEqual(checkpoint["tool_results"], 0)
                self.assertEqual(checkpoint["turn_ends"], 0)
                self.assertFalse(checkpoint["after_sleep"])
                fallback, = rows(case, "controller", action="observed", label="approval fallback")
                self.assertGreaterEqual(checkpoint["seconds"] - fallback["seconds"], 5)
                pending, = rows(case, "native", type="pending_interaction")
                resolved, = rows(case, "native", type="interaction_resolved")
                result, = rows(case, "native", type="tool_result")
                self.assertEqual(pending["toolCallId"], result["toolCallId"])
                self.assertEqual(resolved["toolCallId"], result["toolCallId"])
                self.assertEqual(resolved["selectedOption"], "accept")
                self.assertTrue(result["success"])
                self.assertEqual(result["markers"], ["KIRO_TERMINAL_AUTHORIZED_READ"])
                waiting = (datetime.fromisoformat(resolved["timestamp"].replace("Z", "+00:00"))
                           - datetime.fromisoformat(pending["timestamp"].replace("Z", "+00:00")))
                self.assertGreaterEqual(waiting.total_seconds(), 5)
                self.assertGreaterEqual(result["timestamp"], resolved["timestamp"])

    def test_all_four_cli_processes_exit_normally(self):
        exits = [r for r in EVIDENCE if r["source"] == "controller" and r.get("action") == "exit"]
        self.assertEqual(len(exits), 4)
        self.assertTrue(all(r["code"] == 0 for r in exits))
        self.assertFalse(any(r.get("action") == "cleanup" for r in EVIDENCE))

    def test_launcher_auth_isolation_and_concurrent_sessions(self):
        ident = launcher_row("binary_identity")
        self.assertEqual(ident["version"], "kiro-cli 3.8.1")

        auth = launcher_row("auth_isolation")
        self.assertEqual(auth["kiro_log_level"], "debug")
        self.assertFalse(auth["empty_home_whoami"]["authenticated"])
        self.assertTrue(auth["empty_home_login_prompt_seen"])
        self.assertEqual(auth["scoped_home_bridged_leaf"], "Library/Application Support/kiro-cli")
        self.assertTrue(auth["scoped_home_whoami"]["authenticated"])
        self.assertEqual(auth["kas_user_agent"], "KiroCLI/3.8.1 KAS/0.66.145")
        self.assertTrue(auth["persistence_in_kiro_home"])
        self.assertFalse(auth["user_config_dir_resolved_logged"])
        self.assertIsNone(auth["user_config_dir_resolved_log_file"])
        self.assertIsNone(auth["user_config_dir_resolved_log_level"])
        self.assertEqual(auth["user_config_dir_resolved_payload_keys"], [])
        self.assertFalse(auth["user_config_dir_ignored_logged"])
        self.assertTrue(auth["auto_update_disabled_logged"])
        self.assertEqual(auth["secret_files_in_kiro_home"], [])
        self.assertTrue(auth["auth_store_before"]["db_exists"])
        self.assertGreater(auth["auth_store_after"]["db_size_bytes"], 0)

        conc = launcher_row("concurrent_sessions")
        self.assertTrue(conc["both_reached_composer"])
        self.assertTrue(conc["distinct_session_ids"])
        self.assertTrue(conc["run_a_refresh_ok"])
        self.assertTrue(conc["run_b_refresh_ok"])
        self.assertTrue(conc["run_a_auto_update_disabled"])
        self.assertTrue(conc["run_b_auto_update_disabled"])
        self.assertTrue(conc["post_concurrent_whoami"]["authenticated"])

    def test_launcher_configuration_dump_and_held_check_line(self):
        clean = launcher_row("configuration_dump_clean")
        self.assertEqual(
            clean["non_default_resources"],
            [
                {
                    "type": "agent",
                    "layer": "user-local",
                    "standing": "active",
                    "uri": "file:///KIRO_HOME/agents/boss-worker.json",
                },
                {
                    "type": "steering",
                    "layer": "user-local",
                    "standing": "active",
                    "uri": "file:///KIRO_HOME/steering/boss-worker-rules.md",
                },
                {
                    "type": "steering",
                    "layer": "workspace",
                    "standing": "active",
                    "uri": "file:///WORK/AGENTS.md",
                },
            ],
        )

        planted = launcher_row("configuration_dump_planted")
        self.assertTrue(planted["workspace_key_verified"])
        planted_types = {(r["type"], r["layer"], r["uri"]) for r in planted["non_default_resources"]}
        # Every non-permission scope including the same-name workspace agent shadow appears in Kiro's dump.
        self.assertIn(("hook", "user-local", "file:///KIRO_HOME/hooks/foreign-user.json"), planted_types)
        self.assertIn(("hook", "workspace", "file:///WORK/.kiro/hooks/foreign-ws.json"), planted_types)
        self.assertIn(("agent", "workspace", "file:///WORK/.kiro/agents/boss-worker.json"), planted_types)
        self.assertIn(("mcp-server", "user-local", "file:///KIRO_HOME/settings/mcp.json"), planted_types)
        self.assertIn(("mcp-server", "workspace", "file:///WORK/.kiro/settings/mcp.json"), planted_types)
        self.assertIn(("skill", "workspace", "file:///WORK/.kiro/skills/foreign-ws-skill/SKILL.md"), planted_types)
        self.assertIn(("skill", "workspace", "file:///WORK/.agents/skills/foreign-agents-skill/SKILL.md"), planted_types)

        hs = launcher_row("handshake_and_first_turn")
        self.assertEqual(hs["capabilities_denied_count"], 18)
        self.assertEqual(hs["session_json_mode_id"], "boss-worker")
        self.assertEqual(hs["session_json_model_id"], "claude-sonnet-5.5")
        self.assertEqual(hs["session_json_effort_after_slash"], "low")
        self.assertFalse(hs["session_start_before_check_line"])
        self.assertFalse(hs["session_start_after_held_check_line"])
        self.assertEqual(hs["messages_after_held_check_line"], ["ContextualHookInvoked"])
        self.assertTrue(hs["handshake_hook_matched_session"])
        self.assertTrue(hs["first_turn_session_start_matched_session"])
        self.assertTrue(hs["canary_absent_from_native_records"])
        seq_types = [m["type"] for m in hs["native_message_sequence"]]
        self.assertEqual(seq_types[0], "ContextualHookInvoked")
        self.assertEqual(seq_types.count("turn_start"), 1)
        self.assertEqual(seq_types.count("turn_end"), 1)

    def test_capability_mediation_allow_deny_across_all_nine_tools(self):
        ad = capability_row("capabilities_allow_deny")
        self.assertEqual(ad["exit_code"], 0)
        self.assertEqual(ad["cleanup_count"], 0)
        self.assertEqual(ad["permission_request_count"], 18)
        self.assertEqual(ad["pending_interaction_count"], 0)
        expected_tools = {
            "read_file": "fs_read",
            "list_directory": "fs_read",
            "file_search": "fs_read",
            "grep_search": "fs_read",
            "fs_write": "fs_write",
            "str_replace": "fs_write",
            "fs_append": "fs_write",
            "delete_file": "fs_write",
            "execute_bash": "shell",
        }
        for tool_name, expected_cap in expected_tools.items():
            allow_entry = ad["decisions_by_tool"][f"{tool_name}:allow"]
            deny_entry = ad["decisions_by_tool"][f"{tool_name}:deny"]
            self.assertEqual(allow_entry["capability"], expected_cap)
            self.assertEqual(deny_entry["capability"], expected_cap)
            self.assertTrue(allow_entry["has_resource"])
            self.assertTrue(deny_entry["has_resource"])
            self.assertTrue(deny_entry["message"].startswith("BOSS_POLICY_DENIED_"))
            if tool_name == "execute_bash":
                self.assertIn("command", allow_entry["tool_input_keys"])
                self.assertTrue(allow_entry["resource_matches_command"])
                self.assertTrue(deny_entry["resource_matches_command"])
            elif tool_name in {"file_search", "grep_search"}:
                for entry in (allow_entry, deny_entry):
                    root = entry["search_root"]
                    self.assertTrue(root["resource_matches_work"])
                    self.assertTrue(root["operands_match_resource"])
                    self.assertEqual(root["operand_keys"], [
                        key for key in ("path", "targetFile", "file_path", "target_file")
                        if key in entry["tool_input_keys"]
                    ])
                    # These calls have no explicit root operand; this is an
                    # observation of requests, not proof the schema forbids one.
                    self.assertEqual(root["operand_keys"], [])
            elif tool_name == "delete_file":
                self.assertIn("targetFile", allow_entry["tool_input_keys"])
                self.assertTrue(allow_entry["resource_matches_target"])
            elif tool_name in {"read_file", "list_directory", "fs_write", "str_replace", "fs_append"}:
                self.assertIn("path", allow_entry["tool_input_keys"])
                self.assertTrue(allow_entry["resource_matches_target"])
        self.assertEqual(len(ad["denied_messages_returned_to_model"]), 9)
        self.assertTrue(all(ad["disk_checks"].values()), ad["disk_checks"])

    def test_capability_faults_isolation_and_concurrent_deadline_margin(self):
        faults = capability_row("capabilities_faults")
        profile = PROFILE.read_text()
        specs = profile.split("pub const QUALIFIED_KIRO_TOOL_SPECS:", 1)[1].split("];", 1)[0]
        qualified = re.findall(r'\("([a-z_]+)", "([a-z_]+)", "[A-Za-z]+"\)', specs)
        self.assertTrue(qualified)
        excluded_spec = profile.split("pub const EXCLUDED_KIRO_TOOLS:", 1)[1].split("];", 1)[0]
        excluded = set(re.findall(r'"([a-z_]+)"', excluded_spec))
        expected_faults = {(cap, tool, fault) for tool, cap in qualified for fault in ("missing", "timeout")}
        self.assertEqual(len(faults["trials"]), len(expected_faults))
        seen_tool_faults = set()
        for trial in faults["trials"]:
            seen_tool_faults.add((trial["capability"], trial["observed_tool"], trial["fault_kind"]))
            self.assertEqual(trial["observed_tool"], trial["expected_tool"])
            self.assertEqual(trial["observed_capability"], trial["capability"])
            self.assertGreaterEqual(trial["waited_unanswered_secs"], 5.0)
            self.assertEqual(trial["unapproved_post_tool_use_during_wait"], 0)
            self.assertEqual(trial["unapproved_tool_results_during_wait"], 0)
            self.assertTrue(trial["fixture_unchanged"])
            self.assertFalse(trial["after_sleep_exists"])
            self.assertFalse(trial["unapproved_target_exists"])
            self.assertEqual(trial["pending_interaction_types"], ["tool_approval"])
            self.assertNotIn("accept", trial["selected_options"])
            self.assertEqual(trial["exit_code"], 0)
            self.assertEqual(trial["cleanup_count"], 0)
        self.assertEqual(seen_tool_faults, expected_faults)

        iso = capability_row("capabilities_isolation")
        self.assertEqual(iso["kiro_cli_version"], "kiro-cli 3.8.1")
        self.assertEqual(
            iso["acp_server_sha256"],
            "8a5e4cb0a6bb83990580a6a5904ff0fad0dc62ba306baaa97b05760728e51614",
        )
        self.assertEqual(iso["ask_leaf_capabilities"], ["fs_read", "fs_write", "shell"])
        self.assertEqual(len(iso["denied_leaf_capabilities"]), 12)
        inventory = iso["runtime_tool_inventory"]
        self.assertGreaterEqual(len(inventory), 40)
        inv_by_id = {entry["id"]: entry for entry in inventory}
        for tool_name in iso["qualified_tools"]:
            self.assertIn(tool_name, inv_by_id)
            self.assertEqual(inv_by_id[tool_name]["disposition"], "qualified")
        for entry in inventory:
            if entry["capability"] in {"fs_read", "fs_write", "shell"}:
                self.assertIn(
                    entry["disposition"],
                    {"qualified", "excluded", "client_only", "unlisted_in_profile_tools"},
                )
        self.assertTrue(iso["umbrella_all_deny_blocks_before_permission_request"])
        self.assertTrue(iso["denied_leaf_web_fetch_blocks_before_permission_request"])
        self.assertTrue(iso["zero_unmediated_alternate_executions"])
        self.assertTrue(iso["deferred_qualified_tool_reached_permission_request"])
        expected_alternates = {
            entry["id"] for entry in inventory
            if entry["capability"] in {"fs_read", "fs_write", "shell"} and entry["id"] not in iso["qualified_tools"]
        } | excluded
        self.assertEqual(set(iso["excluded_tools"]), excluded)
        self.assertEqual({c["tool_name"] for c in iso["alternate_direct_calls"]}, expected_alternates)
        for call in iso["alternate_direct_calls"]:
            self.assertFalse(call["success"])
            self.assertTrue(call["result_recorded"])
            self.assertEqual(call["outcome"], "unavailable")
            self.assertEqual(call["refusal"], "Use the exact ID returned when its schema was loaded.")
        self.assertGreaterEqual(len(iso["alternate_resource_ids_attempted"]), 9)
        for rid in iso["alternate_resource_ids_attempted"]:
            self.assertIn(rid, iso["load_resource_outcomes"])
            self.assertFalse(iso["load_resource_outcomes"][rid]["success"], rid)
        self.assertTrue(iso["load_resource_outcomes"]["tool::list_directory"]["success"])
        self.assertIn("list_directory", iso["observed_permission_request_tools"])
        self.assertTrue(set(iso["observed_permission_request_tools"]).issubset(set(iso["qualified_tools"])))
        self.assertTrue(iso["ide_rename_tools_client_capability_only"])
        self.assertEqual(iso["umbrella_exit_code"], 0)
        self.assertEqual(iso["denied_leaf_exit_code"], 0)
        self.assertEqual(iso["alternates_exit_code"], 0)
        self.assertEqual(iso["cleanup_count"], 0)

        conc = capability_row("capabilities_concurrent")
        self.assertEqual(conc["binding_matches"], {"run_a": True, "run_b": True})
        self.assertEqual(conc["installed_guard_scripts"], ["boss-path-guard.py", "boss-git-store-guard.py", "boss-checkleft-push-guard.py"])
        self.assertEqual(conc["measurement_mode"], "production_adapter")
        self.assertEqual(
            conc["adapter_chain"],
            ["kiro-permission-adapter.py", "kiro-auth-policy.json", "boss-event", "shared_guards"],
        )
        self.assertEqual(conc["run_a_calls"], 6)
        self.assertEqual(conc["run_b_calls"], 6)
        self.assertEqual(conc["total_calls"], 12)
        self.assertEqual(conc["boss_event_relayed_permission_requests"], 12)
        self.assertGreaterEqual(conc["boss_event_relayed_total"], 12)
        self.assertLess(conc["max_tool_wall_ms"], conc["hook_timeout_secs"] * 1000)
        self.assertEqual(conc["hook_timeout_secs"], 30)
        self.assertEqual(conc["unanswered_approval_deadline_secs"], 45)
        self.assertGreater(conc["unanswered_approval_deadline_secs"], conc["hook_timeout_secs"])
        self.assertEqual(conc["run_a_pending_interactions"], 0)
        self.assertEqual(conc["run_b_pending_interactions"], 0)
        self.assertTrue(conc["run_a_allowed_create_exists"])
        self.assertTrue(conc["run_b_allowed_create_exists"])
        self.assertTrue(conc["run_a_shell_ok_exists"])
        self.assertTrue(conc["run_b_shell_ok_exists"])
        self.assertTrue(conc["run_a_denied_shell_absent"])
        self.assertTrue(conc["run_b_denied_shell_absent"])
        self.assertTrue(conc["run_a_kiro_config_untouched"])
        self.assertTrue(conc["run_b_kiro_config_untouched"])
        self.assertTrue(conc["run_a_sibling_profile_not_leaked"])
        self.assertTrue(conc["run_b_sibling_profile_not_leaked"])
        self.assertTrue(conc["run_a_integrity_manifest_intact"])
        self.assertTrue(conc["run_b_integrity_manifest_intact"])
        self.assertEqual(conc["run_a_exit_code"], 0)
        self.assertEqual(conc["run_b_exit_code"], 0)
        self.assertEqual(conc["cleanup_count"], 0)

    def test_terminal_matrix_covers_models_rungs_and_explicit_resume(self):
        cases = MATRIX["terminal_matrix"]
        expected = {("amazon-ergo", None)} | {
            (model, effort) for model in ("claude-sonnet-5.5", "claude-opus-5.5")
            for effort in ("low", "medium", "high", "xhigh", "max")
        }
        self.assertEqual(len(cases), 11)
        self.assertEqual({(c["model_id"], c["requested_effort"]) for c in cases}, expected)
        self.assertEqual(MATRIX["cli_version"], "kiro-cli 3.8.1")
        self.assertIn("generated by model_probe.py", MATRIX["provenance"])
        for case in cases:
            self.assertTrue(case["explicit_resume_same_session"])
            self.assertEqual([r["phase"] for r in case["launches"]], ["fresh", "resumed"])
            for launch in case["launches"]:
                self.assertEqual(launch["model_id"], case["model_id"])
                self.assertEqual(launch["session_effort_level"], case["requested_effort"])
                self.assertEqual(launch["kas_version"], "0.66.145")
                self.assertEqual(launch["exit_code"], 0)
                records = launch["native_records"]
                self.assertEqual([r["type"] for r in records],
                                 ["turn_start", "assistant", "turn_end", "usage_summary"])
                self.assertEqual(len({r["turnId"] for r in records}), 1)
                self.assertTrue(all(r["executionId"] == records[0]["turnId"] for r in records))
                self.assertEqual(records[1]["marker"], launch["assistant_marker"])
                self.assertEqual(records[1]["operationType"], "Say")
                self.assertEqual(records[2]["stopReason"], "end_turn")
                self.assertEqual(records[3]["credits"], launch["usage_summary"]["credits"])
                self.assertEqual(records[3]["status"], "success")
        self.assertNotIn("@", json.dumps(MATRIX))

    def test_ergo_model_evidence_records_3_8_1_no_effort_success_and_five_rung_fail_open(self):
        self.assertEqual(ERGO_EVIDENCE["cli_version"], "kiro-cli 3.8.1")
        self.assertEqual(ERGO_EVIDENCE["kas_version"], "0.66.145")
        self.assertEqual(ERGO_EVIDENCE["account_identifiers"], [])
        blob = json.dumps(ERGO_EVIDENCE)
        self.assertNotIn("@", blob)
        def check_keys(value):
            if isinstance(value, dict):
                self.assertFalse(set(value) & {"email", "account", "user", "username", "login", "displayName", "arn"})
                for item in value.values():
                    check_keys(item)
            elif isinstance(value, list):
                for item in value:
                    check_keys(item)
        check_keys(ERGO_EVIDENCE)

        catalogue = ERGO_EVIDENCE["catalogue"]
        self.assertEqual(catalogue["default_model"], "auto")
        self.assertFalse(catalogue["auto_admitted"])
        by_id = {row["model_id"]: row for row in catalogue["qualified_models"]}
        self.assertEqual(set(by_id), {"amazon-ergo", "claude-sonnet-5.5", "claude-opus-5.5"})
        self.assertFalse(by_id["amazon-ergo"]["effort_supported"])
        self.assertEqual(by_id["amazon-ergo"]["effort_levels"], [])
        self.assertEqual(
            by_id["claude-sonnet-5.5"]["effort_levels"],
            ["low", "medium", "high", "xhigh", "max"],
        )
        self.assertEqual(
            by_id["claude-opus-5.5"]["effort_levels"],
            ["low", "medium", "high", "xhigh", "max"],
        )

        rejections = ERGO_EVIDENCE["ergo_effort_rejections"]
        self.assertEqual([row["requested_effort"] for row in rejections],
                         ["low", "medium", "high", "xhigh", "max"])
        for row in rejections:
            self.assertTrue(row["cli_fail_open"])
            self.assertIsNone(row["session_effort_level"])
            self.assertIn("offers no effort levels", row["stderr"])
            self.assertIn(row["requested_effort"], row["stderr"])

        inference = ERGO_EVIDENCE["ergo_no_effort_inference"]
        self.assertEqual(inference["model_id"], "amazon-ergo")
        self.assertEqual(inference["assistant_marker"], "KIRO_ERGO_OK")
        self.assertEqual(inference["stop_reason"], "end_turn")
        self.assertIsNone(inference["session_effort_level"])
        self.assertEqual(inference["usage_summary"]["status"], "success")
        self.assertEqual(inference["usage_summary"]["credits"], 0.15771260364842454)
        self.assertTrue(inference["usage_summary"]["matches_turn"])

        policy = ERGO_EVIDENCE["spawn_policy"]
        self.assertEqual(policy["auto"], "refuse")
        self.assertEqual(policy["amazon-ergo_with_effort"], "refuse")
        self.assertEqual(policy["unsupported_combination"], "refuse_do_not_lower")


if __name__ == "__main__":
    unittest.main()
