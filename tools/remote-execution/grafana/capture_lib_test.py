import contextlib
import io
import os
import signal
import tempfile
import unittest

import capture_browser
import capture_plan


def panel(number, title, y=0, height=8, **extra):
    return {"id": number, "title": title, "gridPos": {"x": 0, "y": y, "w": 12, "h": height}, **extra}


DASHBOARD = {
    "panels": [
        panel(1, "Queue", height=1, type="row"),
        panel(2, "Queue time", y=1),
        panel(3, "Queue depth", y=9),
        panel(4, "Cache", y=17, height=1, type="row", collapsed=True, panels=[panel(5, "Hit rate", y=18)]),
    ]
}


class SelectionTest(unittest.TestCase):
    def ids(self, *wanted):
        return [p["id"] for p in capture_plan.select_panels(DASHBOARD, wanted)]

    def test_a_row_stands_for_its_panels(self):
        self.assertEqual(self.ids("Queue"), [2, 3])
        self.assertEqual(self.ids("cache"), [5])

    def test_ids_exact_titles_and_unique_parts_select_one_panel(self):
        self.assertEqual(self.ids("3", "queue time", "hit"), [3, 2, 5])

    def test_ambiguous_and_unknown_names_list_the_panels(self):
        for name, count in (("que", 3), ("nothing", 0)):
            with self.assertRaises(SystemExit) as raised:
                self.ids(name)
            self.assertIn(f"matches {count} panels", str(raised.exception))
            self.assertIn("Hit rate", str(raised.exception))


class SummaryTest(unittest.TestCase):
    def test_classifies_errors_and_empty_panels(self):
        data = {"results": {"A": {"frames": [{"data": {"values": [[1], [2]]}}]}}}
        nothing = {"results": {"A": {"frames": []}}}
        broken = {"results": {"A": {"error": "parse error"}}}
        errors, empty = capture_plan.summarize_queries(
            [("1", data), ("2", nothing), ("3", broken), ("4", {"message": "bad gateway"}), ("1", nothing)]
        )
        self.assertEqual(errors, {3: {"parse error"}, 4: {"bad gateway"}})
        self.assertEqual(empty, [2])


class ArgumentTest(unittest.TestCase):
    def rejected(self, *argv):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            capture_plan.parse_args(["--dashboard", "d", *argv])

    def test_range_must_be_a_duration_the_fixtures_cover(self):
        for value in ("6x", "", "0h", "6h junk", "20y"):
            self.rejected("--range", value)
        self.assertEqual(capture_plan.parse_args(["--dashboard", "d", "--range", "72h"]).range, "72h")
        self.assertEqual(capture_plan.parse_args(["--dashboard", "d", "--range", "1y"]).range, "1y")

    def test_caption_needs_attach(self):
        self.rejected("--caption", "After")
        self.assertEqual(capture_plan.parse_args(["--dashboard", "d", "--attach", "--caption", "After"]).caption, "After")


class FakeBrowser(capture_browser.Browser):
    """A settled page whose panels end at `bottom(viewport height)`."""

    def __init__(self, bottom):
        self.bottom, self.heights = bottom, []
        self.session, self._events = None, []

    def call(self, method, params=None, session=None, timeout=60):
        if method == "Emulation.setDeviceMetricsOverride":
            self.heights.append(params["height"])
        return {"data": ""}

    def evaluate(self, expression):
        return 0 if expression == capture_browser.LOADING_BARS else self.bottom(self.heights[-1])

    def _pump(self, timeout):
        pass


class FitTest(unittest.TestCase):
    def heights(self, bottom, **options):
        browser = FakeBrowser(bottom)
        with tempfile.TemporaryDirectory() as directory:
            browser.capture("url", 1600, 1000, os.path.join(directory, "shot.png"), **options)
        return browser.heights

    def test_viewport_grows_to_hold_repeated_panels(self):
        margin = capture_browser.BOTTOM_MARGIN
        self.assertEqual(self.heights(lambda height: 1600, fit=True), [1000, 1600 + margin])

    def test_single_panels_and_short_dashboards_keep_their_height(self):
        self.assertEqual(self.heights(lambda height: 1600), [1000])
        self.assertEqual(self.heights(lambda height: 500, fit=True), [1000])

    def test_height_is_capped(self):
        self.assertEqual(self.heights(lambda height: height + 10000, fit=True)[-1], capture_browser.MAX_HEIGHT)


class SignalTest(unittest.TestCase):
    def test_termination_unwinds_and_restores_the_handlers(self):
        before = signal.getsignal(signal.SIGTERM)
        cleaned = []
        with self.assertRaises(SystemExit):
            with capture_plan.exit_on_signals():
                try:
                    os.kill(os.getpid(), signal.SIGTERM)
                finally:
                    os.kill(os.getpid(), signal.SIGTERM)  # ignored during cleanup
                    cleaned.append(True)
        self.assertEqual(cleaned, [True])
        self.assertEqual(signal.getsignal(signal.SIGTERM), before)


if __name__ == "__main__":
    unittest.main()
