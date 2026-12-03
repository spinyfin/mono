"""Check the published native/terminal correlations, without live credentials."""

from datetime import datetime
import json
from pathlib import Path
import sys
import unittest


EVIDENCE = [json.loads(line) for line in Path(sys.argv.pop(1)).read_text().splitlines()]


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


if __name__ == "__main__":
    unittest.main()
