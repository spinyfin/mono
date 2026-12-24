# Boss macOS app — worker guidance

Rules specific to `tools/boss/app-macos`. The repo-root `AGENTS.md` still applies.

## Screenshots: use the component harness by default

Default to the headless component-capture harness (`//tools/boss/app-macos:component_capture`)
for UI screenshots. It renders real SwiftUI views with fixture data inside
real, never-presented `NSWindow`s — without building `Boss.app` or its
bundled Rust binaries, without launching the app, and without triggering
macOS Gatekeeper ("Verifying 'Boss'…").

- Put every state touched into one JSON batch plan (omitting `appearance`
  renders both `light` and `dark` automatically) and run the harness once
  per build:

  ```sh
  bazel run //tools/boss/app-macos:component_capture -- --plan /tmp/capture-plan.json
  ```

- Add `--attach --caption-prefix "<prefix>"` to attach every PNG with
  `boss attach` and print the PR-body caption block. Do not open each PNG
  unless you are checking a specific visual detail.

- Run `bazel run //tools/boss/app-macos:component_capture -- --list` to see
  registered scenes. To add a scene for a component you are changing, add a
  file under `Sources/ComponentCapture/` and register it in
  `ComponentCaptureRegistry.scenes`. See the worked example in
  [Sources/ComponentCapture/WorkHistoryComponentScene.swift](Sources/ComponentCapture/WorkHistoryComponentScene.swift)
  (converted from PR #5052) and `README.md` for plan fields and single-shot
  flags.
- **Full isolated-app capture is the exception.** Use
  `//tools/boss/app-macos:Boss -- --capture-plan ...` only when the change
  concerns app-level layout, window chrome, navigation between screens, or
  behaviour that cannot be rendered in isolation, and explain why in the PR
  body.
- When full-app capture is required, every `bazel run //tools/boss/app-macos:Boss -- --capture-…`
  unzips a fresh ad-hoc-signed copy of `Boss.app`, showing a Gatekeeper
  verification window per launch. Gather every state, light/dark
  appearance, window size, and fixture input into one JSON plan and launch
  the app **once per build**:

  ```sh
  BOSS_SOCKET_PATH=/tmp/boss-shot-$(uuidgen).sock BOSS_ENGINE_AUTOSTART=0 \
    bazel run //tools/boss/app-macos:Boss -- --capture-plan /tmp/captures.json
  ```

- Single-capture flags (`--capture-to`, `--capture-reveal-state`,
  `--capture-appearance`, …) remain for a one-off image and run as a
  one-entry plan. Do not loop them for variants.
- Never leave a capture run running. Both `component_capture` (120s default)
  and full-app capture (300s default) enforce an overall watchdog and exit
  non-zero if a run hangs.

Full-app plan entries support `output`, `revealState`, `appearance`, `size`,
`after`, `briefMarkdown`, `cardJson`, `reviewFooter`, `attachmentImage`,
`mergeStatusFile`, and `arguments` for the long tail of fixture flags. See
`README.md` for complete examples of both harnesses.

## No modals for non-actionable status or errors

**Never use a modal dialog for a non-actionable status or error message in the Boss macOS app** (one the user can do nothing about: engine busy/locked/retry errors, a reveal that failed, a doc pointer that is broken, a background save that hiccuped). Modals steal keyboard focus mid-typing, block every other control, and re-pop for each repeat of a message that arrives unprompted. Use inline, banner, or notification surfaces that don't steal focus, or just log it.

**Modal confirmations and decisions about an action the user just took are fine** — "Merge while revisions are open?", "Dispatch is paused — Start anyway?", the quit confirmation, destructive-action `confirmationDialog`s, and sheets that collect input the user asked to give. Leave those as they are.

Surfaces to use, in order of preference:

- **Inline, next to what failed** — a caption/`Label` beside the control (`IdeasView`'s send-failure note, `WorkDispatchFailureBanner` on a card, `mergeErrorNoticesByTaskID` in the review-guide header). Prefer this whenever the failure belongs to one control or one card.
- **Chrome banner** — set `ChatViewModel.workErrorMessage` for a failure with no narrower home; `ContentView.chromeBanners` renders it as the dismissable `WorkNoticeBanner` in the titlebar accessory slot next to the connection/health banners. A newer message replaces the text in place. Every value is also written to the unified log (`dev.spinyfin.bossmacapp` / `work-notice`).
- **Notifications** — the existing `ReviewNotificationCenter` surface, for events worth a persistent record.
- **Log only** — for a condition the user can neither act on nor benefit from seeing (transport retries already go through `appendSystemMessage`).

Enforcement: `ReportOnlyAlertScanTests` (via `Tests/BossTests/scan_for_report_only_alerts.sh`, run as a Bazel build action over `Sources/`) fails on any SwiftUI `.alert(isPresented:)` or `NSAlert` with fewer than two buttons, and on any `.alert` bound to `workErrorMessage`. A one-button alert is a report, not a decision. The scan does not live in `checkleft`: its line-scoped `text/forbidden-pattern` check cannot see an alert's action block, and an alert's title does not reliably say whether it is a decision, so a regex lint would flag confirmations or miss reports. Do not work around the scan by adding a second throwaway button to a report; move the message to one of the surfaces above.

## Friendly local dates and times

**Every user-visible date and time in the Boss macOS app must be friendly and in the user's local time zone — never UTC, raw ISO-8601, epoch seconds, or showing the current year.**

Format rules:

- **Today** — time only (`"7:16 PM"`, or `"Today 7:16 PM"` where surrounding context needs the day label).
- **Yesterday / Tomorrow** — `"Yesterday 7:16 PM"` / `"Tomorrow 2 PM"`.
- **Within ±6 days** — weekday and local time (`"Thursday 2 PM"`, `"Friday 4:04 PM"`).
- **Beyond ±6 days (same year)** — short date and local time without the year (`"Dec 28, 2 PM"`).
- **Different year** — include the year only when it differs from the current year (`"Jan 2, 2027, 2 PM"`).
- **Date-only** — short month and day without the current year (`"Dec 28"`), adding the year only when it differs (`"Jan 2, 2027"`).
- **Recency and countdowns** — relative phrasing (`"just now"`, `"4 min ago"`, `"2h ago"`, `"in 3 hours"`).
- **Hover detail** — attach `.help(...)` with the exact local timestamp including seconds and UTC offset (`"Dec 17, 2026 at 2:05:37 PM GMT-06:00"`) so precision is always one hover away without cluttering the UI.

**`FriendlyDate` (`tools/boss/friendly-date/Sources/FriendlyDate.swift`, shared with the iOS app) is the sole UI date/time formatter.** Do not write ad-hoc `DateFormatter` / `ISO8601DateFormatter` instances or slice ISO-8601 strings in views; route every user-visible timestamp through `FriendlyDate` and extend it if a new display shape is needed.

**The engine never formats a time for a person** — it does not know the viewer's locale or zone. **New engine display text must carry structured timestamps** (epoch seconds or RFC 3339 fields), and the app composes the line and formats the instant; `AiReviewBadge.last_review` is an example. Writing an instant inside prose is only for free-form text (errors, provider messages, condition evidence) and persisted text (attention bodies, recorded-answer blocks): write it as RFC 3339 with a zone (`boss_engine_utils::iso8601::format_epoch_iso8601`) and render the prose with `EngineText` or `FriendlyDateProse.engine`, which localize the instants and supply the hover text. Instants inside backticks or code fences are left verbatim.

Diagnostic timelines (engine log, activity log, UI stalls) use `FriendlyDate.logTime`, which keeps milliseconds.

Enforcement: the `boss/friendly-local-dates-app` and `boss/friendly-local-dates-engine` checks in `tools/boss/CHECKS.yaml` fail on changed lines that build an ad-hoc date formatter, use a SwiftUI date style, interpolate a raw timestamp, or bake a UTC clock time into engine text. A new surface that shows engine prose must use `EngineText`; the regex cannot check that.
