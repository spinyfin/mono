"""Exercise the read-only boundary and honest accounting across WAL reuse."""

import argparse
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from sample import Sampler, positive_seconds, snapshot
from compare import failure_in_rollout


class SamplingTests(unittest.TestCase):
    def test_failure_requires_the_envelope_boss_consumes(self):
        with tempfile.TemporaryDirectory() as directory:
            home = Path(directory)
            sessions = home / "sessions"
            sessions.mkdir()
            rollout = sessions / "rollout-probe.jsonl"
            message = "codex-io-probe intentional failure"
            rollout.write_text(json.dumps({"type": "response_item", "payload": {"text": message}}) + "\n")
            self.assertFalse(failure_in_rollout(home))
            with rollout.open("a") as output:
                output.write(json.dumps({"type": "event_msg", "payload": {
                    "type": "task_complete", "error": {"message": message}
                }}) + "\n")
            self.assertTrue(failure_in_rollout(home))

    def test_never_follows_transcripts_or_database_symlinks(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            home = root / "home"
            home.mkdir()
            transcripts = root / "transcripts"
            transcripts.mkdir()
            transcript = transcripts / "rollout.jsonl"
            transcript.write_text("unchanged")
            (home / "sessions").symlink_to(transcripts, target_is_directory=True)
            (home / "logs_2.sqlite").symlink_to(transcript)
            (home / "thread-writer-locks").symlink_to(transcripts, target_is_directory=True)
            (home / "state_5.sqlite-wal").write_bytes(b"data")
            self.assertEqual(list(snapshot(home)), ["state_5.sqlite-wal"])
            self.assertEqual(transcript.read_text(), "unchanged")

    def test_counts_rewrites_growth_truncation_and_recreation_separately(self):
        name = "logs_2.sqlite-wal"
        snapshots = [
            {name: (1, 100, 1)},
            {name: (1, 150, 2)},  # 50 bytes appended
            {name: (1, 150, 3)},  # rewrite, no measurable growth
            {name: (1, 0, 4)},  # checkpoint truncation is not negative writes
            {},  # disappearance must not crash the sample
            {name: (2, 80, 5)},  # new inode
        ]
        with patch("sample.snapshot", side_effect=snapshots):
            sampler = Sampler(Path("/unused"))
            for _ in range(5):
                sampler.tick()
        row = sampler.report()["files"][name]
        self.assertEqual(row["observed_changes"], 4)
        self.assertEqual(row["positive_size_delta_bytes"], 130)
        self.assertEqual(row["creations_or_replacements"], 1)

    def test_rejects_nonfinite_or_nonpositive_sampling_intervals(self):
        for value in ["nan", "inf", "-inf", "0", "-1"]:
            with self.subTest(value=value), self.assertRaises(argparse.ArgumentTypeError):
                positive_seconds(value)
        self.assertEqual(positive_seconds("0.05"), 0.05)


if __name__ == "__main__":
    unittest.main()
