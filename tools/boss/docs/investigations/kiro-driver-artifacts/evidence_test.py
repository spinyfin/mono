"""Check the published native/terminal correlations, without live credentials."""

from datetime import datetime
import json
from pathlib import Path
import sys
import unittest


EVIDENCE = [json.loads(line) for line in Path(sys.argv[1]).read_text().splitlines()]
LAUNCHER_EVIDENCE = [json.loads(line) for line in Path(sys.argv[2]).read_text().splitlines()]
del sys.argv[1:3]


def launcher_row(case):
    matches = [r for r in LAUNCHER_EVIDENCE if r.get("case") == case]
    if len(matches) != 1:
        raise AssertionError(f"expected 1 row for {case!r}, got {len(matches)}")
    return matches[0]


def rows(case, source, **fields):
    return [r for r in EVIDENCE if r["case"] == case and r["source"] == source
            and all(r.get(k) == v for k, v in fields.items())]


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


if __name__ == "__main__":
    unittest.main()
