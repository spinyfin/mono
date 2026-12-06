# Kanban card status

Five status buttons stay in a fixed order: CI, AI review, merge, worker, revision. Missing concepts stay grey, including cards without a PR. Native macOS help gives the summary; clicking opens details and links. Titles have no portrait or activity dot. The project chip has a visible background. Revision rollups remain above the footer, with the PR link left and short id right.

Green means good. Pulsing blue means queued or running (static blue with Reduce Motion). Amber means automatic repair or attention soon. Red strictly means human action. Grey means not started, not applicable, or insufficient structured evidence. Actions share a single footer row with the PR link on the left and action icons immediately before the short id on the right. Merge status uses a branching arrow; the merge action retains its merging arrow.

| Icon / state                                                | Colour                                   | Glyph                                  | Tooltip summary                                                           |
| ----------------------------------------------------------- | ---------------------------------------- | -------------------------------------- | ------------------------------------------------------------------------- |
| CI passed                                                   | Green                                    | checkmark.circle.fill                  | All required checks passed                                                |
| CI running                                                  | Pulsing blue                             | clock                                  | Checks running                                                            |
| CI failed, repair active                                    | Amber                                    | xmark.circle.fill                      | Failed, repair in progress                                                |
| CI failed, repair stopped / budget exhausted                | Red                                      | xmark.circle.fill                      | Failed, automatic repair stopped / exhausted                              |
| CI failed, eligibility unavailable                          | Amber                                    | xmark.circle.fill                      | Failed, awaiting engine diagnosis                                         |
| CI failed on current queue head, no repair running          | Red                                      | xmark.circle.fill                      | Failed, needs attention                                                   |
| CI absent                                                   | Grey                                     | checkmark.circle                       | No run reported                                                           |
| AI clean (both clean wire states)                           | Green                                    | checkmark.shield.fill                  | Current head is clean                                                     |
| AI findings                                                 | Amber                                    | exclamationmark.shield.fill            | Findings, automatic revision flow                                         |
| AI running / queued                                         | Pulsing blue                             | brain / clock                          | Running / queued                                                          |
| AI not reviewed, stale, absent, unknown                     | Grey                                     | checkmark.shield                       | Current head not reviewed / not started                                   |
| AI failed, retries exhausted / no verdict                   | Red                                      | exclamationmark.shield.fill            | Failed without verdict, needs attention                                   |
| AI replacement pending                                      | Pulsing blue                             | clock                                  | Replacement pending                                                       |
| Revision blocked, actionable reason                         | Red                                      | arrow.triangle.2.circlepath            | Needs attention                                                           |
| Human review requests changes                               | Red, amber while revision is active      | arrow.triangle.branch                  | Reviewer requested changes                                                |
| AI not required                                             | Grey                                     | checkmark.shield                       | None scheduled                                                            |
| Merge not requested                                         | Grey                                     | arrow.triangle.branch                  | Not requested                                                             |
| Merge requested or resolving conflict                       | Pulsing blue                             | arrow.triangle.branch                  | Waiting for readiness / resolving conflicts                               |
| Merge queued                                                | Pulsing blue                             | arrow.triangle.branch + position badge | In queue, position, reported queue state                                  |
| Merge confirmed merged                                      | Green                                    | arrow.triangle.branch                  | Merged                                                                    |
| Conflict deferred                                           | Amber                                    | arrow.triangle.branch                  | Conflicts resolve when merge is requested                                 |
| Conflict needs attention                                    | Red                                      | exclamationmark.triangle.fill          | Conflict needs attention                                                  |
| Other queue rejection / merge blocker                       | Red, or blue while intent remains active | nosign                                 | Engine explanation                                                        |
| Worker active                                               | Pulsing blue                             | person.crop.circle.fill                | Name, model, activity                                                     |
| Several workers attached                                    | Pulsing blue + count badge               | person.crop.circle.fill                | Names of every attached worker                                            |
| Worker needs input, errored, hung, overdue, invalid hosting | Red, amber when recovery is reported     | person.crop.circle.fill                | Name, model, activity and recovery                                        |
| Worker absent / terminated                                  | Grey                                     | person.crop.circle                     | None running                                                              |
| Revision queued / running                                   | Pulsing blue                             | arrow.triangle.2.circlepath            | Queued or running                                                         |
| Revisions blocked, dependency or unknown reason             | Amber                                    | arrow.triangle.2.circlepath            | Engine-reported dependency (title/PR/state) or `blocked — reason unknown` |
| No revision                                                 | Grey                                     | arrow.triangle.2.circlepath            | None in flight                                                            |

CI-caused dequeue is shown on CI alone. Conflict-caused dequeue uses the conflict state, never the generic rejection glyph. A leftover deferred flag cannot override explicit failed resolution. Merge progress and ended-request text are in the popover rather than a separate card line. The merge popover shows the current or ended merge request, compared heads, automatic remerge count, queue position and readable state, enqueue timestamp, dequeue reason, conflict-cleared signal when supplied, and the card's resolved review state (sharing the AI review icon's resolution, plus GitHub branch-protection review state when reported, and falling back to `"Review state unknown"` with a diagnostic log only when neither review signal exists). The CI popover retains the automatic-fix signal. Human changes-requested review is red on merge, or amber while an automatic revision is in flight. Terminal Trunk entries never pulse as queue progress.

Blocked revisions render the engine's `in_progress_revision_status` summary, tone, detail, and clickable dependency PR links directly: actionable reasons (`human`, `review_feedback`, `merge_conflict`, `ci_failure_exhausted`, `deletion_signoff`, `worker_failed`, etc.) are red; dependency waits name the blocking dependency (including its PR link and state) in amber; genuinely missing or unrecognized reasons explicitly say `reason unknown` and emit structured diagnostics. Parent task blockers are not assumed to describe child revisions.

## Existing payload limits

The client uses structured engine state and does not infer status from prose. `last_reviewed_sha` distinguishes a stale older-head review from a head with no completed review under `not_reviewed`; `reviewBlockedCategory` supplies current-head failure and replacement diagnoses. Clean and queued/running review states take precedence over old failure diagnoses. A stale review stays grey until review starts. Finding counts exist only in formatted labels, so the popover explicitly says the count is unavailable. A timestamp for the merge request and a chronological list of earlier queue attempts are not supplied; enqueue time and the latest dequeue reason are displayed when available. Completion alone does not prove merging; only an explicit merged queue state turns green. Worker identity supplies name and model, not a separate driver. The worker popover lists every worker attached to the card — the row's own execution, in-progress revision workers, and review-batch members — with name, role, model, and running time. Clicking a row focuses that worker. `"Worker: running; identity not yet reported"` appears only when something is running and no attached worker has reported identity. A count badge on the icon appears when more than one worker is attached.

CI repair badges identify active repair and exhausted budgets. A failed/abandoned repair attempt is red while CI is still failing and no matching CI-fix revision is in progress. Only non-blocked revisions with structured CI-fix intent (engine `ci-fix:*` or explicit human-filed CI-fix revisions) whose targeted PR head and attempt match the root's current failure set `has_in_progress_ci_fix_revision` and take precedence over ended automatic repair history; unrelated revisions — including unrelated human-filed, review-feedback, and merge-conflict revisions — and revisions targeting a different head or ended/superseded attempt leave current-head queue failures and ended repairs red. `ci_transient_retrying` and `ci_fix_revision_live` diagnoses are amber; `ci_transient_exhausted` and `ci_fix_exhausted` are red. Exhausted budgets stay red even while a revision runs. Without repair evidence, a known failure is amber and awaits diagnosis, because the payload does not establish that a person must act; a same-head queue failure with no repair running is red. The engine binds GitHub queue failures to the dequeue event’s PR head and reconciles historical event replays by event identity. A superseded failure cannot override a newer green PR head; a same-head queue failure remains current until resubmission. Merge-group failures use the engine combined CI state and `target_url` build links when supplied. Ordinary PR check details contain names/conclusions without build URLs, so the checks-page link is the fallback. Live merge-group checks have no separate detailed payload.

## Capture

Use the isolated fixture, without launching the installed app:

```sh
env -u BOSS_EVENTS_SOCKET BOSS_SOCKET_PATH=/tmp/boss-card-status.sock BOSS_ENGINE_AUTOSTART=0 bazel run //tools/boss/app-macos:Boss -- --capture-reveal-state=card-status --capture-to /tmp/boss-card-status.png
```

The grid covers no PR, CI running, CI failed, AI findings, deferred conflict, conflict needing attention, worker active, revision in flight, in queue, merge requested waiting, dequeued, recovered CI on a new head, a current queue failure, and a human revision fixing CI. The fixture renders actual card views without showing a window or reading production state.

A two-reviewer AI Review card and its worker popover:

```sh
env -u BOSS_EVENTS_SOCKET BOSS_SOCKET_PATH=/tmp/boss-worker-popover.sock BOSS_ENGINE_AUTOSTART=0 bazel run //tools/boss/app-macos:Boss -- --capture-reveal-state=worker-popover --capture-to /tmp/boss-worker-popover.png
```

### Repeated live-status updates and pulse regression

Use the same isolated launch with a timed fixture:

```sh
env -u BOSS_EVENTS_SOCKET BOSS_SOCKET_PATH=/tmp/boss-card-pulse.sock BOSS_ENGINE_AUTOSTART=0 bazel run //tools/boss/app-macos:Boss -- --capture-reveal-state=card-pulse --capture-to /tmp/boss-card-pulse.png
```

This writes `/tmp/boss-card-pulse-0.png` through `-23.png`, sampling every 250 ms while the actual worker card snapshot is rebuilt with new live-status text every 400 ms. Capture work can delay those intervals. The card retains the same worker and card identity. Compare several frames across multiple subtitle updates: the worker and all five progress icons in the adjacent shared status row must dim and brighten repeatedly. Non-progress icons must remain static. The fixture reports the system Reduce Motion setting; when manually repeating with that setting enabled, the card and adjacent status row must remain static blue. The diagnostic controls deliberately run independently of that setting.

The controls below the cards render `person.crop.circle.fill` and `brain` with default pulse and whole-symbol pulse. On macOS 27.0.1, the default worker stays pixel-identical while the default brain pulses, even outside the card. Whole-symbol pulse animates both. This reproduces the symbol-layer issue independently of worker text updates or button identity. The shared status row therefore uses `.pulse.wholeSymbol` for all progress icons, retaining its tone and Reduce Motion gate.

This is an in-process wire-state fixture, not a dispatched worker: it exercises the real snapshot builder and card views without starting an engine or touching production state. See the app README's isolated-engine recipe when transport-level verification is needed. A single still capture cannot establish animation; inspect the sequence.
