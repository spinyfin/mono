"""Tests for the CI runbook server: parser, applies-to-host rule, state store,
renderer, and the HTTP API."""

import http.client
import json
import os
import tempfile
import threading
import unittest
from pathlib import Path

import serve

FRONT = """---
title: Test runbook
classes:
  mac-studio: { os: mac, notes: "big" }
  nuc: { os: linux }
hosts:
  gravitas: { class: mac-studio }
  diziet: { class: nuc, status: onboarding, notes: "a, b" }
  zoologist:
    { class: nuc }
---
"""

BODY = """
# Title

Intro with `code`, **bold**, *em* and [a link](https://example.com).

## A. First

- [ ] Everywhere {#a1 who=claude}
- [ ] Mac only {#a2 who=at-mac hosts=mac}
  Details for `<host>`.

  ```sh
  ssh <host>
  - [ ] not a step {#zz who=claude}
  ```
- [ ] One host {#a3 who=laptop hosts=diziet}

## B. Linux only

### Sub

- [ ] By class {#b1 who=browser hosts=nuc}
- [ ] By name or os {#b2 who=claude hosts=gravitas,linux}

## C. Prose

| Host | Value |
| --- | --- |
| `diziet` | a \\| b |

1. one
2. two
"""

TEXT = FRONT + BODY


def host(rb, name):
    return rb.hosts[name]


class FrontMatterTest(unittest.TestCase):
    def test_classes_and_hosts(self):
        rb = serve.parse_runbook(TEXT)
        self.assertEqual(rb.title, "Test runbook")
        self.assertEqual(set(rb.classes), {"mac-studio", "nuc"})
        self.assertEqual(rb.classes["mac-studio"]["notes"], "big")
        self.assertEqual(
            rb.hosts["diziet"],
            serve.Host("diziet", "nuc", "linux", "onboarding", "a, b"),
        )
        self.assertEqual(rb.hosts["zoologist"].os, "linux")  # flow map on the next line
        self.assertEqual(rb.hosts["gravitas"].os, "mac")

    def test_comments_and_trailing_commas(self):
        front = serve.parse_front_matter(
            ["# a comment", "classes:", '  c: { os: mac, notes: "x # y", }  # trailing', "hosts:", "  h: { class: c }"]
        )
        self.assertEqual(front["classes"]["c"]["notes"], "x # y")

    def test_multiline_flow_mapping(self):
        front = serve.parse_front_matter(["a: { x: 1,", "  y: 2 }"])
        self.assertEqual(front["a"], {"x": "1", "y": "2"})

    def test_unknown_class_is_an_error(self):
        text = "---\nclasses:\n  c: { os: mac }\nhosts:\n  h: { class: nope }\n---\n"
        with self.assertRaisesRegex(serve.RunbookError, "unknown class"):
            serve.parse_runbook(text)

    def test_missing_front_matter(self):
        with self.assertRaisesRegex(serve.RunbookError, "front matter"):
            serve.parse_runbook("# no front matter\n")
        with self.assertRaisesRegex(serve.RunbookError, "not closed"):
            serve.parse_runbook("---\nhosts: {}\n")


class StepParsingTest(unittest.TestCase):
    def setUp(self):
        self.rb = serve.parse_runbook(TEXT)

    def test_steps_in_order_with_attributes(self):
        self.assertEqual([s.id for s in self.rb.steps], ["a1", "a2", "a3", "b1", "b2"])
        a2 = self.rb.step("a2")
        self.assertEqual((a2.title, a2.who, a2.hosts), ("Mac only", "at-mac", ("mac",)))
        self.assertEqual(self.rb.step("b2").hosts, ("gravitas", "linux"))
        self.assertEqual(self.rb.step("a1").hosts, ())

    def test_sections(self):
        self.assertEqual(self.rb.step("a1").section, "A. First")
        self.assertEqual(self.rb.step("b1").section, "B. Linux only")

    def test_example_step_inside_a_fence_is_not_a_step(self):
        self.assertIsNone(self.rb.step("zz"))
        body = self.rb.step("a2").body
        self.assertTrue(any(isinstance(b, serve.Code) and "not a step" in b.text for b in body))

    def test_step_body_is_dedented_paragraphs_and_code(self):
        body = self.rb.step("a2").body
        self.assertIsInstance(body[0], serve.Para)
        self.assertEqual(body[0].text, "Details for `<host>`.")
        self.assertEqual(body[1].info, "sh")
        self.assertTrue(body[1].text.startswith("ssh <host>"))

    def test_duplicate_ids_are_rejected(self):
        text = FRONT + "- [ ] One {#x1 who=claude}\n- [ ] Two {#x1 who=claude}\n"
        with self.assertRaisesRegex(serve.RunbookError, "duplicate step id 'x1'"):
            serve.parse_runbook(text)

    def test_plain_task_items_without_ids_are_ordinary_lists(self):
        rb = serve.parse_runbook(FRONT + "- [ ] just a note\n")
        self.assertEqual(rb.steps, [])

    def test_revision_changes_with_content(self):
        other = serve.parse_runbook(TEXT + "\nmore\n")
        self.assertNotEqual(self.rb.rev, other.rev)
        self.assertEqual(self.rb.rev, serve.parse_runbook(TEXT).rev)


class AppliesToHostTest(unittest.TestCase):
    def setUp(self):
        self.rb = serve.parse_runbook(TEXT)

    def applies(self, step_id, name):
        return serve.applies_to_host(self.rb.step(step_id).hosts, host(self.rb, name))

    def test_omitted_means_all_hosts(self):
        self.assertTrue(self.applies("a1", "gravitas"))
        self.assertTrue(self.applies("a1", "diziet"))

    def test_os_token(self):
        self.assertTrue(self.applies("a2", "gravitas"))
        self.assertFalse(self.applies("a2", "diziet"))

    def test_host_name_token(self):
        self.assertTrue(self.applies("a3", "diziet"))
        self.assertFalse(self.applies("a3", "zoologist"))
        self.assertFalse(self.applies("a3", "gravitas"))

    def test_class_token(self):
        self.assertTrue(self.applies("b1", "diziet"))
        self.assertTrue(self.applies("b1", "zoologist"))
        self.assertFalse(self.applies("b1", "gravitas"))

    def test_any_token_may_match(self):
        self.assertTrue(self.applies("b2", "gravitas"))  # by name
        self.assertTrue(self.applies("b2", "diziet"))  # by os
        self.assertFalse(serve.applies_to_host(("mac-studio",), host(self.rb, "diziet")))

    def test_steps_for(self):
        self.assertEqual([s.id for s in self.rb.steps_for(host(self.rb, "gravitas"))], ["a1", "a2", "b2"])
        self.assertEqual([s.id for s in self.rb.steps_for(host(self.rb, "zoologist"))], ["a1", "b1", "b2"])


class StateStoreTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.now = ["2026-01-01T00:00:00Z"]
        self.store = serve.StateStore(Path(self.tmp.name) / "state", clock=lambda: self.now[0])

    def test_empty_by_default(self):
        self.assertEqual(self.store.load("diziet"), {})

    def test_tick_records_who_and_when(self):
        entry = self.store.tick("diziet", "a1", "agent")
        self.assertEqual(entry, {"by": "agent", "at": "2026-01-01T00:00:00Z"})
        self.assertEqual(self.store.load("diziet"), {"a1": entry})
        data = json.loads((Path(self.tmp.name) / "state" / "diziet.json").read_text())
        self.assertEqual(data, {"host": "diziet", "steps": {"a1": entry}})

    def test_retick_keeps_the_original_record(self):
        self.store.tick("diziet", "a1", "agent")
        self.now[0] = "2026-02-02T00:00:00Z"
        again = self.store.tick("diziet", "a1", "human")
        self.assertEqual(again, {"by": "agent", "at": "2026-01-01T00:00:00Z"})

    def test_untick(self):
        self.store.tick("diziet", "a1")
        self.assertTrue(self.store.untick("diziet", "a1"))
        self.assertEqual(self.store.load("diziet"), {})
        self.assertFalse(self.store.untick("diziet", "a1"))
        self.assertFalse(self.store.untick("gravitas", "a1"))

    def test_hosts_are_independent(self):
        self.store.tick("diziet", "a1")
        self.assertEqual(self.store.load("gravitas"), {})

    def test_corrupt_file_is_a_clear_error(self):
        path = self.store.path_for("diziet")
        path.parent.mkdir(parents=True)
        path.write_text("{not json")
        with self.assertRaisesRegex(serve.StateError, "not valid JSON"):
            self.store.load("diziet")
        path.write_text('{"host": "diziet"}')
        with self.assertRaisesRegex(serve.StateError, "no 'steps'"):
            self.store.load("diziet")

    def test_rejects_path_traversal_host_names(self):
        for bad in ("../x", "a/b", ".hidden", ""):
            with self.assertRaises(ValueError):
                self.store.path_for(bad)

    def test_default_dir_respects_xdg_state_home(self):
        old = os.environ.get("XDG_STATE_HOME")
        self.addCleanup(lambda: os.environ.__setitem__("XDG_STATE_HOME", old) if old is not None else os.environ.pop("XDG_STATE_HOME", None))
        os.environ["XDG_STATE_HOME"] = "/somewhere/state"
        self.assertEqual(serve.default_state_dir(), Path("/somewhere/state/ci-runbook"))
        os.environ.pop("XDG_STATE_HOME")
        self.assertEqual(serve.default_state_dir(), Path.home() / ".local" / "state" / "ci-runbook")

    def test_stale_ids_are_ignored_not_deleted(self):
        rb = serve.parse_runbook(TEXT)
        self.store.tick("diziet", "a1", "agent")
        self.store.tick("diziet", "retired-step", "human")
        view = serve.state_view(rb, host(rb, "diziet"), self.store.load("diziet"))
        self.assertEqual(view["done"], 1)
        self.assertNotIn("retired-step", [s["id"] for s in view["steps"]])
        self.assertIn("retired-step", self.store.load("diziet"))
        # Ticking something else keeps the stale record.
        self.store.tick("diziet", "a3")
        self.assertIn("retired-step", self.store.load("diziet"))

    def test_state_view_only_lists_applicable_steps(self):
        rb = serve.parse_runbook(TEXT)
        self.store.tick("diziet", "a3", "agent")
        view = serve.state_view(rb, host(rb, "diziet"), self.store.load("diziet"))
        self.assertEqual([s["id"] for s in view["steps"]], ["a1", "a3", "b1", "b2"])
        self.assertEqual((view["total"], view["done"]), (4, 1))
        a3 = [s for s in view["steps"] if s["id"] == "a3"][0]
        self.assertEqual((a3["done"], a3["by"]), (True, "agent"))
        a1 = view["steps"][0]
        self.assertEqual((a1["done"], a1["by"], a1["at"]), (False, None, None))


class RendererTest(unittest.TestCase):
    def test_inline(self):
        out = serve.render_inline("`a<b` **bold** *em* [x](https://e.com) [rel](../README.md) <script>")
        self.assertIn("<code>a&lt;b</code>", out)
        self.assertIn("<strong>bold</strong>", out)
        self.assertIn("<em>em</em>", out)
        self.assertIn('<a href="https://e.com"', out)
        self.assertNotIn("<a href=\"../README.md\"", out)
        self.assertIn("&lt;script&gt;", out)

    def test_host_placeholder_is_substituted_everywhere(self):
        rb = serve.parse_runbook(TEXT)
        page = serve.render_page(rb, host(rb, "gravitas"), {})
        self.assertIn("ssh gravitas", page)
        self.assertNotIn("ssh &lt;host&gt;", page)

    def test_page_shows_only_applicable_steps_and_hides_empty_sections(self):
        rb = serve.parse_runbook(TEXT)
        page = serve.render_page(rb, host(rb, "diziet"), {})
        self.assertIn('data-id="a1"', page)
        self.assertNotIn('data-id="a2"', page)
        self.assertIn('data-id="b1"', page)
        mac = serve.render_page(rb, host(rb, "gravitas"), {})
        self.assertIn('data-id="a2"', mac)
        self.assertNotIn('data-id="b1"', mac)
        self.assertIn('id="a-first"', mac)

    def test_section_with_only_inapplicable_steps_is_hidden(self):
        text = FRONT + "## Only linux\n\n- [ ] L {#l1 who=claude hosts=linux}\n\n## Prose\n\nhello\n"
        rb = serve.parse_runbook(text)
        page = serve.render_page(rb, host(rb, "gravitas"), {})
        self.assertNotIn("Only linux", page)
        self.assertIn("Prose", page)

    def test_tables_lists_and_code(self):
        rb = serve.parse_runbook(TEXT)
        page = serve.render_page(rb, host(rb, "diziet"), {})
        self.assertIn("<table>", page)
        self.assertIn('<tr class="me">', page)  # the selected host's row
        self.assertIn("a | b", page)  # escaped pipe
        self.assertIn("<ol><li>one</li><li>two</li></ol>", page)
        mac = serve.render_page(rb, host(rb, "gravitas"), {})
        self.assertIn('class="copy"', mac)  # the code block in step a2

    def test_ticked_step_is_marked_done(self):
        rb = serve.parse_runbook(TEXT)
        page = serve.render_page(rb, host(rb, "diziet"), {"a1": {"by": "agent", "at": "T"}})
        self.assertIn('class="step done" id="step-a1"', page)
        self.assertIn("ticked by agent at T", page)

    def test_who_tags(self):
        rb = serve.parse_runbook(TEXT)
        page = serve.render_page(rb, host(rb, "gravitas"), {})
        self.assertIn("who-at-mac", page)
        self.assertIn("who-claude", page)

    def test_markup_in_titles_and_notes_is_escaped(self):
        text = FRONT.replace("big", "<b>x</b>") + "- [ ] <img src=x> {#x1 who=claude}\n"
        rb = serve.parse_runbook(text)
        page = serve.render_page(rb, host(rb, "gravitas"), {})
        self.assertNotIn("<img src=x>", page)


class RealRunbookTest(unittest.TestCase):
    """The checked-in runbook must stay consumable by the server."""

    @classmethod
    def setUpClass(cls):
        path = Path(serve.__file__).resolve().with_name("ci-worker-runbook.md")
        cls.rb = serve.load_runbook(path)

    def test_has_hosts_and_steps(self):
        self.assertGreater(len(self.rb.hosts), 5)
        self.assertGreater(len(self.rb.steps), 50)

    def test_who_values_are_known(self):
        for step in self.rb.steps:
            self.assertIn(step.who, serve.WHO_ORDER, step.id)

    def test_hosts_tokens_resolve(self):
        known = set(self.rb.hosts) | set(self.rb.classes) | {h.os for h in self.rb.hosts.values()}
        for step in self.rb.steps:
            for token in step.hosts:
                self.assertIn(token, known, f"{step.id}: {token}")

    def test_every_host_has_steps_and_renders(self):
        for host_obj in self.rb.hosts.values():
            self.assertTrue(self.rb.steps_for(host_obj), host_obj.name)
            page = serve.render_page(self.rb, host_obj, {})
            first = self.rb.steps_for(host_obj)[0].id
            self.assertIn(f'data-id="{first}"', page)

    def test_interactive_use_section_documents_the_api(self):
        text = Path(serve.__file__).resolve().with_name("ci-worker-runbook.md").read_text()
        for needle in ("runbooks:serve", "/api/state/", "/api/tick/", "/api/untick/"):
            self.assertIn(needle, text)

    def test_section_n_is_reference_text_not_tickable_steps(self):
        self.assertEqual([s.id for s in self.rb.steps if s.section.startswith("N.")], [])
        page = serve.render_page(self.rb, self.rb.hosts["empiricist"], {})
        self.assertIn('id="n-keeping-hosts-current"', page)
        for label in ("N1.", "N2.", "N3.", "N4.", "N5.", "N6.", "N7.", "N8."):
            self.assertIn(label, page)

    def test_j14_and_n2_delegate_memory_limits_to_release_tooling(self):
        runbook = Path(serve.__file__).resolve().with_name("ci-worker-runbook.md").read_text()
        j14 = runbook[runbook.index("{#j14 "):runbook.index("{#j15 ")]
        self.assertIn("import memory_limits", j14)
        self.assertIn("memory_limits.check_live_ram", j14)
        self.assertIn("memory_limits.render_dropin", j14)
        self.assertNotIn("MEMORY_HIGH_GIB", j14)
        self.assertNotIn("MEMORY_MAX_GIB", j14)
        n2 = runbook[runbook.index("### N2."):runbook.index("### N3.")]
        self.assertNotIn("MEMORY_HIGH_GIB", n2)
        self.assertNotIn("MEMORY_MAX_GIB", n2)
        self.assertIn("Do not re-run J14", n2)

    def test_linux_page_a0_k9_k12_and_no_macos_heading(self):
        linux_host = self.rb.hosts["empiricist"]
        ids = [s.id for s in self.rb.steps_for(linux_host)]
        self.assertIn("a0", ids)
        self.assertIn("k9", ids)
        self.assertIn("k12", ids)
        self.assertNotIn("k7", ids)
        page = serve.render_page(self.rb, linux_host, {})
        self.assertNotIn('<h3 id="macos">macOS</h3>', page)
        self.assertIn("Port 45876", page)
        self.assertNotIn("As K2.", page)


class HttpApiTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.runbook = Path(self.tmp.name) / "runbook.md"
        self.runbook.write_text(TEXT)
        app = serve.App(self.runbook, serve.StateStore(Path(self.tmp.name) / "state"))
        self.server = serve.make_server(app, 0)
        self.port = self.server.server_address[1]
        thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        thread.start()
        self.addCleanup(thread.join, 5)
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)

    def request(self, method, path, body=None, headers=None):
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        try:
            payload = body if isinstance(body, (str, bytes)) or body is None else json.dumps(body)
            conn.request(method, path, body=payload, headers=headers or {})
            response = conn.getresponse()
            raw = response.read().decode("utf-8")
            return response.status, raw
        finally:
            conn.close()

    def api(self, method, path, body=None, headers=None):
        status, raw = self.request(method, path, body, headers)
        return status, json.loads(raw)

    def test_binds_loopback_only(self):
        self.assertEqual(self.server.server_address[0], "127.0.0.1")

    def test_hosts(self):
        status, data = self.api("GET", "/api/hosts")
        self.assertEqual(status, 200)
        self.assertEqual([h["name"] for h in data["hosts"]], ["gravitas", "diziet", "zoologist"])

    def test_state_tick_untick_round_trip(self):
        status, data = self.api("GET", "/api/state/diziet")
        self.assertEqual((status, data["total"], data["done"]), (200, 4, 0))

        status, data = self.api("POST", "/api/tick/diziet/a3", {"by": "agent"})
        self.assertEqual(status, 200)
        self.assertEqual((data["done"], data["by"]), (True, "agent"))

        _, data = self.api("GET", "/api/state/diziet")
        self.assertEqual(data["done"], 1)
        a3 = [s for s in data["steps"] if s["id"] == "a3"][0]
        self.assertEqual((a3["done"], a3["by"]), (True, "agent"))

        status, data = self.api("POST", "/api/untick/diziet/a3")
        self.assertEqual((status, data["done"]), (200, False))
        _, data = self.api("GET", "/api/state/diziet")
        self.assertEqual(data["done"], 0)

    def test_default_ticker_is_human(self):
        _, data = self.api("POST", "/api/tick/diziet/a1")
        self.assertEqual(data["by"], "human")

    def test_unknown_host_and_step_are_404_with_messages(self):
        status, data = self.api("GET", "/api/state/nope")
        self.assertEqual(status, 404)
        self.assertIn("unknown host 'nope'", data["error"])
        self.assertIn("diziet", data["error"])
        status, data = self.api("POST", "/api/tick/nope/a1")
        self.assertEqual(status, 404)
        status, data = self.api("POST", "/api/tick/diziet/zz9")
        self.assertEqual(status, 404)
        self.assertIn("unknown step 'zz9'", data["error"])
        status, data = self.api("POST", "/api/untick/diziet/zz9")
        self.assertEqual(status, 404)

    def test_step_that_does_not_apply_to_the_host_is_404(self):
        status, data = self.api("POST", "/api/tick/diziet/a2")
        self.assertEqual(status, 404)
        self.assertIn("does not apply to host 'diziet'", data["error"])

    def test_bad_bodies_are_400(self):
        for body in ("not json", "[1]", '{"by": ""}', '{"by": 3}', json.dumps({"by": "x" * 100})):
            status, data = self.api("POST", "/api/tick/diziet/a1", body)
            self.assertEqual(status, 400, body)
            self.assertIn("error", data)

    def test_unknown_path_is_404(self):
        status, data = self.api("GET", "/api/nothing")
        self.assertEqual(status, 404)
        status, _ = self.api("POST", "/api/tick/diziet")
        self.assertEqual(status, 404)

    def test_page(self):
        status, raw = self.request("GET", "/")
        self.assertEqual(status, 200)
        self.assertIn("choose a host", raw)
        status, raw = self.request("GET", "/?host=gravitas")
        self.assertEqual(status, 200)
        self.assertIn('data-id="a2"', raw)
        status, raw = self.request("GET", "/?host=nope")
        self.assertEqual(status, 404)

    def test_runbook_is_reread_on_each_load(self):
        self.assertNotIn("Brand new", self.request("GET", "/?host=gravitas")[1])
        self.runbook.write_text(TEXT + "\n- [ ] Brand new {#n1 who=claude}\n")
        self.assertIn("Brand new", self.request("GET", "/?host=gravitas")[1])
        _, data = self.api("GET", "/api/state/gravitas")
        self.assertIn("n1", [s["id"] for s in data["steps"]])

    def test_broken_runbook_is_a_clear_error_not_a_crash(self):
        self.runbook.write_text("# nothing\n")
        status, data = self.api("GET", "/api/state/diziet")
        self.assertEqual(status, 500)
        self.assertIn("front matter", data["error"])
        self.runbook.write_text(TEXT)
        status, _ = self.api("GET", "/api/state/diziet")
        self.assertEqual(status, 200)

    def test_foreign_host_header_and_cross_origin_posts_are_refused(self):
        status, _ = self.api("GET", "/api/hosts", headers={"Host": "evil.example"})
        self.assertEqual(status, 403)
        status, _ = self.api("POST", "/api/tick/diziet/a1", headers={"Origin": "http://evil.example"})
        self.assertEqual(status, 403)
        _, data = self.api("GET", "/api/state/diziet")
        self.assertEqual(data["done"], 0)
        same = f"http://127.0.0.1:{self.port}"
        status, _ = self.api("POST", "/api/tick/diziet/a1", headers={"Origin": same})
        self.assertEqual(status, 200)


if __name__ == "__main__":
    unittest.main()
