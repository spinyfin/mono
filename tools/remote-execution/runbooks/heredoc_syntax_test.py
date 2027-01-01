"""The Python the N12 steps pipe to a host must at least parse."""

import re
import unittest
from pathlib import Path

import runbook_snippets


class HeredocSyntaxTest(unittest.TestCase):
    def test_worker_data_move_heredocs_compile(self):
        text = Path(__file__).with_name("ci-worker-runbook.md").read_text()
        section = re.search(r"^### N12\..*?(?=^##)", text, re.MULTILINE | re.DOTALL)
        self.assertIsNotNone(section)
        snippets = runbook_snippets.python_heredocs([section.group(0)])
        self.assertTrue(snippets)
        for snippet in snippets:
            with self.subTest(snippet=snippet.splitlines()[0]):
                compile(snippet, "<runbook heredoc>", "exec")


if __name__ == "__main__":
    unittest.main()
