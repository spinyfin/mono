# Investigation: merge-backend head binding and cancellation guarantees for automatic merge intent

- **Date:** 2026-12-08
- **Kind:** investigation (read-only). No code, repository settings, queue entries or pull requests were changed; the only writes are this document and the matching amendment to the design.
- **Question:** when Boss submits a merge on its own authority, can the configured GitHub or Trunk mechanism guarantee that only the reviewed PR head merges, and that a cancellation is real? If not, which enforcement closes the gap?
- **Source baseline:** `eecfa180` on `main`; `gh` 2.92.0; live repository settings and GraphQL schema as read on 2026-12-08.
- **Related:** [automatic merge intent design](../designs/auto-merge-intent-for-low-risk-prs.md) (mono#4465), [merge intent](../merge-intent.md), [merge-queue CI verification](../runbooks/merge-queue-ci-verification.md), [Trunk pre-enforcement validation](../runbooks/trunk-merge-queue-pre-enforcement-validation.md), [mono GitHub-to-Trunk investigation](mono-merge-queue-github-to-trunk-2026-10-14.md).
- **Evidence labels:** **[verified]** means read at the cited source line, quoted from the vendor's official documentation, or returned by a live read-only query on the date above. **[inference]** is a conclusion drawn from verified facts. **[unobserved]** marks behaviour that only a live mutation probe can settle; none was run (see [Method and limits](#2-method-and-limits)).

The design requires one property of any backend that carries an automatic merge: the merge applies the reviewed PR contribution and nothing pushed later. This investigation reads the GitHub and Trunk contracts, the two Boss adapters, and three months of production queue history against that property, and records which enforcement the feature must use.

## Verdict

- **Neither configured mechanism binds a submission to a head.** Trunk's submit and cancel calls carry a PR number only, and Trunk documents that a push keeps the entry and waits for the new commit. GitHub checks the expected head once, when the request is made; the armed auto-merge that results has no head, survives pushes by any account with write access, and cannot be withdrawn by the engine once the PR is in the merge queue.
- **Selected enforcement: a backend-required per-head authorization gate** (the design's option b). The engine writes a dedicated commit status on the exact authorized head; the protected branch requires that status. A head the engine did not authorize is then unmergeable on GitHub's side, for both backends, including while the engine is down.
- **Both backends stay unavailable for automatic arming** until the gate is implemented, the repository settings in [section 8](#8-configuration-prerequisites) are applied, and the probe ledger in [section 9](#9-probe-ledger-still-owed) passes on dedicated repositories. Neither backend is marked supported by this document.
- **Live submit/push/cancel/eviction probes were not run.** No isolated repository carries either mechanism, and creating one is an owner action. The choice does not depend on them: the native mechanisms fail on their documented contracts. The gate's queue interactions do depend on them, which is why they gate support rather than the choice.

## 1. The property and the two candidates

The design's invariant: _an automatically authorized merge must apply the reviewed PR contribution, not an arbitrary later contribution._ A branch name, PR number, label or standing-intent row is not a substitute.

Two mechanisms can provide it:

- **(a) Native head binding.** The submission names an expected head atomically, and the backend invalidates the submission when the head is replaced. Cancellation addresses that submission.
- **(b) A per-head authorization gate.** The backend refuses to merge any head that lacks an authorization only the engine can issue, whatever submitted it.

Both are judged against the same scenarios: a head change between decision and submission, an external push after submission, a force-push back to a previously authorized commit, a base advance, a cancellation that races the merge, a queue eviction, and an engine restart.

## 2. Method and limits

### What was exercised

- **Vendor contracts.** GitHub REST, GraphQL and merge-queue documentation; the live GraphQL schema through introspection; the `gh` 2.92.0 source for `gh pr merge`; Trunk's merge-queue API reference (v1 and v2), branch-protection guide and failure reference. URLs are cited inline.
- **Adapter source.** The Direct adapter ([merge_when_ready.rs](../../engine/core/src/merge_when_ready.rs), [merge_orchestration.rs](../../engine/core/src/merge_orchestration.rs), [disarm_drain.rs](../../engine/merge-poller/src/disarm_drain.rs)) and the Trunk adapter ([models.rs](../../trunk_client/src/models.rs), [client.rs](../../trunk_client/src/client.rs), [trunk_queue_poller.rs](../../engine/merge-poller/src/trunk_queue_poller.rs), [review.rs](../../engine/app/src/app/review.rs)).
- **Adapter wire shape under test.** `bazel test //tools/boss/trunk_client:trunk_client_test` passes; it includes `submit_request_serializes_camel_case_and_omits_unset_optionals` and `cancel_pull_request_posts_to_the_right_path`, which pin the request bodies described in section 5.
- **Live read-only state.** Rulesets and branch protection for `spinyfin/mono` and `brianduff/flunge`; `boss engine trunk status` (token configured, queue smoke check ok, flunge queue running with nothing enqueued).
- **Production history as natural experiments.** GraphQL timelines for 1,600 mono PRs (#2871 to #4471, created from 2026-09-03 onward; 1,453 merged) and the most recent merged flunge PRs.

### What was not exercised, and why

No controlled submit, push, cancel or eviction was performed against a real backend.

- **No isolated repository has either mechanism.** GitHub's merge queue exists only for organization-owned public repositories or Enterprise Cloud. The only scratch repository, `brianduff/checkleft-sandbox`, is a private personal repository with no queue, no Trunk installation, auto-merge off and an unprotected default branch.
- **Provisioning is an owner action.** Creating an organization repository, adding a merge-queue ruleset, installing the Trunk app and creating a Trunk queue all change account-level settings.
- **The remaining targets are production.** Probing `mono` or `flunge` would put test entries in the queues real work merges through. The Trunk validation runbook already records that this cannot be done from an unattended session.
- **Worker sessions cannot create scratch PRs outside the managed path**, and reaching around that with raw API calls would defeat the guard that enforces it.

### What is needed to close the gap

A dedicated public repository in the organization with a merge-queue ruleset, a Trunk queue on a dedicated repository reachable with the stored Trunk token, and a sanctioned way for a probe run to open, force-push and submit scratch PRs there. Section 9 lists the probes.

## 3. Configured mechanisms

| Repository         | Boss mechanism                               | What merges the PR                                                | Protection that matters here                                                                                                                                                                                     |
| ------------------ | -------------------------------------------- | ----------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `spinyfin/mono`    | Direct (`merge_mechanism` unset)             | GitHub's native merge queue, entered through `gh pr merge --auto` | Ruleset requires the merge queue (squash, all-green, 60-minute check timeout, no bypass actors). Classic protection requires three `buildkite/mono/*` statuses pinned to one app; `enforce_admins` is **false**. |
| `brianduff/flunge` | Trunk queue (`merge_mechanism: trunk_queue`) | Trunk's app, by calling GitHub's merge API                        | Classic protection requires `buildkite/flunge-ci`; `enforce_admins` is **true**. A ruleset restricting updates exempts the Trunk app. No `.trunk/trunk.yaml`.                                                    |

All rows **[verified]** by live query. Every other registered product has `merge_mechanism` unset. Flunge merges are observably Trunk's: the eight most recent merged PRs were merged by the Trunk app, and the merge commit of flunge#2214 is a single-parent squash committed by GitHub, which is what a call to GitHub's merge API produces.

The engine, the owner and every worker session act on GitHub as the same account with the same token **[verified]**. Workers already call merge mutations with it: the CI-verification runbook has a worker re-enqueue an unchanged head with `enqueuePullRequest`, or arm auto-merge with `--match-head-commit`.

## 4. Contract evidence: GitHub

### 4.1 The expected head is checked once

- The Direct adapter runs `gh pr merge --squash --match-head-commit <sha> [--auto]` **[verified, merge_when_ready.rs]**. `gh` sends that value as `expectedHeadOid` **[verified, gh 2.92.0 `pkg/cmd/pr/merge/merge.go:294`]**.
- On a branch that requires a merge queue, `gh` always uses `enablePullRequestAutoMerge`; it never calls `enqueuePullRequest` **[verified, `merge.go:298-304`, `487`]**.
- GitHub describes the field on `MergePullRequestInput` as "OID that the pull request head ref must match to allow merge; if omitted, no check is performed", and on the auto-merge and enqueue inputs as "The expected head OID of the pull request" **[verified, live schema]**. The REST equivalent returns 409 "if sha was provided and pull request head did not match" ([merge a pull request](https://docs.github.com/en/rest/pulls/pulls#merge-a-pull-request)).
- This closes the race between the engine's decision and the request. Nothing in the contract extends it past the request.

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
- Whether GitHub evicts, rebuilds or merges the stale group is **[unobserved]**.

### 4.4 Cancellation is PR-scoped, and the engine's command does not reach a queued entry

- `disablePullRequestAutoMerge` and `dequeuePullRequest` take a pull request id only. Neither names a head or an entry **[verified, live schema]**, so a cancel cannot be made conditional on what it is cancelling.
- The engine's only GitHub cancellation is `gh pr merge --disable-auto` **[verified, merge_when_ready.rs `gh_disarm_auto_merge`]**. No engine code calls `dequeuePullRequest`.
- `gh` checks queue membership before it looks at `--disable-auto`, reports "already queued to merge", and exits 0 **[verified, `merge.go:214-219`, `543-550`, `167`]**. GitHub's own guide says "You cannot use GitHub CLI to remove a pull request from a merge queue".
- On a queued PR the engine's disarm therefore does nothing and reports success, and the disarm obligation is recorded as complete **[inference from source; unobserved live]**. This affects today's human-requested merges as well as any automatic one.
- A cancellation can always lose to the merge itself. [disarm_drain.rs](../../engine/merge-poller/src/disarm_drain.rs) already treats "GitHub merged the PR first" as an expected outcome.

### 4.5 The asynchronous merge endpoint is the nearest native candidate

`PUT /repos/{owner}/{repo}/pulls/{n}/merge-async` accepts `sha` and `merge_action: merge_queue`, and documents: "if the PR is pushed in between the merge being requested and being executed, the merge will be cancelled" ([pulls reference](https://docs.github.com/en/rest/pulls/pulls)). That is the only documented binding that outlives the request.

It is not selected. The adapter does not use it, its behaviour for an entry already in the queue is not stated, cancellation remains PR-scoped, and none of it has been observed. It is probe 3 in section 9 and may later simplify the GitHub side of the gate.

## 5. Contract evidence: Trunk

- **Submission carries no head.** The adapter sends `repo`, `pr.number`, `targetBranch`, and optionally `priority` and `noBatch` **[verified, models.rs; pinned by the tests in section 2]**. Trunk's v1 and v2 submit schemas accept no commit, expected head or entry id ([API reference](https://docs.trunk.io/merge-queue/using-the-queue/api)); v2 rejects unknown properties. The comment command, bot checkbox, label, browser extension, web app and CLI submit by PR as well.
- **A push keeps the entry.** "A push to the pull request sends a queued entry back to `notReady` to wait on the new commit, and a resubmitted pull request reuses its entry and starts again at `notReady`." The `PR_PUSHED_TO` cancellation reason is documented as applying to "older entries only; a push now returns an entry to `notReady`" **[verified]**. The entry then tests and merges the new head. This is the opposite of invalidation on replacement.
- **Cancellation is by PR number** (`TrunkPrLookup`) **[verified, trunk_queue_poller.rs `cancel_intent`]**. v2 ignores the request body. Trunk does not yet honour idempotency keys on writes.
- **The adapter never compares heads.** Trunk reports the head it indexed (`prSha`), but no engine code reads it **[verified by search]**. The Trunk path's "approved head" is whatever the merge poller last stored.
- **Trunk lands through GitHub's merge API and is subject to branch protection.** "Trunk doesn't admit a submitted PR for testing until GitHub considers it ready to merge." A refusal at landing surfaces as `GITHUB_API_BRANCH_PROTECTION_UNMET`. Classic required status checks "cannot be bypassed by any GitHub App" ([configure branch protection](https://docs.trunk.io/merge-queue/getting-started/configure-branch-protection)) **[verified]**.
- **Documented exceptions bypass protection.** Direct-to-queue submissions merge through Trunk Sudo, "bypassing branch protection", where the rule type allows it.
- **Trunk waits on branch-protection checks while testing.** "By default, Trunk waits on the same required status checks defined in your branch protection rules while testing a PR in the queue", overridable in the Trunk UI or `merge.required_statuses` **[verified]**. This matters for the gate (section 8).

Native binding on Trunk fails on the documented contract. No probe can change that result.

## 6. Evidence matrix

Each cell says whether the mechanism upholds the property in that scenario. "Engine-dependent" means the outcome relies on the engine noticing and acting in time, which is not a backend guarantee.

| Scenario                                             | GitHub, existing adapter                                                                           | Trunk, existing adapter                                                                          | Per-head authorization gate (both backends)                                                                                                    |
| ---------------------------------------------------- | -------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------- |
| Head changes between decision and submission         | **Holds.** `expectedHeadOid` rejects the request **[verified contract]**.                          | **Fails.** No head in the request; Trunk takes the current head **[verified contract]**.         | **Holds.** The new head has no authorization; GitHub reports it unmergeable **[inference from documented protection]**.                        |
| External push after submission, checks still pending | **Fails.** Auto-merge stays armed for write-access pushes **[verified contract and mono#4072]**.   | **Fails.** Entry returns to `notReady` and proceeds on the new head **[verified contract]**.     | **Holds.** The new head never becomes ready, so it is neither enqueued nor admitted **[inference; probes 4 and 6]**.                           |
| External push while the entry is queued or testing   | **Unknown.** Undocumented and absent from production **[unobserved]**.                             | **Fails.** Same as above; a push during landing gives `PR_UPDATED_AT_MERGE_TIME` **[verified]**. | **Holds on Trunk** at GitHub's merge API **[inference]**. **Open on GitHub's queue** until the merge-group mapping is proven **[probe 5]**.    |
| Force-push back to a previously authorized commit    | **Engine-dependent.** Nothing on the backend remembers a head.                                     | **Engine-dependent.**                                                                            | **Holds if revocation was written.** A status persists on a commit, so revoking must overwrite it; that write is a durable obligation.         |
| Base advances                                        | **Holds.** The queue rebuilds and retests the same head.                                           | **Holds.** Same.                                                                                 | **Holds.** Authorization is keyed by commit and unaffected.                                                                                    |
| Cancellation racing the merge                        | **Fails when queued.** `--disable-auto` is a no-op; no dequeue path exists **[verified source]**.  | **Engine-dependent.** Cancel is a separate call by PR number and can fail or lag.                | **Improves.** Revoking the status blocks landing even if the cancel call fails; a merge already committed still wins **[inference; probe 7]**. |
| Eviction, then a repair                              | **Fails.** Workers re-enqueue or re-arm new heads with the shared token (CI-verification runbook). | **Fails.** The poller resubmits by PR number.                                                    | **Holds.** A repaired head needs a new authorization; the unchanged head keeps its own.                                                        |
| Engine restart or downtime                           | **Fails.** An armed request or queued entry proceeds unattended on whatever head is current.       | **Fails.** Same.                                                                                 | **Holds.** No unauthorized head is mergeable while the engine is away.                                                                         |

## 7. Enforcement choice

### 7.1 Decision

**Option (b), a backend-required per-head authorization gate, for both backends.** Option (a) cannot be shown to hold on either: Trunk contradicts it in its documentation, and GitHub's existing adapter path loses the binding as soon as the request is accepted. The gate is the only mechanism whose guarantee follows from documented contracts on both backends and does not depend on the engine being awake.

Both backends keep their existing merge mechanism. The gate is added in front of it; nothing is switched to a different way of merging.

### 7.2 The gate

- **Authorization is a commit status.** The engine posts a dedicated context (proposed name `boss/merge-authorization`) with state `success` on the exact authorized head, immediately before the external submission and inside the same recorded attempt. GitHub's rule is: "Required checks must pass on the latest commit SHA. Checks from earlier commits don't satisfy the requirement."
- **The protected branch requires that context**, in a rule with no bypass for the engine's own identity.
- **Revocation overwrites it.** Any invalidation (head move, veto, kill switch, policy change, writer acquisition) first posts a non-success state on the previously authorized commit, then cancels on the backend. The write is a durable obligation, like today's disarm obligation: until GitHub confirms it, writers and continuations are held and the card says so.
- **The issuer should be a dedicated GitHub App.** GitHub documents that "Any person or integration with write permissions to a repository can set the state of any status check in the repository", and workers share the engine's token. Pinning the required context to an app whose key only the engine holds is what makes the status an authorization and not a convention. The `tools/boss/github` crate already signs app tokens; the existing issue-filing app is unsuitable because its credentials are embedded at build time into the CLI that workers also run.
- **GitHub's merge queue needs a second write.** Queue checks are "coupled" to PR checks, so the context must also be reported on each merge-group commit within the check timeout (60 minutes on mono). The engine may post it there only after verifying that the group commit is the authorized head applied to the group's parent. This is the largest new piece of work and the least proven.
- **GitHub's queue needs a real removal path.** Cancellation uses GraphQL `dequeuePullRequest`, or fails the authorization on the merge-group commit, which is a documented removal reason. `gh pr merge --disable-auto` cannot do it.
- **Trunk needs only the PR-head write**, plus a comparison of Trunk's reported `prSha` with the authorized head so that a mismatch revokes and cancels promptly and is not left to time out.

### 7.3 Alternatives not chosen

- **Tighter engine observation** (cancel on every observed head move). Useful as a fast path and kept, but it is cooperative: it loses to an external push that lands between polls and does nothing while the engine is down.
- **GitHub's asynchronous merge endpoint.** Promising for one backend only, unproven, and leaves cancellation PR-scoped (section 4.5).
- **A required approving review from an app, with stale-review dismissal.** It also binds approval to a head, but it changes the review regime for every PR, dismissal is diff-based and has documented exceptions, and its interaction with either queue is unknown.
- **Waiting for mono to move to Trunk.** The move would remove the merge-group work for mono, and the owner may prefer that order. It does not change the choice: Trunk needs the gate as well.

## 8. Configuration prerequisites

These are owner actions on repository and vendor settings. None has been applied.

| Where              | Required change                                                                                                                                                                                                                    |
| ------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Both repositories  | Create and install a dedicated GitHub App with commit-status write only. Its private key is stored by the engine and never placed in a worker's environment.                                                                       |
| Both repositories  | Add the authorization context to the branch's required status checks, pinned to that app as the expected source.                                                                                                                   |
| `spinyfin/mono`    | Turn on `enforce_admins`, or accept in writing that the shared account can merge past the gate. Today it is off.                                                                                                                   |
| `spinyfin/mono`    | Keep the merge-queue ruleset free of bypass actors (it is today).                                                                                                                                                                  |
| `brianduff/flunge` | Keep the context in classic protection, which no app can bypass, and keep `enforce_admins` on. Do not add Trunk to a bypass list for the rule that holds it.                                                                       |
| Trunk queue        | Set the queue's required statuses explicitly so Trunk does not wait for the authorization context on its test branches. Flunge has no `.trunk/trunk.yaml`, so it currently inherits the list from branch protection.               |
| Trunk queue        | Do not use direct-to-queue or Trunk Sudo for a protected branch that carries automatic merges. Consider disabling comment, label and extension submission (`areCommandsEnabled`, `areLabelCommandsEnabled`, `isExtensionEnabled`). |

**The gate applies to every PR on the branch, not only automatic ones.** A required check cannot be conditional. A merge requested by a person through Boss must therefore receive the same engine-issued authorization for the head that person approved, and a merge performed directly on GitHub needs either that authorization or an admin bypass. This is the main cost of the choice and is called out for owner review in the design amendment.

## 9. Probe ledger still owed

These run on dedicated repositories before either backend is marked supported. Each records the PR, the commits, the calls and the timeline that resulted.

1. **GitHub, push into a live queue entry.** Enqueue a PR, force-push it while queued and while its checks run. Record whether GitHub evicts, rebuilds or merges the earlier group.
2. **GitHub, cancellation.** Call `dequeuePullRequest` on a queued entry and `gh pr merge --disable-auto` on the same state; confirm the second is the no-op the source predicts.
3. **GitHub, asynchronous merge endpoint.** Submit with `sha` and `merge_action: merge_queue`, push before and after enqueue, and record what "cancelled" means in each case.
4. **Gate on a PR head.** With the context required and app-pinned: an unauthorized head cannot be enqueued or armed into merging; a status from a user token does not satisfy the pin; revoking on a queued PR's head has the recorded effect.
5. **Gate on a merge group.** Post the context on a merge-group commit from the app; confirm the group merges only with it, fails at the timeout without it, and is removed when it is failed.
6. **Trunk, push after submission with the gate.** Confirm the entry sits at `notReady` on an unauthorized head and never tests or lands it; record the not-ready timeout behaviour.
7. **Trunk, revocation racing landing.** Revoke after tests pass and before landing; confirm GitHub refuses and Trunk reports the protection failure.
8. **Trunk, required statuses.** Confirm the queue does not wait for the authorization context on its test branch once required statuses are set explicitly.
9. **Restart.** Stop the engine with an entry queued on each backend, push a new head, and confirm nothing merges until the engine returns and reconciles.

## 10. Residual risks

- **Authorization is keyed by commit only.** Two PRs with the same head commit share it, and it does not name a base branch. Both cases merge the reviewed commit; the engine still revokes on a base change it observes.
- **A merge already committed cannot be recalled.** The gate narrows the cancellation race; it does not remove it.
- **An admin bypass defeats any required check.** On mono that is one setting away today.
- **The merge-group mapping is unproven.** If it cannot be made sound and cheap, GitHub's native queue stays unavailable for automatic arming, with that diagnostic, until probe 3 or a Trunk cutover offers another route.
- **Trunk's entry-identity documentation disagrees with itself** between v1 ("gets a new one") and v2 ("reuses it") on resubmission. The gate does not rely on entry identity.

## 11. Follow-up code changes

Not part of this document. The first is independent of automatic merging; the rest are recorded as entries in the design's breakdown.

- **Existing defect:** the engine reports a disarm as complete when the PR is in GitHub's merge queue, because `gh pr merge --disable-auto` exits 0 without acting. Human-requested merges are affected today.
- Provision the dedicated repositories and run the probe ledger.
- Add the engine-owned authorization status, its revocation obligation, and the "gate not configured" diagnostic.
- Bind GitHub merge-queue entries to the authorized head and add a real dequeue path.
- Enforce the gate on Trunk submissions and compare Trunk's observed head.
