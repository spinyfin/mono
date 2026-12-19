# Earlier Kiro worker compaction

## Controls and launch path

Verified on 2026-12-15 with installed `kiro-cli 3.10.2`. Boss's admitted floor is CLI 3.8.2 / KAS 0.66.145, with same-major newer versions accepted by [environment.rs](../../engine/driver/src/kiro/environment.rs). This is a version floor, not an exact binary pin; each run records and verifies its binary identity.

[Kiro's settings reference](https://kiro.dev/docs/cli/reference/settings/) and [CLI 3.3.0 release notes](https://kiro.dev/changelog/cli/3-3/) document `compaction.autoCompactionThreshold`, a context-window percentage applied when a V3 session starts or loads. The CLI accepts 0–100; the installed harness advertises 0–80, default 80. [Compaction documentation](https://kiro.dev/docs/compaction/) also describes `/compact`, `chat.disableAutoCompaction`, and recent-history retention via `compaction.excludeMessages` and `compaction.excludeContextWindowPercent`. There is no documented independent maximum-input cap. Retention and summarization remain Kiro's defaults.

[pane_command.rs](../../engine/driver/src/kiro/pane_command.rs) launches `chat --v3 --agent boss-worker` in a per-run private `KIRO_HOME`; [home.rs](../../engine/driver/src/kiro/home.rs) writes `settings/cli.json` before the integrity manifest is sealed. Previously that file only disabled automatic updates. Workspace settings and unrendered user settings remain refused by the integrity gate. Both the Rust and standalone Python validators admit only the exact default or experimental settings, and the existing digest check binds each run to its rendered choice.

## Policy and rollback

`KIRO_AUTO_COMPACTION_THRESHOLD_PERCENT` in [compaction.rs](../../engine/driver/src/kiro/compaction.rs) is the single threshold setting: **20%**. The authenticated command `kiro-cli chat --list-models --format json` reported 1,000,000-token windows for Amazon Ergo, Sonnet 5.5 and Opus 5.5. Thus the trigger is about 200k tokens, one quarter of Kiro's default trigger, leaving roughly 200k headroom below the 400k target for new tool results and compaction rearming.

This is a trigger, not a hard ceiling: an oversized initial prompt, large tool result, retained history, or Kiro's repeated-compaction guard can exceed it. More frequent summaries also cost credits and can lose detail. Observe both context and total credits per completed run before adoption.

**Ships inert.** The runtime flag `kiro_early_compaction` defaults off. The repo owner can enable it in Debug → Feature Flags or with `bossctl flags set kiro_early_compaction on`. The runner reads it for new Kiro workers. Off restores the native default for newly provisioned runs; already provisioned sessions and resumes retain their attested launch settings. No restart is needed to change subsequent launches.

This uses a standalone flag and before/after comparison because the token-experiment registry currently excludes Kiro, whose spend is in credits. Filter `boss cost rows` / `boss cost series` and the Token Usage window to driver `kiro`, compare periods around enablement, and group by model and pipeline stage. Existing first-call context, peak context and compaction fields now populate for Kiro. Credit accounting remains separate; no credit-to-token conversion or experiment-arm assignment is introduced.

## Measurement contract

The installed KAS bundle's `handleContextUsageUpdate` persists `session_metadata/contextUsage.value.usagePercentage` after model responses. Boss scales the reported percentage by the qualified model window, yielding **provider-meter token equivalents**, not exact billed input tokens. Local records with `estimated: true` (including the post-compaction estimate) are excluded. Unknown models, model routing and malformed meters leave the affected size unknown; cache writes and billing token categories remain unknown. These figures describe observed context meters; a request that fails before a meter arrives is not measured.

The error text `inputSize=...` is **serialized request characters**, not tokens: the bundled `q.converse` implementation logs the serialized request string's length. The reported 1,682,606 and 750,184 values therefore must not be stored as token counts.

Completed native compactions append a `tombstone` with `kind: "summarization"`, followed by an assistant `operationType: "Summary"`. Count the tombstone once by native id; do not count the paired summary, an attempted/failed compaction, or child-execution records. The append-only history preserves earlier meters, so compaction does not erase the peak. Normal incremental capture and restart replay persist these figures in the existing usage rows consumed by the CLI and app.

## Evidence

- Installed CLI `--version`: 3.10.2. Authenticated model catalogue: all three qualified models have 1M windows.
- An isolated no-tool Ergo session with the rendered settings completed successfully and reported `summarizationThreshold: 20` in its native stream. Its persisted context meter was 0.49740002%, or approximately 4,974 tokens.
- Resumed that private session in a scripted PTY and invoked Kiro's own `/compact`: one committed summarization tombstone, followed by a local 0.6% estimate. The regression fixture [kiro_context.jsonl](../../engine/run-cost-capture/src/run_cost/testdata/kiro_context.jsonl) contains those captured records with identifiers normalized; prompt and summary content are omitted.
- Regression tests cover exact configuration validation, Rust/Python gate parity, tamper rejection, replay deduplication, peak retention, child exclusion, unknown/malformed meters, and persistence through usage rows and restart.

The probe verifies setting acceptance and native compaction, not sustained credit-rate savings or the 20% automatic crossing in a long run. Those are rollout measurements. Stop the experiment if treated workers lose task constraints, repeatedly compact without progress, fail admission, or consume more credits per comparable completed run. Traffic allocation and provider retry-after handling are unchanged.
