# Kanban card status

Five status buttons stay in a fixed order: CI, AI review, merge, worker, revision. Missing concepts stay grey, including cards without a PR. Native macOS help gives the summary; clicking opens details and links. Titles have no portrait or activity dot. The project chip has a visible background. Revision rollups remain above the footer, with the PR link left and short id right.

Green means good. Pulsing blue means queued or running (static blue with Reduce Motion). Amber means automatic repair or attention soon. Red strictly means human action. Grey means not started, not applicable, or insufficient structured evidence. The separate action row remains the default; the capture fixture also demonstrates actions in the footer. Merge status uses a branching arrow; the merge action retains its merging arrow.

| Icon / state                                                | Colour                                   | Glyph                                  | Tooltip summary                               |
| ----------------------------------------------------------- | ---------------------------------------- | -------------------------------------- | --------------------------------------------- |
| CI passed                                                   | Green                                    | checkmark.circle.fill                  | All required checks passed                    |
| CI running                                                  | Pulsing blue                             | clock                                  | Checks running                                |
| CI failed, repair active                                    | Amber                                    | xmark.circle.fill                      | Failed, automatic repair in progress          |
| CI failed, repair stopped / budget exhausted                | Red                                      | xmark.circle.fill                      | Failed, automatic repair stopped / exhausted  |
| CI failed, eligibility unavailable                          | Amber                                    | xmark.circle.fill                      | Failed, awaiting engine diagnosis             |
| CI absent                                                   | Grey                                     | checkmark.circle                       | No run reported                               |
| AI clean (both clean wire states)                           | Green                                    | checkmark.shield.fill                  | Current head is clean                         |
| AI findings                                                 | Amber                                    | exclamationmark.shield.fill            | Findings, automatic revision flow             |
| AI running / queued                                         | Pulsing blue                             | brain / clock                          | Running / queued                              |
| AI not reviewed, stale, absent, unknown                     | Grey                                     | checkmark.shield                       | Current head not reviewed / not started       |
| AI failed, retries exhausted / no verdict                   | Red                                      | exclamationmark.shield.fill            | Failed without verdict, needs attention       |
| AI replacement pending                                      | Pulsing blue                             | clock                                  | Replacement pending                           |
| Revision blocked, actionable reason                         | Red                                      | arrow.triangle.2.circlepath            | Needs attention                               |
| Human review requests changes                               | Red, amber while revision is active      | arrow.triangle.branch                  | Reviewer requested changes                    |
| AI not required                                             | Grey                                     | checkmark.shield                       | None scheduled                                |
| Merge not requested                                         | Grey                                     | arrow.triangle.branch                  | Not requested                                 |
| Merge requested or resolving conflict                       | Pulsing blue                             | arrow.triangle.branch                  | Waiting for readiness / resolving conflicts   |
| Merge queued                                                | Pulsing blue                             | arrow.triangle.branch + position badge | In queue, position, reported queue state      |
| Merge confirmed merged                                      | Green                                    | arrow.triangle.branch                  | Merged                                        |
| Conflict deferred                                           | Amber                                    | arrow.triangle.branch                  | Conflicts resolve when merge is requested     |
| Conflict needs attention                                    | Red                                      | exclamationmark.triangle.fill          | Conflict needs attention                      |
| Other queue rejection / merge blocker                       | Red, or blue while intent remains active | nosign                                 | Engine explanation                            |
| Worker active                                               | Pulsing blue                             | person.crop.circle.fill                | Name, model, activity                         |
| Worker needs input, errored, hung, overdue, invalid hosting | Red, amber when recovery is reported     | person.crop.circle.fill                | Name, model, activity and recovery            |
| Worker absent / terminated                                  | Grey                                     | person.crop.circle                     | None running                                  |
| Revision queued / running                                   | Pulsing blue                             | arrow.triangle.2.circlepath            | Queued or running                             |
| Revisions blocked, dependency or unknown reason             | Amber                                    | arrow.triangle.2.circlepath            | Waiting for dependencies / reason unavailable |
| No revision                                                 | Grey                                     | arrow.triangle.2.circlepath            | None in flight                                |

CI-caused dequeue is shown on CI alone. Conflict-caused dequeue uses the conflict state, never the generic rejection glyph. A leftover deferred flag cannot override explicit failed resolution. Merge progress and ended-request text are in the popover rather than a separate card line. The merge popover shows the current or ended merge request, compared heads, automatic remerge count, queue position and readable state, enqueue timestamp, dequeue reason and conflict-cleared signal when supplied. The CI popover retains the automatic-fix signal. Human changes-requested review is red on merge, or amber while an automatic revision is in flight. Terminal Trunk entries never pulse as queue progress.

Blocked revisions are red only for reported `human`, `review_feedback`, `merge_conflict`, `ci_failure_exhausted` or `deletion_signoff` reasons. Dependency waits are amber; missing or unclassified reasons are amber with an explicit explanation. Parent task blockers are not assumed to describe child revisions.

## Existing payload limits

No engine fields are added and no state is inferred from prose. Review freshness folds into `not_reviewed`; `reviewBlockedCategory` supplies current-head failure and replacement diagnoses. Clean and queued/running review states take precedence over old failure diagnoses. A stale review stays grey until review starts. Finding counts exist only in formatted labels, so the popover explicitly says the count is unavailable. A timestamp for the merge request and a chronological list of earlier queue attempts are not supplied; enqueue time and the latest dequeue reason are displayed when available. Completion alone does not prove merging; only an explicit merged queue state turns green. Worker identity supplies name and model, not a separate driver.

CI repair badges identify active repair and exhausted budgets. The latest failed/abandoned repair attempt is red. `ci_transient_retrying` and `ci_fix_revision_live` diagnoses are amber; `ci_transient_exhausted` and `ci_fix_exhausted` are red. Without repair evidence, known failure is amber and explicitly awaits diagnosis, because the payload does not establish that a person must act. Merge-group failures use the engine combined CI state and `target_url` build links when supplied. Ordinary PR check details contain names/conclusions without build URLs, so the checks-page link is the fallback. Live merge-group checks have no separate detailed payload.

## Capture

Use the isolated fixture, without launching the installed app:

```sh
env -u BOSS_EVENTS_SOCKET BOSS_SOCKET_PATH=/tmp/boss-card-status.sock BOSS_ENGINE_AUTOSTART=0 bazel run //tools/boss/app-macos:Boss -- --capture-reveal-state=card-status --capture-to /tmp/boss-card-status.png
```

Set `BOSS_CAPTURE_FOOTER_ACTIONS=1` for the footer alternative. Both grids cover no PR, CI running, CI failed, AI findings, deferred conflict, conflict needing attention, worker active, revision in flight, in queue, merge requested waiting, and dequeued. The fixture renders actual card views without showing a window or reading production state.
