# Boss worker guidance (spinyfin/mono)

This file is injected into Boss-dispatched coding workers. It holds rules
that name Boss (`boss attach`, capture env vars, `$BOSS_BIN`) and therefore
must not sit in `AGENTS.md` / `CLAUDE.md`, which a worker started outside
Boss also reads. See
[repo-boss-guidance.md](tools/boss/docs/repo-boss-guidance.md).

**Screenshots belong in `boss attach` only. Do not try to show images in
the PR description at all. Never commit image files to the branch.**

## Screenshots for visual changes

For visual changes, screenshots are the primary review artifact: a
visual PR without them is not ready for review. Every PR that changes
what the Boss macOS app shows (layout, text, cards, popovers, panes, or
settings) must attach before/after screenshots with `boss attach`.

Do not commit screenshots to embed them, and do not upload them anywhere
to get a URL (GitHub issue or comment uploads, gists, release assets,
image hosts, other branches). The repo owner reviews screenshots from
the kanban, not from GitHub. The PR body only mentions that screenshots
were attached, with their captions and how they were produced. If you
want a picture in the PR, stop: attach it instead.

Screenshots do not have to come from the full app. Any faithful
rendering of the real UI code is acceptable: a small harness or preview
that renders the changed component or view in isolation with
representative data, a snapshot-test image, or the quiet isolated app
capture below. Mock-ups and hand-drawn images are not acceptable. The
PR body must list each screenshot's caption and say how it was
produced. Cover every visual state touched, including single/multiple
items, empty, and error states where applicable, with a before and an
after for each. If a state genuinely cannot be captured, name it and
explain why in the PR body.

To screenshot the real Boss UI quietly, launch an isolated capture
instance (both env vars required):

```sh
BOSS_SOCKET_PATH=/tmp/boss-shot-$(uuidgen).sock BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- --capture-to /tmp/shot.png
```

The instance renders itself in-process via `cacheDisplay` and exits;
it never shows a window, never takes focus, and needs no
screen-recording permission. Read the PNG back and state in the PR
what you verified and what you could not.

Deliver screenshots with `"$BOSS_BIN" attach /tmp/shot.png --caption "<what it shows>"`,
one before and one after for each state; see the [attachment design](tools/boss/docs/designs/worker-screenshot-evidence-attachments.md).
The repo owner reviews them from the kanban through the attachments.
**Never commit image files to the branch** — not under `docs/screenshots`,
not anywhere else. The PR body lists each screenshot's caption and how it
was produced, and must never contain localhost or gallery URLs.
