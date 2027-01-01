# Token experiments: outcomes and decisions

A living register of every token-reduction experiment: what it is, where it stands, what the numbers say so far, and what has been decided about it. One section per experiment. Update the section, the summary table and the "as of" line whenever a flag changes, a decision is made, or a new readout is taken.

- **Why the experiments exist:** [the token-consumption investigation](investigations/token-consumption-reduction-2026-11-19.md) (recommendations R1–R10).
- **How they are built, assigned and read:** [the experiments design](designs/token-consumption-reduction-experiments.md), section 9 for the list and section 10 for the enable order.
- **How to start, split, stop and read one:** [the experiments reference](token-experiments.md), which has a full table per experiment.

**As of:** 2027-01-01, recording the decision to drop `blocking_waits`: the paused trial never recovered, and its last readout showed higher token use, slower merges and a lower merge rate. The flag was already off; the treated path and flags are now retired.

**Previous update:** 2026-12-31, recording the decision to drop `post_merge_size_eligibility`: the saving is too small, and it skips reviews that find serious problems. The flag was already off; the treated path and flags are now retired.

**Previous update:** 2026-12-28, recording that the repo owner stopped `ci_fix_detailed_brief` (failed, no meaningful effect; removal of code and flags under way). Other decisions are unchanged.

**Previous update:** 2026-12-23, recording two decisions by the repo owner from `boss cost rows` and `boss cost experiment` readouts taken that day (`investigation_routing` is adopted for every eligible run, and `ranged_reads` is dropped), and adding the registered-but-not-started entry for `review_fix_evidence_v1` (ships inert, default off). Other decisions are unchanged.

**Previous update:** 2026-12-22 15:50 CET, recording retirement to control for `min_review_changed_lines_v2` and `claude_lean_environment_v2`, with both primary switches verified off at the decision. Code removal is pending. Their all-time `boss cost experiment <key>` readouts were taken shortly before switch-off on December 22.

**Previous update:** 2026-12-15 (~00:15 CST), recording the repo owner's decisions on the 2026-12-14 ~23:57 CST readout (`boss cost experiment <key>` and `boss cost review-yield --experiment <key>`). Other sections retain their dated decisions and readouts; figures without a newer date remain the 2026-12-01 20:25 CT all-time readout.

**Decision approach (2026-12-03).** Cost decisions may use run-level tokens in the experiment's own stage, with family-level quality metrics monitored after adoption. Consistent large stage-specific savings with low quality risk can support adoption without waiting for quality sample thresholds.

## How to read the figures

Unless a section specifies stage- or run-level evidence at a decision, figures below come from `boss cost experiment <key>`. Its definitions are in `boss cost experiment --help`, in the footnotes the command prints under each readout, and in [Reading outcomes](token-experiments.md#reading-outcomes-boss-cost-experiment). The short version:

- **The unit is the PR family** (a task with all its revisions, reviews and guides). A family is in the arm its first launch that recorded the key drew. Mixed, stopped, not-enrolled and not-recorded families are left out of both arms.
- **Deltas are treatment minus control,** printed only once both arms have at least 15 families. Below that the command says "Not comparable" and this register says so too.
- **Estimated cost per merged family** is an API-equivalent list-price estimate from the engine pricing table, not billing. Unpriced runs (no table entry) are counted and never treated as `$0`. **Tokens per merged family** averages only merged families whose every run was measured. The command prints how many merged families it left out. Post-merge reviews are not in it. **Output tokens** and **cache-read tokens per merged family** are the same mean for those token classes; a missing class is left out, never priced as zero.
- **Shared readout caveats (2026-12-14 ~23:57 CST):**
  - All cost figures are affected-stage per-run estimates at API list price (pricing table as of 2026-12-06), not billing.
  - The whole-family cost delta is withheld by the CLI for every experiment because >5% of runs or merged families are unpriced in at least one arm.
  - The CLI reports no significance tests beyond sample-ratio mismatch (SRM) balance checks.
  - Duration deltas are not comparable because the launch driver was not recorded.
  - Quota estimates are uncalibrated.
- **Merged-only metrics** (time to merge, tokens per merged family, revisions per merged PR) are not separately gated, so read them alongside the merged count. Merge rate also counts families still open, so an arm with more recent families looks worse on it.
- **Rate guardrails are read once each arm has 40 families** (design section 9, "Rules that apply to all of them"). Before that only a hard failure stops an experiment.

## Summary

| Experiment                         | Status (latest dated decision)              | Decision                                                   | One-line outcome                                                                                                                                                                                                    |
| ---------------------------------- | ------------------------------------------- | ---------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `worker_autocompact`               | Retired (permanent)                         | Adopted and made permanent, 2026-12-01                     | About −40% tokens per merged family at the decision (−30% now), quality neutral to better.                                                                                                                          |
| `batched_search`                   | retired                                     | Failed, 2026-12-01; dropped from the registry              | Tokens per merged family +11% (+3.0M); the rule barely changed behaviour and the excess was Codex polling outliers.                                                                                                 |
| `delta_rereview`                   | Retired (permanent)                         | Adopted and made permanent, 2026-12-06                     | Review runs/family −1.19; review-stage median tokens/family about −345K; first-try CI pass −4.8 pp remains under monitoring.                                                                                        |
| `codex_review_sol`                 | Retired (permanent)                         | Adopted and made permanent, 2026-12-06                     | Revisions/family −0.44; review-fix revision median tokens about −2.6M; merge rate flat; effectively a non-Claude-driver result.                                                                                     |
| `supervisor_standard_tier`         | Retired                                     | Adopted permanently, 2026-12-08                            | About −9% tokens per merged family (−3.8M); quality neutral. Findings per PR rose slightly without more revisions.                                                                                                  |
| `claude_lean_environment`          | Retired (restarted)                         | Closed 2026-12-03; no outcome decision                     | Driver mix and arm imbalance; replaced by a fresh Claude-only window.                                                                                                                                               |
| `claude_lean_environment_v2`       | Retired to control (`off`; removal pending) | Retired to control, 2026-12-22                             | No clear affected-stage mean savings (+30%); whole-family median −29%. Quality sample threshold met; incomplete coverage, no proven harm.                                                                           |
| `ci_fix_standard_tier`             | Retired (restarted)                         | Closed 2026-12-08; replaced by `ci_fix_standard_tier_v2`   | Zero qualifying no-evidence runs recorded after match tracking landed; replaced by a v2 targeting Standard CI-fix revisions.                                                                                        |
| `ci_fix_standard_tier_v2`          | `off`                                       | None                                                       | Never enrolled any family (no data).                                                                                                                                                                                |
| `ci_fix_detailed_brief`            | Stopped (removal under way)                 | Stopped, 2026-12-28                                        | Failed, no meaningful effect. 19 vs 24 families with CI fixes (21 vs 27 runs): cost/run mean $0.86 vs $0.99, tokens/run mean −5% / median +10%, merged cost −$1.22 (95% CI −$4.57 to +$2.03).                       |
| `investigation_routing`            | Retired (permanent)                         | Adopted and made permanent, 2026-12-23                     | Runs it changes: about −67% tokens per run (13.4M vs 40.7M; 10 vs 9 runs). Findings per PR 7.7 vs 5.3 (worse); quality sample 6/40.                                                                                 |
| `post_merge_review_slim`           | Retired (permanent)                         | Adopted and made permanent, 2026-12-03                     | Tokens per review about −32% mean / −33% median; quality monitored after adoption.                                                                                                                                  |
| `post_merge_size_eligibility`      | Retired (dropped)                           | Dropped, 2026-12-31                                        | About 7% fewer post-merge tokens per merged family, but at most about $4/day saved; excluded reviews produced two merged critical/high fixes.                                                                       |
| `post_merge_review_sonnet`         | Adopted (all)                               | Adopted (all), 2026-12-15                                  | Post-merge review per run −$0.83 (−47%), median −1.37M tokens; findings 3.57 vs 3.58; agy SRM p=0.0046 caveat.                                                                                                      |
| `slim_worker_brief`                | Adopted (all)                               | Adopted (all), 2026-12-15                                  | `filed_work` per run −$1.48 mean / −$1.85 median (−4.49M / −5.25M tokens); merge rate +8.5 pp; findings/PR −0.43.                                                                                                   |
| `review_guide_when_ready`          | Retired (permanent)                         | Adopted and made permanent, 2026-12-03                     | Review-guide stage tokens per merged family about −43% mean / −29% median.                                                                                                                                          |
| `blocking_waits`                   | Retired (dropped)                           | Dropped, 2026-12-30                                        | 21/20 families; `filed_work` +5.2M tokens/merged family, median time to merge +2h 34m, merge rate −9.5 pp.                                                                                                          |
| `revision_gate_bar`                | Retired (permanent)                         | Adopted and made permanent, 2026-12-10                     | Review-finding revision tokens/merged family −1.93M; fewer revision runs; guardrail not tripped.                                                                                                                    |
| `min_review_changed_lines`         | Retired (dropped 2026-12-15)                | Dropped (`off`), 2026-12-15                                | `pre_merge_review` per run +$0.04; stage tokens +67K; re-review batches 0.86 vs 0.87; first-CI −4.8 pp; post-merge +0.80. Retired; uses the operator threshold unconditionally and historical arms remain readable. |
| `min_review_changed_lines_v2`      | Retired to control (`off`; removal pending) | Retired to control, 2026-12-22                             | Fewer review batches (2.26 vs 2.39) bought no clear affected-stage mean savings (+16%). Quality sample threshold met; incomplete coverage, no proven harm.                                                          |
| `terse_worker_output`              | retired                                     | Replaced by `terse_worker_output_instructions`, 2026-12-02 | Prompt placement was weak in a controlled Codex test: narration −50%, not −100%. Recorded arms still read.                                                                                                          |
| `terse_worker_output_instructions` | Retired                                     | Failure, 2026-12-05                                        | Narration is ~3-5% of output; output ~0.5% of tokens / ~20% of cost; ceiling ~1% of cost                                                                                                                            |
| `ci_as_build`                      | Adopted (all eligible families)             | Success, approved 2026-12-09                               | Estimated cost/merged family −$1.87; median time to ready −11m 49s; driver mix and arm balance caveats below.                                                                                                       |
| `ci_watch_guard`                   | Retired (dropped)                           | Dropped (`off`), 2026-12-15                                | Claude-only, 39/34 families: `filed_work` +$4.44 mean / +$0.25 median; next-CI −10 pp; expired waits 16.2% vs 2.7%.                                                                                                 |
| `ranged_reads`                     | Retired (dropped)                           | Dropped (`off`), 2026-12-23                                | Claude implementation and fix runs, 53 vs 46: rounds per run +19%, tokens per run +17%. Early-stop rule met; no sign of a saving.                                                                                   |
| `codex_reasoning_effort`           | Registered, not started (`off`)             | None                                                       | Codex-only, standard-reasoning effort step-down (−1 notch); ships inert, never enrolled any family.                                                                                                                 |
| `review_fix_evidence_v1`           | Registered, not started (`off`)             | None                                                       | SHA-pinned review-fix evidence packet for pre-merge review-finding revisions; ships inert, never enrolled any family.                                                                                               |
| Never enrolled / not started       | `off` or open PR / proposed                 | None                                                       | 8 experiments never enrolled any family (no data); see [Never enrolled any family](#never-enrolled-any-family).                                                                                                     |

## Registered experiments

### `worker_autocompact` (retired: adopted 2026-12-01)

- **Lane:** none.
- **What it is:** Claude workers launch with a 200k auto-compact window, and their rules carry a compact-instructions block telling the summary to keep the task, the open checklist and the done-declaration command verbatim. This is now unconditional behaviour for every Claude worker; other drivers launch unchanged. During the experiment, treated families got this and control families did not. From R5 steps 1–2; see design section 9 and [`token-experiments.md`](token-experiments.md).
- **Status:** retired. The control path, the flags and the registry entry are gone. `boss cost experiment worker_autocompact` still reads the arms recorded while it ran.
- **Outcome so far** (2026-12-01 20:25 CT; families enrolled while it was split):

| Metric                     | Treatment       | Control         | Delta         |
| -------------------------- | --------------- | --------------- | ------------- |
| Families / merged          | 79 / 63 (79.7%) | 34 / 31 (91.2%) | −11.4 pp      |
| Tokens per merged family   | 27.8M           | 39.5M           | −11.7M (−30%) |
| Median time to merge       | 4h 51m          | 7h 22m          | −2h 30m       |
| First-attempt CI pass      | 52/68 (76.5%)   | 24/31 (77.4%)   | −0.9 pp       |
| Review findings per PR     | 5.52            | 6.76            | −1.25         |
| Post-merge follow-ups / PR | 0.24            | 0.42            | −0.18         |

20 treatment and 7 control merged families were unmeasured and are not in the token figure; 11 families were mixed. Since the switch to `all`, new families enter treatment only, so the treatment arm holds more recent, still-open families, which lowers its merge rate.

- **Decision:** **Adopted, on for all**, 2026-12-01 (about 11:15 CT), by the repo owner. At the decision it showed about −40% tokens per merged family with quality neutral to better. The adopt change landed in mono#4080: auto-compaction is unconditional, and the experiment's control path, flags and registry entry were removed. The measurements above are kept as historical evidence.

### `batched_search`

- **Lane:** none. It held `worker_prompt` while it ran; that lane is now free.
- **What it is:** one rule added to the Standard worker brief: issue independent searches, listings and file reads as parallel tool calls in one turn, and sequence calls only when one needs another's result. Applies to every driver; reviewers and other non-Standard runs are never treated. From R7 step 2; see design section 9 and [`token-experiments.md`](token-experiments.md#retired-batched_search).
- **Status:** retired. Not in the running registry; recorded arms still read.
- **Outcome at the decision** (2026-12-01 evening, as read for the decision): treatment 39 families / 27 merged, control 41 / 30. Tokens per merged family +3.0M (+11%, 30.2M against 27.2M). Merge rate −3.9 pp. Median time to merge −16 min. Review findings per PR +0.41.
- **Latest readout** (2026-12-01 20:25 CT, after the flag went off):

| Metric                     | Treatment       | Control         | Delta        |
| -------------------------- | --------------- | --------------- | ------------ |
| Families / merged          | 39 / 27 (69.2%) | 42 / 30 (71.4%) | −2.2 pp      |
| Tokens per merged family   | 30.2M           | 27.2M           | +3.0M (+11%) |
| Median time to merge       | 4h 23m          | 4h 39m          | −16m         |
| First-attempt CI pass      | 26/35 (74.3%)   | 26/35 (74.3%)   | 0.0 pp       |
| Review findings per PR     | 5.41            | 4.88            | +0.53        |
| Post-merge follow-ups / PR | 0.30            | 0.23            | +0.06        |

4 treatment and 6 control merged families were unmeasured; 24 families were mixed and 19 not enrolled.

- **Decision:** **Failed**, declared 2026-12-01 (evening) by the repo owner, and its flag turned off. Dropped in code: the treatment, flags, registry entry, and `worker_prompt` lane claim are gone. `boss cost experiment batched_search` still reports the arms executions recorded while it ran, and says it is retired. Postmortem: [Why it likely failed](#why-it-likely-failed).

#### Why it likely failed

**Short answer:** noise around a treatment that barely changed behaviour. The +11% does not show that batching harms anything; it shows that prompting did not produce batching.

**What it changed.** Treated Standard workers (implementation and every kind of revision, never reviewers) got one rule under the brief's opening line (`tools/boss/engine/execution-runner/src/runner/prompt/tool_use.rs:30`, applied at `prompt.rs:217-221`): "Batch independent tool calls. When you need several independent searches, listings or file reads, issue them together as parallel tool calls in a single turn rather than one per turn…". The hypothesis was that fewer model rounds mean fewer full-context re-reads, and so fewer tokens.

**What happened** (about 20:26 CT, 2026-12-01). Per family, treatment cost more: 30.2M against 27.2M tokens per merged family (39 families / 27 merged against 42 / 30). Per run, treatment was cheaper: 4.40M against 4.71M tokens, and 25.3 against 28.4 rounds. The excess comes from treatment families having more runs: 91 against 71 review-finding revisions and 220 against 180 pre-merge reviews. Review-finding revisions cost 1,084M against 487M tokens, of which Codex accounts for 830M against 311M. Three Codex revision runs alone account for 527M (mono#3986 at 208M tokens and 748 rounds, mono#3994 at 191M, mono#4045 at 128M), and most of their tool calls were `write_stdin` polls of long-running commands (547 of 747, 322 of 408, 168 of 271).

**Likely reasons, ranked:**

1. **The excess is polling outliers in Codex revisions, unrelated to the rule** (confirmed). Those runs did few reads or searches. The investigation's C9 finding, that workers are told to keep polling long commands, explains them better than anything the rule touches.
2. **Codex never batched in either arm** (confirmed). Tool calls per round were exactly 1.00 for every Codex stage. Codex bundles shell commands into one script instead, so the rule had no effect there.
3. **Claude barely changed** (confirmed from the aggregates and 11 transcripts). Tool calls per API message for implementation runs were 1.11 in treatment against 1.18 in control. Control already made 33–41% of its calls in parallel, and 6 of 8 non-empty treatment runs fell in the same 32–52% range. The rule was present in every treatment transcript.
4. **Bigger batched results bloating context:** a hypothesis the data contradicts. Treatment Claude runs read less (244 KB against 736 KB per run), and tokens per round were flat (201K against 198K).
5. **More review findings, hence more revisions** (Claude-first treatment 6.50 against 3.83 findings per PR): no plausible link to the rule; most likely noise.

**Confounders and confidence.** Only 27 and 30 merged families. 24 mixed families (about 23% of those enrolled) were excluded. Per-driver signs contradict each other: Claude-first treatment cost more (35.2M against 25.7M), Codex-first treatment cost less (27.5M against 47.7M). Control had more agy-first families (7 against 4). The experiment overlapped `worker_autocompact`, `delta_rereview` (which changes review cost directly) and `supervisor_standard_tier`. Token data is incomplete: 48 of 87 control implementation runs were measured, and Grok and agy record no tool breakdown.

**What a better variant would test.** Claude only. Check that the rule is followed by measuring tool calls per API message. Measure trimmed tokens per implementation run, not per family. Exclude, or first fix, polling-dominated runs (C9). Run it alone, without review experiments alongside. If tool calls per message do not move, the better levers are ranged reads (R7 step 1) or a cheap-model exploration subagent (R7 step 3).

<a id="delta_rereview"></a>

### `delta_rereview` (retired: adopted 2026-12-06)

- **Lane:** `pre_merge_review` (now free).
- **What it is:** from the second pre-merge review round on, a treated family gets one Light-tier (Sonnet) Claude reviewer with no consolidating supervisor, briefed with the prior round's findings and the diff since the last reviewed commit, plus one whole-PR duplication check. First rounds and manual reviews are unchanged. From R2 step 1; see design section 9 and [`token-experiments.md`](token-experiments.md#delta_rereview).
- **Status:** retired. The control path, the flags and the registry entry are gone. `boss cost experiment delta_rereview` still reads the arms recorded while it ran.
- **Outcome at adoption** (2026-12-06 19:33 CST, from `boss cost experiment delta_rereview`; treatment minus control):

| Measure                               | Treatment | Control | Delta       |
| ------------------------------------- | --------- | ------- | ----------- |
| PR families                           | 178       | 189     |             |
| Review runs per family                |           |         | −1.19       |
| Review-stage median tokens per family |           |         | about −345K |
| Findings per PR                       |           |         | −1.4        |
| Revisions per family                  |           |         | −0.28       |
| Whole-family mean tokens              |           |         | +1.4M       |
| Whole-family median tokens            |           |         | −185K       |
| Merge rate                            |           |         | −0.9 pp     |
| First-try CI pass                     |           |         | −4.8 pp     |

- **Decision:** **Adopted, on for all**, 2026-12-06 (about 19:40 CST), by the repo owner. Large samples, fewer review rounds and findings, a roughly flat merge rate and similar total token use supported adoption. The first-try CI pass decline is the open quality signal to monitor after adoption, not a gate.
- **Readout limits:** tokens only, no dollar figures. Both arms passed the 15-families-per-arm gate, and the sample-ratio check had no warnings; there was no further significance test. Quality is monitored after adoption.

#### Historical failure call and withdrawn decision

The split was re-enabled on 2026-12-01 (about 20:50 CT) after the postmortem below; it was off from about 20:05 CT to 20:50 CT. The following readout and withdrawn decision are historical.

- **Outcome at the failure call** (2026-12-01 20:25 CT readout, the same figures that call was made on):

| Metric                     | Treatment       | Control         | Delta        |
| -------------------------- | --------------- | --------------- | ------------ |
| Families / merged          | 24 / 20 (83.3%) | 40 / 26 (65.0%) | +18.3 pp     |
| Tokens per merged family   | 31.6M           | 22.5M           | +9.2M (+41%) |
| Median time to merge       | 4h 46m          | 3h 2m           | +1h 44m      |
| First-attempt CI pass      | 16/21 (76.2%)   | 26/35 (74.3%)   | +1.9 pp      |
| Review batches per PR      | 1.46            | 2.12            | −0.67        |
| Review findings per PR     | 2.25            | 5.90            | −3.65        |
| Post-merge follow-ups / PR | 0.30            | 0.15            | +0.15        |

Comparable (both arms over 15 families), but the treatment arm is well short of the 40 families its guardrail needs, and only 20 and 26 merged families back the token and time figures. Fewer findings per PR is the treatment working as designed (a lighter repeat round), not evidence of quality. Its guardrail, post-merge critical and high findings per merged PR, is read with `boss cost review-yield`, which is not in the CLI yet (open in mono#3963).

- **Decision:** **Failure call withdrawn after postmortem; re-running until the token-measurement fix (Codex cache reads counted once; medians and per-stage tokens) lands.** History: declared a failure 2026-12-01 (about 20:05 CT) by the repo owner on the figures above (+41% tokens per merged family, post-merge follow-ups per merged PR 0.30 against 0.15) and its flag turned off; the call was withdrawn and the split re-enabled at about 20:50 CT after the postmortem below.

#### Postmortem: why it looked like a failure

> **Note: this postmortem contradicts the failure call, which was withdrawn as a result.** It finds that the review change cut review-stage tokens as designed, and that the per-family excess comes from outliers in runs the treatment does not touch.

**What it changed.** Only pre-merge review rounds after the first. Instead of two reviewers plus a supervisor, one Light-tier Claude reviewer (Sonnet) runs, with no supervisor. It verifies the prior round's findings, reviews only the delta, and runs one whole-PR duplication check (`tools/boss/engine/pr-review/src/delta_render.rs:176-206`; "Do not re-review unchanged parts…" at line 193; design at `tools/boss/docs/designs/token-consumption-reduction-experiments.md:974-989`). The hypothesis was that repeat reviews drop from about 2.1M to 0.6M tokens per batch, with no more post-merge findings.

**What happened.** The review change worked as designed. Treatment single-reviewer batches had a median of 0.48M tokens, against 1.5–1.8M for full batches. Pre-merge review cost per merged family fell from 3.1M to 2.0M, and supervisor cost from 0.3M to 0.2M. The +9.2M per family is a mean driven by outliers outside review:

- The treatment median family was 11.9M, against 23.3M for control.
- One treatment family cost 150M, including a single 128M Codex revision triggered by a first-round full review, which the treatment does not touch.
- Without that family, the means are 25.5M against 25.6M.

**Likely reasons for the apparent failure, ranked:**

1. **Outliers in runs the treatment cannot affect** (confirmed): implementation, revision, CI-fix and progression runs. Review is only about 12% of a family's tokens, so the best possible saving (about 1.1M per family) is lost in single-run noise of 50–130M.
2. **Codex tokens are double-counted** (confirmed). Codex's reported input already includes cache reads, and the total adds cache reads again (documented at `tools/boss/docs/designs/token-usage-window.md:61`). Corrected, the means are 23.4M against 20.9M and the medians 11.2M against 16.5M.
3. **More post-merge follow-ups** (about 7 against 4; partly hypothesis). 4 of the 7 came from families that were themselves follow-ups. Some are whole-PR issues a delta-only review can miss (duplication on #219, #4035 and #4045; unfulfilled-requirement highs on isse #221). But on isse #221 the delta reviewers carried the high finding forward correctly, and the PR merged with it still open. Most are low severity.
4. **Slower merges** (4h 46m against 3h 2m): hypothesis; nothing ties it to the treatment.

**Confounders and confidence.** Small, unbalanced arms (24 against 41, with 27 mixed families excluded). The driver mix differs. It overlapped `worker_autocompact` (79% against 68% of families) and `batched_search`. Follow-ups were matched by PR number, so isse and mono numbers could collide. Confidence that the treatment increased tokens: low. Confidence that it cut review-stage tokens: moderate to high.

**What a redesigned test would do:**

- Measure review-stage tokens per round, not tokens per merged family.
- Use medians or trimmed means, with Codex cache reads counted once.
- Run at least 40 families per arm with no overlapping experiments, or stratify by driver.
- Keep the post-merge guardrail, broken down by severity and category, counting a follow-up chain as one.
- Consider adding a whole-PR unfulfilled-requirements check.

The guardrail source the experiments reference names, `boss cost review-yield`, does not exist in the CLI yet (it is open in mono#3963).

<a id="codex_review_sol"></a>

### `codex_review_sol` (retired: adopted 2026-12-06)

- **Lane:** none.
- **What it is:** Sol for eligible Codex leaf reviewers in pre-merge Light or Standard batches, at unchanged effort; see [`token-experiments.md`](token-experiments.md#codex_review_sol).
- **Status:** retired. The control path, the flags and the registry entry are gone. `boss cost experiment codex_review_sol` still reads the arms recorded while it ran.
- **Outcome at the decision** (2026-12-06 19:33 CST, from `boss cost experiment codex_review_sol`; treatment minus control):

| Measure                               | Treatment | Control | Delta          |
| ------------------------------------- | --------- | ------- | -------------- |
| PR families                           | 116       | 92      |                |
| Revisions per family                  |           |         | −0.44          |
| Findings per PR                       |           |         | −1.0           |
| Review-fix revision median tokens     |           |         | about −2.6M    |
| Review-stage mean tokens per run      |           |         | +94K           |
| Review-stage median tokens per family |           |         | −334K          |
| Merge rate                            |           |         | −0.2 pp (flat) |
| First-try CI pass                     |           |         | +4.9 pp        |
| Median time to merge                  |           |         | +43m           |

- **Readout limits:** tokens only, no dollar figures. Both headline arms passed the 15-families-per-arm gate, and the sample-ratio check had no warnings; there was no further significance test. The Claude-first slice is only 3 treatment versus 1 control families, below the comparison gate, so the result is effectively a non-Claude-driver result.
- **Decision:** **Adopted, on for all**, 2026-12-06 (about 19:40 CST), by the repo owner. Across the two adopted experiments, large samples pointed to fewer review rounds and findings at a flat merge rate and similar total token use. Quality is monitored after adoption; the longer median time to merge remains visible in the readout.

<a id="supervisor_standard_tier"></a>

### `supervisor_standard_tier` (retired as adopted 2026-12-08)

- **Lane:** none (its runs are disjoint from the other routing experiments').
- **What it is:** the consolidating supervisor of a pre-merge review batch launches on the Balanced tier (Sonnet on Claude) whatever the batch profile, instead of Opus for a Deep batch. Leaf reviewers are unchanged. Aimed at moving about 83M tokens a week off Opus's usage limit rather than cutting tokens. From R9; see design section 9 and [`token-experiments.md`](token-experiments.md#supervisor_standard_tier).
- **Status:** retired as adopted on 2026-12-08. The Balanced supervisor tier is unconditional; flags, split wiring, and the control path are removed. Retired metadata preserves historical cost reports.
- **Final split-window evidence** (roughly Nov 28–Dec 3; 154 treatment families, 59 control): review-supervisor median cost per run $0.21 versus $0.30; first-CI pass 91.2% versus 78.2%; CI-fix loops per family 0.21 versus 0.32; revisions per family 1.36 versus 1.54. The repo owner adopted the treatment permanently on 2026-12-08.
- **Outcome at the decision** (2026-12-02 about 21:30 CT, from `boss cost experiment supervisor_standard_tier`):

| Measure                         | Treatment | Control | Delta             |
| ------------------------------- | --------- | ------- | ----------------- |
| Families                        | 66        | 70      |                   |
| Merged                          | 80.3%     | 78.6%   | +1.7 pp           |
| First CI pass                   | 80.3%     | 80.6%   | −0.3 pp           |
| CI-fix loops/family             | 0.35      | 0.31    | +0.03             |
| Revisions/merged PR             | 1.42      | 1.60    | −0.18             |
| Review findings/PR              | 5.41      | 4.61    | +0.79             |
| Post-merge follow-ups/merged PR | 0.13      | 0.27    | −0.14             |
| Median time to merge            | 5h 19m    | 5h 2m   | +17m              |
| Tokens/merged family            | 39.7M     | 43.5M   | −3.8M (about −9%) |

15 merged treatment families and 17 merged control families had no token measurement, so the token figure is indicative only. 29 mixed and 70 not-enrolled families were excluded.

Per-driver samples were small. Codex-first treatment merged 22/28 (78.6%) against 22/25 (88.0%) for control, and first CI passed 84.0% against 91.7%. That is a gap of about three families, inside noise. Codex's merge rate should be watched after adoption. Agy-first treatment had a longer median time to merge (17h 20m against 4h 51m). Grok-first treatment was better on every outcome measure.

- **Decision:** **Adopted, on for all**, 2026-12-02 (about 21:30 CT), by the repo owner. Cheaper, with no measurable quality regression; findings per PR rose slightly without raising revisions or follow-ups. The flag reads `all`. Removing the split code is a separate change.

### `claude_lean_environment` (retired: restarted 2026-12-03)

- **Lane:** none.
- **What it is:** Claude workers launch without skills or slash commands, without inherited MCP servers, without the user-level instruction and settings files, and with unused built-in tools disallowed; project instructions and hooks stay. From R3 step 1; see design section 9 and [`token-experiments.md`](token-experiments.md#claude_lean_environment).
- **Status:** closed on 2026-12-03, retired as `Restarted`. The split began 2026-12-01 (about 20:10 CT).
- **Closing readout:** 66 treatment versus 37 control families overall, 20 versus 7 among Claude-first families, and 50 mixed families excluded. Enrollment included Codex, Grok and agy families that the treatment does not affect.
- **Decision:** no outcome decision. Driver mix and arm imbalance make this window unsuitable for deciding the treatment. Historical records remain readable with `boss cost experiment claude_lean_environment`.

### `claude_lean_environment_v2`

- **Status at retirement:** retired to control by the repo owner on **2026-12-22 at 15:50 CET**. The primary switch `claude_lean_environment_v2` was verified off at the decision. Removal of the treatment and experiment code is pending; this records the decision, not completed code removal.
- **Decision:** keep the normal Claude environment. Stripping skills, inherited MCP servers, user settings and unused tools demonstrated no clear mean savings after meeting the quality sample threshold. This is not a finding of proven harm.
- **Readout at retirement:** all-time `boss cost experiment claude_lean_environment_v2`, read shortly before switch-off on December 22. Treatment/control order; affected-stage means are tokens per **measured finished PR family**, not per run or whole-family medians.

| Measure                                             | Treatment | Control   |
| --------------------------------------------------- | --------- | --------- |
| PR families                                         | 93        | 93        |
| Measured finished families (`filed_work`)           | 90        | 89        |
| Mean `filed_work` tokens / measured finished family | 8,548,123 | 6,591,458 |
| Whole merged family median tokens                   | 6,857,686 | 9,674,683 |
| Merge rate                                          | 96.8%     | 96.8%     |
| First-CI pass                                       | 89.2%     | 84.8%     |

- **Interpretation and limits:** affected-stage mean tokens were **+30%**, with an approximate 95% interval for the treatment-minus-control difference of **−2.02M to +5.93M tokens**. Verdict: `no_clear_difference`, with incomplete coverage. The quality guardrail sample was **85 / 40 required**, so the sample threshold was met. Contrary evidence remains visible: the whole merged family median improved **29%**, first-CI pass was higher, and merge rates were equal. That whole-family median improvement does not establish affected-stage mean savings sufficient to justify stripping tools.

#### Historical readout and undecided status (2026-12-15)

- **Lane:** none.
- **What it is:** the same lean-environment treatment as the original window, with Claude-only enrollment: only families first launched on Claude draw treatment or control. The fresh key keeps the original window's families out of this comparison.
- **Status:** running (split) as of 2026-12-15. CLI health shows measured activity from about 2026-12-08 CST; this approximates the start, not the exact flag-switch time. Both `claude_lean_environment_v2` and `claude_lean_environment_v2_ab_split` are on.
- **Outcome so far** (2026-12-14 ~23:57 CST): median says cheaper, mean says dearer due to outliers; too few samples — judge on medians. Read the window with `boss cost experiment claude_lean_environment_v2`; see [`token-experiments.md`](token-experiments.md#claude_lean_environment) for treatment details and per-run readout commands.
- **Decision:** none (still running in split as of 2026-12-15).

### `ci_fix_standard_tier` (retired: restarted 2026-12-08)

- **Lane:** none.
- **What it is:** a CI-fix revision minted with no failing check attached (a merge-queue rebounce or an eviction with no evidence) launches with standard reasoning at `medium` effort instead of the investigation tier. From R9; see design section 9 and [`token-experiments.md`](token-experiments.md#ci_fix_standard_tier).
- **Status:** closed on 2026-12-08, retired as `Restarted` with successor `ci_fix_standard_tier_v2`. The split began 2026-12-01 (about 20:12 CT).
- **Closing readout:** over 30 days, 626 CI-fix revisions were minted at Standard reasoning and only one at Investigation reasoning (predating per-run match recording); zero qualifying runs were recorded after match tracking landed.
- **Decision:** retired on 2026-12-08 by the repo owner with no outcome decision, and replaced by `ci_fix_standard_tier_v2`. Historical records remain readable with `boss cost experiment ci_fix_standard_tier`.

### `ci_fix_standard_tier_v2`

- **Lane:** none.
- **What it is:** engine-minted CI-fix revisions carrying failing-check evidence (minted at Standard reasoning) run at one effort level lower than control would, floored at `small`, on the same model tier and reasoning. Control is unchanged. See [`token-experiments.md`](token-experiments.md#ci_fix_standard_tier_v2).
- **Status:** `off`; ships inert. The repo owner can enable `ci_fix_standard_tier_v2` in Feature Flags with `token_experiments` on; `ci_fix_standard_tier_v2_ab_split` defaults on for a half-and-half split.
- **Outcome so far:** none. Read the new window with `boss cost experiment ci_fix_standard_tier_v2`.
- **Decision:** none.

<a id="ci_fix_detailed_brief"></a>

### `ci_fix_detailed_brief` (stopped: 2026-12-28)

- **Lane:** `worker_prompt` (removal of code and flags under way).
- **What it is:** CI-fix revisions in the treatment group started with a detailed Buildkite and GitHub failure brief, and the control group got the short brief.
- **Status:** stopped on 2026-12-28 by the repo owner. Code and flags are being removed separately; historical arms remain readable with `boss cost experiment ci_fix_detailed_brief`.
- **Outcome at the decision** (from `boss cost experiment ci_fix_detailed_brief`, window 2026-12-22 08:54 CST to 2026-12-28 late evening; treatment vs control):

| Measure                                    | Treatment | Control   | Delta / note                           |
| ------------------------------------------ | --------- | --------- | -------------------------------------- |
| Enrolled families compared                 | 161       | 169       |                                        |
| Families that reached a CI fix             | 19        | 24        |                                        |
| CI-fix runs                                | 21        | 27        |                                        |
| Estimated cost per CI-fix run (list price) | $0.86     | $0.99     | mean                                   |
| Estimated cost per CI-fix run (list price) | $0.58     | $0.64     | median                                 |
| Tokens per CI-fix run (mean)               | 3,959,297 | 4,180,841 | 5% lower                               |
| Tokens per CI-fix run (median)             | 2,223,426 | 2,017,674 | 10% higher                             |
| CI-fix runs per family that had one        | 1.11      | 1.12      | fixes did not take fewer attempts      |
| Estimated cost per merged family (mean)    | $12.37    | $13.59    | −$1.22 (95% interval −$4.57 to +$2.03) |
| First-try CI pass rate                     | 95.3%     | 93.1%     | no clear difference                    |
| Merged rate                                | 80.1%     | 86.4%     | −6.3 pp (95% interval −14.4 to +1.8)   |

- **Decision:** **Failed, no meaningful effect, stopped**, 2026-12-28, by the repo owner. It did no measurable harm, but showed no real benefit. It was not proven worse; it was stopped because no saving showed up and the most it could save was small.
- **Lessons:**
  - An early readout on 2026-12-23 showed 86% fewer tokens in this stage, from 7 vs 15 runs. It disappeared as more data arrived. Do not act on samples that small.
  - CI fixes are a small part of the cost of a PR, so even a large improvement here saves little. Before starting an experiment, check that it could plausibly save at least about 5% of a PR's total cost.

<a id="investigation_routing"></a>

### `investigation_routing` (retired: adopted 2026-12-23)

- **Lane:** none.
- **What it is:** on Claude, a `large` design or investigation run launches at `high` instead of `xhigh` on the same model, and a `small` or `medium` design run launches on the investigation model (Opus) instead of the design model (Fable). From R9; see design section 9 and [`token-experiments.md`](token-experiments.md#investigation_routing).
- **Status:** retired. The behaviour is unconditional for every eligible run; the control path and the flags are gone. `boss cost experiment investigation_routing` still reads the arms recorded while it ran.
- **Earlier partial adoption (2026-12-09):** Opus became unconditional for `trivial`, `small` and `medium` Claude runs with investigation reasoning, in every arm.
- **Outcome at the decision** (read 2026-12-23 from `boss cost rows` and `boss cost experiment`). Run figures cover only the runs the experiment changes: Claude, `large` effort, investigation reasoning, implementation and design stages, since 2026-12-04.

| Measure                | Treatment | Control | Delta      |
| ---------------------- | --------- | ------- | ---------- |
| Runs                   | 10        | 9       |            |
| Tokens                 | 133.8M    | 366.1M  |            |
| Tokens per run         | 13.4M     | 40.7M   | about −67% |
| Model rounds per run   | 114       | 350     |            |
| Qualifying PR families | 6         | 7       |            |
| Families merged        | 6/6       | 6/7     |            |
| Revisions per family   | 2.17      | 2.71    |            |
| Findings per PR        | 7.7       | 5.3     | worse      |

- **Robustness:** by task, and without the largest one on each side, the saving is about −64%.
- **Quality sample:** 6 of 40. Reaching 40 would have taken about 12 weeks.
- **Do not quote the headline figure as the effect.** The `boss cost experiment investigation_routing` headline (5.63M versus 9.90M tokens per family, −43%, 100 versus 106 families) covers every implementation run in the enrolled families. The experiment does not change most of those runs.
- **Decision:** **Adopted, on for all**, 2026-12-23, by the repo owner, without waiting for the quality sample: the saving on affected runs is large and not driven by one outlier. Revert if designs or diagnoses get noticeably worse.

<a id="review_guide_when_ready"></a>

### `review_guide_when_ready` (retired: adopted 2026-12-03)

- **Lane:** none.
- **What it is:** one review guide when the PR is ready or first opened, at `small` effort. From R6; see [`token-experiments.md`](token-experiments.md#review_guide_when_ready). Implemented in mono#3951.
- **Status:** retired. The control path, the flags and the registry entry are gone. `boss cost experiment review_guide_when_ready` still reads the arms recorded while it ran.
- **Outcome at the decision** (2026-12-03 about 14:00 CST; treatment versus control): review-guide stage tokens per merged family about −43% mean (304K versus 534K) and −29% median (260K versus 369K); guide runs per task 1.15 versus 1.54; per-guide median tokens 331K versus 655K.
- **Confounders:** arm counts were 30 treatment versus 10 control, from a chance cluster of families created in the first hours; assignment was verified correct. Whole-family deltas were confounded by cohort timing and were not used for the decision.
- **Decision:** **Adopted, on for all**, 2026-12-03 (about 14:00 CST), by the repo owner. Consistent large savings in the experiment's own stage and low quality risk supported adoption; family-level quality is monitored after adoption rather than gating it.

<a id="post_merge_review_slim"></a>

### `post_merge_review_slim` (retired: adopted 2026-12-03)

- **Lane:** `post_merge_review` (now free).
- **What it is:** post-merge reviewers run at `medium` effort instead of `large`, get the merged diff embedded (lockfiles excluded), and families minted by a post-merge review are not themselves post-merge reviewed. From R1 steps 1–2; see design section 9 and [`token-experiments.md`](token-experiments.md#post_merge_review_slim).
- **Status:** retired. The control path, the flags and the registry entry are gone. `boss cost experiment post_merge_review_slim` still reads the arms recorded while it ran.
- **Outcome at the decision** (2026-12-03 about 14:00 CST): tokens per post-merge review about −32% mean and −33% median, from 6 treatment versus 10 control reviews (Opus at `medium` versus `large` effort). Post-merge follow-ups per merged PR were 0.00 versus 0.09.
- **Decision:** **Adopted, on for all**, 2026-12-03 (about 14:00 CST), by the repo owner. Consistent large savings in the experiment's own stage and low quality risk supported adoption. The 40-reviews-per-arm guardrail is converted to post-adoption monitoring, with family-level quality monitored rather than gating adoption.

<a id="post_merge_review_sonnet"></a>

### `post_merge_review_sonnet`

- **Former lane:** `post_merge_review`; no longer holds a lane.
- **What it is:** Claude post-merge review members run on Sonnet instead of Opus, keeping `medium` effort, embedded diff, and every other setting unchanged; supervisors, pre-merge reviews, and non-Claude members are unaffected. Approved by the repo owner on 2026-12-09; see [`token-experiments.md`](token-experiments.md#post_merge_review_sonnet).
- **Status:** retired, adopted (all) on 2026-12-15 (~00:15 CST). The experiment and split flags are removed; Claude post-merge members use Sonnet at medium effort unconditionally. Historical arms remain available through `boss cost experiment post_merge_review_sonnet`. Previously running (split) from about 2026-12-10 CST.
- **Outcome at the decision** (2026-12-14 ~23:57 CST, from `boss cost experiment post_merge_review_sonnet` and `boss cost review-yield --experiment post_merge_review_sonnet`; treatment minus control; affected-stage per-run estimates at API list price as of 2026-12-06, not billing; whole-family cost delta withheld by CLI because >5% of runs or merged families are unpriced in at least one arm):

| Measure                          | Treatment | Control | Delta         |
| -------------------------------- | --------- | ------- | ------------- |
| Families                         | 180       | 203     |               |
| Merged families                  | 153       | 175     |               |
| Post-merge reviews               | 44        | 60      |               |
| Post-merge review per run        | —         | —       | −$0.83 (−47%) |
| Post-merge review median tokens  | —         | —       | −1.37M        |
| Findings per review              | 3.57      | 3.58    |               |
| Confirmed follow-ups / merged PR | 0.13      | 0.12    |               |
| Rejected findings                | 0         | 0       |               |

- **Guardrails & caveats:** Its 40-reviews-per-arm stop check was met and not tripped. Caveat: agy arm imbalance (32 treatment vs 60 control, SRM p=0.0046), so the whole-family −5.3M token delta (mostly `filed_work`, upstream of the treatment) is driver-mix noise; only the per-review figures are evidence. No significance tests beyond SRM balance checks; duration deltas are not comparable because the launch driver was not recorded; quota estimates are uncalibrated.
- **Decision:** **Adopted (all)**, 2026-12-15 (~00:15 CST), by the repo owner.

<a id="post_merge_size_eligibility"></a>

### `post_merge_size_eligibility` (retired: dropped 2026-12-31)

**Dropped on 2026-12-31: the saving is too small, and it skips reviews that find serious problems.** The repo owner had already switched it off. The treated path, experiment and split flags, and active registry entry are removed. Any frozen Deep classification qualifies for automatic post-merge review again. The key is retired, never reused, and `boss cost experiment post_merge_size_eligibility` still reads the recorded halves as a finished experiment. The historical size rule and `boss cost review-yield` breakdown remain available. `post_merge_followup_bar_v2` stays off and unchanged.

**Readout:** 2026-12-31 about 22:10 CST, families launched since the split began on 2026-12-23 09:10 CST. Treatment admitted only PRs above the size/complexity floor; control admitted any frozen Deep classification.

| Measure                                    | Treatment   | Control     |
| ------------------------------------------ | ----------- | ----------- |
| Families enrolled / merged                 | 226 / 196   | 200 / 172   |
| Post-merge reviews                         | 83          | 89          |
| Post-merge review tokens, total            | 240,318,549 | 225,756,354 |
| Post-merge review tokens per merged family | About 1.23M | About 1.31M |
| Mean tokens per post-merge review          | 2,925,713   | 2,474,036   |
| Follow-ups per merged family               | 0.27        | 0.26        |
| Critical or high follow-ups merged         | 24          | 27          |

Post-merge review tokens per merged family were about 7% lower in treatment; no interval was calculated. Follow-ups per merged family showed no clear difference. The mean per-review delta was +451,676 tokens (95% interval 67,030 to 836,323).

**What it would have skipped:** of 89 control reviews, the size rule would have excluded 11. Those 11 had 26 findings, including two critical or high findings, and led to five merged follow-ups, two from critical or high findings. The 78 kept reviews led to 25 merged critical or high follow-ups.

**Stop rule:** two of 11 is a lower rate than 25 of 78, so the documented stop rule (excluded PRs yield such fixes at the rate kept ones do) was not shown to be met. Eleven reviews is too few to say more. The decision is about the small saving relative to the serious problems missed, not a claim that the stop rule fired.

**Value:** at about $1.77 a review (API list price), skipping 11 reviews in about 8.5 days across roughly half of PRs saves at most about $4 a day if applied to all PRs. Skipped reviews are smaller than average, so the real saving is probably lower. This excludes follow-up work costs.

**Headline caveat:** the report said "Not promising" because it compares tokens per review. Removing small reviews makes the remaining reviews larger by construction; total post-merge tokens per merged family is the fairer measure. The experiment was not dropped for using more tokens. First-attempt CI passed more often in treatment (88.2% versus 76.4%), but the treatment acts only after merge and cannot be credited for that difference.

<a id="slim_worker_brief"></a>

### `slim_worker_brief` (adopted 2026-12-15)

- **Lane:** `worker_prompt`.
- **What it is:** each worker rule is stated once, with kind-specific text sent only to the worker kinds that use it. From R3 steps 2–3 (mono#3949); see [`token-experiments.md`](token-experiments.md#slim_worker_brief).
- **Status:** adopted (all) on 2026-12-15 (~00:15 CST).
- **Outcome at the decision** (2026-12-14 ~23:57 CST, from `boss cost experiment slim_worker_brief` and `boss cost review-yield --experiment slim_worker_brief`; treatment minus control; affected-stage per-run estimates at API list price as of 2026-12-06, not billing; whole-family cost delta withheld by CLI because >5% of runs or merged families are unpriced in at least one arm; no significance tests beyond SRM balance checks; duration deltas not comparable because launch driver was not recorded; quota estimates uncalibrated):

| Measure                       | Treatment | Control | Delta                       |
| ----------------------------- | --------- | ------- | --------------------------- |
| Families                      | 167       | 171     |                             |
| Merged families               | 148       | 137     |                             |
| `filed_work` per run (cost)   | —         | —       | −$1.48 mean / −$1.85 median |
| `filed_work` per run (tokens) | —         | —       | −4.49M mean / −5.25M median |
| Tokens per merged family      | —         | —       | −1.6M                       |
| Merge rate                    | —         | —       | +8.5 pp                     |
| First-CI pass                 | —         | —       | +2.9 pp                     |
| Findings per PR               | —         | —       | −0.43                       |
| Post-merge follow-ups per PR  | —         | —       | +0.06                       |

- **Decision:** **Adopted (all)**, 2026-12-15 (~00:15 CST), by the repo owner.

### `blocking_waits` (retired: dropped 2026-12-30)

- **Lane:** none. It no longer occupies `worker_prompt`.
- **What it is:** longer blocking waits on Codex and background waits on Claude; see [`token-experiments.md`](token-experiments.md#blocking_waits).
- **Status:** retired. The control path, the flags and the registry entry are gone. `boss cost experiment blocking_waits` still reads the arms recorded while it ran. Stored launch records still carry `codex_background_terminal_timeout_ms` when they recorded it.
- **Outcome at the decision** (2026-12-14 ~23:57 CST): 21 treatment / 20 control families; `filed_work` +5.2M tokens per merged family, median time to merge +2h 34m, merge rate −9.5 pp.
- **Decision:** **Dropped (`off`)**, 2026-12-30, by the repo owner. The trial had been paused on 2026-12-03 without an outcome. Claude traffic was too sparse while Claude was ramped down in the driver split, and the last readout pointed the wrong way. The flags and treated path have since been retired.

<a id="revision_gate_bar"></a>

### `revision_gate_bar` (retired: adopted 2026-12-10)

- **Lane:** `pre_merge_review` (now free).
- **What it is:** a pre-merge finding in one of the four always-on categories mints a revision only at medium severity or above; lower findings are posted as one PR comment instead. From R2 step 3; see [`token-experiments.md`](token-experiments.md#revision_gate_bar).
- **Status:** retired. The control path, the flags and the registry entry are gone. Automatic pre-merge verdicts use the raised bar unconditionally. `boss cost experiment revision_gate_bar` still reads the arms recorded while it ran.
- **Outcome at the decision:** `boss cost experiment revision_gate_bar`, all-time, taken 2026-12-10 CST. Estimated costs are API list price, not billing. Deltas are treatment minus control.

| Metric                                                     | Treatment | Control | Delta                                                  |
| ---------------------------------------------------------- | --------- | ------- | ------------------------------------------------------ |
| Families / merged                                          | 75 / 52   | 73 / 59 | SRM p = 1.0; past the 40-family-per-arm guardrail gate |
| Review-finding revision tokens per merged family (primary) | —         | —       | −1.93M (median −1.6M)                                  |
| Revision-fix runs per family                               | —         | —       | −0.22                                                  |
| Mean tokens per remaining revision-fix run                 | —         | —       | +3.2M                                                  |
| Tokens per merged family                                   | —         | —       | −6.2M (median −0.39M)                                  |
| Post-merge findings per review                             | —         | —       | −0.31                                                  |
| Confirmed follow-ups per merged PR                         | —         | —       | −0.03                                                  |
| Median time to merge                                       | —         | —       | −4h 42m                                                |
| Revisions per merged PR                                    | —         | —       | −0.40                                                  |
| First-CI pass rate                                         | —         | —       | −1.8 pp                                                |
| Merge rate                                                 | —         | —       | −11.5 pp (confounded by still-open families)           |

- **Guardrails:** the stop rule (post-merge findings in the four always-on categories exceeding 1.5× control after 40 families per arm) was not tripped. Post-merge findings and confirmed follow-ups decreased. Merge rate counts still-open families, so its −11.5 pp delta is confounded and is not a concluded regression.
- **Measurement caveat:** the CLI withheld the whole-family cost delta because 8% of treatment merged families were unpriced; the token savings do not establish a dollar saving.
- **Decision:** **Success; adopted for every family**, called by the repo owner on 2026-12-10 at about 23:45 CST. Fewer revision-fix runs and lower primary-stage tokens per merged family supported adoption despite higher tokens per remaining run. The flags and control path have since been retired.

### `min_review_changed_lines`

- **Lane:** `pre_merge_review`.
- **What it is:** a revision push changing fewer than 10 lines since the last reviewed commit is not re-reviewed. A PR's first review is never skipped. From R2 step 2; see [`token-experiments.md`](token-experiments.md#min_review_changed_lines).
- **Status:** retired (dropped 2026-12-15). Previously running (split) from 2026-12-10 CST in `pre_merge_review`; its flags and lane membership are removed.
- **Outcome at the decision** (2026-12-14 ~23:57 CST, from `boss cost experiment min_review_changed_lines` and `boss cost review-yield --experiment min_review_changed_lines`; treatment minus control; affected-stage per-run estimates at API list price as of 2026-12-06, not billing; whole-family cost delta withheld by CLI because >5% of runs or merged families are unpriced in at least one arm; no significance tests beyond SRM balance checks):

| Measure                             | Treatment | Control | Delta   |
| ----------------------------------- | --------- | ------- | ------- |
| Families                            | 182       | 158     |         |
| Merged families                     | 155       | 132     |         |
| `pre_merge_review` per run          | —         | —       | +$0.04  |
| Stage tokens per merged family      | —         | —       | +67K    |
| Round-2+ re-review batches / family | 0.86      | 0.87    |         |
| First-CI pass                       | —         | —       | −4.8 pp |
| Post-merge findings per review      | —         | —       | +0.80   |
| Confirmed follow-ups per PR         | —         | —       | +0.06   |

- **Decision:** **Dropped (`off`)**, 2026-12-15 (~00:15 CST), by the repo owner. The skip rarely fires (0.86 vs 0.87 round-2+ re-review batches per family), stage cost/tokens did not improve, and quality signals moved the wrong way. Retained the operator threshold unconditionally (defaulting to 0), removed the experimental 10-line floor, and preserved historical arms and cost readouts.

### `min_review_changed_lines_v2`

- **What it is:** skip automatic re-review below 20 changed patch lines.
- **Status at retirement:** retired to control by the repo owner on **2026-12-22 at 15:50 CET**. The primary switch `min_review_changed_lines_v2` was verified off at the decision. Removal of the treatment and experiment code is pending; the earlier version's decision and readout above are unchanged.
- **Decision:** keep existing control review behavior. The small reduction in review batches bought no clear token savings after meeting the quality sample threshold. This is not a finding of proven harm.
- **Readout at retirement:** all-time `boss cost experiment min_review_changed_lines_v2`, read shortly before switch-off on December 22. Treatment/control order; affected-stage means are tokens per **measured finished PR family**, not per run or whole-family medians.

| Measure                                                   | Treatment  | Control    |
| --------------------------------------------------------- | ---------- | ---------- |
| PR families                                               | 139        | 124        |
| Measured finished families (`pre_merge_review`)           | 113        | 98         |
| Mean `pre_merge_review` tokens / measured finished family | 4,586,566  | 3,965,642  |
| Review batches / PR                                       | 2.26       | 2.39       |
| Whole merged family median tokens                         | 15,361,685 | 15,433,336 |
| Merge rate                                                | 84.2%      | 81.5%      |
| First-CI pass                                             | 86.4%      | 86.2%      |

- **Interpretation and limits:** affected-stage mean tokens were **+16%**, with an approximate 95% interval for the treatment-minus-control difference of **−337K to +1.58M tokens**. Verdict: `no_clear_difference`, with incomplete coverage. The quality guardrail sample was **101 / 40 required**, so the sample threshold was met. Contrary evidence remains visible: review batches fell from 2.39 to 2.26, the whole merged family median was slightly lower, and merge and first-CI rates were slightly higher. These do not demonstrate affected-stage mean savings; the whole-family median is a separate measure.

<a id="terse_worker_output"></a>

### `terse_worker_output` (retired)

- **Lane:** none; replaced on 2026-12-02 by `terse_worker_output_instructions`.
- **What it was:** the terse-output rule placed in the worker prompt body, directly under the opening line, for Standard workers on every driver. See [`token-experiments.md`](token-experiments.md#retired-terse_worker_output).
- **Status:** retired and dropped from the registry. The split ran from about 20:00 to 21:10 CT on 2026-12-02 before the repo owner paused it. Too few families enrolled for an outcome. Recorded arms still read, and the report names the replacement.
- **Outcome:** a controlled test of the placement, not a production result (2026-12-02, codex-cli 0.169.0, gpt-6-astra, three runs per arm; the same text each time):

  | Arm                            | Tool calls (mean) | Messages before final | Narration words | Final message words |
  | ------------------------------ | ----------------- | --------------------- | --------------- | ------------------- |
  | Control                        | 13.3              | 2.0                   | 47.3            | 39.7                |
  | Directive prepended to prompt  | 13.3              | 1.7                   | 23.7            | 27.7                |
  | Directive as developer message | 12.7              | 0.0                   | 0.0             | 31.7                |

- **Decision:** move the directive to each driver's instruction channel under a new key.

<a id="terse_worker_output_instructions"></a>

### `terse_worker_output_instructions` (retired: failure)

- **Historical lane:** `worker_prompt`; no longer holds a lane.
- **What it was:** the same terse-output rule, delivered through the driver's developer/system instruction channel (Claude `--append-system-prompt`, Codex `developer_instructions`, Grok `--rules`; Agy has none and keeps the prompt top), appended to the driver's existing instructions. See [`token-experiments.md`](token-experiments.md#terse_worker_output_instructions).
- **Status:** retired after the failure decision on 2026-12-05 (~23:30 CST). Enrollment and both flags are removed; stale persisted flags are ignored. New launches deliver no directive and stop old arms, while completed launches keep their historical attribution. The cost report still reads historical arms and includes the recorded failure numbers below.

**Outcome** (window since 2026-12-04 11:02 CST, read 2026-12-05 ~23:00 CST; treatment 39 / control 56 families, binomial p=0.10; per-driver groups below the 15-family comparison gate):

| Metric (primary stage filed_work)                  | Treatment | Control |
| -------------------------------------------------- | --------- | ------- |
| Tokens per merged family                           | 10.96M    | 9.59M   |
| Mean tokens per run                                | 17.1M     | 10.5M   |
| Median tokens per run                              | 10.5M     | 8.3M    |
| Output tokens per merged family (whole family)     | 110,458   | 103,569 |
| Cache-read tokens per merged family (whole family) | 19.48M    | 18.27M  |
| Merge rate                                         | 74.1%     | 73.2%   |
| First CI pass                                      | 88.0%     | 84.2%   |
| Median time to merge                               | 20h 57m   | 23h 50m |

**Spot check of delivery and compliance** (2026-12-05, 5 treatment and 4 control filed_work runs via `bossctl agents prompt` and transcripts): the directive was delivered to agy (prompt body) and Codex (developer message) treatment runs and absent from control; Grok delivery (via `--rules`) could not be verified because the launch instruction payload is not persisted. Codex obeyed (0-1 interim messages vs 15-24 in control); Grok did not (narrated every turn); agy showed no visible difference. Where output goes: Codex hidden reasoning 30-46% of output, the rest mostly tool-call arguments (patches, commands); agy and Grok output dominated by edit/tool arguments and thinking; visible narration is ~3-5% of output.

**Why it failed:** output tokens are ~0.3-0.6% of total tokens (cache reads dominate) and roughly 20% of list-price cost (an output token costs ~50x a cache read). The directive can only reach narration (~3-5% of output), so its ceiling is about 1% of cost: far below task-to-task variation. The agy treatment's higher token use (median 2.5x control) is a task-mix effect (larger tasks, peak context ~500K, two outlier runs at 81M and 64M tokens), not caused by a ~100-token directive.

**Decision:** Failure, called 2026-12-05 by the repo owner. Lessons: evaluate experiments on cost/quota, not raw tokens; verify a treatment targets a material share of cost before running it; larger levers are edit-argument size (whole-file rewrites) and rounds x context.

<a id="ci_as_build"></a>

### `ci_as_build` (success: adopted 2026-12-09)

- **Historical lane:** `worker_prompt` (formerly registered after `blocking_waits` and `terse_worker_output_instructions`; the adopted workflow no longer holds the lane).
- **What it is:** treated Standard implementation and conflict-resolution workers in local Bazel workspaces with a `.buildkite` directory skip the full local build/test pass before pushing and after a rebase. They push, wait with `gh pr checks <pr-number> --watch` in the same session, read failing logs, and fix and push until CI is green. Individual local targets remain allowed; the pre-push lint gate is unchanged. Source: [historical experiment key](../engine/feature-flags/src/flags/ci_as_build.rs) and [default prompt and eligibility](../engine/execution-runner/src/runner/prompt/ci_as_build.rs). See also [the experiment reference](token-experiments.md#ci_as_build).
- **Status:** adopted as the default for eligible workspaces, approved by the repo owner on 2026-12-09. The flag and split are retired; historical results remain available through `boss cost experiment ci_as_build`.
- **Outcome at the decision:** `boss cost experiment ci_as_build`, all-time, taken 2026-12-09 at about 18:45 CST. Estimated cost is API list price, not billing. Deltas are treatment minus control.

| Metric                                  | Treatment            | Control               | Delta                                       |
| --------------------------------------- | -------------------- | --------------------- | ------------------------------------------- |
| Families                                | 99                   | 109                   | Binomial p=0.53; guardrail sample reached   |
| Estimated cost per merged family        | —                    | —                     | −$1.87 (median −$1.89; trimmed mean −$3.66) |
| `filed_work` estimated cost per run     | $8.68 (median $4.43) | $11.49 (median $6.11) | —                                           |
| `filed_work` runs per qualifying family | 1.41                 | 1.30                  | —                                           |
| Merge rate                              | —                    | —                     | +8.0 pp                                     |
| First-CI pass rate                      | —                    | —                     | +5.1 pp                                     |
| CI-fix loops per family                 | —                    | —                     | −0.06                                       |
| Revisions per family                    | —                    | —                     | −0.36                                       |
| Revisions per merged PR                 | —                    | —                     | −0.15                                       |
| Review findings per PR                  | —                    | —                     | −1.01                                       |
| Post-merge follow-ups per merged PR     | —                    | —                     | +0.04                                       |
| Median time to ready                    | —                    | —                     | −11m 49s                                    |
| Median time to merge                    | —                    | —                     | +2h 15m                                     |

**Time-to-merge caveat:** the +2h 15m gap is very likely a driver-mix confound rather than a treatment effect: almost all of it occurs after the PR is ready, while waiting for hand merge. Merged treatment families were 43% agy / 25% codex, versus 25% agy / 56% codex in control. Agy families take about 17–18h to merge in both arms, versus about 6h for codex. Within-driver medians were:

| Driver | Treatment   | Control    | Reported delta   |
| ------ | ----------- | ---------- | ---------------- |
| agy    | 18.4h       | 16.8h      | +1.5h            |
| codex  | 6.3h        | 6.7h       | −0.4h            |
| grok   | 7.1h        | 10.0h      | −2.9h            |
| claude | 15.9h (n=6) | 1.3h (n=3) | Too few families |

Reweighting to a common driver mix puts the gap at about −0.2h to +0.6h. These are reported rounded values, not evidence of a causal merge-time regression.

**Open measurement question:** arm balance was off in ways family-hash assignment should not produce: codex-first families were 26 treatment versus 57 control (p=0.0009), and non-Boss-product families were 11 versus 1 (those repositories may not be eligible). The cause was not determined. The overall family-count p=0.53 does not resolve these subgroup imbalances; interpret pooled comparisons with that limitation.

**Decision:** **Success; adoption for every eligible family approved by the repo owner on 2026-12-09** (evening CST). Lower estimated cost and faster readiness, with the recorded quality guardrails, supported adoption. Keep the driver-mix caveat and unexplained arm imbalance alongside this conclusion.

<a id="ci_as_checkleft"></a>

### `ci_as_checkleft`

- **Lane:** `worker_prompt` (registered after `blocking_waits` and `ci_fix_detailed_brief`, so it is held while any of them is splitting). The default CI build workflow does not hold the lane.
- **What it is:** in local repositories with Buildkite CI and `CHECKS.yaml`/`CHECKS.toml`, treated Standard workers skip the pre-push `checkleft run` gate (cube push gate, PreToolUse push guard, and rules/prompt requirements) and wait on CI in the same run, treating CI's checkleft findings like local lint output until green. See [`token-experiments.md`](token-experiments.md#ci_as_checkleft).
- **Status:** registered, `off` (ships inert). The owner switches `ci_as_checkleft` on to start a split.
- **Outcome so far:** none.
- **Decision:** none. Compare median time to ready (first poll that saw the PR ready for review) and tokens per merged family per arm, within one driver only.

### `ci_watch_guard` (experiment dropped 2026-12-15)

- **Lane:** none; Claude-only.
- **What it was:** the tool guard refused CI watch commands for Claude workers, except eligible workers whose default CI build workflow required waiting on CI. See [`token-experiments.md`](token-experiments.md#ci_watch_guard).
- **Status:** retired (dropped 2026-12-15). The flag, split companion, and guard are removed; the former OFF behavior is permanent. Recorded arms and outcome readouts are preserved. Previously running (split) from about 2026-12-08 CST.
- **Outcome at the decision** (2026-12-14 ~23:57 CST, from `boss cost experiment ci_watch_guard` and `boss cost review-yield --experiment ci_watch_guard`; treatment minus control; affected-stage per-run estimates at API list price as of 2026-12-06, not billing; whole-family cost delta withheld by CLI because >5% of runs or merged families are unpriced in at least one arm; no significance tests beyond SRM balance checks):

| Measure                       | Treatment | Control | Delta                       |
| ----------------------------- | --------- | ------- | --------------------------- |
| Families                      | 39        | 34      |                             |
| Merged families               | 38        | 34      |                             |
| `filed_work` per run (cost)   | —         | —       | +$4.44 mean / +$0.25 median |
| `filed_work` per run (tokens) | —         | —       | +1.43M median               |
| Next-CI green                 | —         | —       | −10 pp                      |
| Findings per PR               | —         | —       | +0.90                       |
| Expired waits                 | 16.2%     | 2.7%    |                             |

- **Decision:** **Dropped (`off`)**, 2026-12-15 (~00:15 CST), by the repo owner. Small sample, but worse on every axis.

<a id="ranged_reads"></a>

### `ranged_reads` (retired: dropped 2026-12-23)

- **Lane:** none; Claude-only.
- **What it was:** a PreToolUse hook refused a `Read` of a text file over 350 lines unless it named a range, and treated launches lowered Claude's read-output cap to 10,000 tokens. From R7 step 1 (mono#4018); see [`token-experiments.md`](token-experiments.md#ranged_reads).
- **Status:** retired. The flag, split companion, hook, guard script and environment export are removed; every launch now matches what control launched with. `boss cost experiment ranged_reads` still reads the arms recorded while it ran.
- **Outcome at the decision** (read 2026-12-23; all affected Claude implementation and fix runs since 2026-12-17):

| Measure              | Treatment | Control | Delta |
| -------------------- | --------- | ------- | ----- |
| Runs                 | 53        | 46      |       |
| Tokens per run       | 7.62M     | 6.53M   | +17%  |
| Model rounds per run | 63.1      | 53.1    | +19%  |

- **Decision:** **Dropped (`off`)**, 2026-12-23, by the repo owner. This meets the documented early-stop rule (rounds up 15% with tokens no lower). The family-level token interval includes zero, so harm is not proven; there is no sign of a saving.

<a id="codex_reasoning_effort"></a>

### `codex_reasoning_effort`

- **Lane:** none; Codex-only, `standard` reasoning only.
- **Hypothesis:** based on the 2026-12-14 ~23:57 CST readout across 1,153 PR families, Codex was both the highest-volume driver (462 families by first launch) and the most expensive per merged family ($23.21 mean / $15.58 median API list-price estimate vs Claude $13.46/$6.23, Grok $16.70/$11.30, Agy $15.73/$8.97), with strong quality (first-CI pass 87.9%, revisions/family 1.29, median time to merge 5h 4m). Because ~96% of tokens are cache reads and `filed_work` accounts for ~47% of tokens per merged family, lowering Codex's reasoning effort by one notch on `standard`-reasoning coding work should cut reasoning/turn volume and cache-read spend materially without degrading merge rate, first-CI pass rate, or revision volume.
- **Arms:**
  - **Treatment:** for Codex-first PR families whose root work item uses `standard` reasoning, every Codex `standard`-reasoning coding execution in the family (filed work, review-finding revisions, CI fixes, conflict resolutions) launches with `model_reasoning_effort` one notch lower than control (`max`→`xhigh`, `xhigh`→`high`, `high`→`medium`, `medium`→`low`, `low` floored at `low`, unset unchanged), keeping the selected model (`gpt-6-astra` / `gpt-6.1-sol`) and prompt addendum unchanged. `investigation` rows, non-Codex drivers, reviewers, and review guides are never treated; non-Codex and non-`standard`-root families record `not_applicable`.
  - **Control:** current Codex effort mapping (`trivial`→`low`, `small`→`medium`, `medium`→`high`, `large`→`xhigh`, `max`→`max`).
- **Metrics:** primary readout via `boss cost experiment codex_reasoning_effort` (primary stage `filed_work` tokens/cost per finished family, whole-family tokens/cost per merged family, per-stage breakdown across `review_finding_revision`, `ci_fix_revision`, and `conflict_revision`, plus quality metrics) and per-run effort verification via `boss cost rows --experiment codex_reasoning_effort --group-by experiment_arm,effort_value,pipeline_stage`.
- **Guardrail:** 40 enrolled families per arm (`GuardrailSample::Families`). Hard stop immediately on any treated launch failure, hook loss, or rejected `model_reasoning_effort` flag. Once both arms reach 40 enrolled families, stop if treatment first-attempt CI pass rate drops >10 pp below control, merge rate drops >10 pp below control (accounting for still-open families), or revisions per family exceed 1.5× control. See [`token-experiments.md`](token-experiments.md#codex_reasoning_effort).
- **Status:** registered, not started (`off`; ships inert). The repo owner flips `codex_reasoning_effort` on (with `codex_reasoning_effort_ab_split` default on) to start the split.
- **Outcome so far:** none.
- **Decision:** none.

<a id="review_guide_single_call"></a>

### `review_guide_single_call_v4`

- **Lane:** none.
- **What it is:** a treated family's review guide is written by one direct model call instead of an agent session. See [`token-experiments.md`](token-experiments.md#review_guide_single_call).
- **Status:** registered, not started (`off`; ships inert).
- **Outcome so far:** none. Restarted 2026-12-23 from `review_guide_single_call_v3` because the treatment call moved from pinned `claude-sonnet-4-6` to the Sonnet family model (currently `claude-sonnet-5-6`, explicit `medium` effort). The earlier keys `review_guide_single_call` and `review_guide_single_call_v2` did not count the treatment's model call, so their token figures are invalid and must not be used for a decision.
- **Decision:** none.

<a id="review_fix_evidence_v1"></a>

### `review_fix_evidence_v1`

- **Lane:** `worker_prompt` (priority 190, registered after `blocking_waits`, `ci_fix_detailed_brief`, `ci_as_checkleft` and `containing_project_slim_v2`).
- **What it is:** injects a SHA-pinned `## Pinned review-fix evidence` packet into pre-merge review-finding revision prompts from local artifacts only (reviewed commit SHA and comparison merge-base, one-line-per-finding anchor index, validated unified diff hunks at the reviewed commit, and recorded CI/check outcomes pinned to that SHA), with explicit stale/unavailable handling and control fallback on missing core provenance. See [`token-experiments.md`](token-experiments.md#review_fix_evidence_v1).
- **Status:** registered, not started (`off`; ships inert). The repo owner switches `review_fix_evidence_v1` on (with `review_fix_evidence_v1_ab_split` default on and `token_experiments` on) to start the split.
- **Outcome so far:** none.
- **Decision:** none.

<a id="never-enrolled-any-family"></a>

## Never enrolled any family (no data)

These eight experiments have never enrolled any family (no data):

- `codex_reasoning_effort` (registered, not started; see [above](#codex_reasoning_effort))
- `review_fix_evidence_v1` (registered, not started; see [above](#review_fix_evidence_v1))
- `ci_fix_standard_tier_v2` (registered, `off`; see [above](#ci_fix_standard_tier_v2))
- `post_merge_followup_bar` (designed, not started)
- `ci_as_checkleft` (registered, `off`; see [above](#ci_as_checkleft))
- `containing_project_slim` (registered, `off`; see [`token-experiments.md`](token-experiments.md#containing_project_slim))
- `coordinator_autocompact` (designed, not started)
- `coordinator_size_rotation` (designed, not started)

## Not yet registered

### Designed, not started

Listed in design section 9 with no pull request found as of this writing: `post_merge_followup_bar` (R1 step 4), and the coordinator pair `coordinator_autocompact` and `coordinator_size_rotation` (R8).
