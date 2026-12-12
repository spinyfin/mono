# Investigation: merge-backend head binding and cancellation guarantees for automatic merge intent

- **Date:** 2026-12-08
- **Kind:** investigation. The 2026-12-08 pass was read-only: no code, repository settings, queue entries or pull requests were changed, and the only writes were this document and the matching amendment to the design. On 2026-12-11 live mutation probes ran in `spinyfin/merge-probe-gh`; `brianduff/merge-probe-trunk` was checked for Trunk readiness but could not run Trunk probes ([section 9.1](#91-probe-repository-runbook-and-results-2026-12-11)). The GitHub work was a partial, backend-only evidence checkpoint, not a completed qualification. No production repository, queue or setting was touched.
- **Question:** when Boss submits a merge on its own authority, can the configured GitHub or Trunk mechanism guarantee that only the reviewed PR head merges, and that a cancellation is real? If not, which enforcement closes the gap?
- **Source baseline:** `eecfa180` on `main`; `gh` 2.92.0; live repository settings and GraphQL schema as read on 2026-12-08.
- **Related:** [automatic merge intent design](../designs/auto-merge-intent-for-low-risk-prs.md) (mono#4465), [merge intent](../merge-intent.md), [merge-queue CI verification](../runbooks/merge-queue-ci-verification.md), [Trunk pre-enforcement validation](../runbooks/trunk-merge-queue-pre-enforcement-validation.md), [mono GitHub-to-Trunk investigation](mono-merge-queue-github-to-trunk-2026-10-14.md).
- **Evidence labels:** **[verified]** means read at the cited source line, quoted from the vendor's official documentation, or returned by a live read-only query on the date above. **[inference]** is a conclusion drawn from verified facts. **[unobserved]** marks behaviour that only a live mutation probe can settle; none was run in the 2026-12-08 pass (see [Method and limits](#2-method-and-limits)). **[probed]** means observed in a live probe in a dedicated test repository on 2026-12-11, with the PR and commits cited in section 9.1.

The design requires one property of any backend that carries an automatic merge: the merge applies the reviewed PR contribution and nothing pushed later. This investigation reads the GitHub and Trunk contracts, the two Boss adapters, and three months of production queue history against that property, and identifies the simpler head-bound route to test before choosing any additional enforcement.

## Selected next step

**Probe results, 2026-12-11** ([section 9.1](#91-probe-repository-runbook-and-results-2026-12-11), conclusions in [section 9.2](#92-conclusion-per-backend)):

- **GitHub's exercised REST path supports the simpler route, but qualification is incomplete.** `enqueuePullRequest` with `expectedHeadOid`, submitted once required checks are green, refused a stale head. Once the PR was queued, GitHub refused every REST ref update and force-push to its head branch, and `dequeuePullRequest` removed the entry within one read every time. These results cover only the scenarios in [section 9.1](#91-probe-repository-runbook-and-results-2026-12-11): asynchronous submission to an already-queued PR, an accepted request followed by a push before enqueue, invalidation/resubmission and several race/restart cases remain unobserved. Git-protocol pushes, a mono-equivalent required-check configuration and repeated race timings also remain open. GitHub is therefore **not yet supported for automatic arming**, and removing the contingency gate remains pending those confirmations ([section 9.2](#92-conclusion-per-backend)).
- **Auto-merge is ruled out for automatic intent.** An auto-merge armed with `expectedHeadOid` merged a head pushed after arming. This result does not depend on the unexercised queue cases.
- **Trunk remains unproven and is not supported.** The Trunk app did not act on the test repository and the probe session had no Trunk API key, so no Trunk probe ran. The documented contract still predicts that the simpler route fails on Trunk.

The 2026-12-08 plan follows unchanged; the bullets above supersede its "not proven" statements for the exercised GitHub scenarios only.

- **Run the isolated live probes first.** Test the hypothesis that Boss can submit against a specific head through GitHub `enqueuePullRequest` / merge with `expectedHeadOid`, or a Trunk equivalent if one exists, and rely on the backend evicting or refusing the submission after a push. Engine-side cancel on push complements that backend property.
- **The existing adapters have gaps.** GitHub's persistent auto-merge path and Trunk's documented PR-only submission do not establish that property. This evidence motivates probing candidate APIs; it does not establish that all native head-bound routes fail.
- **A per-head authorization gate is a contingency.** Only if the probes show the simpler route cannot hold the exact-head property on a backend should its gate be designed in detail and split into implementation rows, under the requirements in [section 8](#8-contingency-per-head-authorization-gate).
- **2026-12-08 baseline: native head binding had not been proven by live probes.** At that date no controlled submit/push/cancel/eviction probe had run, neither backend was supported, and the ledger in [section 9](#9-probe-ledger) was unobserved. The 2026-12-11 GitHub results above supersede that baseline only for the exercised cases; they do not establish support or eliminate the gate decision.

## 1. The property and the two candidates

The design's invariant: _an automatically authorized merge must apply the reviewed PR contribution, not an arbitrary later contribution._ A branch name, PR number, label or standing-intent row is not a substitute.

Test candidate (a) first; consider (b) only if live probes show (a) cannot provide it:

- **(a) Native head binding plus engine cancellation.** The submission names an expected head atomically, and the backend evicts or refuses it when the head is replaced. The engine also cancels on an observed push and confirms the removal.
- **(b) Contingency authorization gate.** If needed, design an engine-issued status that approves by default and denies heads that differ from an open automatic intent, with the operational safeguards in section 8.

Both are judged against the same scenarios: a head change between decision and submission, an external push after submission, a force-push back to a previously authorized commit, a base advance, a cancellation that races the merge, a queue eviction, and an engine restart.

## 2. Method and limits

### What was exercised

- **Vendor contracts.** GitHub REST, GraphQL and merge-queue documentation; the live GraphQL schema through introspection; the `gh` 2.92.0 source for `gh pr merge`; Trunk's merge-queue API reference (v1 and v2), branch-protection guide and failure reference. URLs are cited inline.
- **Adapter source.** The Direct adapter ([merge_when_ready.rs](../../engine/core/src/merge_when_ready.rs), [merge_orchestration.rs](../../engine/core/src/merge_orchestration.rs), [disarm_drain.rs](../../engine/merge-poller/src/disarm_drain.rs)) and the Trunk adapter ([models.rs](../../trunk_client/src/models.rs), [client.rs](../../trunk_client/src/client.rs), [trunk_queue_poller.rs](../../engine/merge-poller/src/trunk_queue_poller.rs), [review.rs](../../engine/app/src/app/review.rs)).
- **Adapter wire shape under test.** `bazel test //tools/boss/trunk_client:trunk_client_test` passes; it includes `submit_request_serializes_camel_case_and_omits_unset_optionals` and `cancel_pull_request_posts_to_the_right_path`, which pin the request bodies described in section 5.
- **Live read-only state.** Rulesets and branch protection for `spinyfin/mono` and `brianduff/flunge`; `boss engine trunk status` (token configured, queue smoke check ok, flunge queue running with nothing enqueued).
- **Production history as natural experiments.** GraphQL timelines for 1,600 mono PRs (#2871 to #4471, created from 2026-09-03 onward; 1,453 merged) and the most recent merged flunge PRs.

### What was not exercised, and why

The 2026-12-08 read-only pass performed no controlled submit, push, cancel or eviction against a real backend.

- **The 2026-12-08 pass had no isolated repository with either mechanism.** GitHub's merge queue exists only for organization-owned public repositories or Enterprise Cloud. The only scratch repository, `brianduff/checkleft-sandbox`, is a private personal repository with no queue, no Trunk installation, auto-merge off and an unprotected default branch.
- **Provisioning is an owner action.** Creating an organization repository, adding a merge-queue ruleset, installing the Trunk app and creating a Trunk queue all change account-level settings. On 2026-12-11 the owner-provisioned `spinyfin/merge-probe-gh` was available; `brianduff/merge-probe-trunk` still lacked a working Trunk app/queue.
- **Production was not a valid substitute.** Probing `mono` or `flunge` would put test entries in the queues real work merges through. The Trunk validation runbook already records that this cannot be done from an unattended session.
- **Worker sessions cannot create scratch PRs outside the managed path**, and reaching around that with raw API calls would defeat the guard that enforces it. The 2026-12-11 GitHub probes used the Git database REST API rather than `git push` / `jj git push`; that transport limitation is part of the evidence boundary in section 9.2.

The 2026-12-11 run exercised a subset of GitHub's backend contract and no Trunk behavior. It did not involve an isolated Boss engine, even though the probe repositories now provide the GitHub side needed for that next step. Section 9.1 records both the exercised scenarios and the unexercised ones.

### What is still needed to close the gap

Complete the remaining GitHub ledger scenarios, a git-protocol push from an external actor, and a mono-equivalent required-check configuration; then run the engine-present and restart cases against a fixture engine that contains only the probe repositories. Trunk needs its GitHub app and queue on `brianduff/merge-probe-trunk`, plus a probe-scoped API key with "Merge and cancel PRs" permission. Until those steps are recorded, the evidence supports only the narrower statements in section 9.2.

## 3. Configured mechanisms

| Repository         | Boss mechanism                               | What merges the PR                                                | Protection that matters here                                                                                                                                                                                     |
| ------------------ | -------------------------------------------- | ----------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `spinyfin/mono`    | Direct (`merge_mechanism` unset)             | GitHub's native merge queue, entered through `gh pr merge --auto` | Ruleset requires the merge queue (squash, all-green, 60-minute check timeout, no bypass actors). Classic protection requires three `buildkite/mono/*` statuses pinned to one app; `enforce_admins` is **false**. |
| `brianduff/flunge` | Trunk queue (`merge_mechanism: trunk_queue`) | Trunk's app, by calling GitHub's merge API                        | Classic protection requires `buildkite/flunge-ci`; `enforce_admins` is **true**. A ruleset restricting updates exempts the Trunk app. No `.trunk/trunk.yaml`.                                                    |

All rows **[verified]** by live query. Every other registered product has `merge_mechanism` unset. Flunge merges are observably Trunk's: the eight most recent merged PRs were merged by the Trunk app, and the merge commit of flunge#2214 is a single-parent squash committed by GitHub, which is what a call to GitHub's merge API produces.

The engine, the owner and every worker session act on GitHub as the same account with the same token **[verified]**. Workers already call merge mutations with it: the CI-verification runbook has a worker re-enqueue an unchanged head with `enqueuePullRequest`, or arm auto-merge with `--match-head-commit`.

## 4. Contract evidence: GitHub

### 4.1 Expected-head inputs and the existing adapter

- The Direct adapter runs `gh pr merge --squash --match-head-commit <sha> [--auto]` **[verified, merge_when_ready.rs]**. `gh` sends that value as `expectedHeadOid` **[verified, gh 2.92.0 `pkg/cmd/pr/merge/merge.go:294`]**.
- On a branch that requires a merge queue, `gh` always uses `enablePullRequestAutoMerge`; it never calls `enqueuePullRequest` **[verified, `merge.go:298-304`, `487`]**.
- GitHub describes the field on `MergePullRequestInput` as "OID that the pull request head ref must match to allow merge; if omitted, no check is performed", and on the auto-merge and enqueue inputs as "The expected head OID of the pull request" **[verified, live schema]**. The REST equivalent returns 409 "if sha was provided and pull request head did not match" ([merge a pull request](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request)).
- These inputs check the head at submission. Whether the candidate enqueue or merge path also prevents a later head from landing is **[unobserved]** and must be probed separately from the existing persistent auto-merge path.

### 4.2 An armed auto-merge has no head

- `AutoMergeRequest` exposes author, commit text, `enabledAt`, `enabledBy` and merge method. It has no head field **[verified, live schema]**.
- GitHub's rule for dropping it: "Auto-merge is disabled if someone without write permissions pushes new changes to the head branch or switches the base branch" ([automatically merging a pull request](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/automatically-merging-a-pull-request)). A push by an account **with** write access leaves it armed.
- Production agrees. All 57 `AutoMergeDisabledEvent`s in the sample are `manually_disabled`; none follows from a push. mono#4072 was armed at 03:02:55Z, force-pushed at 04:20:39Z, entered the queue at 04:32:40Z with no intervening arm or disarm event, and merged the force-pushed head **[verified]**. mono#4027 stayed armed across at least nine force-pushes.
- Every pusher in Boss's world has write access, so the armed window is unbound **[inference from the three points above]**. [merge-intent.md](../merge-intent.md) already states this: "left armed, it would merge whatever the worker pushes the moment checks pass".

### 4.3 What a queued entry does under a push is not documented

- A queue entry is built as a merge group on a `gh-readonly-queue/*` branch, with "a different `sha` from the pull request" ([managing a merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)).
- The documented removal reasons are CI failure, CI timeout, a user removal, and a branch-protection failure. The webhook's reason enum has no head-changed value **[verified]**. The documentation says nothing about a push to a queued PR.
- Production cannot fill the gap: the sample has **zero** force-pushes into a live entry. Of 1,853 queue exits (1,447 merged, 289 failed checks, 106 merge conflicts, 5 manual, 4 queue cleared, 2 timeouts), the four manual removals that were followed by a push each precede it by 16 to 53 seconds: something removed the entry first and pushed afterwards. The fifth was a close.
- An unofficial community report describes a force-pushed queued PR staying queued on stale CI. It is not a GitHub statement and is not relied on here.
- Whether GitHub evicts, rebuilds or merges the stale group was **[unobserved]** in the 2026-12-08 pass. The 2026-12-11 isolated probes instead found that GitHub refuses REST ref updates while the PR is queued, so no replacement head joined those entries **[probed]**. That observation does not cover every push transport or cancellation/eviction race; see the coverage table in section 9.1.

### 4.4 Cancellation is PR-scoped, and the engine's command does not reach a queued entry

- `disablePullRequestAutoMerge` and `dequeuePullRequest` take a pull request id only. Neither names a head or an entry **[verified, live schema]**, so a cancel cannot be made conditional on what it is cancelling.
- The engine's only GitHub cancellation is `gh pr merge --disable-auto` **[verified, merge_when_ready.rs `gh_disarm_auto_merge`]**. No engine code calls `dequeuePullRequest`.
- `gh` checks queue membership before it looks at `--disable-auto`, reports "already queued to merge", and exits 0 **[verified, `merge.go:214-219`, `543-550`, `167`]**. GitHub's own guide says "You cannot use GitHub CLI to remove a pull request from a merge queue".
- On a queued PR the engine's disarm therefore does nothing and reports success, and the disarm obligation is recorded as complete **[inference from source; confirmed live on the 2026-12-11 REST/GraphQL probes]**. This affects today's human-requested merges as well as any automatic one.
- A cancellation can always lose to the merge itself. [disarm_drain.rs](../../engine/merge-poller/src/disarm_drain.rs) already treats "GitHub merged the PR first" as an expected outcome.

### 4.5 The asynchronous merge endpoint is the nearest native candidate

`PUT /repos/{owner}/{repo}/pulls/{n}/merge-async` accepts `sha` and `merge_action: merge_queue`, and documents: "if the PR is pushed in between the merge being requested and being executed, the merge will be cancelled" ([pulls reference](https://docs.github.com/en/rest/pulls/pulls)). That is the only documented binding that outlives the request.

Include this endpoint in the simpler-route probes alongside GraphQL `enqueuePullRequest` and merge with `expectedHeadOid`. The adapter does not use it. The 2026-12-11 probes found that a stale `sha` was refused and a matching green request returned 202 before enqueue; they did **not** establish the endpoint's behavior on an already-queued PR or an accepted request followed by a push before enqueue ([section 9.1](#91-probe-repository-runbook-and-results-2026-12-11)). Cancellation remains PR-scoped.

## 5. Contract evidence: Trunk

- **Submission carries no head.** The adapter sends `repo`, `pr.number`, `targetBranch`, and optionally `priority` and `noBatch` **[verified, models.rs; pinned by the tests in section 2]**. Trunk's v1 and v2 submit schemas accept no commit, expected head or entry id ([API reference](https://docs.trunk.io/merge-queue/using-the-queue/api)); v2 rejects unknown properties. The comment command, bot checkbox, label, browser extension, web app and CLI submit by PR as well.
- **A push keeps the entry.** "A push to the pull request sends a queued entry back to `notReady` to wait on the new commit, and a resubmitted pull request reuses its entry and starts again at `notReady`." The `PR_PUSHED_TO` cancellation reason is documented as applying to "older entries only; a push now returns an entry to `notReady`" **[verified]**. The entry then tests and merges the new head. This is the opposite of invalidation on replacement.
- **Cancellation is by PR number** (`TrunkPrLookup`) **[verified, trunk_queue_poller.rs `cancel_intent`]**. v2 ignores the request body. Trunk does not yet honour idempotency keys on writes.
- **The adapter never compares heads.** Trunk reports the head it indexed (`prSha`), but no engine code reads it **[verified by search]**. The Trunk path's "approved head" is whatever the merge poller last stored.
- **Trunk lands through GitHub's merge API and is subject to branch protection.** "Trunk doesn't admit a submitted PR for testing until GitHub considers it ready to merge." A refusal at landing surfaces as `GITHUB_API_BRANCH_PROTECTION_UNMET`. Classic required status checks "cannot be bypassed by any GitHub App" ([configure branch protection](https://docs.trunk.io/merge-queue/getting-started/configure-branch-protection)) **[verified]**.
- **Documented exceptions bypass protection.** Direct-to-queue submissions merge through Trunk Sudo, "bypassing branch protection", where the rule type allows it.
- **Trunk waits on branch-protection checks while testing.** "By default, Trunk waits on the same required status checks defined in your branch protection rules while testing a PR in the queue", overridable in the Trunk UI or `merge.required_statuses` **[verified]**. This would matter if the contingency gate is needed (section 8).

The documented submit route does not provide native head binding. The Trunk probes must verify the observed push/cancel behavior and determine whether a head-bound equivalent exists; do not infer an unsupported expected-head field. If no such route exists or replacement heads can merge, that evidence triggers contingency design for Trunk only.

## 6. Evidence matrix for the existing adapters

These findings describe the inspected adapters, not the candidate head-bound routes. "Engine-dependent" means the outcome relies on the engine noticing and acting in time, which is not a backend guarantee. The candidate routes were unobserved in the 2026-12-08 pass; [section 9.1](#91-probe-repository-runbook-and-results-2026-12-11) records the partial 2026-12-11 GitHub results and the cases still open.

| Scenario                                       | GitHub, existing adapter                                                                                                          | Trunk, existing adapter                                                                                               |
| ---------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| Head changes between decision and submission   | `expectedHeadOid` rejects a mismatch **[verified contract]**.                                                                     | No head in the submit request **[verified contract]**.                                                                |
| External push after submission, checks pending | Persistent auto-merge survives write-access pushes **[verified contract and mono#4072]**.                                         | Entry returns to `notReady` for the new head **[verified contract]**.                                                 |
| Push while queued or testing                   | REST ref updates were refused while queued **[probed 2026-12-11]**; eviction, rebuild and other push transports **[unobserved]**. | New head is tested; a push during landing gives `PR_UPDATED_AT_MERGE_TIME` **[verified contract, not a live probe]**. |
| Force-push back to an earlier accepted commit  | Cancellation and reuse remain **engine-dependent**.                                                                               | Cancellation and reuse remain **engine-dependent**.                                                                   |
| Base advances                                  | Queue rebuilds and retests the PR contribution **[documented]**.                                                                  | Queue rebuilds and retests the PR contribution **[documented]**.                                                      |
| Cancellation racing merge                      | Existing `--disable-auto` is a queued-entry no-op **[verified source; confirmed live 2026-12-11]**.                               | Separate cancel by PR number may fail or lag; reliability **[unobserved]**.                                           |
| Eviction followed by repair                    | Existing paths can re-arm new heads with the shared token **[verified source]**.                                                  | Poller resubmits by PR number **[verified source]**.                                                                  |
| Engine downtime with a replacement head        | Armed auto-merge merged a later head with no engine present **[probed 2026-12-11]**; queued-entry behavior **[unobserved]**.      | Documented route proceeds on the new head; controlled downtime test **[unobserved]**.                                 |

The 2026-12-11 probes narrowed the GitHub cells for the exercised backend-only REST path: a queued push was refused, `--disable-auto` was a no-op on a queued PR, and an armed auto-merge merged a later head with no engine present. They did not exercise eviction/resubmission, force-push reuse after invalidation, an engine restart, or a cancellation landing race. The Trunk cells are unchanged. The coverage table in section 9.1 is authoritative for the remaining gaps.

## 7. Selected experiment: head-bound submission and cancel on push

Start with the isolated-repository ledger below. For GitHub, test `enqueuePullRequest` and merge with `expectedHeadOid`, plus the asynchronous endpoint's `sha` binding. Keep the required queue in place: a route that bypasses it is not a solution. For Trunk, establish whether an equivalent head-bound submission is available and test the documented PR-only path as a baseline.

For each backend, answer three questions with calls and timelines: **is submission head-bound; does a later push evict, rebuild, or merge the old/new head; and does cancellation take effect reliably?** Observe both the backend alone and the engine's cancel-on-push behavior. Pausing the engine after submission distinguishes backend protection from a successful polling race.

A backend qualifies only if submission rejects a stale expected head, replacement heads cannot inherit the submission, and cancellation is confirmed in backend state. A successful cancel response alone is not proof. A new head must need new qualification and a new submission; silently rebuilding and merging it fails the exact-head property. Record if the old head lands during a push or cancellation race, including whether the merge had already committed before cancellation. Base advances must preserve the reviewed PR contribution.

A passing probe selects the simpler route for that backend. A failing probe triggers detailed contingency design for that backend; an inconclusive probe leaves it unproven. Neither outcome permits automatic arming before implementation and acceptance evidence are complete. A successful result on one backend says nothing about the other.

## 8. Contingency: per-head authorization gate

**Not the selected plan and not an active implementation breakdown.** Only if section 9 shows the simpler route cannot hold the exact-head property on a backend should a gate be designed in detail and split into rows. Potential units are an engine-issued status crate, GitHub merge-queue binding, and Trunk enforcement for the affected backend. File lists, estimates, and admission dependencies will be specified only if the evidence makes that work necessary.

The owner requirements for any later design are:

- **Approve by default.** Post success on every head except heads of PRs with an open automatic merge intent for a different head. Human merges, including merges outside Boss, must not need a separate Boss approval.
- **Shadow period.** Post the status but do not require it until missing or late statuses on merged PRs are measured at zero. Record the observation window, merged-PR count and timing evidence; an unmeasured absence of failures is insufficient.
- **One-step break-glass.** Document how to disable the rule or use admin bypass in one step, and keep admin bypass available. Enforcing this gate for administrators is not a prerequisite; automated paths must not use that escape hatch.
- **Restart reconciliation and alerting.** Reconcile live heads and open automatic intents after restart, repair missing or stale statuses, and alert on otherwise green PRs missing the status.
- **Kill switch means approve-everything.** When automatic merging is disabled, cancel automatic submissions and revert the status policy to success for every head, including clearing stale denials. Ordinary merges must not depend on restoring automation.

A later design must reconcile these requirements with exact-head enforcement, including status timing on a new head, force-push reuse, PRs sharing a commit, GitHub merge-group mapping, Trunk admission and landing checks, and recovery during downtime. It must establish issuer identity and repository settings using existing credential/transport infrastructure where possible. No new app, required context, or branch-protection change is a prerequisite for the selected simpler-route probes.

If the contingency is triggered, its own validation must cover required-status timing and issuer protection, GitHub group mapping and removal, Trunk push/revocation races and test-branch statuses, shadow measurements, restart alerts, break-glass and the approve-everything kill switch. Those are conditional validation obligations, not probes to run before testing native binding.

## 9. Probe ledger

**The 2026-12-08 list below is the plan. Results are in [section 9.1](#91-probe-repository-runbook-and-results-2026-12-11). The 2026-12-11 run exercised only the cases explicitly recorded there; GitHub probes 3 and 8 are incomplete, probe 9 is only a no-engine auto-merge observation, and Trunk probes 5 to 9 remain unobserved.** Use dedicated repositories with no production work. Each run records repository settings/API version, PR, original and replacement commits, submission/cancel payloads and responses, queue identity and state, timestamps, checks, final merged head/contribution, and cleanup. Repeat races at controlled checkpoints and report counts and every outcome, not only successful examples. No authorization gate is installed for these probes.

1. **GitHub, head-bound submit.** Exercise `enqueuePullRequest` and merge with `expectedHeadOid` on a queue-required branch. Try both matching and stale heads and a push between decision and request. Record acceptance/rejection and the selected queue entry; do not substitute persistent auto-merge for either candidate.
2. **GitHub, push after submission.** Push and force-push with write access while checks are pending, while queued, while group checks run, and near landing. For each API, record whether the entry is evicted, rebuilt on the new head, or merges the old/new head. Start with engine cancellation paused, then repeat with cancel on push enabled.
3. **GitHub, asynchronous merge endpoint.** Submit with `sha` and `merge_action: merge_queue`, push before and after enqueue, and record what "cancelled" means and which head, if any, merges. Include an already-queued PR.
4. **GitHub, cancellation reliability.** Call `dequeuePullRequest` on a queued entry and compare `gh pr merge --disable-auto` in the same state. Observe actual removal and whether any merge or automatic re-entry follows; repeat during testing and near landing. Test pending auto-merge disarm separately and distinguish a merge committed before cancel from ineffective cancellation.
5. **Trunk, head-bound submit availability.** Check the current supported API for an expected-head equivalent, if any, and record the precise contract. Exercise matching/stale-head requests if available; otherwise explicitly record its absence and the PR-only baseline. Never invent an accepted field.
6. **Trunk, push after submission.** Submit, push/force-push before readiness, during testing, and near landing. Record eviction, return to `notReady`, rebuild, and the old/new head actually merged. Compare backend behavior with engine cancellation paused and cancel on push enabled; a replacement head landing is a failed hypothesis.
7. **Trunk, cancellation reliability.** Cancel at each queue stage, including after tests pass and near landing. Record response, observed removal latency, subsequent state and final merge result; a successful response without removal is not success. Include resubmission so a late PR-scoped cancel cannot silently target a newer attempt.
8. **Both backends, reuse and base advance.** Force-push back to an earlier accepted SHA after invalidation, exercise eviction/resubmission, and advance the base. Verify that replacement heads require fresh qualification/submission and that base rebuilds preserve only the reviewed PR contribution.
9. **Both backends, restart.** Pause the engine with a submitted request or queued entry, push a new head, and record the backend's result before restart. Restart and observe reconciliation and cancellation. A replacement head must not merge while the engine is absent; reconciliation alone cannot establish backend protection.

### 9.1 Probe-repository runbook and results (2026-12-11)

This section is the probe-repository runbook. The separate `merge-backend-probe-repositories.md` deliverable is folded in here: repository settings, isolated-engine access and reset steps are below, followed by the dated evidence. Keeping the procedure beside the results makes the evidence boundary visible; no standalone runbook ships in this PR.

#### Repository settings

- **GitHub repository:** `spinyfin/merge-probe-gh` (public, organization-owned). Its "Merge Queue" ruleset uses squash, `ALLGREEN`, build 5, merge 1 to 5, 5-minute wait, 60-minute check timeout, and no bypass actors. It also requires the GitHub Actions check `check`, which runs on `pull_request` and `merge_group` and sleeps 90 seconds. The `PROBE_SLEEP` variable was never set. Merge groups landed about 115 to 135 seconds after they were first observed.
- **The probe does not copy mono's required-check mechanism.** Read-only queries on 2026-12-11 (`gh api repos/spinyfin/mono/rules/branches/main`, `gh api repos/spinyfin/mono/branches/main/protection`, and the equivalent `rules/branches/main` query on `spinyfin/merge-probe-gh`) showed that mono's merge-queue and pull-request rules match the probe ruleset, but mono's three required checks are **classic branch-protection status checks** (`buildkite/mono/mac-app-build`, `buildkite/mono/checks`, and `buildkite/mono/bazel-build-test`, app id 805657, `enforce_admins: false`). The probe's `check` is a **ruleset required status check** instead. Results therefore cannot be generalized to mono's configuration without a separate confirmation.
- **Trunk repository:** `brianduff/merge-probe-trunk` (private). Classic protection requires `check` with `enforce_admins`, and `check` also runs on `trunk-merge/**` pushes. The Trunk app and queue were not operational there during this pass.
- **No authorization gate or production target is used.** Do not probe `spinyfin/mono` or `brianduff/flunge`, do not install an authorization app/status for these native-binding probes, and re-read the settings before each session so the result has a dated baseline.

#### Isolated-engine access

The 2026-12-11 results were backend-only: **no Boss engine was involved**. The following is the access procedure for the remaining engine-present, cancellation and restart cases; it was not exercised in this pass.

Start a fresh fixture engine with worker pools off and a unique socket. The non-production `--socket-path` puts the engine in test-fixture mode, deriving its database, events socket, pid file and control token from that path:

```sh
ENGINE_SOCKET="/tmp/boss-merge-probe-$(uuidgen).sock"
env -u BOSS_EVENTS_SOCKET \
  BOSS_WORKER_POOL_SIZE=0 \
  BOSS_AUTOMATION_POOL_SIZE=0 \
  BOSS_REVIEW_POOL_SIZE=0 \
  BOSS_ATTACHMENT_PORT=0 \
  bazel run //tools/boss/engine/core:engine -- --socket-path "$ENGINE_SOCKET"
```

In another shell, point every client explicitly at that same socket and create only the probe products in the fixture database. Use the slug returned by `product create`:

```sh
boss --socket-path "$ENGINE_SOCKET" --no-engine-autostart \
  product create --name merge-probe-gh \
  --repo git@github.com:spinyfin/merge-probe-gh.git --no-autostart
boss --socket-path "$ENGINE_SOCKET" --no-engine-autostart \
  product set-merge-mechanism <github-probe-slug> --mechanism direct
boss --socket-path "$ENGINE_SOCKET" --no-engine-autostart \
  product show <github-probe-slug>
```

For Trunk, repeat with `git@github.com:brianduff/merge-probe-trunk.git`, set `trunk_queue`, and use `boss --socket-path "$ENGINE_SOCKET" engine trunk set-token` only with a probe-scoped key that has the "Merge and cancel PRs" permission. If the fixture cannot isolate that credential from the production key, stop instead of reading or reusing the production secret. Confirm `boss --socket-path "$ENGINE_SOCKET" engine trunk status` before submitting.

The fixture database contains only products created in it, but the engine still has the host account's GitHub access; it can reach any repository that account can reach. The probe-repository restriction is an operational boundary, not a sandbox. Never register `spinyfin/mono` or `brianduff/flunge` in the fixture, never launch the installed production app or engine, and do not set `CUBE_DATA_DIR` or other runtime overrides to production locations. For app inspection, use the isolated capture recipe with `BOSS_SOCKET_PATH="$ENGINE_SOCKET"` and `BOSS_ENGINE_AUTOSTART=0`. See the [isolated-engine investigation](isolated-second-boss-instance-e2e-testing-2026-10-09.md) for the full path-isolation boundary.

#### Reset procedure

Preserve the probe PR and its timeline as evidence; reset by creating a fresh scenario, not by rewriting `main`.

1. **Withdraw backend state.** For any open probe PR, call `dequeuePullRequest` if it has a `mergeQueueEntry`, and `disablePullRequestAutoMerge` if it has an `autoMergeRequest`. Read back `mergeQueueEntry: null`, `autoMergeRequest: null`, no subsequent merge, and no automatic re-entry. A successful mutation response alone is not enough.
2. **Close the scratch PR.** Record why it was closed. Delete its uniquely named head branch only after it is no longer queued, using `gh api -X DELETE repos/<owner>/<probe-repo>/git/refs/heads/<branch>`. Merged branches may already be deleted by repository policy; closed-PR branches are not.
3. **Verify the baseline.** Confirm the probe repository has no unintended open scratch PR or queue entry, and re-read `rules/branches/main` (plus classic `branches/main/protection` for Trunk) to confirm that settings match the recorded baseline. Never change `main`, required checks or queue rules to make a scenario pass.
4. **Start the next scenario from a unique branch.** Create it from the current `main`, record base and head SHAs, and leave prior probe commits and PRs intact. For the eviction/resubmission case, do not substitute a manual dequeue for an actual eviction.
5. **Reset an engine fixture separately.** Stop only the fixture process identified by the pid derived from its unique socket path, discard only that fixture's temporary directory and database, and use a new socket path for the next run. Never clean up the production engine, production database, or the default Cube state.

#### 2026-12-11 method

- **Actor and transport:** every call used the owner's account, which is a repository admin and is the same token the engine and workers use. Commits were created and pushed with the Git database REST API (`POST git/blobs`, `git/trees` and `git/commits`, then `PATCH git/refs/heads/<branch>`, with `force: true` for force-pushes). Merge actions used GraphQL `enqueuePullRequest`, `mergePullRequest`, `enablePullRequestAutoMerge`, `disablePullRequestAutoMerge` and `dequeuePullRequest`, REST `PUT pulls/{n}/merge-async`, and `gh` 2.92.0 for `gh pr merge --disable-auto`. Observation polled the PR's `mergeQueueEntry`, head, check rollup and timeline, plus the `gh-readonly-queue/*` refs, every 4 to 12 seconds.
- **No engine was involved.** Neither repository was registered with Boss, so every result describes the backend alone. That is also the restart-like gap of probe 9: nothing cancelled or reconciled anything. It is **not** an engine restart test.
- **Not exercised:** git-protocol pushes (`git push` and `jj git push`), because worker sessions may not run them. The refusals below came from the REST ref update. Their message cites protected-branch enforcement, which GitHub applies server-side to every push **[inference]**. Mono production history agrees with this: section 4.3 found zero force-pushes into a live entry, and the manual removals there always came before the push. Each scenario ran once unless a count is given.
- **Operational note for future probes:** 4-second polling with a full timeline query exhausted the account's GraphQL quota from about 06:45 to 06:50Z. That quota is shared with the production engine. The later runs polled every 12 seconds with a smaller query and stayed inside the quota. Poll no faster than that.

#### Coverage against the ledger

| Ledger item | Exercised and recorded                                                                                                       | Not exercised or not complete                                                                                                                      | Status                             |
| ----------- | ---------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------- |
| 1           | Matching/stale `enqueuePullRequest`, matching/stale `mergePullRequest`, and a push between the reviewed head and submission. | None of the listed submission variants beyond the direct-merge route rejecting on a queue-required branch.                                         | Covered for the backend REST path. |
| 2           | Six REST ref updates/force-pushes across `QUEUED`, `AWAITING_CHECKS`, 39 s before landing, and a second queue position.      | Git-protocol/external-actor push, candidate-path checks-pending push, engine cancel-on-push, and repeated timings.                                 | Partial.                           |
| 3           | Stale `sha`, matching green `merge-async`, and a request while the required check was pending.                               | Asynchronous submission on an already-queued PR; an accepted request followed by a push before enqueue.                                            | Partial.                           |
| 4           | Three `dequeuePullRequest` removals, queued no-op behavior for both auto-merge disarm calls, and pending auto-merge disarm.  | A cancellation that races a landing merge, repeated timings, and late cancellation after resubmission.                                             | Partial.                           |
| 8           | Base advance (#21), plus force-push attempts against still-locked entries (#10/#11).                                         | Force-push back to an earlier accepted SHA **after invalidation**, actual eviction, and resubmission/reuse after dequeue. #14 was not resubmitted. | Partial.                           |
| 9           | A replacement head merged through persistent auto-merge with no engine present (#16).                                        | Engine-present queue submission, pause/restart reconciliation, and post-restart cancellation.                                                      | Partial; not a restart test.       |
| 5, 6, 7     | None.                                                                                                                        | All Trunk submission, push and cancellation cases.                                                                                                 | Unobserved.                        |

**Scope disposition (2026-12-11):** the unexercised GitHub scenarios are deferred live-probe work, not passing evidence. This includes the item 3 async cases (already-queued PR and push after acceptance but before enqueue), item 8 force-push/reuse after invalidation and actual eviction/resubmission, the remaining cancellation/restart races, git-protocol pushes, and a mono-equivalent required-check configuration. #10/#11 do not test reuse after invalidation because their force-pushes were refused while the entries remained locked; #14 does not test resubmission because it was only dequeued and pushed. The Trunk scenarios remain separately blocked by the missing app/queue and probe-scoped credential. Neither deferral counts toward backend qualification.

#### GitHub: head-bound submission (probes 1 and 3)

| PR  | Calls and heads                                                                                                                                                             | Response                                                                                                                 | Outcome                                                                                                                         |
| --- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| #2  | Opened at `f5621937`, pushed `b0f9bc69`, then `enqueuePullRequest(expectedHeadOid: f5621937)` while checks were pending and again after they passed (06:11:38Z, 06:13:17Z). | `UNPROCESSABLE`: "expected head oid does not match the current head oid", both times. No entry was created.              | **[probed]** A stale head is refused at submission.                                                                             |
| #2  | `mergePullRequest(expectedHeadOid: f5621937)` at 06:11:39Z.                                                                                                                 | "Head branch was modified. Review and try the merge again."                                                              | **[probed]** Refused.                                                                                                           |
| #2  | `enqueuePullRequest(expectedHeadOid: b0f9bc69)` at 06:13:18Z, matching and green.                                                                                           | Entry `QUEUED`; merge group `f4a0446a` built at 06:13:38Z.                                                               | Merged at 06:15:48Z as `f4a0446a` with the contents of `b0f9bc69`.                                                              |
| #3  | `mergePullRequest(expectedHeadOid: 13afa225)`, matching and green.                                                                                                          | "Repository rule violations found. Changes must be made through the merge queue."                                        | **[probed]** A direct merge is not a route on a queue-required branch. Closed.                                                  |
| #4  | `merge-async` with `merge_method: squash` and `merge_action: merge_queue`.                                                                                                  | 422: custom merge parameters are not supported with the `merge_queue` action.                                            | Request shape error; the later calls omit `merge_method`. Closed.                                                               |
| #5  | Opened at `1e96b9ee`, pushed `4e24b6fd`, then `merge-async {sha: 1e96b9ee, merge_action: merge_queue}`.                                                                     | 400 `{"status":"failed","details":{"message":"Pull request head branch was modified."}}`                                 | **[probed]** A stale `sha` is refused.                                                                                          |
| #5  | `merge-async {sha: 4e24b6fd, merge_action: merge_queue}`, matching and green.                                                                                               | 202 `pending` with `expected_head_sha`. `GET merge-async/{uuid}` later returned `enqueued`.                              | Queued at 06:44:30Z, merged at 06:46:56Z as `151753c8` with the contents of `4e24b6fd`.                                         |
| #6  | `merge-async {sha: f76e30c0}` while checks were pending.                                                                                                                    | 202 `pending`; `GET merge-async/{uuid}` later returned `failed`: "Pull request Required status check "check" is queued." | **[probed]** Never queued, so the documented "pushed in between" cancellation had no window to act. Closed.                     |
| #8  | `enqueuePullRequest(expectedHeadOid: 8f3f9a71)` while checks were pending.                                                                                                  | `UNPROCESSABLE`: "Pull request Required status check "check" is queued."                                                 | **[probed]** Neither queue route accepts a PR before its required checks pass. A later push to `eb06038f` was accepted. Closed. |

#### GitHub: push after submission (probes 2, 8 and 9)

Every push and force-push to a queued PR was refused with HTTP 422: "A pull request for this branch has been added to a merge queue. Branches that are queued for merging cannot be updated. To modify this branch, dequeue the associated pull request." The entry stayed in place and merged the submitted head. That happened 6 times out of 6, in every queue state reached **[probed]**.

| PR  | Submission                                                                                                             | Push attempted                                                                                           | Merged                                                                                  |
| --- | ---------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------- |
| #9  | `enqueuePullRequest` at `d352970b`, 07:00:42Z                                                                          | Fast-forward to `3291029e` 3 s later, while `QUEUED`: refused                                            | `971b3a49` at 07:03:10Z, with the contents of `d352970b`                                |
| #10 | `enqueuePullRequest` at `ec7569b5` (earlier commit `592d17e3`)                                                         | Force-push back to `592d17e3` immediately, while `QUEUED`: refused                                       | `e96abd55`, with the contents of `ec7569b5`                                             |
| #7  | `merge-async` at `d3310717`                                                                                            | Fast-forward to `437747db` about 25 s into the group's checks (`AWAITING_CHECKS`): refused               | `8d146abb` at 06:51:57Z, with the contents of `d3310717`                                |
| #11 | `enqueuePullRequest` at `e823bb4d` (earlier commit `53022fc1`)                                                         | Force-push back to `53022fc1` about 20 s into the group's checks: refused                                | `1149d3bf` at 07:12:38Z, with the contents of `e823bb4d`                                |
| #12 | `enqueuePullRequest` at `25d01ff6`; group `15c5db69` built at 07:14:54Z                                                | Fast-forward to `fe2e44ff` at 07:16:13Z, 79 s into the group's checks and 39 s before it landed: refused | `15c5db69` at 07:16:52Z, with the contents of `25d01ff6`                                |
| #21 | `enqueuePullRequest` at `bfdc28ba`, in position 2 behind #20; its group `9bd09325` was built on #20's group `bb79dee4` | Fast-forward to `e23c4ee0` while both groups ran: refused                                                | #20 as `bb79dee4`, then #21 as `9bd09325` (parent `bb79dee4`), touching only #21's file |

PR #21 also covers base advance: the entry ahead changed #21's base, and #21's merge applied only its own reviewed contribution **[probed]**.

#### GitHub: cancellation (probe 4)

| PR  | State when cancelled                                                                           | Calls and responses                                                                                                                                                                                                                                          | Observed removal                                                                                                                                                     |
| --- | ---------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| #13 | `AWAITING_CHECKS`, about 20 s into the group's checks at the dequeue                           | `gh pr merge 13 --disable-auto`: exit 0, stderr "! Pull request ... is already queued to merge", entry unchanged. `disablePullRequestAutoMerge`: success (`autoMergeRequest: null`), entry unchanged. `dequeuePullRequest` at 07:19:39Z: returned the entry. | The next read 0.4 s later had no entry (1.4 s from the call). Timeline `RemovedFromMergeQueueEvent` reason `manual`. No merge and no re-entry in the next 5 minutes. |
| #14 | `QUEUED`, 1 s after enqueue                                                                    | `dequeuePullRequest`                                                                                                                                                                                                                                         | Gone 1.3 s after the call, reason `manual`. A push to `3122188f` was then accepted and its checks passed. No automatic re-entry and no merge in the next 5 minutes.  |
| #15 | `AWAITING_CHECKS`, 80 s into the group's checks, about 35 to 55 s before a group usually lands | `dequeuePullRequest` at 07:35:30Z                                                                                                                                                                                                                            | Gone 1.6 s after the call, reason `manual`, with group head `41e19620` discarded. No merge in the next 5 minutes.                                                    |
| #18 | Auto-merge armed, checks pending, not queued                                                   | `gh pr merge 18 --disable-auto`: exit 0                                                                                                                                                                                                                      | `AutoMergeDisabledEvent` `manually_disabled`. The PR did not merge after its checks passed.                                                                          |

So `dequeuePullRequest` is the only call that withdrew a queued entry, and it did so 3 times out of 3. `gh pr merge --disable-auto` and `disablePullRequestAutoMerge` both report success on a queued PR and leave the entry in place, which confirms section 4.4 live **[probed]**. No cancel lost a race to a landing merge; the latest one came 80 s into a group's checks.

#### GitHub: auto-merge armed, then a push (probes 4 and 9)

| PR  | Calls                                                                                                                                         | Outcome                                                                                                                                                                                                                                                                        |
| --- | --------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| #16 | `enablePullRequestAutoMerge(expectedHeadOid: 9a971777)` at 07:40:55Z while checks were pending; fast-forward push to `623c7296` at 07:41:02Z. | The push was accepted and auto-merge stayed armed, with no disable event. Checks passed on `623c7296`, GitHub queued the PR at 07:42:46Z, and it merged at 07:45:13Z as `975be1e3` with the contents of `623c7296` **[probed]**. `expectedHeadOid` binds only the arming call. |
| #17 | `enablePullRequestAutoMerge(expectedHeadOid: <previous head>)` after a push                                                                   | Refused: "expected head oid does not match the current head oid" **[probed]**.                                                                                                                                                                                                 |

#### Trunk: no probe ran

- **The Trunk app is not acting on the test repository.** A `/trunk merge` comment on `brianduff/merge-probe-trunk#1` at 06:43:16Z (head `7366f3bc`, `check` green) got no bot reply and created no `trunk-merge/*` branch. A final read at 2026-12-11T08:17:27Z, 1 hour 34 minutes after the comment, still returned only the owner's comments from `repos/brianduff/merge-probe-trunk/issues/1/comments` and no `trunk-io` check suite from `repos/brianduff/merge-probe-trunk/commits/7366f3bc/check-suites`. This was the final Trunk read in this pass. The head has check suites from `github-actions` and two Buildkite apps but none from `trunk-io`. Flunge PR heads have a `trunk-io` suite and a `trunk-io[bot]` reply.
- **No API route was available.** The Trunk API key lives in the engine's keychain, and `boss engine trunk status` lists only the Flunge queue. The probe session had no key, and reading the engine's secret was out of bounds.
- **Cleanup:** PR #1 was briefly closed at 06:57:46Z and then reopened at 06:57:53Z, so it is available for a smoke test. Its `/trunk merge` comment remains.
- **Trunk probes 5 to 9 remain unobserved.** To run them, install the Trunk GitHub app on `brianduff/merge-probe-trunk`, create a Trunk queue for its `main`, and give a probe session a key with the "Merge and cancel PRs" permission, or run the API calls from the owner's session.

#### Cleanup

All GitHub probe PRs (#2 to #21) are merged or closed. Merged branches were deleted by the repository setting, and branches of closed PRs remain. No repository variable or setting changed. Probe PRs added files under `probe/` on `main` of `spinyfin/merge-probe-gh` only.

### 9.2 Conclusion per backend

**GitHub: the exercised REST queue path held the exact-head property in the probe repository; backend qualification and the gate decision remain open.** The exercised route was `enqueuePullRequest` with `expectedHeadOid` set to the reviewed head, called only after required checks had passed on that head. The narrower conclusion rests on three observations: submission refused a stale head; GitHub refused every REST ref update and force-push to a queued PR's branch; and neither queue route accepted a PR while its required checks were pending in these runs. `merge-async` with `sha` and `merge_action: merge_queue` showed the same submission-time mismatch refusal and green-check enqueue behavior. These observations do not cover the unexercised cases in [section 9.1](#91-probe-repository-runbook-and-results-2026-12-11), including the async endpoint on an already-queued PR and a push after acceptance but before enqueue.

Engine requirements and open questions from this evidence:

- **Never arm auto-merge for automatic intent.** `enablePullRequestAutoMerge` and `gh pr merge --auto` bind the head only at arming, and `merge-probe-gh#16` merged a later head with no engine present. Automatic intent waits for green checks on the reviewed head and then enqueues.
- **Keep engine cancellation and writer exclusion in the design.** REST pushes to queued entries were refused, but that does not establish the behavior of git-protocol or external-actor pushes, an accepted asynchronous request before enqueue, or cancellation/restart races. `expectedHeadOid` closes the submission-time head mismatch; it is not evidence for those other windows.
- **Cancel with `dequeuePullRequest` and confirm the removal** by reading `mergeQueueEntry: null` and a `RemovedFromMergeQueueEvent`. Replace the engine's `gh pr merge --disable-auto` for queued PRs, including human-intent disarm; it exits 0 and leaves the entry.
- **Treat a dequeue as final for that head in the exercised path.** After a dequeue, a push was accepted and GitHub did not re-queue the PR on its own in the 5 minutes watched. A new head needs fresh qualification and a fresh submission. The late-cancel/resubmission case remains unexercised.
- **Expect worker pushes to fail while a PR is queued.** A revision or conflict fix must dequeue first, and that ends the automatic submission.

Residual GitHub limits: git-protocol pushes were not exercised (the refusal is server-side protected-branch enforcement, **[inference]**). Apart from the 6 refused pushes and 3 dequeues, each timing ran once. A cancel that loses to a landing merge was not observed. The probe repository requires its check through a ruleset, while mono's three required checks are classic branch-protection status checks, as recorded with the read-only API queries in [Repository settings](#repository-settings); the mono-equivalent configuration was not exercised. Consequently these results pass only the exercised REST ref-update path in the probe repository. Removing the contingency gate remains pending the outstanding ledger scenarios, a git-protocol/external-actor push, repeated race timings, and confirmation against mono's required-check configuration. Re-check mono's settings before enabling automatic arming.

**Trunk: unproven, and not supported for automatic arming.** No live probe ran. The verified contract in section 5 still applies: submission carries no head, and a push returns the entry to `notReady` and tests the new head. On that contract the simpler route cannot hold the exact-head property on Trunk. Per section 7 that would trigger the contingency gate for Trunk only, but this evidence is documentary, not a passing or failing probe. Run Trunk probes 5 to 9 once the app and an API key are available, before designing the gate or admitting Trunk.

## 10. Residual risks

- **Native binding is unproven on Trunk.** A request-time comparison alone does not establish protection after submission. On GitHub, the 2026-12-11 probes showed that the queue's branch lock refused REST ref updates to enqueued PRs, while auto-merge did not preserve the armed head (section 9.2). The remaining transports, queue cases and mono-equivalent configuration stay open.
- **Polling can lose a race.** Cancel on push complements backend refusal/eviction; it cannot protect an unattended queue by itself.
- **A merge already committed cannot be recalled.** Probe timelines must distinguish that case from cancellation that reported success without taking effect.
- **Cancellation is PR-scoped in the inspected APIs.** Serialize attempts and probe delayed cancel/resubmit races before claiming reliable withdrawal.
- **Trunk's entry-identity documentation differs** between v1 and v2 on resubmission. Capture the version and observed identity rather than assuming either contract.
- **A gate has its own unproven interactions.** If needed, its approve-by-default policy, status timing and queue mapping require separate design and evidence; it is not a proven fallback today.

## 11. Implementation boundary

The 2026-12-11 probes completed only a backend-only subset of GitHub's section 9 ledger. The outstanding GitHub scenarios are explicitly deferred live-probe work, not passing evidence: they include item 3 (an already-queued PR and a push after acceptance but before enqueue), item 8 (force-push reuse after invalidation and actual eviction/resubmission), cancellation/restart races, git-protocol pushes, and a mono-equivalent required-check configuration. Trunk probes 5 to 9 also remain unrun because the Trunk app does not act on the test repository and a probe session has no API key.

The design's admission entry remains blocked for both backends until the relevant evidence is complete. For GitHub, the candidate route to validate is green-checks-then-`enqueuePullRequest` with `expectedHeadOid`; cancellation requires `dequeuePullRequest` with observed removal, and the contingency-gate decision remains open pending the limitations in section 9.2. The source finding that `gh pr merge --disable-auto` reports success without withdrawing a queued entry, now confirmed live, must be addressed by that cancellation path, including its existing human-intent use.

The engine-issued status crate, GitHub gate binding and Trunk gate enforcement are only possible contingency work under section 8. Do not schedule or implement them until probe evidence requires a gate for the affected backend. This investigation and design amendment change no runtime behavior or repository settings.
