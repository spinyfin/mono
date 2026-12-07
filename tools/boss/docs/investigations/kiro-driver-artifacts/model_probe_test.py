"""Fixture checks for fail-closed observations and native turn joins."""

import copy
import json
from pathlib import Path
import tempfile
import unittest

from model_probe import correlated_turn, fresh_directory, kas_version, observe_session, qualified_catalogue


class ModelProbeTest(unittest.TestCase):
    def test_kas_pair_must_be_observed_in_this_launch(self):
        with tempfile.TemporaryDirectory() as root:
            home = Path(root) / "kiro-home"
            log = home / "logs/day/kiro.log"
            log.parent.mkdir(parents=True)
            for text in ("", "KiroCLI/3.8.1 KAS/0.66.146", "KiroCLI/3.8.2 KAS/0.66.145"):
                log.write_text(text)
                with self.assertRaises(RuntimeError):
                    kas_version(home)
            log.write_text("KiroCLI/3.8.1 KAS/0.66.145\n")
            self.assertEqual(kas_version(home), "0.66.145")
            with self.assertRaises(RuntimeError):
                kas_version(home, {log: log.stat().st_size})
            with log.open("a") as out:
                out.write("KiroCLI/3.8.1 KAS/0.66.144\n")
            with self.assertRaises(RuntimeError):
                kas_version(home)

    def test_catalogue_never_invents_default_or_ids(self):
        rows = [{"model_id": m} for m in ("amazon-ergo", "claude-sonnet-5.5", "claude-opus-5.5")]
        self.assertEqual(qualified_catalogue({"models": rows, "default_model": "auto"})["default_model"], "auto")
        for raw in ({"models": rows}, {"models": rows, "default_model": "amazon-ergo"},
                    {"models": rows[:-1], "default_model": "auto"},
                    {"models": rows + rows[:1], "default_model": "auto"}):
            with self.assertRaises(RuntimeError):
                qualified_catalogue(raw)

    def turn(self):
        rows = [{"type": kind, "turnId": "turn-one", "executionId": "turn-one"}
                for kind in ("turn_start", "assistant", "turn_end", "usage_summary")]
        rows[1]["operationType"] = "Say"
        rows[1]["content"] = [{"type": "text", "text": "FIXTURE_OK"}]
        rows[2]["stopReason"] = "end_turn"
        rows[3].update(status="success", promptTurnSummaries=[{"unit": "credit", "usage": 0.1}])
        return rows

    def test_credit_join_rejects_missing_duplicate_and_cross_turn_records(self):
        rows = self.turn()
        self.assertTrue(correlated_turn(rows, "FIXTURE_OK")["usage_summary"]["matches_turn"])
        streamed = [rows[0], {**rows[1], "operationType": "Reasoning"}, *rows[1:]]
        self.assertTrue(correlated_turn(streamed, "FIXTURE_OK")["usage_summary"]["matches_turn"])
        for index in range(4):
            for mode in ("missing", "duplicate", "other-turn", "other-execution"):
                changed = copy.deepcopy(rows)
                if mode == "missing":
                    del changed[index]
                elif mode == "duplicate":
                    changed.append(changed[index])
                elif mode == "other-turn":
                    changed[index]["turnId"] = "turn-two"
                else:
                    changed[index]["executionId"] = "turn-two"
                with self.subTest(index=index, mode=mode), self.assertRaises(RuntimeError):
                    correlated_turn(changed, "FIXTURE_OK")
        with self.assertRaises(RuntimeError):
            correlated_turn([rows[1], rows[0], *rows[2:]], "FIXTURE_OK")

    def test_fresh_directory_and_session_fields_fail_closed(self):
        with tempfile.TemporaryDirectory() as root:
            case = Path(root) / "case"
            fresh_directory(case)
            session = case / "session.json"
            for doc in ({}, {"modelId": "wrong", "effortLevel": None}, {"modelId": "amazon-ergo", "effortLevel": "high"}):
                session.write_text(json.dumps(doc))
                with self.assertRaises(RuntimeError):
                    observe_session(session, "amazon-ergo", None)
            session.write_text(json.dumps({"modelId": "amazon-ergo", "effortLevel": None, "schemaVersion": "1.0.0"}))
            self.assertEqual(observe_session(session, "amazon-ergo", None)["model_id"], "amazon-ergo")
            with self.assertRaises(RuntimeError):
                fresh_directory(case)


if __name__ == "__main__":
    unittest.main()
