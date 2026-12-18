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

**Default: render components in isolation with the component harness.**
Use `//tools/boss/app-macos:component_capture` by default for UI
screenshots. It builds and runs a plain headless macOS CLI binary — no
`Boss.app` bundle, no bundled Rust binaries, no Gatekeeper prompt, and no
engine launch — while hosting each real SwiftUI view in a real,
never-presented `NSWindow` so scroll geometry and light/dark semantic
colours match the app. Mock-ups and hand-drawn images are not acceptable:
scenes must render the real UI code with representative fixture data.

Put every visual state you touched (single/multiple items, expanded,
empty, and error states where applicable) into one JSON plan and run the
harness once per build. Omitting `appearance` renders both `light` and
`dark` automatically (writing `<stem>-light.png` and `<stem>-dark.png`):

```json
{
  "timeoutSeconds": 120,
  "captures": [
    {
      "component": "work-history",
      "state": "populated",
      "output": "/tmp/work-history-populated.png",
      "size": "860x850"
    },
    {
      "component": "work-history",
      "state": "empty",
      "output": "/tmp/work-history-empty.png"
    },
    {
      "component": "work-history",
      "state": "error",
      "output": "/tmp/work-history-error.png"
    }
  ]
}
```

```sh
bazel run //tools/boss/app-macos:component_capture -- --plan /tmp/capture-plan.json --attach --caption-prefix "After"
```

`--attach` renders the plan, runs `"$BOSS_BIN" attach` for every PNG and
prints the `## Screenshots` block (captions and how they were produced) to
paste into the PR body. Do not write the captions or run `attach` by hand, and
do not open each PNG: open one only when you are checking a specific visual
detail. Run it once on the old code with `--caption-prefix "Before"` and once
on the new code with `"After"`, using different output paths. Set an entry's
`caption` field when component and state do not describe it. `--dry-run`
previews the captions and block without attaching.

To see registered scenes, run
`bazel run //tools/boss/app-macos:component_capture -- --list`. To add a
scene for a component you are changing, add a `<Feature>ComponentScene.swift`
file under `tools/boss/app-macos/Sources/ComponentCapture/` and register it
in `ComponentCaptureRegistry.scenes`. See the worked example
[WorkHistoryComponentScene.swift](tools/boss/app-macos/Sources/ComponentCapture/WorkHistoryComponentScene.swift)
(converted from PR #5052) and `tools/boss/app-macos/README.md` for full
plan options and single-shot flags.

The PR body must list each screenshot's caption and say how it was
produced (the printed block does both). Cover
every visual state touched, including single/multiple items, empty, and error
states where applicable, with a before and an after for each. If a state genuinely cannot be captured, name it and
explain why in the PR body.

### Exception: full isolated-app capture

Use full isolated-app capture (`//tools/boss/app-macos:Boss`) **only**
when the change concerns app-level layout, window chrome, navigation
between screens, or behaviour that cannot be rendered in isolation — and
**state in the PR body why full-app capture was required**.

When full-app capture is necessary, launch an isolated capture instance
(both env vars required). **Batch every image into one capture plan and
launch the app once per build — never once per screenshot.** Each
`bazel run //tools/boss/app-macos:Boss -- --capture-…` unzips a fresh
ad-hoc-signed copy of the app, which makes macOS show a "Verifying
'Boss'…" Gatekeeper window on the repo owner's screen. Three variants
used to mean three prompts in a minute.

Put all states, appearances, window sizes, fixture inputs, and output paths
in one JSON plan. Include every before/after pair whose binary is unchanged:
one launch covers all of them.

```json
{
  "timeoutSeconds": 180,
  "captures": [
    {
      "output": "/tmp/brief-light.png",
      "revealState": "revision-brief",
      "appearance": "light",
      "briefMarkdown": "/tmp/brief.md"
    },
    {
      "output": "/tmp/brief-dark.png",
      "revealState": "revision-brief",
      "appearance": "dark",
      "briefMarkdown": "/tmp/brief.md"
    },
    {
      "output": "/tmp/review-popover.png",
      "revealState": "merge-popover",
      "cardJson": "/tmp/cards.json"
    }
  ]
}
```

```sh
BOSS_SOCKET_PATH=/tmp/boss-shot-$(uuidgen).sock BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- --capture-plan /tmp/captures.json
```

The app performs the captures sequentially in-process, writes each PNG,
and exits. Every capture run is bounded by an overall timeout (300s by
default; plan `timeoutSeconds`, or `--capture-timeout <seconds>`) and exits
non-zero with a message if it hangs. Never leave a capture run running.

When only one image is needed, the original single-capture flags still
work — they run as a one-entry plan:

```sh
BOSS_SOCKET_PATH=/tmp/boss-shot-$(uuidgen).sock BOSS_ENGINE_AUTOSTART=0 \
  bazel run //tools/boss/app-macos:Boss -- --capture-to /tmp/shot.png
```

The instance renders itself in-process via `cacheDisplay` and exits;
it never shows a window, never takes focus, and needs no
screen-recording permission. Open a PNG only when checking a specific visual
detail, and state in the PR what you verified and what you could not.

Deliver full-app screenshots (the component harness's `--attach` already does
this) with `"$BOSS_BIN" attach /tmp/shot.png --caption "<what it shows>"`,
one before and one after for each state; see the [attachment design](tools/boss/docs/designs/worker-screenshot-evidence-attachments.md).
The repo owner reviews them from the kanban through the attachments.
**Never commit image files to the branch** — not under `docs/screenshots`,
not anywhere else. The PR body lists each screenshot's caption and how it
was produced, and must never contain localhost or gallery URLs.
