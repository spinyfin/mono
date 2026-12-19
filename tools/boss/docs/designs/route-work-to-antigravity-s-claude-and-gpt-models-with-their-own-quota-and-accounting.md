# Antigravity's Claude and GPT models: the quota group, not the model, is the routable driver

- Date: 2026-12-03 (local); qualification evidence updated 2026-12-04; conservative pre-registration quota gating recorded 2026-12-06.
- Status: design only. This document changes no implementation, no allocation and no stored setting.
- Baseline: `main` at `4c4181e9`, which includes mono#4184; authenticated Antigravity catalogue captured on 1.5.23 (2026-12-04 UTC); qualified minimum 1.5.7 does not establish Claude execution parity.
- Evidence: [Claude model qualification investigation](../investigations/agy-claude-model-qualification.md), including the original posture failure and the post-mono#4219 recapture from `main` at `d7919c0a7b13`: passing control, all six Claude IDs, production launcher/permission/Stop captures, token reconciliation and five complete quota readings. Consumption independence remains unconfirmed by a quiet-account check, so registration adopts the conservative gating decision: `agy-3p` is gated on both `3p-*` windows and active `agy` (`gemini-*` / `FailedRun`) holds until a quiet-account bracketed check rules out auxiliary Gemini spend. Genuine provider-error evidence remains open.
- Builds on: mono#4184 (provider quota windows, merged 2026-12-03), mono#3857 (0% is off), mono#4125 (driver-scoped experiment enrolment), mono#3565 (Antigravity zero-share rollout).
- Related designs: [Antigravity driver](antigravity-driver-fourth-driver-google-gemini-cli.md), [Antigravity acceptance ledger](antigravity-driver-acceptance-ledger.md), [Kiro workers](add-kiro-kiro-cli-as-a-worker-driver.md), [trustworthy per-work-item cost attribution](trustworthy-per-work-item-cost-attribution.md), [Token Usage window](token-usage-window.md).
- Related operational docs: [driver traffic settings](../driver-traffic-and-api-key-settings.md), [Antigravity driver quota](../agy-driver-quota.md), [token experiments](../token-experiments.md).

The contested property is **which unit Boss routes, exhausts and accounts when Antigravity hosts a Claude or GPT model: the provider's quota group, the model's vendor, or a model choice inside the existing `agy` driver**. This design picks the quota group. Antigravity's "Claude and GPT models" group becomes one new routable driver, `agy-3p`, that runs on the Antigravity harness, starts at 0% traffic, and has its own quota state, its own usage rows and its own experiment population.

## Verdict

1. **Representation.** One routable driver slug per Antigravity quota group. `agy` keeps the Gemini group. A new slug `agy-3p` (label "Antigravity · Claude/GPT") dispatches only models from the "Claude and GPT models" group. Both run the same driver code and the same harness.
2. **Models.** The v1 menu is Claude Sonnet 5.5 and Claude Opus 5.5, each at `low`, `medium` and `high`. All six IDs have now executed with matching native identity, both ID-only and with matching effort flags. Overall registration qualification remains incomplete. No GPT model is dispatched in v1. A model Antigravity does not offer is refused, never substituted.
3. **Traffic.** `agy-3p` is a fifth explicit share in the driver traffic split, 0% on fresh and migrated installs. Pins reach it at 0%. Absorbing Claude Code's work while Claude Code is quota-limited happens only in proportion to the share the repo owner funds; there is no automatic spill-over in v1.
4. **Quota.** Built on mono#4184, not beside it. Bracketed captures confirm both Sonnet 5.5 and Opus 5.5 spend `3p-weekly` and `3p-5h` (with real future reset timestamps once spent), while concurrent Gemini activity confounded the Gemini-bucket delta. Registration therefore records and enforces the **conservative gating decision**: `agy-3p` is gated on both `3p-*` windows and active `agy` (`gemini-*` / `FailedRun`) holds, while `agy` remains gated on `gemini-*` only. When quota fan-out lands, it keeps that conservative coupling unless a quiet-account bracketed check confirms zero auxiliary Gemini consumption.
5. **Accounting.** Runs are attributed to driver `agy-3p` plus the observed model id. Usage is tokens in the classes Antigravity reports, never dollars and never credits. `agy-3p` is its own experiment population: neither `claude` nor `agy`.
6. **Qualification.** Claude captures now support the observed launcher, rules, permission, transcript, usage and Stop paths. They are documented evidence, not yet implementation regression fixtures or full registration qualification. The capture ledger gates the code; an end-to-end ledger on a real isolated engine informs the repo owner's decision to fund the share.

## Goals

- Make the "Claude and GPT models" quota group usable as additional capacity, chiefly while Claude Code's own quota is tight.
- Exhaustion of one Antigravity quota group never blocks dispatch to the other.
- The repo owner controls the share of traffic explicitly; nothing reaches the new models until a share is funded or a run is pinned.
- A run's usage is attributed to the allowance that paid for it, and is visible in the app as well as in `boss cost`.
- Nothing Boss relies on from the harness (prompt delivery, hooks, permission guard, transcript parsing, token capture, Stop handling) is assumed to hold for a Claude model because it holds for a Gemini model.

## Non-goals

- Changing any existing share, default model, or the behaviour of the `claude`, `codex`, `grok` or `agy` drivers.
- Dispatching GPT models through Antigravity in v1. CLI 1.5.23's authenticated catalogue contains no GPT entry; the older `gpt-oss-120b-medium` listing establishes no current availability or mapping to a Boss Codex tier.
- Design-tier and investigation-tier executions on `agy-3p` in v1 (the group offers no model at the tier Claude Code uses for them).
- Adding `agy-3p` to the PR-review or automation-triage pools, or to the pre-merge reviewer pair.
- Automatic spill-over, a per-vendor share, or a dollar estimate for subscription-billed runs.
- Background quota polling. Quota reads stay as lazy as mono#4184 leaves them.

## Background and evidence

### What the provider exposes

Antigravity's "Models & Quota" view for the repo owner's account on 2026-12-03 shows two separately labelled groups, each with a weekly and a five-hour window. Whether Claude consumes only its labelled group still requires measurement:

| Group                 | Models listed                        | Weekly remaining | Five-hour remaining |
| --------------------- | ------------------------------------ | ---------------- | ------------------- |
| Gemini models         | Gemini 4 Neon, Carbon, Hydrogen, ... | 99.04%           | 96.13%              |
| Claude and GPT models | Claude Opus 5.5, Claude Sonnet 5.5   | 100%             | 100%                |

`agy --print /usage` reports the same data as buckets `gemini-weekly`, `gemini-5h`, `3p-weekly` and `3p-5h`. The fixture in the repository (`engine/driver-quota/src/agy_usage_fixture.json`) contains `3p-weekly` but no `3p-5h` bucket. The quota-exhausted error an Antigravity run prints ("Individual quota reached ... Resets in 52h32m50s") names no group.

The investigation's original live response includes `3p-5h`, with both third-party fractions `1` and reset `1970-01-01T00:00:00Z`. The recapture reports active third-party resets `2026-12-11T17:35:23Z` and `2026-12-04T22:35:23Z`, and declining fractions across both model sequences. Preserve each observation as reported; neither a past timestamp nor an absent bucket provides a future reset estimate. A local `/usage` invocation reports zero model turns and has no observed model identity.

### What Boss does today

- A driver is a string slug. `DriverRegistry` maps slug to driver; `work_executions.driver` persists it; the traffic split, quota exhaustion, availability, health notices, probe reservations, quota entries and experiment scopes are all keyed on it.
- `DriverTrafficSplit` holds four shares that sum to 100. A share of 0 is off for allocated work (mono#3857); task pins, product defaults and pool kinds bypass the split. Allocation renormalises the configured split over the drivers that are eligible and not exhausted ("effective routing").
- The `agy` driver dispatches Gemini families only. Its menu's ownership predicate rejects `claude-opus-5-5-high` and `gpt-oss-120b-medium`, with tests pinning that, and a comment in `engine/driver/src/agy.rs` says not to dispatch Claude or GPT ids through it.
- Model-name predicates decide which driver owns a model override. Claude's predicate matches any id containing `claude`, so Antigravity's own Claude ids are already claimed by the `claude` driver.
- Quota exhaustion is one record per driver slug. A Gemini-group exhaustion therefore blocks all of `agy`.
- Cost classification refuses to price `agy` and `grok` runs by **driver**, before the model-name price table is consulted. That table matches by substring, so a model named `claude-opus-5-5-high` on an unlisted driver would be priced at Anthropic API rates.
- Experiment applicability is by driver slug, taken from the first driver of a PR family. The registered scopes are `claude` only (several) and `claude` plus `codex` (one). None names `agy`.

### What mono#4184 added

mono#4184 gives each driver quota reading a list of windows. Each window carries its model group and an `applies_to_dispatch` flag; only flagged windows count toward the driver's availability. Its Antigravity parser keeps every bucket of both groups under the single `agy` entry, flags only `gemini-*` buckets, and leaves the Claude/GPT group display-only. `record_quota_snapshot` turns an exhausted flagged window into a per-driver hold, a healthy read clears only a quota-read hold, and waiting rows are re-decided. A companion recovery chain is in progress in the engine (provider admission probes, then automatic and manual recovery through `bossctl`, then a re-check button in the app). Every part of both is keyed on the driver slug.

## Alternatives considered

### A. A model choice inside `agy`, with a Sol-style sub-split

Keep one `agy` driver, add Claude families to its menu, and add a percentage that sends a fraction of `agy` executions to a Claude model, as `codex_sol_percentage` does for Sol.

Rejected for three checkable reasons:

1. It cannot express the configuration this work exists for: Gemini at 0% and Antigravity-hosted Claude funded. A sub-split is a fraction of the parent share, so funding the child funds the parent.
2. Exhaustion, availability, health notices, probe reservations, mono#4184's quota entries and the recovery chain are keyed by slug. Per-group state inside one slug needs a second key threaded through all of them, several of which are being changed in open pull requests.
3. It puts two model vendors in one experiment row. Per-driver experiment deltas for `agy` would average Gemini and Claude runs, which is the driver-mix failure that retired `claude_lean_environment`.

The Sol precedent does not transfer. Sol and Astra draw on one Codex allowance and form one population; the sub-split only chooses a model. Here the two sides differ in exactly the properties a slug carries: allowance, availability and population.

### B. One slug per quota group (chosen)

`agy` for the Gemini group and `agy-3p` for the Claude/GPT group, both implemented by the Antigravity driver. Described under [Chosen approach](#chosen-approach).

### C. One slug per vendor (`agy-claude`, `agy-gpt`)

Rejected. Two shares would draw on one allowance, so each would exhaust the other, and the rule "one slug's availability is independent of any other's" would be false by construction. It would also reserve a share for GPT when the current authenticated catalogue contains none. A later qualified GPT model joins `agy-3p` as a model.

### D. A second backend of the `claude` driver

Treat Antigravity as another way to reach Claude: when Claude Code is exhausted, run the same Claude model through Antigravity under driver `claude`.

Rejected. The harness, billing, lifecycle and capability set all differ: Antigravity does not provide the command-outcome observation that conflict resolution and CI remediation require, its transcript and token classes differ, and its usage is subscription quota rather than Claude Code usage. Usage rows, experiment arms and capability checks keyed on `claude` would silently cover two different things. The Kiro design settled the same question the same way: "a Claude model reached through Kiro is still driver `kiro`, with Kiro billing and lifecycle."

### E. Automatic spill-over from Claude Code

Considered as a traffic rule rather than a representation, and rejected for v1 under [Traffic assignment](#traffic-assignment).

## Chosen approach

### Representation

**Invariant (amended for conservative pre-registration gating): one routable slug dispatches models from exactly one quota group, and maps to one independently exhaustible provider allowance except where consumption independence is unconfirmed.** Two slugs may share a harness, a binary, a login and a code path. Because quiet-account measurement has not yet ruled out auxiliary Gemini consumption during Claude-group runs, `agy-3p` carries a conservative coupling at registration: any active `agy` hold (including `gemini-*` quota-read holds and `FailedRun` holds) also withholds `agy-3p`, while `3p-*` / `agy-3p` holds withhold `agy-3p` only. Relaxing that one-way gate requires a recorded quiet-account bracketed check confirming zero auxiliary Gemini spend.

Consequences that follow from the invariant rather than from extra mechanism:

- A failed run's quota error is attributed to the run's slug. The error text names no group, and it does not need to.
- Per-slug exhaustion, availability, notices, probe reservations and recovery separate the two groups with no change of key.
- A share in the split is a share of one allowance, so "0% is off" keeps its meaning.

`agy-3p` mirrors the provider's own bucket prefix (`3p-weekly`, `3p-5h`). Once persisted in `work_executions.driver` the slug is a shipped identifier and is not renamed.

**Harness becomes an explicit, non-persisted attribute.** `DriverDescriptor` gains a `harness` value. For the four existing drivers it equals the slug; for `agy-3p` it is `agy`. Today about thirty non-test Rust files outside the Antigravity driver module name the `agy` slug, and several of those comparisons mean "runs on the Antigravity harness" rather than "is the Gemini share": live-background-task detection (`engine/app/src/app/broadcasts.rs`), the durable transcript store (`engine/driver/src/transcript_store.rs`), native transcript conformance, the home-retention label in `bossctl`, and the quota probe. A second slug would silently fall into each one's "not Antigravity" branch. Every such site is classified as one of three kinds and changed accordingly:

| Kind       | Meaning                                                                                | Keyed on after this work |
| ---------- | -------------------------------------------------------------------------------------- | ------------------------ |
| Harness    | Depends on the CLI, its transcript, hooks, home or probe                               | `descriptor().harness`   |
| Allowance  | Depends on which quota the run draws on (split, exhaustion, quota entry, pricing gate) | slug                     |
| Population | Depends on which runs are comparable (experiments, reviewer eligibility)               | slug                     |

The sweep lands before the new slug exists and changes no behaviour. A registry-driven test then asserts that every registered driver whose harness is `agy` resolves each harness-keyed behaviour, so a later slug cannot regress it. This sweep is the main cost of the chosen representation and is accepted in exchange for not adding a second key to quota state.

### Models and auto-selection

Under split allocation an execution has no vendor until a driver is chosen; the chosen driver's menu then maps effort and reasoning to one of its own models. "Mapping Claude tiers onto Antigravity" therefore only arises for pins, product defaults and overrides that name a model.

| Request                                                       | Result on `agy-3p`                                                                   |
| ------------------------------------------------------------- | ------------------------------------------------------------------------------------ |
| Standard reasoning                                            | Claude Sonnet 5.5, effort mapped to the rung suffix, clamped to the family's ceiling |
| Investigation reasoning (within an implementation run)        | Claude Opus 5.5, same rung mapping                                                   |
| Driver pin with alias `sonnet` or `opus`                      | The corresponding family                                                             |
| Driver pin with an exact Antigravity catalogue id in the menu | Used verbatim                                                                        |
| Product default model that the driver does not own            | Falls back to the driver's default, as for every non-Claude driver today             |
| `fable`, `haiku`, any `gpt-*` id, any Gemini id               | Refused as an incompatible model; never substituted                                  |
| Design-tier or investigation-tier execution                   | Not eligible in v1 (`design_investigation_model` is unset, as for Grok)              |
| Codex tiers (`gpt-6-astra`, `gpt-6.1-sol`)                    | No mapping; that work stays on `codex`                                               |

The authenticated CLI 1.5.23 catalogue fixes the six candidate IDs:

| Family | Exact IDs                                                                     |
| ------ | ----------------------------------------------------------------------------- |
| Sonnet | `claude-sonnet-5-5-low`, `claude-sonnet-5-5-medium`, `claude-sonnet-5-5-high` |
| Opus   | `claude-opus-5-5-low`, `claude-opus-5-5-medium`, `claude-opus-5-5-high`       |

Choose Trivial → `low`, Small → `medium`, and Medium/Large/Max → `high` for either family. All six IDs now pass cube/scratch rules and progression in ID-only form and execute through the production launcher with matching `--effort`. This supports the existing mapping's available rungs, not a claim about comparative reasoning quality. Do not invent unsuffixed vendor IDs, `xhigh` or `max` rungs, or copy Gemini's ceilings. The captured IDs are final for this CLI/catalogue; overall registration still waits on the open qualification rows.

The launcher's contradiction check currently uses the Gemini-specific `model_id_rung`. Before adding Claude, use a shared family-aware resolver or equivalent group-specific validation so requested, launched and recorded effort agree; accepting a Claude string without checking a conflicting `--effort` is insufficient.

**An unpinned model override never selects `agy-3p`.** Two existing rules would otherwise send Claude-pinned work to Antigravity without anyone asking: the eligibility filter keeps every driver whose menu owns the override, and the effort resolver, given a task-level model on an engine-default driver, swaps to the lexicographically smallest slug whose menu owns the model, which for any slug starting `agy` sorts before `claude`. Override-driven driver selection therefore considers a model's native owner only. `agy-3p` is reached through its split share or a driver pin, and a model named alongside that pin is then checked against the `agy-3p` menu.

Three existing rules encode the old premise and change in the same pull requests that change the premise: the `agy` menu tests that pin "Antigravity rejects Claude ids" (still true for `agy`, newly false for `agy-3p`), `validate_driver_model_pair` in the CLI (rejects any non-`claude` driver paired with a Claude alias), and `check_model_driver_compatibility` at spawn.

### Traffic assignment

- **Share.** `DriverTrafficSplit` gains a fifth share, `agy-3p`, default 0. It is appended at the end of the bucket line, so adding it at 0% moves no existing bucket assignment. A stored four-share setting decodes with the new share at 0, following the stored-row migration precedent from the `agy` share.
- **Controls.** `bossctl dispatch traffic-split` gains the share; the Driver Traffic panel gains a row and a colour; effective routing and its exclusions list show the slug like any other.
- **Pins.** A task or product driver pin reaches `agy-3p` at 0%, exactly as pins reach any 0% driver. A pinned run waits when `agy-3p` is exhausted; it is never rerouted.
- **Capabilities.** The capability set is a property of the harness, so `agy-3p` declares what `agy` declares. It lacks command-outcome observation, so conflict resolution and CI remediation stay Claude-only. Pool kinds stay pinned to `claude`. The reviewer pair is unchanged.
- **No sub-split.** There is no Sol-style percentage inside `agy-3p`; model choice within the slug follows effort and reasoning.

**Spill-over: explicit share only in v1.** Effective routing already renormalises the configured split over available drivers. With `claude` and `agy-3p` both funded, an exhausted `claude` hands its share to the remaining funded drivers in proportion; with only those two funded, `agy-3p` absorbs all of it. That is the absorption this work wants, and it is governed by a number the repo owner set.

An additional automatic rule (route to `agy-3p` when `claude` is exhausted, whatever its share) is rejected for v1 because it would:

1. Make 0% no longer mean off, reversing mono#3857 for one driver.
2. Move load onto the least-observed harness exactly when Claude Code is unavailable to cover its failures.
3. Make `agy-3p` enrolment correlate with Claude Code's quota state, a confound no experiment row could separate.

It would not apply to pinned work under any design: a pin that waits is an existing guarantee. A separately configured "standby share that applies only while Claude Code is exhausted" would keep 0% honest and is recorded as a deferred entry; it should be decided after the acceptance ledger has evidence.

### Quota

**One read, two entries, conditional on measured consumption.** The Antigravity quota probe still runs `agy --print /usage` once. Its result fans out into two driver quota entries:

| Entry    | Windows                      | Summary window  |
| -------- | ---------------------------- | --------------- |
| `agy`    | `gemini-weekly`, `gemini-5h` | `gemini-weekly` |
| `agy-3p` | `3p-weekly`, `3p-5h`         | `3p-weekly`     |

Each window appears under exactly the entry whose dispatch it gates, and is flagged `applies_to_dispatch` there. mono#4184's parser rule ("flag buckets whose id starts with `gemini-`") becomes a bucket-prefix-to-entry mapping; an unrecognised group stays visible under `agy` as display-only and is logged, so a new provider group cannot silently gate dispatch. A probe failure or malformed read fans out to both entries. Both entries carry the same observation time, and the per-driver freshness rule applies to each.

Bracketed captures on Antigravity 1.5.23 confirm that both Sonnet 5.5 and Opus 5.5 decrement `3p-weekly` and `3p-5h` and transition both buckets from `1970-01-01T00:00:00Z` to real future reset timestamps. However, concurrent Gemini worker traffic ran on the shared account during those brackets, so zero auxiliary Gemini consumption is not yet established. **Pre-registration resolution (2026-12-06):** registration adopts the conservative gating option and amends the representation invariant above rather than assuming independence. In the interim before quota fan-out lands, `record_quota_snapshot` mirrors exhausted `3p-*` windows from the `agy` reading onto `agy-3p`, and `available_drivers` / `driver_availability` withhold `agy-3p` whenever either `agy-3p` or `agy` has an active hold (including `gemini-*` windows and `FailedRun` holds). Quota fan-out must preserve conservative gating of `agy-3p` on both `3p-*` and `gemini-*` windows unless a quiet-account bracketed check (idle drift control plus Gemini-only and Claude-only brackets with reporting settled and no concurrent Gemini sessions) confirms zero auxiliary Gemini spend. Shared authentication failure affects both routes regardless of quota independence. Keep the existing lazy-read, freshness, recovery and hold semantics.

The recapture brackets both families and includes repeated readings. Third-party fractions decline and then hold steady, but Gemini also moves, including between families when no capture model turn ran. Reset timestamps remain unchanged. This active-account sample establishes neither independence nor coupling; no dispatch-gating change is justified by those deltas. A controlled interval is still required before registering independent allowances. Do not exhaust quota to force evidence.

Everything downstream is mono#4184's code running per slug, unchanged: the binding window is the latest reset among exhausted flagged windows, a healthy read clears only a quota-read hold with no probe owner, a fresh exhaustion revokes a probe reservation, and waiting rows are re-decided. Weekly and five-hour windows need no new handling because the window list already carries both. The only structural edits are the entry order constant (`DRIVER_QUOTA_ORDER`) and the fan-out.

**Failed-run signal.** A quota error from a run is recorded against the run's slug by the existing per-driver path. It needs no group parsing because of the representation invariant.

**Recovery chain.** The in-progress chain (admission probes, automatic and manual recovery, the app's re-check) is slug-keyed, so it gains per-group behaviour by acquiring a second slug. One requirement is stated here so that it is not left implicit: an admission probe for a slug on the Antigravity harness must exercise a model from that slug's group. A probe that omits the model flag tests the Gemini group whichever slug asked, and would clear or keep an `agy-3p` hold on Gemini evidence. Quota notices need nothing new: the health issue is already one per blocked driver and names the binding window as "group: label".

**Ordering.** mono#4184 is on `main`, so the quota entry in the breakdown extends its types in place. It does not copy, fork or re-derive them. If the recovery chain lands first, the quota entry carries the per-slug probe model; if the quota entry lands first, the chain's probe work does. Whichever is second forward-ports rather than replaces.

### Accounting

- **Attribution key.** Driver slug `agy-3p` from the launch record plus the model id observed in the transcript. Harness is a function of the slug and is not stored. Driver answers "which allowance paid", model answers "which model ran", harness answers "which CLI ran it".
- **Unit.** Tokens, in the classes the Antigravity transcript reports: input, cache read and output. Classes it does not report stay absent rather than zero. A run whose rows name more than one model keeps the existing mixed-model treatment.
- **No dollars.** `agy-3p` joins the driver-keyed subscription gate that already covers `agy` and `grok`, ahead of the model-name price table. A test pins that a Claude-named model on `agy-3p` is never priced at API rates. The Kiro design states the same rule for the same reason.
- **No credits.** Antigravity reports quota as percentages of a window, not credits. Boss does not derive credits or tokens from percentages. Quota consumption is visible as the per-slug quota windows.
- **Input convention.** Add `agy-3p` as fresh input with separate cache reads. Sonnet's native sums (input 6983, cache read 23213, output 249) match its JSON usage; Opus's sums (6948, 23183, 248) do too. Reported totals are 7232 and 7196 respectively, excluding cache reads. Do not subtract cache reads from input again. Native thinking/cache-write fields were absent and remain unavailable; JSON thinking 0 does not establish per-step zeroes.
- **In the app.** The Token Usage window shows `agy-3p` as its own driver series with its own label and the subscription note in place of a dollar figure. Settings shows its quota windows as its own row. `boss cost` shows the same split by driver, and by model within driver.
- **Model-only groupings.** A view grouped by model alone may place an Antigravity-hosted Claude run beside a Claude Code run of a similarly named model. Dollar totals never include `agy-3p` runs; they appear as unpriced with their cause.

**Experiments: `agy-3p` is its own population.** It is not `claude`: the claude-scoped treatments change the Claude Code harness (its environment, its prompts, its hooks), none of which exist under Antigravity. It is not `agy`: the model vendor differs, and with it output style, tool use and token profile. Concretely:

- An experiment scoped to `claude` marks an `agy-3p` family not applicable. The same holds for the one scoped to `claude` and `codex`.
- A future experiment scoped to `agy` does not implicitly include `agy-3p`; a scope names each slug it covers.
- An unscoped experiment enrols `agy-3p` families and compares them against control within `agy-3p`, under the existing minimum of fifteen families per arm.
- A family's population is its first driver, as today.

### Harness parity and qualification

The rules, progression and quota diagnostics accept optional `--model <vendor-id>`, retain the authenticated catalogue, version and binary SHA-256, and separate requested from observed identity. The unchanged default-model control now passes after mono#4219 and remains Gemini evidence only. The recapture records 28 explicit-Claude sessions plus that control and five no-turn quota reads, all exit 0. Every Claude session exclusively observes its requested ID. Synthetic wiring tests are not live qualification, and the original failed control is retained historically. The investigation fills every row below with observed, not observed or not obtainable evidence and reasons; observed subsets must not be expanded to unmeasured cases:

| Boss relies on        | What could differ for a Claude model                                           | Failure if unverified                                     |
| --------------------- | ------------------------------------------------------------------------------ | --------------------------------------------------------- |
| Model ids and effort  | Rung suffixes, whether `--effort` is honoured or encoded in the id             | Launch fails or runs at the wrong effort                  |
| Prompt delivery       | Log markers that gate the bracketed paste                                      | Brief never delivered                                     |
| Hook adapter tool map | Tool names and argument keys the model emits                                   | Unknown tools are denied (fail-closed), so the run stalls |
| Rules root            | Whether `AGENTS.md` under the rules root is loaded                             | Worker runs without Boss rules                            |
| Permission guard      | Review-mode prompts, progression verbs                                         | Hang at an unanswered prompt                              |
| Transcript parsing    | Row shapes, thinking rows, tool calls matched by position                      | Wrong tool results attributed; parse failure              |
| Token capture         | Field names, net versus gross input, mixed-model rows                          | Wrong or missing usage                                    |
| Stop handling         | Idle signal, termination reasons, Esc recovery, background commands            | Run never completes, or completes early                   |
| Error vocabulary      | Quota, rate-limit and overload wording, reset text                             | Exhaustion unrecognised; no hold recorded                 |
| Quota independence    | Whether a Claude run also spends Gemini quota; presence of `3p-5h`             | Holds recorded against the wrong group                    |
| Account terms         | Whether automated use of third-party models is within the subscription's terms | Recorded as a risk for the repo owner                     |

Qualification has two studies, and they do different jobs:

1. **Capture study — chooses.** The post-fix diagnostics and isolated launcher captures now supply committed redacted artifacts for Sonnet and Opus. They establish execution of the six IDs, the chosen rung forms and fresh-input convention, and support reuse of the observed adapter/transcript/Stop paths. Independence, genuine provider errors and unreported token classes remain explicit gaps. The study gates driver code and registration according to that evidence; its passing subsets do not silently close the remaining rows.
2. **End-to-end ledger — validates.** After registration at 0%, pinned executions run through a real isolated engine to merged pull requests and are recorded in an acceptance ledger. Fixture-driven tests cannot find integration faults between allocation, launch, hooks, completion and accounting; only the genuine path can.

The ledger sits at the end, so it gates only what comes after it: the repo owner's decision to fund the share. It does not gate registration, and it cannot hold back pinned runs, which reach a 0% driver by design. The Antigravity precedent is recorded honestly: its ledger had no completed entries when traffic was opened on 2026-11-21. This design does not pretend the ledger is enforced. It asks that the ledger exist and be current, so the decision is informed.

### Input and harness decisions from the investigation

- **Prompt input:** retain the production bracketed-paste launcher. All eight interactive captures record one readiness/paste/submit sequence and exactly one accepted initial brief. Low/medium/high standard and high reviewer sessions execute subsequent inputs. This is local PTY/launcher evidence, not a production engine or Ghostty acceptance run.
- **Settings verifier:** the post-mono#4219 control and every model-session log pass structural verification with `V2Migrated:false`. Preserve comparison of every allow/deny/ask entry and permission preset, and rejection of dropped rules, unknown fields, missing hooks or authentication. No policy relaxation is indicated.
- **Hook adapter:** reuse the observed `read_file`, `write_file`, `run_command`, `define_subagent` and `invoke_subagent` mappings and retain denial of `manage_task`. Both reviewer captures attempted and were denied native and shell writes; no output file was created. Standard allowed calls completed without dialogs. No positive approval-dialog interaction or native `edit_file` call was observed; do not generalize beyond the captured map or add speculative spellings.
- **Transcript:** keep the Antigravity native dialect regardless of vendor. Production replay accepted all 31 retained streams, including repeated calls/results, reviewer denials, background notices, children and multiple turns. Add regression fixtures from these captures. Thinking records and mixed-model streams were not observed; preserve existing missing/mixed treatment without calling it live-qualified.
- **Usage:** use fresh input plus separate cache reads, supported by exact native/JSON reconciliation for both families. Preserve missing categories and mixed-model attribution. Per-step thinking/cache-write fields were absent; no support for invented fields or synthetic zeroes is justified.
- **Stop:** retain parent identity and `fullyIdle` gating. Production replay emits no boundary for child or non-idle Stops, and one for each idle parent Stop. Esc interrupted the foreground turn while the background command survived; a recovery reply was non-idle until that command finished. Only `NO_TOOL_CALL` was captured, with no `USER_CANCELED` hook. No new termination vocabulary is justified; retain unknown reasons as diagnostic `Other`.
- **Errors:** no genuine quota, throttle or overload error occurred. Keep those rows open and preserve their separate categories; permission denials are not provider exhaustion. Add third-party classifier wording only from genuine errors with reset/retry evidence. A 429 alone does not prove weekly exhaustion, and quota must not be exhausted to manufacture a fixture.

Before registration, implement the family-aware effort resolver and captured regression fixtures, the harness/native-owner/startup prerequisites and the driver-keyed unpriced accounting gate with the now-observed input convention. No new adapter spelling, transcript dialect or Stop reason is required by the measured cases. Controlled quota evidence and genuine provider-error coverage remain open qualification gates; account terms remain a recorded risk. Both models' overall verdict is not qualified for registration.

### Rollout

No entry funds allocated traffic. The new slug is registered at 0%; a fresh install and a migrated install both read 0. Registration is **not inert for pinned work**, so ownership rules, capability checks, startup enforcement and the accounting gate must precede it. Only the repo owner funds the share, through the Driver Traffic panel or `bossctl dispatch traffic-split`. Rollback is setting the share back to 0, which stops allocated work immediately and leaves pins and history intact.

## Risks / open questions

- **Cross-group consumption.** If a Claude-model run also spends Gemini quota (for example through auxiliary calls), a hold could land on the wrong slug. The capture study confirmed `3p-weekly` and `3p-5h` spend, but concurrent Gemini worker traffic on the shared account confounded the Gemini-bucket delta, so zero auxiliary Gemini spend is not yet proven. **Mitigation in force at registration (2026-12-06):** `agy-3p` is conservatively gated on both `3p-*` windows and active `agy` (`gemini-*` / `FailedRun`) holds, and the independence invariant is amended accordingly. Relaxing that coupling requires a quiet-account bracketed check; quota fan-out preserves conservative gating otherwise. A wrongly attributed failed-run hold self-heals through the existing re-probe interval.
- **Missing five-hour bucket.** The older fixture has no `3p-5h`; the current live capture does. An absent bucket means unknown/not reported, never full allowance and not by itself a malformed read.
- **Error wording.** Claude-group quota and overload messages remain unrecorded after the recapture. An unrecognised message means no hold and repeated failing dispatch. Capture genuine errors when encountered; do not exhaust quota to provoke one or classify permission denials as provider errors.
- **Harness sweep misses a site.** A literal slug comparison left behind degrades `agy-3p` silently. Mitigated by the registry-driven test, not by review alone.
- **Shared login.** Both slugs use one Antigravity login. A credential failure takes both down; quota separation does not imply credential separation.
- **File overlap with work in flight.** The split files overlap with Kiro's registration; the quota files overlap with the recovery chain; the experiment registry overlaps with mono#4169. Orders are fixed in the breakdown.
- **Provider change.** The groups, bucket ids and listed models are the provider's and can change without notice. Unknown buckets stay display-only and are logged.
- **Account terms.** Whether subscription terms cover automated use of the third-party group is a question for the repo owner, carried from the Antigravity design's risk list.
- **Design tier.** Leaving `agy-3p` out of design and investigation executions is a v1 choice, not a finding. It is one menu field to revisit once the ledger shows how Opus performs under this harness.

## Proposed implementation task breakdown

Breakdown size: 12 entries (9 in-scope, 3 deferred) — a capture study and a behaviour-neutral harness sweep, then the driver, its ownership rules and its accounting gate before registration at 0%, then quota fan-out, app surfaces and end-to-end acceptance, spanning the driver, allocation, quota and accounting subsystems plus the macOS app.

Estimates include tests and build plumbing and stay within 25 files and 1,500 changed lines per entry, under the repository's 30-file limit. No entry funds a share.

Order and parallelism:

- The capture study and the harness sweep have no dependencies and run in parallel.
- The ownership rules and the accounting gate both follow the driver entry and run in parallel; both must merge before registration, because a pinned run reaches a registered driver at 0%.
- After registration, the quota entry and the app entry run in parallel. The quota entry owns `DriverQuotaSection.swift`; the app entry owns `SettingsView.swift` and the Token Usage files.
- Registration edits the same split files as Kiro's registration entry. Whichever merges second forward-ports the first's share rather than replacing the struct.
- The quota entry builds on mono#4184, which has merged. It shares `driver_exhaustion.rs` and the quota crate with the recovery chain; the later of the two forward-ports.
- The accounting gate touches `engine/feature-flags/src/experiments.rs`, as does mono#4169; the later of the two forward-ports.

### Qualify Claude models under the Antigravity harness

The model-selecting probes and post-fix capture pass are complete. The linked investigation records all six IDs, both rules layouts, progression, production-launcher sessions, interactive reviewer denials, Stop/recovery, native/JSON usage and all quota buckets. It keeps each unavailable or unobserved parity case explicit, and this design incorporates the observed IDs/rungs and input convention. Overall registration qualification remains open for the reasons above.

Major deliverables:

1. Probes that take a model argument, with isolation unchanged.
2. Investigation report and redacted artifacts covering every row of the parity table.
3. Amendment to this design: final ids and rungs, input convention, quota independence, and the adapter, transcript and error changes required.

Likely changed files:

- `tools/boss/engine/driver/bin/agy_rules_probe.rs`
- `tools/boss/engine/driver/bin/agy_progression_probe.rs`
- `tools/boss/engine/driver/bin/agy_quota_probe.rs`
- `tools/boss/engine/driver/src/agy/rules_probe.rs`
- `tools/boss/engine/driver/src/agy/progression_probe.rs`
- `tools/boss/engine/driver/src/agy/quota.rs`
- `tools/boss/engine/driver/src/agy/probe_capture.rs`
- `tools/boss/engine/driver/src/agy/probe_isolation.rs`
- `tools/boss/docs/investigations/agy-claude-model-qualification.md` (new; all redacted artifacts embedded in the document)
- `tools/boss/docs/designs/route-work-to-antigravity-s-claude-and-gpt-models-with-their-own-quota-and-accounting.md`

Estimated size: ~13 files / ~1,400 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Key Antigravity-harness behaviour on a harness attribute

Add `harness` to `DriverDescriptor` and move every comparison that means "runs on the Antigravity harness" from the literal slug to it. Classify each of the roughly thirty files that name the `agy` slug as harness, allowance or population, change the harness ones, and leave the others on the slug. No behaviour changes: there is still one slug per harness when this merges. Add the registry-driven test that every driver with harness `agy` resolves each harness-keyed behaviour.

Major deliverables:

1. `harness` on the descriptor for all four drivers, with a helper predicate.
2. Harness-keyed sites converted, with the classification recorded in the pull request.
3. Registry-driven coverage test.

Likely changed files:

- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/agy.rs`
- `tools/boss/engine/driver/src/claude.rs`
- `tools/boss/engine/driver/src/codex.rs`
- `tools/boss/engine/driver/src/grok.rs`
- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/engine/driver/src/transcript_store.rs`
- `tools/boss/engine/app/src/app/broadcasts.rs`
- `tools/boss/engine/core/src/conformance/native_transcript.rs`
- `tools/boss/engine/core/src/conformance/mod.rs`
- `tools/boss/engine/core/src/interrupt_recovery.rs`
- `tools/boss/engine/core/src/agy_quota_probe.rs`
- `tools/boss/engine/core/src/host_capability_probe.rs`
- `tools/boss/engine/core/src/events_socket.rs`
- `tools/boss/engine/execution-runner/src/runner/pane_spawn.rs`
- `tools/boss/engine/completion/src/codex_unobserved_command.rs`
- `tools/boss/bossctl/src/homes.rs`

Estimated size: ~19 files / ~600 changed lines

Effort hint: medium

Dependencies: none

Scope: in-scope

### Add the `agy-3p` driver and its Claude model menu

Parametrise the Antigravity driver by quota group and add a second descriptor, slug constant and model menu for the Claude/GPT group, built from the qualification fixtures. Apply the adapter, transcript and error-vocabulary changes the study found, each with a recorded fixture. The driver is not registered, so nothing can dispatch to it. The `agy` menu and its tests are unchanged; new tests pin that `agy-3p` owns only its captured Claude ids and refuses Gemini, GPT, `fable` and `haiku`.

Major deliverables:

1. Group-parametrised driver with the `agy-3p` descriptor and slug constant.
2. Claude model menu: families, rung mapping, aliases, ownership predicate, no design or investigation model.
3. Fixture-driven goldens for launch command, transcript, token capture, Stop handling and error classification with Claude models.

Likely changed files:

- `tools/boss/engine/driver/src/agy.rs`
- `tools/boss/engine/driver/src/agy/model_menu.rs`
- `tools/boss/engine/driver/src/agy/model_menu_3p.rs` (new)
- `tools/boss/engine/driver/src/agy/pane_command.rs`
- `tools/boss/engine/driver/src/agy/classify_error.rs`
- `tools/boss/engine/driver/src/agy/transcript.rs`
- `tools/boss/engine/driver/src/agy/hooks.rs`
- `tools/boss/engine/driver/src/agy/adapter.py`
- `tools/boss/engine/driver/src/agy/turn_boundary.rs`
- `tools/boss/engine/driver/src/agy/testdata/*` (~6 files)
- `tools/boss/engine/driver/BUILD.bazel`
- `tools/boss/engine/core/src/conformance/agy_goldens.rs`
- `tools/boss/engine/core/src/conformance/fixtures.rs`
- `tools/boss/protocol/src/types/driver_split.rs`

Estimated size: ~20 files / ~1,300 changed lines

Effort hint: large

Dependencies: Qualify Claude models under the Antigravity harness; Key Antigravity-harness behaviour on a harness attribute

Scope: in-scope

### Restrict model-override driver selection to native owners

Make override-driven driver selection consider a model's native owner only, so an unpinned Claude override can never select `agy-3p`, and accept a Claude alias or captured id when the driver pin is `agy-3p`. Sweep the rules and tests that pin the old premise in this same change: the allocation eligibility filter, the effort resolver's owner swap, the CLI's driver and model pair validation, and the spawn-time compatibility check. Tests use a registry that contains `agy-3p`, since the production registry does not yet.

Major deliverables:

1. Native-owner rule in eligibility and in the effort resolver, with tests for an unpinned override, a driver pin with alias, and an unsupported model.
2. CLI validation and spawn-time compatibility updated, with the tests that pinned the old rule revised.

Likely changed files:

- `tools/boss/engine/effort/src/lib.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/tests.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/cli/src/data.rs`
- `tools/boss/cli/src/work_update_args.rs`
- `tools/boss/engine/driver/src/lib.rs`
- `tools/boss/engine/driver/src/registry.rs`

Estimated size: ~10 files / ~500 changed lines

Effort hint: medium

Dependencies: Add the `agy-3p` driver and its Claude model menu

Scope: in-scope

### Keep `agy-3p` usage unpriced and make it its own experiment population

Add `agy-3p` to the driver-keyed subscription gate ahead of the model-name price table, and to the input-convention table with the value the capture study recorded. Pin with tests that a Claude-named model on `agy-3p` is never priced, that a claude-scoped experiment marks an `agy-3p` family not applicable, and that an `agy` scope does not include it. Give `boss cost` the driver label. Update the usage and experiment docs.

Major deliverables:

1. Pricing gate and input convention for `agy-3p`, with the never-priced test.
2. Experiment applicability tests for the three scope cases.
3. `boss cost` label and documentation.

Likely changed files:

- `tools/boss/engine/usage-report/src/classify.rs`
- `tools/boss/engine/core/src/cost_pricing.rs`
- `tools/boss/engine/core/src/cost_report.rs`
- `tools/boss/engine/core/src/run_cost/native.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/engine/feature-flags/src/experiments.rs`
- `tools/boss/engine/execution-runner/src/runner/experiment_arms.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/docs/run-token-usage.md`
- `tools/boss/docs/token-experiments.md`

Estimated size: ~12 files / ~500 changed lines

Effort hint: small

Dependencies: Add the `agy-3p` driver and its Claude model menu

Scope: in-scope

### Register `agy-3p` as a traffic share at 0%

Register the driver and add the fifth share to the split: struct field, bucket order (appended last), renormalisation, validation text, stored-setting migration, `bossctl` flags, and the app's split model so a five-share payload decodes. Because registration makes `agy-3p` reachable by pins immediately, confirm before registering that the quiet-account quota-independence check is recorded (or record the conservative decision to gate `agy-3p` on both `3p-*` and `gemini-*` windows and amend the independence invariant). Tests pin that a fresh install and a migrated four-share setting both read 0, that no existing bucket assignment moves, that a pin reaches the driver at 0%, and that conflict resolution and CI remediation stay Claude-only. The pull request states that allocated traffic remains off until the repo owner funds the share, while pins can reach the registered driver immediately.

Major deliverables:

1. Registry entry and fifth split share with migration.
2. `bossctl` flag and the app's split model.
3. Allocation tests for zero share, pins, capabilities and bucket stability.
4. Recorded resolution of the pre-registration quota-independence prerequisite: conservative gating adopted and implemented (`agy-3p` withheld on both `3p-*` windows and active `agy` holds, with the independence invariant, Quota, and Risks sections amended above).

Likely changed files:

- `tools/boss/engine/driver/src/registry.rs`
- `tools/boss/protocol/src/types/driver_split.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/tests.rs`
- `tools/boss/engine/work-db/src/driver_allocation/traffic_split_migration.rs`
- `tools/boss/engine/work-db/src/driver_allocation/launch_flag_fold_migration.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/engine/app/src/app/tests/driver_traffic_split.rs`
- `tools/boss/engine/app/src/app/driver_availability.rs`
- `tools/boss/bossctl/src/lib.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/app-macos/Sources/DriverTrafficSplit.swift`
- `tools/boss/app-macos/Tests/BossTests/DriverTrafficSplitTests.swift`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`

Estimated size: ~17 files / ~900 changed lines

Effort hint: medium

Dependencies: Restrict model-override driver selection to native owners; Keep `agy-3p` usage unpriced and make it its own experiment population

Scope: in-scope

### Fan the Antigravity quota read out into per-group entries

Extends the quota window model that mono#4184 put on `main`. Map each `/usage` bucket to the entry whose dispatch it gates, emit one entry for `agy` and one for `agy-3p` from the single read, add `agy-3p` to the entry order, and treat an absent bucket as no window. Unknown groups stay display-only under `agy` and are logged. Tests cover: Gemini exhausted leaves `agy-3p` allocatable; the reverse; a failed probe marks both; a healthy read clears only its own slug's quota-read hold. Add a fixture with all four buckets. Show the second row in Settings. If the recovery chain's admission probe has merged, pass each slug's own model to it; otherwise record that requirement in the quota doc for the chain to pick up.

Major deliverables:

1. Bucket-to-entry fan-out and entry order, on mono#4184's window model (gating `agy-3p` on `3p-*` only if quiet-account independence is confirmed, or on both `3p-*` and `gemini-*` if coupling is observed or unconfirmed).
2. Quiet-account bracketed `/usage` verification (idle drift control plus Gemini-only and Claude-only brackets with no concurrent Gemini sessions) if not already recorded before registration.
3. Per-slug independence tests through `record_quota_snapshot` and effective routing.
4. Settings quota row for `agy-3p` and the updated quota doc.

Likely changed files:

- `tools/boss/protocol/src/types/driver_quota.rs`
- `tools/boss/engine/driver-quota/src/agy.rs`
- `tools/boss/engine/driver-quota/src/agy_usage_fixture.json`
- `tools/boss/engine/driver-quota/src/agy_usage_all_groups_fixture.json` (new)
- `tools/boss/engine/driver-quota/src/lib.rs`
- `tools/boss/engine/driver-quota/src/cache.rs`
- `tools/boss/engine/driver-quota/src/probes.rs`
- `tools/boss/engine/core/src/agy_quota_probe.rs`
- `tools/boss/engine/work-db/src/driver_exhaustion.rs`
- `tools/boss/engine/work-db/src/driver_exhaustion_tests.rs`
- `tools/boss/engine/work-db/src/quota_recovery_tests.rs`
- `tools/boss/app-macos/Sources/Settings/DriverQuotaSection.swift`
- `tools/boss/app-macos/Sources/BossDriverQuotaCapture.swift`
- `tools/boss/app-macos/Tests/BossTests/DriverQuotaSectionTests.swift`
- `tools/boss/docs/agy-driver-quota.md`
- `tools/boss/docs/dispatch-wait-reasons.md`

Estimated size: ~17 files / ~800 changed lines

Effort hint: medium

Dependencies: Register `agy-3p` as a traffic share at 0%

Scope: in-scope

### Show the `agy-3p` share and its usage in the app

Add the Driver Traffic row and colour for the new share, and give the Token Usage window the driver's label, its own series and the subscription note in place of a dollar figure. Verify with an isolated capture instance and attach the screenshots; state what was and was not verified.

Major deliverables:

1. Driver Traffic row for the fifth share.
2. Token Usage labelling and series for `agy-3p`.

Likely changed files:

- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/app-macos/Sources/TokenUsageFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageSeriesMapper.swift`
- `tools/boss/app-macos/Sources/EngineClient+Requests.swift`
- `tools/boss/app-macos/Tests/BossTests/TokenUsageFormatterTests.swift`
- `tools/boss/app-macos/Tests/BossTests/DriverTrafficSplitTests.swift`

Estimated size: ~8 files / ~350 changed lines

Effort hint: small

Dependencies: Register `agy-3p` as a traffic share at 0%

Scope: in-scope

### Verify `agy-3p` through the genuine Boss execution path

Run pinned executions on a real isolated engine, with the share at 0%, from dispatch to a merged pull request, and record each in a new acceptance ledger: allocation source, model, hooks and permission decisions, completion, captured usage, and what the quota windows showed before and after. Fix integration faults found, or record them as blockers with the evidence. Update the operational docs index. The ledger informs the repo owner's decision to fund the share; this entry does not fund it.

Major deliverables:

1. Acceptance ledger with the pinned end-to-end runs and their evidence.
2. Fixes for integration faults found on the genuine path.
3. Operational documentation for enabling, observing and rolling back the share.

Likely changed files:

- `tools/boss/docs/designs/antigravity-claude-gpt-acceptance-ledger.md` (new)
- `tools/boss/docs/operational-docs.md`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`
- `tools/boss/docs/agy-driver-quota.md`
- `tools/boss/docs/agy-worker-credentials.md`
- `tools/boss/engine/driver/src/agy/*` (~4 files) only if faults are found

Estimated size: ~9 files / ~600 changed lines

Effort hint: medium

Dependencies: Fan the Antigravity quota read out into per-group entries; Show the `agy-3p` share and its usage in the app

Scope: in-scope

### Add a standby share that applies only while Claude Code is exhausted

A separately stored, repo-owner-configured share that `agy-3p` receives only while `claude` is held for quota, so the regular share can stay at 0% and still mean off. Needs a stored setting, its exposure through the split result, the panel control, and an allocation-source value so experiment and usage rows can tell standby runs apart. To be decided after the acceptance ledger has evidence.

Major deliverables:

1. Stored standby share with allocation-source labelling.
2. Panel and `bossctl` controls.

Likely changed files:

- `tools/boss/protocol/src/types/driver_split.rs`
- `tools/boss/engine/work-db/src/driver_allocation.rs`
- `tools/boss/engine/work-db/src/driver_allocation/tests.rs`
- `tools/boss/bossctl/src/traffic_split.rs`
- `tools/boss/app-macos/Sources/DriverTrafficSplit.swift`
- `tools/boss/app-macos/Sources/Settings/SettingsView.swift`
- `tools/boss/docs/driver-traffic-and-api-key-settings.md`
- `tools/boss/protocol/src/wire.rs`
- `tools/boss/protocol/src/request_contract.rs`
- `tools/boss/engine/work-db/src/driver_allocation/traffic_split_migration.rs`
- `tools/boss/engine/work-db/src/driver_exhaustion.rs`
- `tools/boss/engine/app/src/app/driver_availability.rs`
- `tools/boss/engine/app/src/app/tests/driver_traffic_split.rs`
- `tools/boss/engine/execution-runner/src/runner/worker_spawn/traffic_split_tests.rs`
- `tools/boss/app-macos/Tests/BossTests/DriverTrafficSplitTests.swift`

Estimated size: ~18 files / ~900 changed lines

Effort hint: medium

Dependencies: Verify `agy-3p` through the genuine Boss execution path

Scope: deferred (future / not a v1 blocker) — changes what a share means under exhaustion and should follow real acceptance evidence

### Add harness and model-vendor dimensions to usage reports

Let `boss cost` and the Token Usage window group by harness and by model vendor, so "all Claude models wherever they ran" and "everything on the Antigravity harness" are one query each. Derived from the slug and the observed model; nothing new is stored.

Major deliverables:

1. Two new usage dimensions in the protocol, the report and the CLI.
2. Token Usage window grouping.

Likely changed files:

- `tools/boss/protocol/src/types/usage_report.rs`
- `tools/boss/engine/usage-report/src/classify.rs`
- `tools/boss/engine/work-db/src/cost_report_db.rs`
- `tools/boss/cli/src/cost_cmds.rs`
- `tools/boss/app-macos/Sources/TokenUsageFormatter.swift`
- `tools/boss/app-macos/Sources/TokenUsageModels.swift`
- `tools/boss/app-macos/Sources/TokenUsageSeriesMapper.swift`
- `tools/boss/protocol/src/types.rs`
- `tools/boss/engine/core/src/cost_report.rs`
- `tools/boss/engine/core/src/cost_report/outcomes.rs`
- `tools/boss/engine/rpc-reporting/src/cost.rs`
- `tools/boss/engine/work-db/src/cost_report_guide_tests.rs`
- `tools/boss/engine/work-db/src/run_rows.rs`

Estimated size: ~15 files / ~700 changed lines

Effort hint: medium

Dependencies: Keep `agy-3p` usage unpriced and make it its own experiment population

Scope: deferred (future / not a v1 blocker) — driver and model rows already answer the accounting question

### Offer a qualified GPT model on the `agy-3p` share

When Antigravity lists a GPT model worth dispatching, qualify it with the same capture study and add it to the `agy-3p` menu as a model, not as a new share. Decide then how reasoning and effort select between the Claude and GPT families.

Major deliverables:

1. Capture evidence for the GPT model under the harness.
2. Menu entry, ownership rule and fixtures.

Likely changed files:

- `tools/boss/engine/driver/src/agy/model_menu_3p.rs`
- `tools/boss/engine/driver/src/agy/classify_error.rs`
- `tools/boss/engine/driver/src/agy/testdata/*` (~4 files)
- `tools/boss/engine/core/src/conformance/agy_goldens.rs`
- `tools/boss/docs/investigations/agy-claude-model-qualification.md`

Estimated size: ~9 files / ~500 changed lines

Effort hint: small

Dependencies: Verify `agy-3p` through the genuine Boss execution path

Scope: deferred (future / not a v1 blocker) — no dispatchable GPT model is recorded in the group today
