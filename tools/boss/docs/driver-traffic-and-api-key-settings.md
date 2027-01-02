# Driver traffic split and API key storage: reference

The Engine Settings pane keeps its captions to one sentence each. This
document is where the detail that used to live in those captions moved to.

## Driver traffic split

The eight shares (Codex / Claude / Grok / Antigravity / Antigravity (Claude) / Kiro / Bedrock / OpenRouter)
control what percentage of new work is sent to each driver. The OpenRouter share
covers [small coding tasks and small revisions](#openrouter-traffic-share). Set it from Settings
→ Engine → Driver Traffic, or with `bossctl`. They always sum
to 100%. **0% is off** for allocated work: that driver receives none. Any share
above 0 is eligible in proportion to its share. Work-kind and model
restrictions can narrow the eligible set further. The split survives
restarts and applies to new and queued allocations; explicit pins remain
available for a registered driver at 0%. A kind whose capability gate permits
only one driver also uses that driver at 0%, provided it can launch and meets
the model requirements. Kiro is registered with zero default allocation and can run only on the local Mac, including when pinned.

Settings → Engine → Driver Traffic picks one level per driver with one click:
**Off, A little, Normal, A lot**. Beside each row is a read-only percentage
and bar. Weights are Off 0, A little 1, Normal 3, A lot 12. A driver's
percentage is its weight divided by the total, rounded to whole numbers that
always sum to 100 (largest remainder, leftover by remainder then the engine's
bucket order). A driver that is not Off never rounds to 0%. Changing one
driver's level never changes another driver's level; only the percentages
move. Hovering a level, or moving keyboard focus to it, previews the
resulting percentages for every driver without applying them. Clicking
applies the whole new split once. The last driver that is on cannot be set
to Off; Settings says why.

The engine stores the levels and turns them into percentages;
the app sends one driver's new level and renders what the engine returns,
including the preview. Allocation still uses the percentage split and its
existing rules for holds, exclusions, and overflow.

Splits that do not come from a stored set of levels stay exact. Today's
saved split (Grok 65, Antigravity 15, Antigravity (Claude) 15, Codex 5) is
one of those: Settings shows the closest level for each driver, marks the
split custom, and keeps using those percentages until the first level click.
That click switches to levels; the hover preview shows the full resulting
split before it. Setting exact percentages from `bossctl` returns to a
custom split. An upgrade never rewrites the saved percentages.

`bossctl dispatch traffic-split` shows levels next to percentages when the
engine has them, and can set one driver with `--level grok=a_lot` (also
`a-little`, `a little`, `little`, `lot`). Exact percentage options keep
working (`--set grok=10,claude=60,codex=30,agy=0,agy-3p=0` or per-driver
`--grok`/`--claude`/`--codex`/`--agy`/`--agy-3p`/`--kiro`/`--bedrock`/`--openrouter`,
plus `--json`) and return the split to custom. Connected sessions receive the
updated split. Allocation snapshots in
`execution_driver_decisions.split_at_decision` include an `exclusions` array
such as `agy excluded: 0% share` when a driver holds no share, including when
allocation is refused because every eligible driver is at 0%.

- **PR reviews sit outside the traffic split.** Pre-merge two-reviewer
  batches use the configured **Code Review Drivers** pair (see below), and
  Light single-reviewer batches keep the review pool's pinned Claude/Opus
  driver. This explains why a driver with a large configured traffic share
  can still appear to receive no review traffic — the split only governs
  allocated work items. Automation triage is allocated from the traffic
  split like other unpinned work, on a cheap model (small effort, standard
  reasoning). Quota exhaustion reroutes it the same way as ordinary
  allocated work.
- **An explicit per-row driver, or a product's default driver, overrides
  the split** for that row.
- **Changing the split only affects work dispatched afterwards.** Nothing
  already running is reassigned.
- **Shares are renormalised over the drivers eligible for a given
  work-item kind.** For a kind some driver cannot run, its share is
  redistributed proportionally among the remaining eligible drivers, so an
  ineligible driver never receives work it cannot do.
- **The split also skips a driver that no enabled host can run.** After a
  host has been probed for drivers, a funded driver missing from every
  enabled host is excluded and its share is redistributed among the
  remaining funded drivers. Driver Traffic and
  `bossctl dispatch traffic-split` show
  `bedrock excluded: no enabled host can run it` (and the same shape for
  any other driver). Explicit pins, pool routing, and a sole
  capability-eligible driver still fail at placement. The
  `traffic_split_host_capability` kill switch restores the previous pick.
  Before any enabled host has been probed the split fails open so startup
  does not starve work.
- **A driver that cannot launch remotely stays on the local host.** Only
  Claude launches on a remote worker host. Every other driver is placed on
  `local` only, even when a remote host has its binary or is named by a pin
  or a host request, and the hold reason says it requires a local host. A
  remote host does not count as able to run such a driver for the split.
  The `local_only_driver_host_placement` kill switch restores placement by
  installed binary alone; the launcher still refuses the remote launch.
- **Allocation is deterministic per work item** — the same row under the
  same split always lands on the same driver.
- **With the levels control, raising or lowering one driver does not
  take from a hidden donor list.** The other drivers keep their levels;
  only the derived percentages move so the eight still sum to 100%.
- **The previous steppers (flag off) raise a share by draining Claude first,
  then Codex, then Grok, then Antigravity, then Antigravity (Claude), then
  Kiro, then Bedrock, then OpenRouter, each only as far as zero; lowering a share hands the
  whole surplus to Claude (or to Codex when Claude itself is lowered).**
- **Up to seven drivers may sit at 0%.** A driver at zero receives no split-selected work.
  Fresh installations start both Antigravity shares at 0%. If every eligible driver is
  at 0%, allocation fails visibly rather than selecting a driver at zero,
  except for explicit pins and a sole capability-eligible driver. The last
  driver that is on cannot be set to Off from the levels control.

`conflict_resolution` and `ci_remediation` require command-outcome observation
and currently permit only Claude. Their `capability` routing decision works
like a pin: the traffic share cannot starve them, but quota exhaustion still
holds them. Model restrictions never enable an incapable driver or turn an
ordinary allocation into a capability pin.

The engine's current merge-conflict and CI-fix producers instead create
revision tasks (`core/src/conflict_watch.rs`, `merge-poller/src/ci_watch.rs`).
`work-db/src/dispatch_helpers.rs::reconcile_revision_execution` dispatches these
as `revision_implementation`, which follows ordinary driver allocation.
The specialized execution-kind restriction does not apply to those revisions.
CI retrigger attempts and stranded-attempt recovery in
`merge-poller/src/ci_watch.rs` still create `ci_remediation` executions
(`on_ci_failure_detected` for `retrigger`,
`rescue_stranded_ci_remediation_attempt` for pending attempts with no
revision task), so the Claude-only capability pin and quota hold still
apply to that live work. Only `fix` attempts ride `revision_implementation`.

## Code review drivers

Automated pre-merge two-reviewer code review runs on a persisted pair of two
distinct review-capable drivers, defaulting to **`claude` + `codex`**. The
eligible review drivers are **`agy`** (Antigravity), **`claude`**, and
**`codex`**; other drivers (`grok`, `agy-3p`, `kiro`, `bedrock`) are not eligible for new
review pairs.

- **Configuring.** Pick the two reviewers in **Settings → Engine → Code Review
  Drivers** (placed directly above **Driver Quota**), or script the same engine
  RPCs with `bossctl review drivers` / `bossctl review drivers get` and
  `bossctl review drivers set <first> <second>` (add `--json` for machine
  output). Both the UI and the engine reject duplicate drivers and ineligible
  drivers. Connected app sessions subscribe to `review.drivers` and reflect CLI
  updates live.
- **Scope and timing.** Changing the pair applies to two-reviewer pre-merge
  batches dispatched afterwards; batches already collecting keep the members
  written at dispatch. Unavailable unstarted reviewers are re-resolved against
  the current pair and the existing funded eligible fallback set. Light
  single-reviewer batches start on Claude and, if it is unavailable before
  start, move to the configured pair and then to eligible funded fallbacks.
  Configured pair drivers remain eligible even at zero mainline traffic share.
  Parked batches re-check availability without waiting for their stored quota
  deadline and keep their member identity, attempt and target. Running reviews
  keep their driver. Post-merge reviews always use `claude` at `large` effort;
  a long provider hold can move an unstarted post-merge reviewer onto another
  eligible driver.
- **Independence from the authored PR.** Engine dispatch uses the configured
  pair as-is. The pair is independent of the reviewed row's authoring driver
  and model: there is no author-exclusion and no per-author substitution. A PR
  authored by `claude`, `codex`, or `agy` still receives whichever two
  reviewers are configured, including a second leaf of the author's own
  driver. That rule shipped with the persisted pair in #4003; this settings
  surface does not change it.
- **Antigravity (`agy`) review model and effort.** `agy` review leaves use
  `gemini-helium` at `medium` provider effort (`gemini-helium-high`).

## Quota exhaustion and effective routing

When a driver reports quota exhaustion, the engine withholds it from
allocated work until the provider reset (or a short re-probe hold). The
configured split in Settings and `bossctl dispatch traffic-split` is
unchanged. Allocation renormalises those same eight shares over the
drivers that remain available, using the same cumulative-flooring rule
already used when a work-kind cannot run on every driver. That
renormalised split is the **effective** routing shown beside the
configured percentages, and as a nested `effective` object on
`bossctl dispatch traffic-split --json`. Older clients that only read
`split` keep working.

One engine-level health issue is raised per exhausted driver. It carries
the provider message, when the quota resets or a re-probe is held, and
which drivers still take allocated work. When every funded driver is
exhausted, the issue is an error and new allocated work waits. These
notices appear in the existing health banner, the Settings Health Issues
list, and `bossctl state` (`quota_issues` in `--json`). They are not
per-task attention cards or modal alerts. A reset or probe transition is
pushed to connected sessions, so the display updates without reopening
Settings.

Expired diagnostic rows still listed for forensics are not treated as
blocked. Work-kind capabilities and explicit pins can still restrict
routing further than this global effective split; a pin still reaches a
driver at 0%. When no eligible driver has quota, the execution stays ready
with a timed quota hold. Its card shows the driver and quota reset time,
including for capability-pinned work at 0%; it becomes dispatchable again
when the hold clears.

## Moving a run stuck on a provider rate limit

A run that a provider keeps refusing for a rate limit does not stay on that provider indefinitely. Once it has gone 10 minutes without a completed tool call, counted from the first refusal since its last one, the engine ends the run and starts the same work again on a different eligible provider. A resume or a prompt that is refused again is not progress and does not restart the 10 minutes. A provider retry hint longer than 10 minutes moves the run at once. The first refusal time is persisted, so an engine restart does not reset it.

Before the run ends, its committed and uncommitted work is saved to the execution's recovery bookmarks, and the next run continues from it. If the work cannot be saved the run is kept and the execution gets a recovery-failed attention. A move does not count against the work's retry budget and does not end an active merge request on the PR. The work does not go back to the refusing provider for an hour, or for as long as the provider's retry hint says if that is longer.

A run stays with its provider and uses the ordinary recovery (a Kiro run backs off and resumes in place) when its work is pinned to the provider, by a task driver or a product default driver, or when no other eligible provider can take it. If the alternative disappears after a move and before dispatch, the successor is held until the exclusion expires or an alternative returns rather than going back to the refusing provider. Quota exhaustion is handled as described above and is not affected.

The suspected-hang prompt is not sent to a run that the engine knows is waiting on a provider rate limit.

The `provider_stall_move` flag (on by default) turns all of this off.

## Enabling, observing, and rolling back `agy-3p`

The routing label is **Antigravity (Claude)**: the driver selects only Claude
Sonnet 5.5 and Opus 5.5, not GPT. The vendor's **Claude and GPT models** quota
bucket is broader than the models Boss routes. The app and `bossctl` share
`DRIVER_LABEL_AGY_3P` in `protocol/src/types/driver_split.rs`; the app's Swift
constant is generated from it and its SwiftPM copy is checked for drift.

`agy-3p` ("Antigravity (Claude)") ships at **0%** allocated traffic on fresh
and upgraded installs. At 0%, allocated work never routes to it and Claude Code
exhaustion does not spill over automatically; allocation snapshots record
`agy-3p excluded: 0% share`.

- **Pinning while at 0%.** Explicit task or product pins (`--driver agy-3p`)
  reach `agy-3p` without funding the share. Standard reasoning selects Claude
  Sonnet 5.5 (`claude-sonnet-5-5-{low,medium,high}` by effort). Because
  `design_investigation_model` is intentionally unset for `agy-3p` in v1,
  `--driver agy-3p --reasoning investigation` without `--model` is refused
  fail-closed at spawn; select Claude Opus 5.5 explicitly with
  `--driver agy-3p --model opus` (or an exact `claude-opus-5-5-{low,medium,high}`
  id). PR reviews, conflict resolution, and CI remediation remain on their
  existing drivers regardless of share. Automation triage is allocated from
  the traffic split like other unpinned work.
- **Enabling (funding a share).** Set **Antigravity (Claude)** to A little,
  Normal, or A lot in **Settings → Engine → Driver Traffic**. The other
  drivers keep their levels; only the percentages move. From the CLI,
  `bossctl dispatch traffic-split --level agy-3p=normal` does the same for
  one driver. Exact percentages still work: read the current split first with
  `bossctl dispatch traffic-split`, then apply a full eight-driver split that
  sums to 100 with
  `bossctl dispatch traffic-split --set claude=...,codex=...,grok=...,agy=...,agy-3p=...,kiro=...,bedrock=...,openrouter=...`
  (omitted drivers default to `0` and totals other than `100` are rejected;
  exact `--set` returns the split to custom).
  Once both `claude` and `agy-3p` hold positive shares, Settings shows a
  caption that both are on, and effective routing automatically redistributes
  `claude`'s share across the remaining available funded drivers (including
  `agy-3p`) when `claude` is held for quota.
- **Observing.**
  - Effective split and 0% exclusions: `bossctl dispatch traffic-split --json`
    and **Settings → Engine → Driver Traffic**.
  - Quota windows and active holds: **Settings → Engine → Driver Quota**
    (`agy-3p` row: `3p-weekly`, `3p-5h`) and `bossctl state --json`
    (`quota_issues`). See [Antigravity provider quota](agy-driver-quota.md).
  - Usage and estimates: `boss cost window --since 24h --usd`,
    `boss cost rows --since 24h --group-by driver`, `boss cost task <id> --usd`, and the
    **Token Usage** window (`agy-3p` has its own driver series; `cache_write`
    remains `unknown` / `NULL`, and `--usd` shows a clearly labelled
    API-equivalent `subscription_estimate`). See
    [Per-run token usage](run-token-usage.md).
  - Experiments: `boss cost experiment` keeps `agy-3p` as its own population
    (`first launch on agy-3p`), separate from both `claude` and `agy`. See
    [Token experiments](token-experiments.md).
  - End-to-end acceptance runs and open caveats:
    [`agy-3p` acceptance ledger](designs/antigravity-claude-gpt-acceptance-ledger.md).
- **Rolling back.** Set **Antigravity (Claude)** to Off in **Settings → Engine → Driver
  Traffic** (the other drivers keep their levels). From the CLI,
  `bossctl dispatch traffic-split --level agy-3p=off`, or read the current
  split first with `bossctl dispatch traffic-split`, then set `agy-3p=0` in a
  full `--set` split that sums to 100 — for example, returning a `10%` share
  to `claude` from `claude=50,codex=30,grok=10,agy=0,agy-3p=10`:
  `bossctl dispatch traffic-split --set claude=60,codex=30,grok=10,agy=0,agy-3p=0`.
  Rollback takes effect immediately for subsequent and queued allocations
  without an engine restart, leaves already-running workers undisturbed, and
  preserves recorded usage, quota, and experiment history.

## Codex Sol model

The **Sol for eligible Codex work** control beside Driver Traffic is an
independent engine setting, `codex_sol_percentage`: 0–100%, default **100%**:
Sol is the standard model for eligible Codex work, and this share is an
override that sends the remaining share back to Astra. It applies after the Codex driver has been selected; it never changes the
Claude/Grok split. Changes apply to new model decisions. At 0%, automatic
selection keeps its existing model. No running execution is reassigned.

The share is only stored once someone sets it. Migration `20261030_0900_sol_default_full_share` moved an existing stored 50 to 100, because a stored 50 cannot be told apart from the former 50% default; any other stored value is kept.

Sol (`gpt-6.1-sol`, verified against `codex debug models --bundled`) is
eligible for standard reasoning with trivial or small effort, and standard
engine-created CI-fix, merge-conflict, and PR-review-finding revisions at any
effort. Investigation reasoning, design/investigation kinds, and other
medium/large/max work retain Astra. Reviewer pool policy and
existing explicit model overrides keep their own models. Automation
triage is not pool-pinned: it uses the allocated driver's cheap tier,
and on Codex that is Sol at the default 100% share (enrollment in
`sol_pr_outcomes` is skipped because a triage execution has no tasks row).

The draw is SHA-256 of `codex-sol:<execution id>`, using the first eight
bytes as an unsigned big-endian integer modulo 100. Sol wins when that
bucket is below the configured percentage. `execution_sol_decisions` records
eligibility, bucket, percentage, arm, and selected model. The draw is fixed;
an escalation can change only the selected model and escalation marker.
The one exception is an execution that never launched: its Sol draw is redrawn on each pre-start retry, so lowering the share (for example to 0% after a failed Sol preflight) takes effect for it. A decision stored while the work was ineligible is likewise redrawn once it becomes eligible. Non-Codex drivers and explicit model choices never touch this state.
`work_executions.model` records the model actually launched. Unlaunched
decisions are not counted as observations. Selection fails with
a clear error if the installed CLI catalog lacks Sol or its required effort
levels; it never substitutes another model after that failure.

A launched Sol execution that fails, is abandoned, declares
itself blocked, or exits undeclared permanently escalates that work item to
Astra. Operator cancellation, supersession and post-crash orphan recovery are not worker failures and do not escalate. A failed run within an execution also records the escalation. New
executions cannot erase this history by succeeding or by changing the share.

### Comparing outcomes

Run `boss cost sol` (or `boss --json cost sol`) for an all-history comparison
of recorded eligible work. Each PR family enrolls in the arm of its first
launched eligible execution. Subsequent revisions and retries, including
escalation to Astra, remain charged to that enrollment arm. PR families
without a recorded eligible assignment are excluded. A family first enrolled by a
revision is included, but only runs, revisions, findings and CI observations
from enrollment onward are counted; earlier ineligible work is not charged to
the arm.

The report shows both arms and their denominators:

- First-attempt CI pass rate: first terminal CI observation on the first
  published head after enrollment, captured when the PR is polled even while
  the worker is still running. Pending/missing observations do not count
  as passes; later heads and CI reruns cannot replace the initial result.
- Revisions per merged PR: distinct revision work items with a launched
  execution before the observed merge, including nested revision chains.
- Automated review findings per PR: findings from verdicts the engine acted on
  (not dropped-duplicate or stale-head passes) up to merge, or all findings so far for open PRs.
- Token cost per merged PR: all recorded runs in the PR family up to merge,
  including original work, revisions, and escalated retries. Input, output,
  and cache token totals are included. Unmeasured runs are shown explicitly;
  the per-PR average covers merged families whose every run was measured, and
  the number of merged families left out is reported. These are token counts; no unverified
  Sol/Astra dollar prices are assumed.

These are observed outcomes, not an assertion that Sol and Astra cost the
same per token. The comparison is observational when classification, rollout
share, or the mix of revision-first families changes during collection.

## API key storage

The engine needs an Anthropic API key for live worker summaries and pane
summarization; both are disabled until one is available.

Saving a key in Settings stores it and restarts the engine so the new
value takes effect; the Settings value overrides any `ANTHROPIC_API_KEY`
already present in the engine's inherited environment.

Where it's stored depends on whether the running build holds the
`keychain-access-groups` entitlement:

- **Current builds** — no build ships that entitlement, so both ad-hoc
  bazel builds and the Developer ID release store the key in a private
  `0600` file under Application Support. (Keychain access control does
  not work reliably for ad-hoc-signed binaries, and the entitlement is
  restricted by Apple.)
- **A future build with the entitlement** would store it in the macOS
  data-protection Keychain instead.

Either way the entry is keyed by `APIKeyStore.service` — check that
service identifier first when debugging where a key actually went (e.g.
inspecting Keychain Access, or finding the Application Support file).

## Amazon Bedrock (OpenCode ACP)

`bedrock` launches packaged opencode 1.19.6 over `boss-agent-host` against
Amazon Bedrock ConverseStream (`global.amazon.ergo-1.0` in `us-east-2`).
Pin work with `--driver bedrock`, or fund its share in Settings → Engine →
Driver traffic split. The Bedrock share defaults to **0%**, including when
reading older saved splits. Appending its bucket after Kiro preserves every
existing percentage and bucket assignment. No database migration or automatic
share change is needed.

To allocate Bedrock work, the repo owner saves a bearer token in Settings and
either raises its share or enables the 5% route trial below. CLI users can
supply `--bedrock <pct>` or `--set bedrock=<pct>,claude=<remainder>`; omitted
drivers become zero, so read and preserve the other desired shares when setting
a full split. No Bedrock quota probe is available. Driver Quota shows the local
**monthly dollar limit** as a spend line, progress bar and token count; absence
of a probe never marks Bedrock exhausted. Boss enforces a
local **monthly dollar limit** (default **$200** per calendar month in the host's
local time zone, stored in `metadata['bedrock_monthly_budget_usd']`). See
[Monthly dollar limit](#monthly-dollar-limit) below. Observed provider refusals
still use normal routing holds. At the current concurrency limit, an unpinned Bedrock launch
records `allocation_overflow` and is placed among the remaining eligible
drivers, or waits if no eligible overflow driver is available.

### Concurrent workers: the maximum and the current limit

Two numbers govern how many Bedrock workers run at once:

- **Maximum workers** is the owner's setting: **2** unless someone chose
  otherwise, from 1 to 8. The engine validates it, stores it in
  `metadata['bedrock_concurrency_config']`, and applies it without a restart.
  Set it in Settings → Engine → Driver Traffic, beside the Bedrock share, or
  with `bossctl dispatch bedrock-concurrency --set <n>`. Without `--set` the
  command prints the maximum, active workers, current limit and last throttle
  signal; add `--json` for structured output, which also has the current
  window's `probe_active_secs`, `probe_admitted_requests` and
  `probe_throttled_attempts`.
- **Current limit** is what dispatch enforces. It starts at **1** and the
  default-on `bedrock_adaptive_concurrency` controller steps it up toward the
  maximum only after at least 30 active minutes at the limit covering at least
  100 admitted requests with no throttling storm and under 15% of requests
  throttled. A throttling storm or a terminal 429 steps it down.

Active time is time with a prompt in flight to a Bedrock worker. Everything the
turn waits on counts, including a long local command or a retry backoff,
because the worker holds its slot throughout. Time between prompts, and time
with no Bedrock worker, does not count, and neither does time with fewer
workers running than the limit.

Active time and requests are credited together: time since the last response is
added when the next one arrives, and is dropped if the run ends first. A run
that has ended earns nothing more, even if its process or session is still
there. A stored window that has active time but no requests is discarded.

Progress is stored, so it survives an engine restart. Requests a worker makes
while the engine is down are counted once the worker is re-adopted, with at
most 30 seconds of active time after each response. A run that ends while the
engine is down is not counted. Progress also builds up while the limit is
already at the maximum and is kept when the maximum is raised, but only a
completed window ever raises the limit.

Each completed window logs one "Bedrock step-up window completed" line with its
active seconds, admitted and throttled requests, throttled share and step-up
decision ("raised the limit", "already at the maximum", or "too many requests
throttled"). When partial or buffered progress is discarded before completing a
window, such as on a throttling storm or when a run ends with unconfirmed time
after its last request, the engine logs "Bedrock step-up window reset" (or
"Bedrock buffered probe progress discarded") with the counters and reason. If a
worker makes requests for several minutes while zero step-up progress is
recorded for it, the engine logs a warning once for that run naming the reason.
All are logged at info or warn, which the engine records by default.

So the current limit can stay below the maximum when throttling is heavy.
When the limiter was designed, 9.4–14.5% of a single worker's requests were
throttled, above the original 5% step-up threshold; on 2026-12-24 the
threshold was raised to under 15% because ordinary healthy runs regularly
throttled between 5% and 15%. Existing installs that had the former 500 bps
default stored in `metadata['bedrock_concurrency_config']` are moved once to
1500 bps by migration `20261224_1327_bedrock_step_up_max_throttled_15pct`;
any other stored value and current probe-window progress are kept. The upper
bound of 8 is the highest concurrency those measurements covered.

Lowering the maximum below the number of running workers stops none of them;
it only holds new admissions until enough finish. Raising it does not raise the
current limit, which has to earn each step.

Turning `bedrock_adaptive_concurrency` off pins the current limit to 1,
whatever the maximum is. Turning `bedrock_concurrency_cap` off removes the cap,
so no maximum is enforced (it does **not** disable the monthly dollar limit). The stored maximum can still be changed in either
state and takes effect when the flag is turned back on.

The runtime kill switch `bedrock_traffic_allocation` defaults **on**.
`bossctl flags set bedrock_traffic_allocation false` excludes Bedrock from
new and queued percentage allocations and renormalises the remaining funded
eligible shares, without rewriting the saved split or blocking explicit pins.
It does **not** stop trial-allocated treatment (see below). If no eligible
funded share remains, allocation fails visibly. Unsetting the flag or setting
it to true restores its saved allocation.

On every Bedrock launch, the engine reads the bearer token fresh from
the app's `APIKeyStore` file backend
(`~/Library/Application Support/Boss/bedrock-bearer-token`, overridable
via `BOSS_BEDROCK_TOKEN_FILE` for isolated engines and tests), trims
surrounding whitespace and newlines, and writes the value to a `0600`
file inside the per-run OpenCode home (outside the workspace). Because
the file is read on each launch rather than cached at startup, saving,
rotating, or clearing the token in Settings takes effect on the next
launch without restarting the engine. (If a future Keychain-backed store
is enabled for signed builds, the engine will need a shared Keychain
access group with the app to read it directly.)

The pane exports `AWS_BEARER_TOKEN_BEDROCK` by catting that per-run
file after unsetting any inherited `AWS_*` values. A missing or
whitespace-only token fails closed (`DriverCredentialsUnavailable`); the
engine never launches Bedrock without it. A dedicated credential-recovery
probe checks the same secret-store file so a recorded Bedrock credential
hold clears automatically once a valid token is stored. Agent tool shells
never inherit the bearer token: the plugin scrubs it from Bash/`task`
subagent environments, and PreToolUse guards run for both root and
`task` calls.

There is no Bedrock quota probe. HTTP `429` retries are absorbed in
`boss-bedrock-plugin.mjs`; persistent storms surface as
`DriverThrottlingStorm`. Settings storage for the token is described in
the next section.

### Monthly dollar limit

Bedrock is pay-per-token, so the engine enforces a local monthly dollar limit
independent of `bedrock_concurrency_cap`:

- **Kill switch.** The `bedrock_monthly_budget` engine flag (default **on**)
  gates enforcement. `bossctl flags set bedrock_monthly_budget false` releases
  budget-owned waits and reports no hold or near-limit state; spend is still
  recorded and shown. It does not affect `bedrock_concurrency_cap`, and the
  limit itself has no "unlimited" value.
- **Setting and default.** Whole US dollars stored in
  `metadata['bedrock_monthly_budget_usd']`, defaulting to **$200**. Edit it in
  **Settings → Engine → Driver Traffic** or via
  `bossctl dispatch bedrock-budget --set <USD>` (read-only status is shown by
  `bossctl dispatch bedrock-budget` and `bossctl dispatch traffic-split`, with
  `--json`). Changes are audit-logged (`bedrock_monthly_budget_changed`,
  human-only RPC). **`0` stops all new Bedrock launches; there is no unlimited
  value.**
- **Estimate, not the AWS bill.** Spend is estimated from recorded tokens and
  API list prices in `tools/boss/engine/cost-pricing/src/table.rs` (normalising
  Bedrock's stored gross `input_tokens` to net input first, rounded up to
  integer microdollars per entry so comparisons never undercount). Driver Quota
  marks every spend figure **est.**; `bossctl` and live conditions label it an
  **estimate at list price, not the AWS bill**. The same window's recorded token
  total appears beside the bar, with the cached share and any runs that have no
  token data under **Details**.
- **Calendar month and month-boundary attribution.** Windows follow the
  calendar month in the host's local time zone and reset at `00:00` on the 1st
  of the next month. Every `set_run_cost_snapshot` update on a Bedrock run
  records its token delta into `bedrock_monthly_usage(run_id, month_key)` for
  the local month when the update was recorded (including runs still in
  progress). If a pre-existing run already held tokens before this table
  existed and later updates in a new month, its prior tokens are seeded into
  its previous `usage_updated_at`/`started_at`/`created_at` month before the
  new delta is applied. Pre-existing runs with no `bedrock_monthly_usage` rows
  at all fall back to `work_runs`, dated by `usage_updated_at`, then
  `started_at`, then `created_at` (flagged in `legacy_attributed_runs`).
- **Enforcement across every launch path.** When estimated spend reaches the
  limit (or equals `$0`), no new Bedrock run starts via traffic split,
  redistribution, the `bedrock_opencode_trial_5pct` trial, explicit or product
  driver pins, sole-capability fallback, retry, or resume (including probe
  executions). Eligible unpinned work routes to other drivers through the
  existing "Bedrock unavailable" path. Pinned work waits with reason
  `bedrock_budget` naming the limit and when it resets. Raising the limit
  releases held work immediately. Runs already in progress finish, so actual
  spend can overshoot by the work in flight.
- **Fail closed.** If monthly spend cannot be established, new Bedrock launches
  stop with an explicit reason instead of assuming `$0`:
  - Unreadable `bedrock_monthly_budget_usd` metadata
  - Unreadable timestamps, negative token counts, or database read errors
  - A current-month Bedrock model missing from the pricing table (including
    `<mixed>`, `<synthetic>`, or unknown model id)
  - A current-month run with incomplete token classes or `usage_unavailable`
    set (in progress or finished), or an in-progress run that has recorded no
    tokens 15 minutes after it started

  For a run with no recorded tokens, only a `usage_unavailable` reason other
  than the default "No provider token usage observed" marker fails closed.

- **Reservations for tokenless runs (not a hold).** A launched run with no
  recorded tokens that is still inside the 15-minute window, or that finished
  without reporting usage, is charged a conservative $5 reservation toward the
  month, so it is neither free nor an unreleasable hold. The limit still
  applies, and the status and limit reasons say how many runs and dollars are
  reservations. A limit hold that exists only because of reservations is
  rechecked every minute, so it releases as soon as real usage lands or the
  run finishes; otherwise raising the limit or the month rolling over releases
  it.
- **Never-reached runs.** A run recorded as never having reached its provider
  (`work_runs.provider_never_reached`), with no transcript and no tokens,
  counts as `$0`. A run without that record is treated as possibly launched,
  including unmeasured runs from before the record existed.
- **Live conditions and visibility.** Settings → Engine → Driver Quota,
  `bossctl dispatch traffic-split`, and `bossctl dispatch bedrock-budget` show
  month-to-date spend, the limit, and held state. Edit the monthly dollar
  limit in Settings → Engine → Driver Traffic. Live conditions emit
  `bedrock_budget_near_limit` at **90%** of the limit and `bedrock_budget_held`
  when held (at the limit or failing closed). Updating the limit re-evaluates
  waiters and refreshes live conditions immediately; a timer fires at the
  local month reset to release held work.

### 5% OpenCode route trial (`bedrock_opencode_trial_5pct`)

The trial ships **inert**. `DriverTrafficSplit.bedrock` stays at 0% and
`bedrock_opencode_trial_5pct` defaults **off**, so zero automatic production
work hits Bedrock until the repo owner opts in.

**Enable.** `bossctl flags set bedrock_opencode_trial_5pct true`. About 5% of
eligible Standard-reasoning `implementation` and `revision` families
(`treatment_buckets: 5`, family-root bucket on the trial key, independent of
the traffic-split hash) record reason `trial` and driver `bedrock`. Control
families stay on the ordinary split (Bedrock 0% by default). Pins and pool
routing skip the trial. Treatment ignores the 0% Bedrock share and the
`bedrock_traffic_allocation` kill switch. Treatment uses the same enabled-host
filter as control; a family is not enrolled if no enabled host supports Bedrock.
The current concurrency limit still applies (initially 1 worker, adaptive by
default via `bedrock_adaptive_concurrency`, bounded by the
[maximum workers setting](#concurrent-workers-the-maximum-and-the-current-limit),
and disabled by `bedrock_concurrency_cap=false`). A treatment launch at that limit overflows
with `allocation_overflow`, or waits when no eligible overflow driver is
available. Allocation snapshots on every eligible launch while
the trial is on include `trial_key` and `trial_arm` (`treatment`, including
when the candidate overflows or is held, or `control`).

**Disable.** `bossctl flags set bedrock_opencode_trial_5pct false` stops new
trial enrollment immediately. Running workers keep their recorded driver.

If Bedrock through OpenCode is unavailable (missing CLI or credentials),
pinned Bedrock work waits or is refused with a recorded reason. Trial treatment
also waits on credential or CLI admission holds; disabling
`bedrock_opencode_trial_5pct` releases those families to ordinary routing.
There is no Codex-harness rollback. To stop ordinary and trial Bedrock
allocations, turn off `bedrock_opencode_trial_5pct` and either set
`bedrock_traffic_allocation` false or set `bedrock=0` in Settings.
Explicit pins bypass both traffic settings and must be removed separately
from unfinished work and product defaults to stop pinned allocations.

### Graduation gates before raising the Bedrock share

There is **no trial readout, sample-ratio monitor, or automatic pause** for this
route trial. `TrialGuardrails::DEFAULT` declares thresholds; it does not enforce
them. The owner must use the [manual trial queries](bedrock-opencode-trial-manual-checks.md)
over `execution_driver_decisions.split_at_decision`, inspect the evidence, and
disable the trial if a gate fails. Forty enrolled families is only a suggested
first inspection: at 5% treatment it cannot supply 20 completed Bedrock families
or the declared minimum of 15 mature families per arm.

Evaluate at **≥ 20 completed Bedrock families**, with at least 15 mature control
families and comparable first-launch cohorts, **before** raising
`DriverTrafficSplit.bedrock` above 0%:

1. **Throttling resilience:** 0% of launched Bedrock runs abort due to HTTP
   `429` throttling.
2. **Outcome quality:** merged-PR rate within 5 percentage points of control
   (≥ 85%), first-attempt CI pass rate ≥ 80%, and revisions per merged PR
   within standing experiment guardrails.
3. **Accounting completeness:** 100% of completed Bedrock runs record all
   four token classes (input, output, cache write, cache read) and a USD
   estimate in Token Usage (0 unmeasured completed runs), with aggregate
   prompt-cache read share ≥ 90% on multi-turn runs.
4. **Boundary and secret integrity:** 0 credential leaks and 0 bypassed
   `PreToolUse` guard checks across root and `task` subagent transcripts.

After those gates pass: turn the trial off and fund a steady-state Bedrock
share (subject to the configured adaptive concurrency limit).

## Bedrock bearer-token store (engine-readable contract)

The Amazon Bedrock bearer token uses the same `APIKeyStore`, but it is
**not** injected into the engine environment and saving or clearing it
does not restart the engine. The engine reads the store itself when it
launches each Bedrock worker, so a change applies to the next worker.

The account is `APIKeyStore.bedrockBearerTokenAccount`
(`BOSS_BEDROCK_BEARER_TOKEN`) under `APIKeyStore.service`
(`dev.spinyfin.bossmacapp.secrets`). No build currently holds the
`keychain-access-groups` entitlement, so every build uses the file
backend with this stable contract:

- **Path:** `$HOME/Library/Application Support/Boss/bedrock-bearer-token`,
  i.e. `APIKeyStore.bedrockBearerTokenFileRelativePath` appended to the
  user's home directory. The engine mirrors that constant rather than
  inventing its own path.
- **Format:** one UTF-8 bearer token, written atomically with no trailing
  newline. Readers trim leading/trailing whitespace and newlines and
  treat an empty result as absent.
- **Permissions:** the containing directory is created `0700` and the
  file is forced to `0600` after the atomic rename.

`BOSS_BEDROCK_TOKEN_FILE` overrides the path for tests and screenshot
captures; it is a test affordance, not part of the production contract.

If a future build gains the `keychain-access-groups` entitlement, this
account moves to the data-protection keychain and the file is no longer
written or read. The engine reader must then query the same keychain
access group — app and engine signed with the same team and group — and
must not silently fall back to the old file. There is no automatic
migration between the two backends.

## OpenRouter API key and recorded run data

The OpenRouter key has its own `APIKeyStore` account
(`APIKeyStore.openRouterApiKeyAccount`, `BOSS_OPENROUTER_API_KEY`) and follows
the Bedrock token's contract above: saved, replaced and cleared in **Settings →
Engine → OpenRouter**, never injected into the engine environment, no engine
restart, and read by the engine on each OpenRouter launch from
`$HOME/Library/Application Support/Boss/openrouter-api-key`
(`BOSS_OPENROUTER_KEY_FILE` overrides the path for tests and screenshot
captures). Settings shows only whether a key is stored.

Each OpenRouter run records its tokens like any other run, plus one
`run_provider_requests` row per `(run_id, gateway, serving_provider)`:
`requests`, `throttled`, `failed` (includes throttled), `uncosted` (successful
responses with no reported cost), the four token sums and `reported_cost_nanos`
(billionths of a dollar). Responses that named no provider use an empty
`serving_provider`. The reported cost excludes OpenRouter's 5.5% card-purchase
fee. Recording is gated by the `openrouter_opencode_acp` flag.

Nothing is sent to OpenRouter until a key is stored and either a task is pinned
to `openrouter` or its [traffic share](#openrouter-traffic-share) is raised above
zero. Before the first pin or raising the share, set the OpenRouter account to
"ZDR only" and run the [live check](designs/openrouter-trial-deepseek-v4-1-flash-workers-on-the-opencode-driver.md#live-check-opt-in-run-by-the-repo-owner).

### OpenRouter response host check

The `openrouter_response_host_check` engine flag (default **on**) makes the
worker refuse a successful response unless it names an approved serving host
(`unapproved_provider` or `unverified_provider`).
`bossctl flags set openrouter_response_host_check false` stops those refusals
for runs launched afterwards; the serving host is still recorded, and Amazon
Ergo 1.0 pins are refused while it is off. The request-side routing
restrictions (`only`, `zdr`, `data_collection`) apply in both states.

### Weekly dollar limit

OpenRouter has its own weekly dollar limit, separate from Bedrock's monthly
limit and from the [worker maximum](#openrouter-worker-maximum):

- **Kill switch.** The `openrouter_weekly_budget` engine flag (default **on**)
  gates enforcement. `bossctl flags set openrouter_weekly_budget false`
  releases budget-owned waits immediately while spend stays visible.
- **Setting and default.** Whole US dollars stored in
  `metadata['openrouter_weekly_budget_usd']`, defaulting to **$10**. Set it from
  Settings → Engine → Driver Traffic (OpenRouter weekly limit), or with
  `bossctl dispatch openrouter-budget --set <USD>` (human-only RPC, audit-logged
  as `openrouter_weekly_budget_changed`). Read it with
  `bossctl dispatch openrouter-budget`. The command prints spend, limit,
  reset time, and how much is estimated. **`0` stops all new OpenRouter
  launches; there is no unlimited value.**
- **Week and spend.** The window is Monday 00:00 through the next Monday 00:00
  in host local time, including across daylight-saving changes. Spend sums
  OpenRouter's reported cost in `run_provider_requests` for every run active
  in the week. Rows have no timestamp and are replaced whole, so a run that
  crosses Monday counts in both weeks. In-flight runs count. The figure is
  OpenRouter-reported usage and excludes its 5.5% card-purchase fee. Driver Quota
  shows the same window's recorded token total beside the bar, with the cached
  share and any runs that have no token data under **Details**.
- **Missing cost.** A successful response without a reported cost is priced
  from its own tokens at the serving host's listed rates, where the model
  records them (Ergo). Otherwise, and for tokens with no request rows, the
  model's dearest approved rates apply. A run that records only unrecognized
  model names is priced at the dearest model. The amount is marked estimated.
  A finished run with neither request rows nor tokens is
  charged a fixed `$0.50` reservation unless it is known to have failed before
  reaching a provider, in which case it is `$0`. Missing cost alone does not
  hold OpenRouter. The reservation is based on only two measured trial runs,
  so it is one named constant.
- **Enforcement across every launch path.** At the limit, pinned, retried and
  resumed OpenRouter work waits with reason `openrouter_budget`; running work
  finishes and can overshoot. Raising the limit, turning the flag off, or the
  Monday reset releases waiting work. An unreadable limit or a database error
  fails closed.
- **Live conditions.** `openrouter_budget_near_limit` fires at **90%** and
  `openrouter_budget_held` at the limit or while failing closed.

### OpenRouter traffic share

The share starts at **0%**, including when reading older saved splits and
levels, so no work is allocated to OpenRouter until the repo owner raises it
from Settings → Engine → Driver Traffic (the OpenRouter row in the levels or
percentage view), with `bossctl dispatch traffic-split --level openrouter=a_little`,
or an exact split with `--openrouter <pct>` or `--set openrouter=<pct>,...` (omitted drivers
become 0). OpenRouter's bucket comes after Bedrock's, so at 0% every existing
assignment is unchanged.

**The share is a fraction of small coding tasks and small revisions, not of all
work**: 5% means about 5% of the launches OpenRouter qualifies for. A launch
qualifies only when all of these hold:

- it implements or revises code (CI fixes, merge and conflict recovery,
  progression rebases, reviews, designs, design postmortems and investigations
  never qualify);
- reasoning is `standard`;
- effort is `trivial` or `small` (unset reasoning or effort does not qualify);
- for a revision, the task at the root of its chain is implementation work
  (the revision qualifies on its own effort and reasoning, regardless of the
  root's size), and none of the parsed finding sections in its description has
  `critical` severity (revisions with only lower-severity or no finding
  sections remain eligible).

Work that does not qualify is split among the other drivers as if OpenRouter's
share were 0. Explicit task or product pins are not filtered: they launch at any
share, whatever the task, subject to the worker maximum and the weekly dollar
limit.

The `openrouter_traffic_allocation` flag (default **on**) is the kill switch.
`bossctl flags set openrouter_traffic_allocation false` removes OpenRouter from
automatic routing and shares its percentage among the other funded drivers,
without rewriting the saved split or blocking pins. Settings → Engine → Driver
Traffic shows that state as an orange notice under the OpenRouter row and still
writes the saved share.

### OpenRouter worker maximum

At most this many OpenRouter workers run at once, pinned and allocated runs
together. It is a plain stored number (`metadata['openrouter_max_workers']`)
with no adaptive controller: **1** by default, from 1 to 8. Set it from
Settings → Engine → Driver Traffic (OpenRouter maximum workers), or with
`bossctl dispatch openrouter-concurrency --set <n>`. Read it with
`bossctl dispatch openrouter-concurrency` (also shown by
`bossctl dispatch traffic-split`); changes apply without a
restart and are audit-logged as `openrouter_max_workers_changed`.

The ceiling of 8 matches Bedrock's and is **not measured** for OpenRouter: only
two OpenRouter runs existed when it was chosen, and they did not overlap.

Unpinned work over the maximum overflows onto remaining eligible drivers with
reason `allocation_overflow` (recording `overflow_from: "openrouter"`), using
the same path as Kiro and Bedrock. Explicit pins and unpinned work with no
eligible alternative wait with reason `openrouter_concurrency` and are retried
until occupancy drops below the maximum. Lowering the maximum stops no running
worker.

## Kiro setup and zero-allocation rollout

Kiro is registered but ships with **zero allocated traffic**. Existing saved settings decode a missing `kiro` share as zero; existing percentages and selection buckets remain unchanged. Production allocation remains off until end-to-end acceptance and explicit enablement by the repo owner. An explicit pin can select Kiro at 0%; remote hosts remain ineligible even with a pin or a positive share. The live gate, isolated-engine observations, and failed live items are recorded in the [Kiro acceptance ledger](designs/kiro-driver-acceptance-ledger.md).

Install the upstream Kiro CLI distribution on the local Mac, outside worker startup, and verify `kiro-cli --version` reports **3.8.1 or later on major 3** (`3.x >= 3.8.1`). The admitted engine floor is **KAS 0.66.145** (`0.x >= 0.66.145`); versions below the floor, on another major version, or unparseable fail admission. Boss disables automatic updates in each private Kiro home using `app.disableAutoupdates: true` and `KIRO_NO_AUTO_UPDATE=1`, and verifies the terminal log before admitting work. Sign in with `kiro-cli login` using an account with the required Kiro entitlement and credits. Authentication alone does not establish entitlement or available credits. Remote hosts are outside the qualified scope.

Kiro usage is measured in **credits**, not tokens or dollars. Credit records must not be converted to token counts or dollar estimates. Standard work selects `amazon-ergo` (Amazon Ergo 1.0, 1M context, 1.20× credits); `claude-sonnet-5.5` is the qualified standard alternative, and investigation and review roles select `claude-opus-5.5`. Model availability depends on account entitlement; `auto` is refused. Ergo has no effort control, as approved by the repo owner on 2026-12-07, and records unsupported effort. The Claude models map trivial/small/medium/large/max to low/medium/high/xhigh/max; the launcher sets and verifies effort in-session before releasing the brief. When `kiro_experiment_enrolment` is on (the default), Kiro families enrol in experiments matching their declared applicable drivers; turning it off restores the previous exclusion (`not_applicable`) at launch and at readout. Token metrics continue to leave Kiro out.

Kiro workers always launch the V3 agent (`kiro-cli chat --v3`) from a private `KIRO_HOME`, so the engine chosen in your own terminal (the "Switch to V3 / Stay on V2" prompt, or `kiro-cli settings chat.agentEngine`) does not affect them. The plan-credit reading also uses V3: Boss opens `kiro-cli chat --v3 --trust-workspace --trust-tools=` in a private PTY and reads the local `/usage` panel. It never sends `/usage` to V3 headlessly, because that would be a model turn. See the [Kiro V3 agent qualification](investigations/kiro-v3-agent-qualification.md).
