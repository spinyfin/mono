# Stacked changes: start dependent work before its prerequisite merges

A task that depends on another waits today until the prerequisite's pull request has merged, even when that pull request is finished, reviewed and only waiting its turn. This design starts the dependent as soon as the prerequisite is ready to merge, as a native GitHub stacked pull request that Boss reviews as its own change, holds until the prerequisite lands, and rebases without the owner. While workers would otherwise be idle it keeps working ahead, to any depth, and it leaves a few workers free so that nothing the owner asks for waits behind it.

## Scope vs. the ask

1. **What was asked** — The repo owner, 2027-01-01: "I want to add support for stacked changes in dependent work. What this would mean: once a change has completed, reviewed, and all review findings resolved, tasks that depend on it are unlocked from executing unless they need external input. They'd be marked such that GitHub recognizes them as stacked changes, and our internal boss ai review, review guide, and diff ui would look at them as a delta from their ancestor, would prevent merging until ancestor merged, and would automatically handle rebasing after ancestor merges." ("Unlocked from executing" is read as "unlocked to start executing".) Project description: "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge. The dependent PR is a native GitHub stacked PR; Boss's AI review, review guide and diff view show only its change relative to its ancestor; it cannot merge until the ancestor has merged; and Boss rebases it automatically afterwards." The brief names five requirements: early start, native GitHub stacks, delta everywhere in Boss, no merge before the ancestor, and automatic rebase.

   The repo owner, 2027-01-02, after the first version of this design: "I want stacked changes even if merges are faster, because we might as well use token capacity while waiting for ci capacity"; "I think stacks of two is too little. I even think it's artificial to have a limit. There are long stretches of time when [B]oss becomes idle. Why not work ahead during those times?"; and "What we might need is better prioritization- if I'm asking for things interactively, it's bad if I'm starved because the engine is chocked up doing stacked work". These add two requirements: work ahead at any depth when workers are idle, and never let that work hold up what the owner asks for.

2. **What this design solves** — All seven, for a dependent that has one unmerged prerequisite in the same repository, on a repository whose default branch uses GitHub's merge queue (mono does). The engine records each stack it creates, so a stack Boss did not plan is still refused exactly as it is since mono#3656. Twenty PR-sized tasks deliver it behind one switch that stays off until the last safety piece has landed.

3. **Scope changes** —
   1. **Decision S1 (twenty PRs, above the usual ten).** The number is the same as in the first version: one task was added, for keeping stacked work behind all other work, and two small GitHub tasks became one. The change crosses six subsystems that each assume the default branch or an ordinary PR today: dependency gating, dispatch and CI priority, the PR base guard, Cube, the merge flow, and review. Each entry is one capability under the 1,500-line limit. Needs approval by the repo owner ([question 4](#open-questions-for-the-owner)).
   2. **Decision S2 (several dependents on one prerequisite all start early; one of them is in the GitHub stack).** A GitHub stack is a straight line and a PR can be in only one stack (observed: a second child is refused with HTTP 422). The first dependent to open its PR is registered. The others are ordinary PRs on the same branch, handled by the path that already exists for a PR GitHub will not register (Decision S7). The price is one restack by Boss for each of them when the prerequisite lands; see [Several dependents on one prerequisite](#several-dependents-on-one-prerequisite).
   3. **Decision S3 (at most one unmerged prerequisite; no limit on depth).** A PR has one base, so a dependent starts early only when all but one of its prerequisites have landed. Nothing limits how deep a stack grows except what GitHub accepts, whether the PR below is ready, free workers, and builds that are not backed up. A prerequisite that is already in the merge queue can be built on too, because the owner wants early starts even when merges are quick; see [How deep a stack can grow](#how-deep-a-stack-can-grow).
   4. **Decision S4 ("must be installed or deployed first" is a marker on the dependency).** Boss does not track deployments. A dependency can be marked "wait for the merge", which keeps today's behaviour for that one dependency.
   5. **Decision S5 (GitHub merge queue only, same repository only).** A product that merges through Trunk or without a queue, and a dependency that crosses repositories or products, keeps today's wait-for-merge behaviour.
   6. **Decision S6 (GitHub does the rebase when it can; Boss does it otherwise).** The requirement says Boss rebases. For a registered stack that applies cleanly, GitHub retargets and force-pushes the descendant about four seconds after the ancestor lands (observed), so Boss adopts that result instead of racing it. Boss does the rebase itself in the cases where GitHub was observed not to: a conflict, an ancestor whose content changed after a history rewrite, and a stack GitHub would not register.
   7. **Decision S7 (GitHub sometimes will not register the stack).** GitHub refuses to create a stack once the ancestor is in the merge queue (observed: HTTP 422). When the ancestor is in the queue and in no stack at the moment the dependent's PR opens, the PR is based on the ancestor's branch without being a GitHub stack. Boss still shows it as stacked, holds its merge and rebases it; GitHub shows two ordinary PRs until the ancestor lands.
   8. **Decision S8 (stacked work goes last, and stops starting while only three workers are free or builds are backed up).** Running workers are never stopped, so going last in the queue is not enough. An early start needs more than three free workers, and fewer than two open PRs whose required builds have been unfinished for over 45 minutes. To count them all, the merge poller reads the checks of more PRs while stacked work waits to start. Both numbers are recommended constants, not proven values; [Stacked work never holds up other work](#stacked-work-never-holds-up-other-work) says what would confirm them.
   9. **Decision S9 (PRs of one stack land together when the owner has asked to merge each of them).** The first version merged one PR at a time, which repeats CI on every PR above each landing. Every PR still needs its own merge request from the owner. Boss never has more than one merge group's worth of a stack in the queue (five PRs in mono); see [Landing several PRs together](#landing-several-prs-together).
   10. **Decision S10 (CI for a stacked PR runs at the lowest priority, on a limited number of Buildkite agents, until its ancestor lands or the owner presses Merge on it).** This covers the remote build machines and both sets of Buildkite agents, and changes files under `.buildkite`. At most five stacked builds on the main queue and seven stacked Mac app builds hold an agent at once, so `bazel-build-test` and Mac app builds of stacked PRs can never fill either set of agents; both numbers are recommended constants taken from one night's builds. Jobs already uploaded when Merge is pressed keep the Buildkite priority and limit they have; the next build gets the normal ones.

4. **Not delivered** — This change delivers the document and its task breakdown, with no code. Out of scope: a dependent on two unmerged prerequisites; the `gh stack` extension; GitHub webhooks (Boss polls); tracking deployments; adopting stacks a person or worker created outside Boss; Trunk-queue products.

Success is measured by things that are all false today: (a) a dependent's worker starts while its prerequisite's PR is still open; (b) that dependent's PR lands on the default branch with no manual rebase, retarget or merge-ordering by the owner; (c) each link records the head start its dependent gained and the rework it cost, so the two can be compared; (d) the eight end-to-end scenarios in [Tests](#tests) pass with the switch on; (e) dependents start at any depth while workers are free and builds are not backed up, and no run the owner asked for waits for a worker while stacked work is running.

## Open questions for the owner

Each has a recommendation, and the breakdown follows the recommendations. All four are also in the questions file beside this document.

1. **If the owner presses Merge on a descendant before its ancestor has landed, should Boss remember it and merge after the ancestor lands?** Recommendation: **yes**. It is the existing merge-request model with one more thing to wait for: the card says "Will merge after #A lands", and the request is carried out only if the descendant's own change is still the one that was approved. The alternative is a disabled Merge button with the reason shown, which is a subset of the same work. Either way the descendant cannot merge early. Landing several PRs together (Decision S9) needs **yes**: with a disabled button the owner could only ever ask for the lowest PR.
2. **Should every dependency be eligible for an early start unless marked, or only the ones marked?** Recommendation: **eligible by default**. The engine already excludes the cases it can detect (see [What counts as external input](#what-counts-as-external-input)), and "wait for the merge" is set on the few dependencies that need a deployed or installed prerequisite. Opt-in per dependency would leave most of the benefit unused, because plans are written before anyone knows which PRs will sit in the queue.
3. **When an ancestor's PR is closed without merging, what happens to the descendant?** Recommendation: **keep the descendant's PR open, take it out of the stack, hold it and ask the owner per case** (rework it without the ancestor, include the ancestor's change, or close it). Closing it automatically throws away finished work; including the ancestor's change automatically would land something the owner just rejected.
4. **Is a breakdown of twenty PRs approved?** Recommendation: **yes**. A smaller first version is possible by deferring review carry-over (nineteen PRs); restacked descendants would then be re-reviewed after every landing.

## Design context

- **Date:** 2027-01-02
- **Status:** Proposed design for review
- **Scope:** `tools/boss/engine/stacked-changes` (new), `tools/boss/engine/work-db`, `tools/boss/engine/merge-poller`, `tools/boss/engine/completion`, `tools/boss/engine/dispatch`, `tools/boss/engine/worker-settings`, `tools/boss/engine/merge-intent-review`, `tools/boss/engine/pr-diff`, thin wiring in `tools/boss/engine/core` and `tools/boss/engine/app`, `tools/boss/github`, `tools/boss/protocol`, `tools/boss/cli`, `tools/cube`, `tools/boss/app-macos`, `tools/boss/app-ios`, `.buildkite`
- **Source baseline:** `spinyfin/mono` `180fb6f45f19` on `main`; file and line references are to that commit
- **Supersedes:** [Auto-Rebase Stacked PRs on Base Merge](auto-rebase-stacked-prs.md), which was never built. What is reused is listed under [Reused from the superseded design](#reused-from-the-superseded-design).
- **Related:** [merge intent](../merge-intent.md), [auto-merge backend head contract](../investigations/auto-merge-backend-head-contract.md) (the sandbox and its runbook), [dispatch wait reasons](../dispatch-wait-reasons.md), mono#3656, mono#3807, mono#3828, mono#3837 (the default-branch guard), mono#5906 (removal of the earlier stack structuring)

## Verdict

**What changes.** When a prerequisite is at the point where the only step left is the merge, the engine releases its dependents, records a _stack link_ for each, and starts their workers on top of the prerequisite's head when enough workers are free. A dependent that is itself ready releases the next one, so a stack grows for as long as there is spare capacity. Cube opens the dependent's PR against the prerequisite's branch and the engine registers them as a GitHub stack. The link is the only thing that makes a non-default base acceptable.

**What GitHub already does, and where it stops.** All observed in a sandbox on 2027-01-02 UTC:

| Need                                | GitHub does it                                                                                                                     | Boss must build                                                                                                      |
| ----------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| Show the PRs as a stack             | Yes, after one API call per stack; chained bases alone are not a stack                                                             | The call, and a retry when it is refused                                                                             |
| Show only the descendant's change   | Yes, while the ancestor's branch only moves forward                                                                                | Detection of a rewritten ancestor, which pollutes the descendant's diff until it is restacked                        |
| Refuse an early merge               | Partly: the older merge calls are refused on a stacked PR, but the new one merges the descendant together with everything below it | The hold itself                                                                                                      |
| Rebase after the ancestor lands     | Yes, in about four seconds, dropping the ancestor's commits, when the result is clean                                              | The rebase for a conflict, for an ancestor whose content changed after a rewrite, and for a PR outside the stack     |
| Merge a PR that is in a stack       | Only through the asynchronous merge API; Boss's current merge command is refused, even for the bottom PR                           | A second merge route                                                                                                 |
| Land several PRs at once            | Yes: PRs of one stack that are in the queue together land at the same moment, with no extra CI on them                             | One request per PR the owner approved, sent from the bottom up; GitHub itself also merges ancestors nobody asked for |
| Survive an ancestor closed unmerged | No: deleting the ancestor's branch closes the descendant for good                                                                  | Take the descendant out of the stack and retarget it first                                                           |

**Turning it off.** The switch `stacked_dependent_work` (off by default until the last task) gates only the creation of new stacks. Everything needed to finish an existing stack is keyed on the recorded link, so a stack that is open when the switch goes off still merges and rebases normally.

**Who goes first.** Everything else. An early start, and any repair the engine makes to it, ranks below all other ready work, leaves three workers free, and does not start while builds are backed up. Its CI runs at the lowest priority, and its long builds on a limited number of Buildkite agents, until its ancestor has landed or the owner presses Merge on it.

**Cost.** Twenty PRs, the same number as the first version. No new polling loop, but while stacked work waits to start the merge poller reads the checks of more PRs, up to 48 GraphQL points an hour for every 100 of them, out of the 3,500 an hour it may use. Each stacked PR also costs three to seven extra REST calls over its life. One extra CI run per descendant each time something below it lands without it; none for PRs that land together.

**Decisions needed.** Questions 1 to 4 above. The number of workers kept free and the limit that stops stacked work when builds are backed up are starting values, to be checked two weeks after the switch goes on.

## What was checked

Sandbox experiments ran in `spinyfin/merge-probe-gh`, the repository provisioned for the earlier merge probes, on 2027-01-02: rows 1 to 17 between 03:55 and 05:33 UTC, rows 18 to 28 between 07:38 and 08:28 UTC. It has the same merge-queue rule as mono (squash, all-green, up to five entries, branch deleted on merge) and one required GitHub Actions check. Nothing was probed in mono. Calls were plain REST and GraphQL requests from the owner's account; the engine was not involved. "Observed" below means seen in those experiments; PR numbers are the sandbox's.

One finding concerns Boss itself. Worker sessions run behind a guard that refuses writes to repository administration endpoints, and the stack endpoints are not on its list: a call with the repository path written out is inspected and allowed, while one that passes the path in a shell variable is refused as a write to the repository itself. In production the engine makes these calls, never a worker, and the breakdown adds the stack endpoints to the guard's refused list.

### Observed

| #   | Question                                                                                       | Result                                                                                                                                                                                                                                                                                                                                                      |
| --- | ---------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | Do chained bases make a stack?                                                                 | No. #22 ← #23 ← #24 with chained bases all reported `stack: null`.                                                                                                                                                                                                                                                                                          |
| 2   | Can a stack be created and extended by API?                                                    | Yes. `POST /repos/{o}/{r}/stacks` with `{"pull_requests":[22,23]}` → 201 (stack 25); `POST …/stacks/25/add` with `[24]` → 200. Three PRs in one call works. Draft PRs can be stacked. A stack needs at least two PRs (422 with one). The bottom PR need not target the default branch. Stack numbers come from the PR and issue sequence.                   |
| 3   | Can two PRs share an ancestor in a stack?                                                      | No. Adding a second child → 422 "Pull requests must form a stack, where each PR's base ref is the previous PR's head ref"; a second stack on the same ancestor → 422 "Pull request #32 is already part of a stack".                                                                                                                                         |
| 4   | Does CI run on a PR whose base is not the default branch?                                      | In the sandbox, yes: the required check ran on the `pull_request` event for #23 and #24, and GitHub reported it as required on mid-stack draft #46. In mono, history shows it did once: mono#3642's head received all three `buildkite/mono/*` statuses on 2026-11-16 while its base was another PR's branch.                                               |
| 5   | The ancestor gets an ordinary new commit.                                                      | Nothing happens to the descendant. Its head is unchanged and its file list still shows only its own file.                                                                                                                                                                                                                                                   |
| 6   | The ancestor's history is rewritten while both are open.                                       | GitHub does not restack. The descendant then lists the ancestor's old commit as its own (#37, #53, #55: two commits and two files instead of one) and can become conflicting. The descendant's timeline gets a `base_ref_force_pushed` event.                                                                                                               |
| 7   | The ancestor is squash-merged by the queue.                                                    | About four seconds later GitHub retargeted #23 to `main` and force-pushed #23 and #24 with the ancestor's commits dropped, not replayed. CI reran on both. The stack stayed registered. The events carry the name of the account that queued the merge, so they cannot be told apart from Boss's own pushes by actor.                                       |
| 8   | A descendant is pushed while its ancestor is in the queue.                                     | Allowed, and the landing restack kept the pushed commit (#46).                                                                                                                                                                                                                                                                                              |
| 9   | The ancestor is rewritten onto a newer `main` with the same content, then lands.               | GitHub restacked the descendant cleanly (#53: one commit, one file). This is what Boss's freshness update does just before queueing.                                                                                                                                                                                                                        |
| 10  | The ancestor lands and the descendant does not apply cleanly.                                  | GitHub retargets the descendant to `main` and stops: no force-push, no event, no comment. It stays conflicting and still carries the ancestor's commits (#24 after a conflicting edit; #55 after the ancestor's content changed in a rewrite).                                                                                                              |
| 11  | The ancestor of an unregistered pair lands.                                                    | GitHub retargets the descendant and never rebases it (#49, #51: still two commits, reported mergeable).                                                                                                                                                                                                                                                     |
| 12  | Can a stack be created when the ancestor is already queued?                                    | No: 422 "Pull request #48 is in the merge queue".                                                                                                                                                                                                                                                                                                           |
| 13  | Do today's merge calls work on a stacked PR?                                                   | No. REST `PUT …/pulls/27/merge` → 403 "Merging stacked PRs via this endpoint is not supported"; GraphQL `mergePullRequest` refused; `gh pr merge --squash --match-head-commit` on #24, the last open PR of its stack and already targeting `main`, → "Auto-merge is not supported for stacked pull requests". After unstacking, the same command merged it. |
| 14  | What does the asynchronous merge do?                                                           | On the bottom PR (`PUT …/pulls/45/merge-async` with `{sha, merge_action: "merge_queue"}` → 202) it queues only that PR. On the top PR (#29) it queued #28 and #29; both landed as separate squash commits. #29 then reports merged with its base name still the ancestor's branch, and a merge commit that is on `main`.                                    |
| 15  | The ancestor is closed unmerged.                                                               | Nothing changes until its branch is deleted; then GitHub closes the descendant (#27), and it can be neither reopened nor retargeted, even after unstacking. While stacked, a base change is refused (422).                                                                                                                                                  |
| 16  | What order avoids that?                                                                        | Unstack → change the descendant's base to `main` (200) → the ancestor's branch can go (#33 survived; #35, left on the branch, was closed). Unstacking dissolves the whole stack, and a new stack can be created for the PRs above (#40, #41).                                                                                                               |
| 17  | What does reading stack state cost?                                                            | `stack { number size baseRefName }` and `stackEntry { position }` fit in the existing PR query for the same one point.                                                                                                                                                                                                                                      |
| 18  | How many PRs may a stack have?                                                                 | GitHub documents no maximum. A create call with 51 numbers was accepted as a size; 101 was refused with 422 "No more than 100 items are allowed".                                                                                                                                                                                                           |
| 19  | What happens when the fourth PR of five is asked to merge?                                     | #58 to #61 entered the queue within two seconds, each with its own queue CI run, and landed at the same moment as four squash commits. #62, left above them, was retargeted and restacked once: one extra CI run instead of the four that four separate landings cause.                                                                                     |
| 20  | Does a stack larger than the five-entry group land?                                            | Yes. All eight PRs #70 to #77 landed at the same moment. The first five passed their queue CI and then waited for the other three. No PR was closed and no extra PR CI ran.                                                                                                                                                                                 |
| 21  | A PR in the middle fails its queue CI (#66 of #65 ← #66 ← #67).                                | #65 landed alone. #66 and #67 left the queue, were restacked, stayed open and stayed in the stack. One new CI run each.                                                                                                                                                                                                                                     |
| 22  | Does one request per PR, from the bottom up, still land them together?                         | Yes. #81 to #85 were each sent with their own head over 96 seconds and landed within one second, with no extra PR CI. The last one joined while the others were still being checked; they passed first and waited for it for about 1 min 50 s.                                                                                                              |
| 23  | What if only a descendant is asked to merge?                                                   | GitHub queues every PR below it as well, without asking: a request for #87 alone also queued #86. The head given in the request protects only the PR it names. Taking #86 out of the queue took #87 out too; both stayed open with their heads unchanged.                                                                                                   |
| 24  | An unrelated PR enters the queue between two PRs of a stack (#91, then #94, then #92 and #93). | #92 and #93 were accepted and fell out of the queue within 15 seconds. #91 and #94 landed. #92 and #93 were restacked, stayed open and reran CI once each.                                                                                                                                                                                                  |
| 25  | Can a PR be added to a stack whose bottom PR is queued?                                        | Yes (#80 → 200). Only creating a stack with a queued PR is refused (row 12).                                                                                                                                                                                                                                                                                |
| 26  | What happens to ordinary PRs based on a stacked PR's branch when it lands?                     | As row 11: #63 and #64 were retargeted to `main`, stayed open, and kept the ancestors' commits.                                                                                                                                                                                                                                                             |
| 27  | A descendant lacks the ancestor's newest commit when both are queued.                          | Accepted, although GitHub documents that a stack must have a linear history. #86 and #87 landed together and each squash commit held exactly its own files.                                                                                                                                                                                                 |
| 28  | A PR is asked to merge while its own required check is still running.                          | The call returns 202, and its result then fails with "Required status check \"check\" is in progress". Nothing is queued.                                                                                                                                                                                                                                   |

### Documented by GitHub, not probed

- What happens to a stack that does not fit in a merge group. GitHub's [reference](https://docs.github.com/en/pull-requests/reference/stacked-pull-requests) says a group may exceed its maximum by up to half and a larger stack moves to the next group as a unit; its [troubleshooting page](https://docs.github.com/en/pull-requests/how-tos/merge-and-close-pull-requests/troubleshooting-stacked-pull-requests) says a large stack may split across groups. Row 20 matches neither: eight PRs landed at once with a maximum of five. Users [report](https://github.com/github/gh-stack/issues/444) that a split can close the PR just above it. Boss avoids the case by never sending more than fits.
- `merge_action: direct_merge` on the asynchronous merge, for repositories without a queue.
- The `stacked` action on the `pull_request` webhook, and `includeStack` on the auto-merge mutations (auto-merge for stacks was still rolling out on 2026-10-06).
- `gh stack` needs `gh` 2.90 or later and a git working tree; a Cube workspace has no `.git` directory.

The statement "only the asynchronous merge API can merge a stack" is confirmed: GitHub's documentation says so and row 13 shows it.

### Not verified

- Whether mono's three required Buildkite checks, which are classic branch-protection checks rather than a ruleset check, are reported as required on a mid-stack PR. Only the first real stack in mono can show this.
- A worker's push arriving inside the four seconds between GitHub's retarget and its force-push.
- Extending a stack past 100 PRs.
- A stack that shares a full merge group with unrelated PRs ahead of it.
- A negative priority on the remote build machines and on Buildkite. Both are supported according to the scheduler's source and [Buildkite's documentation](https://buildkite.com/docs/pipelines/configure/workflows/managing-priorities); neither was run.
- The limit on stacked jobs. It uses Buildkite [concurrency groups](https://buildkite.com/docs/pipelines/configure/workflows/controlling-concurrency) as documented; none was run. It is not known whether a job held by a limit has already reported its check to GitHub. If it has not, the stop for backed-up builds does not see that PR until the job is released.
- How long remote build actions wait today. The build machines record it, but only the machine that runs the build hub can read it. The limit that stops stacked work when builds are backed up is therefore based on how long checks take, which Buildkite reports.
- How GitHub decides which commits to drop on landing. The results match an ordinary rebase that skips commits already applied upstream; that is an inference.

## Goals

- A dependent starts when its prerequisite is ready to merge, and not before.
- Spare workers are used for the next ready dependent, however deep it sits.
- Stacked work never delays other work: not for a worker, and not for CI.
- GitHub shows the two PRs as a stack, through its own feature.
- AI review, the review guide and the diff view show exactly the descendant's own commits.
- A descendant never lands before its ancestor. It lands after it, or at the same moment when the owner has asked to merge both, and its card says what it is waiting for.
- Boss never merges a PR without the owner's request for that PR.
- After the ancestor lands, the descendant sits on the default branch with only its own commits, without the owner, and a worker is used only for a real conflict.
- The protection of mono#3656 stays for every stack the engine did not record, and a merge into an ancestor's branch never counts as landed.
- One writer at a time for every branch in a stack.
- The head start gained and the rework caused are recorded on each link, so they can be compared.

## Non-goals

- A dependent on two unmerged prerequisites.
- A new scheduler or a capacity setting: the existing dispatch order gains one rule and the capacity check gains two.
- Stopping a running worker to make room.
- Reacting to GitHub webhooks. The merge poller's existing pass is the trigger.
- Deciding whether a prerequisite has been deployed or installed.
- Re-blocking a dependent that has already started because its prerequisite stopped being ready.
- Making Trunk-queue or queue-less products stackable.

## Where today's code assumes the default branch

Paths are relative to `tools/boss/engine` unless they start with `tools/`. "Change" says what this design does to each place; "none" means the place is not reached for a stacked PR or is already correct. "Task" names the task in the [breakdown](#proposed-implementation-task-breakdown) that makes the change; every place with a change has one. The tables use these short names:

| Short name      | Task in the breakdown                                                                     |
| --------------- | ----------------------------------------------------------------------------------------- |
| Base guard      | Accept a recorded ancestor branch as a pull request base                                  |
| Poller          | Merge poller follows stacked pull requests and counts only landings on the default branch |
| Early release   | Release a dependent when its prerequisite is ready                                        |
| Stacked run     | Run stacked work on the ancestor's head with stacked-run worker instructions              |
| Goes last       | Keep stacked work behind all other work in dispatch and CI                                |
| Merge hold      | Hold a descendant's merge until its ancestor lands                                        |
| Stack merge     | Merge pull requests in a stack and land approved ones together                            |
| Adopt           | Adopt GitHub's restack after an ancestor lands                                            |
| Restack         | Restack a descendant when GitHub does not                                                 |
| Delta           | Show only a descendant's own change in Boss review surfaces                               |
| Carry-over      | Carry reviews and guides across a restack                                                 |
| Ancestor closed | Handle an ancestor closed without merging                                                 |
| Cube            | Cube: recorded stack parent for a change                                                  |
| App             | Show the stack in the app                                                                 |

### PR base guard (mono#3656 and its follow-ups)

| Where                                                                                                                                                                                                          | Assumes                                                                                                                                            | Change                                                                                                                                                                    | Task       |
| -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------- |
| `tools/boss/github/src/pr_base.rs:9` `require_default_branch`                                                                                                                                                  | A managed PR's base is the default branch; the refusal text says "Stacked changes are not supported"                                               | Stays the policy for unrecorded stacks. A recorded stack is accepted one level up, where the link can be looked up.                                                       | Base guard |
| `work-db/src/pr_state.rs:47-255` `PrBaseVerdict { NotChecked, DefaultBranch, Refused }`, `base_verdict`, `bounded_base_verdict`                                                                                | The verdict needs only a PR URL                                                                                                                    | Gains an outcome for "base is the recorded ancestor's branch"; callers pass the work item so the link can be checked.                                                     | Base guard |
| `completion/src/pr_binding_guard.rs:82-253`, `pr_transition.rs:608-619`, `run_done_declaration.rs:125-648`, `pending_finalize.rs:51-97`                                                                        | Completion refuses a PR on any other base and a merge into any other base                                                                          | Accept the recorded ancestor's branch; keep refusing everything else.                                                                                                     | Base guard |
| Binding paths: `app/src/app/proposals.rs:804-845`, `app/src/app/work_items.rs:1175-1202`, `work-db/src/published_pr.rs:86`, `completion/src/recheck.rs:617-725`, `core/src/pr_binding_repair_sweep.rs:405-475` | Same guard before a PR is bound                                                                                                                    | Same rule as above, through the shared verdict.                                                                                                                           | Base guard |
| `core/src/abandoned_branch_pr_sweep.rs:269-283, 736-845`                                                                                                                                                       | A PR created for an abandoned branch targets the default branch                                                                                    | Uses the recorded ancestor's branch when the work item has an open link.                                                                                                  | Base guard |
| `merge-poller/src/probe.rs:2081` `base_branch_error`                                                                                                                                                           | Any open or merged PR on another base is an error                                                                                                  | Not set when the base is the recorded ancestor's branch.                                                                                                                  | Poller     |
| `merge-poller/src/sweep.rs:1416-1438`                                                                                                                                                                          | An open PR on another base skips the rest of the pass: conflict detection, CI failure detection, guide reconcile, merge resumption, queue handling | A linked PR takes the normal path.                                                                                                                                        | Poller     |
| `merge-poller/src/merged_transition.rs:10-86`, `sweep/terminal.rs:147-162`, `sweep.rs:2906` `refuse_unlanded_base`                                                                                             | "Merged" on another base is never "landed"                                                                                                         | Kept, with one refinement: landed means the merge commit is on the default branch, because a PR that lands as part of a stack keeps its old base name (observed, row 14). | Poller     |

### Merging and merge requests

| Where                                                                                                                                                        | Assumes                                                                                                                         | Change                                                                                                                                                                                                                                                                                                       | Task                    |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------------------- |
| `core/src/merge_when_ready.rs:812` `run_merge_command` (`gh pr merge --squash --match-head-commit`)                                                          | The older merge call works                                                                                                      | Refused by GitHub for any PR in a stack, including the ancestor. A second executor behind the existing `DirectMergeExecutor` seam (`:181`) uses the asynchronous merge.                                                                                                                                      | Stack merge             |
| `core/src/merge_orchestration.rs` (`orchestrate`, `validate_probe`, `ready`)                                                                                 | No check of what the PR is based on                                                                                             | The hold: not ready while an open link's ancestor has not landed. The stack merge then also accepts an ancestor that is in the queue on its own request.                                                                                                                                                     | Merge hold; Stack merge |
| `work-db/src/merge/merge_popover.rs:101` `can_request_merge`, `:142` `build`; `tools/boss/app-macos/Sources/Models.swift:722-747` `isMergeWhenReadyEligible` | Eligibility ignores the base                                                                                                    | Both learn the stack hold; the popover gains a stage and names the ancestor as the blocker.                                                                                                                                                                                                                  | Merge hold; App         |
| `merge-poller/src/queue_capability.rs:12-169`                                                                                                                | Queue capability is looked up per base branch                                                                                   | Skipped for a stacked base; the stack's capability is the default branch's. The lookup also reads how many entries the queue merges at once.                                                                                                                                                                 | Stack merge             |
| `merge-freshness/src/github.rs`, `core/src/merge_freshness_wiring.rs:212`                                                                                    | Freshness compares against the PR's base and needs a queue on it                                                                | Skips a PR with an open link, so it never rewrites a descendant before landing. Also skips an ancestor when the PR above it has a merge request too, because a rewrite would stop the two landing together. It engages for any other ancestor, and that rebase is one source of rewritten ancestors (row 9). | Restack; Stack merge    |
| `merge-intent-review/src/source.rs:166-284`, `source/main_snapshot.rs:9-60`                                                                                  | Both heads of a merge request are compared against the PR's current base, and the approved merge base must still be an ancestor | For a linked PR the "before" side uses the sits-on commit recorded when Merge was requested, so a remembered request is carried out only for the change that was approved.                                                                                                                                   | Merge hold              |
| `storage-values/src/merge_mechanism.rs`, `merge-poller/src/trunk_queue_adopt.rs`, `trunk_queue_poller.rs:1955-2565`                                          | Trunk queue targets one branch                                                                                                  | None; Trunk products are not eligible (Decision S5).                                                                                                                                                                                                                                                         | None                    |

### Conflicts, rebases and CI repair

| Where                                                                                                                                                               | Assumes                                                                     | Change                                                                                                                                                                         | Task        |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ----------- |
| `core/src/conflict_ladder.rs:511, 903`, `core/src/cube_client.rs:218` → `cube workspace rebase`                                                                     | The mechanical rebase goes onto the default branch and pushes               | The largest hazard: run on a descendant it would replay the ancestor. For a linked PR the ladder calls the stacked restack instead.                                            | Restack     |
| `core/src/conflict_watch.rs:452, 2440`, `app/src/app/review_ci_rebase.rs:353-356`, `work-db/src/merge/merge_conflict_handoff.rs:198`, `work-db/src/blocking.rs:615` | `"main"` as a fallback base name                                            | Replaced by the PR's recorded base.                                                                                                                                            | Restack     |
| `conflict-diagnosis/src/current_base.rs:18`                                                                                                                         | Already uses the PR's base, but fails once the ancestor's branch is deleted | Falls back to the default branch when the link says the ancestor has landed.                                                                                                   | Restack     |
| `work-db/src/engine_rebase_hold.rs:75` `try_hold_chain_for_engine_rebase`                                                                                           | A push hold covers one revision chain, in memory                            | A durable hold on the link covers the descendant while the stack is landing.                                                                                                   | Adopt       |
| `work-db/src/queue_ci_success.rs:86-163`, `merge-poller/src/queue_ci_contract.rs:28`, `merge-poller/src/ci_main_red.rs:26, 295`                                     | A PR that leaves the queue after a failed check failed on its own           | A descendant can now be in the queue behind its ancestor. Only the lowest failed entry is treated as failed; the PRs above it leave the queue without being at fault (row 21). | Stack merge |
| `work-db/src/queue_ci_evidence.rs:17`, `execution-runner/src/runner/prompt.rs:1737-1743`, `worker-settings/src/turn_end_wording.rs:59`                              | Worker text says "rebase onto main"                                         | Uses the PR's base name.                                                                                                                                                       | Stacked run |

### Review, guide and diff

| Where                                                                                                                               | Assumes                                                                | Change                                                                                                                                                                                             | Task              |
| ----------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------- |
| `execution-runner/src/runner/worker_spawn.rs:291-404` (`gh pr diff`, delta re-review)                                               | The PR's GitHub diff is the change                                     | GitHub's diff is right only while the ancestor moves forward by appending. For a linked PR the review compares the sits-on commit with the head instead, which stays right when the link is stale. | Delta             |
| `pr-review/src/render.rs:1020, 1094, 1181`                                                                                          | Review prompt text names `main`                                        | Names the PR's base.                                                                                                                                                                               | Delta             |
| `work-db/src/review/review_badge.rs:912-1090`, `pr_review_verdicts`                                                                 | A verdict is current when its head is the PR's head; no base is stored | The base used at review time and a digest of the PR's own change are stored, so a restack can carry the verdict.                                                                                   | Carry-over        |
| `completion/src/lib.rs:835-946` `fetch_diff_signature`, `finalize_passes.rs:2433`, `review_skip.rs:8`, `observed_head_review.rs:29` | "Patch unchanged" compares two heads against one base                  | For a linked PR, old base...old head is compared with new base...new head.                                                                                                                         | Carry-over        |
| `pr-review-sources/src/lib.rs:697`, `pr_review_guide_source_comparisons` `UNIQUE(series_id, observed_base_sha, head_sha)`           | A new base commit means a new guide                                    | A push to the ancestor would regenerate the descendant's guide. Guides carry over on the same digest.                                                                                              | Delta; Carry-over |
| `pr-diff/src/`, `tools/boss/protocol/src/types/pr_diff.rs:55-104`                                                                   | The view has base and head commits but no base name                    | Adds the base branch and ancestor PR so the app can say "relative to #A".                                                                                                                          | Delta             |
| `completion/src/merge_parent_deletion.rs:92-166`, `core/src/design_detector.rs:279-564`                                             | The merged PR's base is where the document lives                       | None; design and investigation work is never stacked.                                                                                                                                              | None              |

### Cube

| Where                                                                                                     | Assumes                                                                                  | Change                                                                                                                                                                                   | Task |
| --------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---- |
| `tools/cube/src/cli.rs:642-662`, `app/pr.rs:300-322` `pr create`                                          | Base is always the live default branch; there is no `--base`                             | Base comes from the stack parent recorded on the change, never from the worker.                                                                                                          | Cube |
| `tools/cube/src/app/pr.rs:412`                                                                            | An existing open PR is returned without a base check                                     | Refuses when the existing PR's base differs from the recorded one.                                                                                                                       | Cube |
| `tools/cube/src/app/workspace_local_rebase.rs:98-215`, `app/jj.rs:533-553` (`jj rebase -b @ -d <base>`)   | Everything between the base and `@` is the PR's; a mergeable PR keeps its published head | Would replay a rewritten or squash-merged ancestor. Stacked variant moves only the commits after the recorded parent head, and also runs when that head is no longer in the base branch. | Cube |
| `tools/cube/src/app/workspace_ops.rs:830-1203` `workspace rebase` (`:971` destination)                    | Destination is the default branch                                                        | Takes the recorded parent as destination for a stacked change.                                                                                                                           | Cube |
| `tools/cube/src/app/checkleft_gate.rs:141-171`                                                            | `checkleft run` compares with the default branch                                         | For a stacked change passes `--base-ref` with the recorded parent, so the 45-file limit counts the PR's own files.                                                                       | Cube |
| `tools/cube/src/app/change.rs` `change create`                                                            | `parent_change_id` is always empty                                                       | Records the stack parent: branch and the parent head the work sits on.                                                                                                                   | Cube |
| `tools/cube/src/app/reset.rs:529-568`, `reuse_guard.rs:85`, `salvage.rs:129-136`, `squash_bookmark_gc.rs` | Fresh work starts on the default branch; cleanup compares with it                        | Positioning is done by the engine through `workspace goto`. Cleanup forgets local bookmarks only and never deletes a branch on GitHub, so it needs no change.                            | None |

### Dispatch, worker instructions and checks

| Where                                                                                                                                                                                                                                                                                 | Assumes                                                                                                                                                         | Change                                                                                                                                                      | Task        |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------- |
| `dispatch/src/coordinator/execution.rs:34, 1786-2085` `GotoTarget { Pr, Revision }`                                                                                                                                                                                                   | Fresh work has no starting point other than the default branch                                                                                                  | A stacked run is positioned on the ancestor's head and that head is recorded as its base.                                                                   | Stacked run |
| `worker-settings/src/prompt_fragments.rs:72-174`, `worker_rules_sections.rs:143-221`, `operator_question.rs:140-182`, `execution-runner/src/runner/prompt.rs:349, 1424-1430`, `prompt/revision_rebase.rs:65`, `prompt/run_done.rs:342`, goldens under `core/src/conformance/goldens/` | Workers are told stacks are not supported and to rebase onto the default branch                                                                                 | A stacked run gets its own wording. The prohibition stays for every other run.                                                                              | Stacked run |
| `tools/boss/cli/src/propose.rs:873-2400`, `tools/boss/docs/change-file-count-protocol.md:21-23`                                                                                                                                                                                       | Help and protocol text forbid another base                                                                                                                      | Say that only the engine starts a stack.                                                                                                                    | Stacked run |
| `tools/checkleft/src/change_detection/base.rs:248-362`                                                                                                                                                                                                                                | Locally compares with the default branch; in a PR build with the PR's base                                                                                      | None in checkleft or CI. Cube passes the base locally (above).                                                                                              | None        |
| `.buildkite/pipeline.yml`, `.buildkite/steps/mac_app_build_decision.py:799`                                                                                                                                                                                                           | Nothing skips a PR on another base; the Mac build decision compares with the default branch                                                                     | None. The Mac decision may build more than needed for a descendant, which is safe.                                                                          | None        |
| `work-db/src/dispatch/dispatch_class.rs`                                                                                                                                                                                                                                              | Every revision ranks above every new task                                                                                                                       | A new lowest class for stacked work: the dependent's first run, and the repairs the engine makes to it, until its ancestor lands.                           | Goes last   |
| `dispatch/src/coordinator/scheduler.rs:1535-1542`, `work-db/src/dispatch/dispatch_admission.rs`, `work-db/src/driver/driver_dispatch.rs:136-175`                                                                                                                                      | All work may use every worker the limit allows                                                                                                                  | Stacked work starts only while more than three workers are free, under the overall limit and under the limit for its agent.                                 | Goes last   |
| `merge-poller/src/probe_tier.rs`, `merge-poller/src/ci_stall.rs`, `merge-poller/src/walk_order.rs:152`                                                                                                                                                                                | Parked, dormant, review-held and other products' PRs are probed without their checks; only a notice that CI has stopped moving uses how long a check has waited | While a stacked run waits to start, read those PRs' checks too (dormant ones aside), and tell dispatch when builds are backed up, so no stacked run starts. | Goes last   |
| `work-db/src/review/review_batch_solo.rs:50-175`                                                                                                                                                                                                                                      | Every review of an open PR may use every reserved review slot                                                                                                   | Reviews of a stacked PR use spare slots only, the rule post-merge reviews already follow.                                                                   | Goes last   |
| `.buildkite/steps/remote-execution.sh:486-592`, `worker-bin/src/agent_bazelrc.rs`                                                                                                                                                                                                     | A PR build sends its remote actions at priority 5 whatever its base, or 20 once Merge is pressed (mono#5970); a worker's own builds send none                   | Priority -1 for a PR whose ancestor has not landed, unless Merge is pressed on it, and for the worker building it.                                          | Goes last   |
| `.buildkite/hooks/post-checkout`, `.buildkite/steps/nativelink_pipeline.py`, `.buildkite/steps/mac-app-build-decide.sh`                                                                                                                                                               | Jobs of all builds share the agents in order of arrival                                                                                                         | Jobs of a stacked PR's build get Buildkite priority -1 and its long jobs a concurrency limit, unless Merge is pressed on it.                                | Goes last   |

### Dependency gating

| Where                                                                                                                                                                                                                                                                                                | Assumes                                                                               | Change                                                                                                                                                                                                                                                                                                               | Task                    |
| ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ----------------------- |
| `work-db/src/work_dependencies.rs:337-359, 602` (`status_satisfies`, `gating_prereqs_for`) and about fifty other production files in `work-db/src` that restate the predicate, plus `tools/boss/cli/src/project_deps.rs` and `tools/boss/app-macos/Sources/ChatViewModel+Dependencies.swift:335-366` | A `blocks` dependency is satisfied only when the prerequisite is `done` or `archived` | None of them change. The release converts the one dependency to a relation they do not read (see [Releasing the dependent](#releasing-the-dependent)).                                                                                                                                                               | None                    |
| `work-db/src/work_dependencies/cycle.rs:62, 341`                                                                                                                                                                                                                                                     | Only `blocks` relations are checked for cycles                                        | The new relation is included.                                                                                                                                                                                                                                                                                        | Early release           |
| `work-db/src/pr_flow.rs:2304-2397` `mark_chore_pr_closed_unmerged`                                                                                                                                                                                                                                   | A PR closed unmerged marks its task `done` and releases dependents                    | The function keeps its behaviour for the task. A link never reads task status to decide "landed": the poller task takes it from the merge commit on the default branch, and the closed-ancestor task detaches the link when this path runs; see [Ancestor closed without merging](#ancestor-closed-without-merging). | Poller; Ancestor closed |

## Alternatives considered

### Alternative 1: chained bases only, with no GitHub stack

Open the dependent's PR against the prerequisite's branch and let Boss do everything else. Rejected on two observed facts. Chained bases are not a stack to GitHub (row 1), so requirement 2 is not met. And for an unregistered pair GitHub retargets but never rebases (row 11), so Boss would perform every rebase that GitHub performs by itself in four seconds for a registered stack (row 7). The unregistered path still has to exist for the case in Decision S7, but as the exception.

### Alternative 2: drive stacks with the `gh stack` extension

Rejected: it needs a git working tree and `gh` 2.90 or later installed as an extension. Cube workspaces are jj workspaces with no `.git` directory, and the extension is not installed on the owner's Mac. Every operation needed was done with five REST calls (rows 2, 14, 16).

### Alternative 3: start early on a local branch and open the PR only after the prerequisite lands

The worker would write the code early, but the PR, its CI and its review would still start after the merge. Rejected because it delivers only part of requirement 1, none of requirements 2 and 3, and keeps finished work invisible: the owner could not look at it, and CI would not have run on it, until the prerequisite merged.

### Alternative 4: put the dependent's work on the prerequisite's PR

Rejected: it reopens a PR that has just been reviewed clean, so the prerequisite's own merge moves later, and it breaks the one-capability-per-PR rule the plans are written to. A check: the prerequisite's review verdict is tied to its head (`review_badge.rs:1039`), so every dependent commit would invalidate it.

### Alternative 5: unstack before every merge and keep the existing merge command

Rejected on row 16: unstacking dissolves the whole stack, not one PR. Unstacking the ancestor to merge it would turn its descendants into unregistered pairs, which GitHub does not rebase (row 11), and GitHub would stop showing them as a stack at the moment it matters most. It is kept as the fallback when the asynchronous merge fails, because it was observed to work (row 13).

### Alternative 6: re-block the dependent when the prerequisite stops being ready

Rejected: the engine's release cascade deliberately does not re-block work that has started when a prerequisite regresses, and a running worker cannot be paused usefully. What must not happen is an early merge, and the merge hold already prevents that without touching the run.

### Alternative 7: teach every dependency gate about readiness

Change `gating_prereqs_for` and each restatement of it to treat a ready prerequisite as satisfied. Rejected on a count: the predicate is restated in about fifty production files of `work-db`, plus the CLI and the Mac app, and readiness needs CI, review and mergeability facts that most of those places do not load. A missed copy would hold a released dependent or release a held one. Recording the decision once and converting the dependency changes none of them.

### Alternative 8: one merge request for a whole run of approved PRs

Ask GitHub to merge the highest approved PR and let it take the rest. Rejected on row 23: GitHub then queues every PR below it, whether or not the owner asked for it, and checks only the head of the PR that was named. An ancestor could gain a commit after its approval and land with it. One request per PR, sent from the bottom up, lands them together just the same (row 22) and ties each landing to its own approval.

### Alternative 9: stop a running stacked worker when the owner asks for something

Rejected: it throws away the part of the run already paid for, and the stopped run has to start again later. Keeping three workers free gives the same immediate start without it.

## Chosen approach

### Vocabulary

- **Ancestor**: the prerequisite task, and its PR, that a stacked dependent is built on. "Parent" is avoided because the engine uses it for revisions.
- **Descendant**: the dependent task and its PR.
- **Stack link**: the engine's record that one descendant is stacked on one ancestor. A stack of six PRs is five links.
- **Sits-on commit**: the commit of the ancestor's history that the descendant's own commits start from. The descendant's own change is everything between it and the descendant's head.
- **Stacked work**: the first run of a dependent that started early, and every repair the engine makes to it, until its ancestor lands.
- **Landed**: merged, with the merge commit on the default branch.
- **Restack**: move the descendant's own commits, and nothing else, onto a new sits-on commit.
- **Registered**: GitHub knows the link as part of a stack. **Stale**: the ancestor's branch no longer contains the sits-on commit, so GitHub's page for the descendant shows the ancestor's old commits as well.
- **Open link**: a link that has not closed, that is, one in state `planned`, `open` or `landing`. Where the single state is meant, `open` is written as code.

### Load-bearing rules

These are the properties the tasks must preserve. Each says what breaks without it.

1. **Only a recorded link makes a non-default base acceptable.** A PR is accepted on another branch only when that branch is the ancestor's in an open link for that work item. Everything else is refused as today, so mono#3656 keeps protecting against stacks nobody planned.
2. **Landed means on the default branch.** Nothing reads an ancestor task's status, or a PR's "merged" flag alone, to decide that a link has landed. A PR closed unmerged marks its task `done` today (`pr_flow.rs:2304`), and a PR merged as part of a stack still names the ancestor's branch as its base (row 14).
3. **A descendant's change is sits-on to head, everywhere in Boss.** Review, guide, diff view, file counts and "is the patch the same" all use the link's sits-on commit, not whatever GitHub currently reports as the base. GitHub's own figure is wrong while the link is stale, and also after a retarget that was not followed by a rebase (rows 6, 10, 11).
4. **A restack moves only the commits after the sits-on commit.** Replaying everything between the new base and the head, which is what every rebase in Cube and the engine does today, resurrects a squash-merged or rewritten ancestor.
5. **One writer per branch at a time.** A descendant's branch is pushed by its running worker, or by the engine, or by GitHub during a landing, never by two of them. Every push is compare-and-swap against the head the writer last saw.
6. **Boss sends a PR to merge only on a request for that PR, and a descendant only when every PR below it has landed or is in the queue on its own request.** Asked to merge a descendant, GitHub also queues every ancestor, approved or not (row 23), so this order is what keeps an unapproved PR from landing. The hold is in the engine's merge gate, so it applies to a remembered request, an automatic one and a retry alike.
7. **The ancestor is never delayed by its descendant.** Registering a stack, restacking or a failed call on the descendant must not stop or slow the ancestor's merge. The one exception is a descendant the owner has also asked to merge: landing the two together may hold the ancestor for at most one queue CI run. Where the two conflict, the link goes unregistered and Boss does the work GitHub would have done.
8. **Creation is switched; completion is not.** The switch decides whether new links are made. Every step that finishes an existing link is keyed on the link.
9. **Stacked work never holds up other work.** It ranks last, leaves workers free, builds last and on only some of the agents, and stops starting when builds are backed up. Without all four, a full set of long stacked runs or a long line of their builds would leave the owner's next request waiting.
10. **One repair at a time in a stack, from the bottom up.** Without it, one change to the lowest of ten PRs could start nine repairs, most of them on top of code that is about to change again.

### The stack link

A new focused crate, `tools/boss/engine/stacked-changes` (`boss-engine-stacked-changes`), holds the rules as pure functions over plain inputs: readiness, eligibility, when a link is stale, which repair in a stack may run next, which PRs may be sent to merge, what to do after a landing. It depends on value and contract crates only. `work-db` stores the link and gathers the inputs; `core` and `app` only wire it.

The link is a new table, `stack_links`, added by its own migration registry entry. It is not a column on the dependency edge: an edge can be removed by the owner or by cycle cleanup while a stack is open, and the stack must still be finishable.

| Field                             | Meaning                                                                                                                                                                                                                                                                                             |
| --------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| descendant work item              | The chain root of the dependent. At most one open link per descendant.                                                                                                                                                                                                                              |
| ancestor work item, PR and branch | What it is stacked on. Several links can name the same ancestor (Decision S2).                                                                                                                                                                                                                      |
| sits-on commit                    | Rule 3. Set when the run is positioned, and kept current by the upkeep rule below.                                                                                                                                                                                                                  |
| GitHub stack number               | Empty while unregistered.                                                                                                                                                                                                                                                                           |
| state                             | `planned` (released, no PR yet), `open`, `landing` (ancestor landed, descendant not yet clean on the default branch), `landed`, `detached`                                                                                                                                                          |
| stale since                       | Set when the ancestor's branch stops containing the sits-on commit.                                                                                                                                                                                                                                 |
| push hold                         | Who may push the descendant's branch during a landing, stored so it survives an engine restart.                                                                                                                                                                                                     |
| times and counters                | Released, PR opened, ancestor landed, settled; restacks by GitHub, by the engine and by a worker; conflict runs; reviews carried and regenerated. The head start and the rework are measured from these (see [Cost, and how the time saved is measured](#cost-and-how-the-time-saved-is-measured)). |

**Keeping the sits-on commit current.** Each time the poller sees a new head on the descendant or on its PR's base branch, the engine takes `m`, the merge base of the descendant's head and the head of the PR's base branch (the ancestor's branch, or the default branch once the PR has been retargeted), and applies the first case that matches:

1. **`m` is the recorded commit, or descends from it: record `m`.** The descendant has been moved forward onto newer commits of the ancestor, by a push that restacked it or by a merge of the ancestor's branch. Those commits are the ancestor's, so they leave the descendant's change. When the ancestor only appended commits and the descendant did not move, `m` is still the recorded commit and nothing changes.
2. **Otherwise, if the recorded commit is still an ancestor of the descendant's head: keep it.** The base was rewritten, or landed by squash, and the descendant has not been restacked yet. The link is stale, or is waiting for its restack after a landing. GitHub's own figure now includes the ancestor's change (rows 6, 10, 11); the recorded commit does not.
3. **Otherwise record `m`.** The descendant was restacked onto the rewritten or landed base and no longer contains the old commit.

Case 1 cannot be replaced by "keep the recorded commit while it is an ancestor of the head". When the ancestor goes from S to S+C and the descendant is then restacked onto C, S is still below the new head, and keeping it would put C into the descendant's review, guide, diff view and digest. The rule costs one compare call when `m` is unchanged, a second when it moved, and a third when the second shows that `m` does not descend from the recorded commit.

```mermaid
stateDiagram-v2
    [*] --> planned: dependent released early
    planned --> open: descendant PR bound
    planned --> landed: ancestor landed before the PR opened
    open --> landing: ancestor landed
    landing --> landed: descendant clean on the default branch
    open --> landed: landed in the same group
    open --> detached: ancestor or descendant closed unmerged
    planned --> detached: ancestor closed unmerged
    landing --> detached: descendant closed unmerged
    landed --> [*]
    detached --> [*]
```

### When a prerequisite is ready

One property: **the only step left for the prerequisite is the merge itself.** A prerequisite is ready to be stacked on when all of these hold at its PR's current head:

1. Its task is `in_review` with an open PR in the dependent's repository.
2. It is not blocked, parked or waiting for an answer, and no revision is running or queued for it.
3. Required CI is `success`.
4. GitHub reports no conflict with its base.
5. The AI review is finished and clean (`reviewed_all_clear` or `review_not_required`), with no finding waiting for a decision or held back.
6. It is not a design, investigation or design postmortem, whose merge is their approval.
7. Its PR targets the default branch, or it is itself a descendant whose link is not stale. Its depth does not matter.

This is deliberately stricter than the board's "Ready" section, which does not require a finished AI review (`review_section.rs`). It is the same bar the merge flow uses before it settles a request (`review_section_allows_settle`, `core/src/merge_intent.rs:457`), plus conditions 6 and 7. The time an early start saves is therefore the time a finished PR waits for the owner to press Merge, plus its time in the queue, and in a deeper stack the same again for every PR below it.

A prerequisite that is already in the merge queue is still ready. The dependent usually finishes after the landing and then opens an ordinary PR; if it finishes sooner, its PR is unregistered for a few minutes (Decision S7).

**When the prerequisite stops being ready after the dependent has started, nothing is taken back.** The dependent keeps running and keeps its PR. What the change costs is decided later by the restack: see [When the ancestor changes](#when-the-ancestor-changes). Its merge is held by the link in every case.

### What counts as external input

Most cases can be inferred from data the engine already has. One cannot.

| Case                                                                                                 | How it is known                                | Effect                                                           |
| ---------------------------------------------------------------------------------------------------- | ---------------------------------------------- | ---------------------------------------------------------------- |
| Prerequisite is done by a person                                                                     | `tasks.human_driven`; it has no PR             | Never ready                                                      |
| Prerequisite is waiting for an answer                                                                | Open owner question; `blocked_reason`          | Not ready (condition 2)                                          |
| Prerequisite is a design, investigation or postmortem                                                | Task kind                                      | Never ready (condition 6)                                        |
| Dependent is waiting for an answer, a person or human setup                                          | The dependent's own hold                       | Held as today; the early release removes only the one dependency |
| Dependent is a design, investigation, postmortem or revision                                         | Task kind                                      | Not eligible                                                     |
| Dependent has already started                                                                        | It has a run or a PR                           | Not eligible; its work is based on the default branch            |
| Different repository or product                                                                      | The dependency is external                     | Not eligible (Decision S5)                                       |
| No GitHub merge queue on the default branch                                                          | Existing queue-capability lookup, cached 300 s | Not eligible (Decision S5)                                       |
| **Prerequisite must be installed, deployed or released before the dependent can be built or tested** | **Nothing records this today**                 | **Needs a setting**                                              |

The setting is one new column on the dependency, `requires_landing`, false by default. When true the dependency behaves exactly as today. It can be set in two places: by the planner, as an optional field on a plan's edge, which is validated with the plan and copied to the dependency when the plan's tasks are created; and by `boss task depend add --wait-for-merge` and its chore and project forms. A prerequisite created from a worker's question needs no setting: the dependent has already started, so it is not eligible, and a prerequisite that a person must complete is never ready. The planning instructions tell the planner when to set it: the dependent needs the prerequisite's binary installed, its migration applied to live data, or its release published. Boss does not check that the deployment happened; that remains the existing human-driven prerequisite.

### Several prerequisites

A dependent starts early when every gating prerequisite but one has landed and the remaining one is ready. Its PR is based on that one. Two unmerged prerequisites would need two bases.

The project order chain is not a second obstacle: a predecessor in review already does not hold its successor (`work-db/src/queued_wait.rs:595`).

### How deep a stack can grow

There is no depth limit, neither a constant nor a setting. A dependent whose prerequisite is itself a descendant follows the same rules as any other. What bounds a stack is:

- **GitHub.** It documents no maximum. One create call takes at most 100 PRs (row 18), and the engine adds PRs one at a time; whether a stack can be extended past 100 was not tried. An eight-PR stack registered, ran CI and landed (row 20). If GitHub refuses to extend a stack, the new link stays unregistered, like any other refusal.
- **The PR below.** Each dependent starts only when the PR below it is finished, reviewed clean and green. A stack therefore grows by one finished PR at a time, and stops growing at a PR that waits for a repair or an answer.
- **Free workers.** An early start needs more than three free workers, no other ready work, and builds that are not backed up; see [Stacked work never holds up other work](#stacked-work-never-holds-up-other-work).

Depth has two costs. A change low in the stack reaches everything above it, which [What happens above a change](#what-happens-above-a-change) contains. And each separate landing repeats CI on every PR above it, which [Landing several PRs together](#landing-several-prs-together) avoids.

### Several dependents on one prerequisite

All of them start early, in dispatch order, as workers allow. Each gets its own link and starts from the ancestor's head. The first one to open its PR is registered with GitHub. GitHub refuses the others (row 3), so their links stay unregistered.

|                                    | The registered dependent                 | Each other dependent                                                                                   |
| ---------------------------------- | ---------------------------------------- | ------------------------------------------------------------------------------------------------------ |
| On GitHub before the landing       | Part of the stack                        | An ordinary PR against the ancestor's branch; Boss still shows it as stacked                           |
| When the ancestor lands            | GitHub retargets and restacks it         | GitHub retargets it and leaves the ancestor's commits in it (rows 11, 26); the engine restacks it once |
| CI after the landing               | One run, or none when they land together | One run                                                                                                |
| Landing together with the ancestor | Yes                                      | No, it waits for the landing                                                                           |
| Its own dependents                 | Join the same stack                      | Stay unregistered until it has been restacked, then form a stack with it                               |

**What it costs to build.** About 150 lines spread over tasks that exist anyway, and no new task, so it is included. The unregistered path is already needed for Decision S7. What changes is that a prerequisite may have several open links, the closed-ancestor steps run for each of them, and the app can name more than one.

Two dependents that edit the same code will conflict when the second one merges, as any two parallel PRs do today.

### Stacked work never holds up other work

Running workers are not stopped, so four things are needed: stacked work goes last, it leaves workers free, its CI goes last and gets only some of the agents, and no more of it starts while builds are backed up. All four are worked out from the link or from the PR's base, so they end by themselves when the ancestor lands.

**Order.** `DispatchClass` ranks conflict repairs first, then CI repairs, review repairs, other revisions, and all new work. A new last class holds stacked work. Without an explicit rule, a repair to a stacked PR would rank above every new task, because every revision does. A run is in the last class while its link is `planned` or `open`, if it is the dependent's first run or a repair the engine created (a conflict, CI or review fix). Two things keep the rank they have today: a revision the owner asks for on a stacked PR, because that is the owner's request, and anything marked critical or started by hand. A stacked run that has been given a place but has not started gives it up to other ready work, as lower classes already do.

**Free workers.** By default at most eight workers run at once; the owner can change that while the engine runs, up to 32. Stacked work starts only while more than **three** of them are free, so it always leaves at least three. With a limit of eight it stops at five busy workers, and with 32 at 29; with a limit of three or fewer nothing starts early. All other work can still use every worker. The same rule applies to the separate limit that paces each agent's quota, which stacked runs could otherwise fill first. Stacked work does not push out automation runs. AI reviews have their own slots, and a stacked PR's review takes only spare ones, as post-merge reviews do today. A run held by this rule says so in its wait reason.

Three is a constant in the new crate. It lets three requests made close together start at once while, at the default limit, five workers can still work ahead. A larger burst waits for the next run of any kind to finish and then goes ahead of all stacked work. Two numbers from the first two weeks would confirm it, both from dispatch records the engine already keeps: how many runs the owner asked for waited for a worker while stacked work was running, which should be none, and the largest number of such requests that arrived within one typical run. If the first is not zero, raise the constant to the second.

**CI on the remote build machines.** A build for a PR whose ancestor has not landed sends its actions at priority **-1**. An ordinary PR build uses 5, and workers' own builds use 0. Values from 1 to 4 would still go ahead of a worker building something the owner asked for. The scheduler's source stores priorities as signed numbers and sorts -1 below 0, so no other level has to move. A stacked run's own worker builds use -1 too, through the Bazel settings file the engine already writes for each run.

The build finds out in one of two ways. With a PR number, it compares the PR's base with the default branch. A branch's first build usually starts before its PR exists, so without a number it checks whether one of the branch's own commits is the head of another `boss/` branch. That is one git call and no GitHub API quota. It misses only when the ancestor has gained a commit since the dependent started, and that one build runs at the ordinary priority. When the ancestor lands, GitHub changes the base before it pushes the restacked head, so the next build is an ordinary one.

**Pressing Merge ends the low priority for that PR's CI.** While the owner's merge request on a PR is active, the engine keeps the `merge-requested` label on it, and each CI step reads that label when it starts and then uses priority 20 (mono#5970). The build checks the label before it checks for a stack. A stacked PR the owner has asked to merge therefore builds like any other PR with Merge pressed, even while its ancestor is still open. Only a request on that PR counts, not one on its ancestor. A step that is already running keeps its priority, and if the label cannot be read the build stays at -1. Repairs to the PR keep their place in the dispatch order, and their workers' own builds stay at -1, until the ancestor lands.

**CI on the Buildkite agents.** A step needs a free agent before its remote priority matters, and stacked builds can fill the agents as well. There are two separate sets. These figures are from 300 mono builds over seven hours on 2027-01-02. They leave out the few jobs that other pipelines run on the same agents, so the real peaks can be a little higher:

|                                               | Main queue (`bazel-any`)                 | Mac app build (`macos-arm64`)             |
| --------------------------------------------- | ---------------------------------------- | ----------------------------------------- |
| Agents                                        | 28: 12 on Linux, 16 on Macs              | 24, on eight Macs                         |
| Jobs                                          | 1,172                                    | 338                                       |
| Jobs that waited over a minute for an agent   | 7                                        | None; the longest wait was 2 seconds      |
| Most agents busy at once                      | 23                                       | 17                                        |
| Median length of the main job                 | 13 minutes                               | 9.5 minutes                               |
| When all are busy, one comes free about every | 30 seconds                               | 25 seconds                                |
| Jobs in one PR build                          | Four, three of which take under a minute | One, or none when the app is not affected |

All builds share each queue in order of arrival today. A stacked build gets two rules, both set when the pipeline is uploaded:

- **Priority.** Its jobs get Buildkite's job priority `-1`, and every other job has 0, so any waiting ordinary job goes first.
- **A limit.** At most **five** stacked `bazel-build-test` jobs run at once on the main queue, and at most **seven** stacked Mac app builds on the Mac queue. Each of these two long steps gets a Buildkite [concurrency group](https://buildkite.com/docs/pipelines/configure/workflows/controlling-concurrency), `stacked/bazel-any` or `stacked/macos-arm64`, with that limit. Buildkite counts a group across pipelines, and a job held back by it does not compete for an agent. The other jobs of a PR build get the priority only: three take under a minute, and the two verification jobs added to a PR that changes the NativeLink files are rare.

The job that uploads the pipeline can have neither, but it takes about four seconds. The hook that already runs before the upload adds both for the main queue, and the separate upload of the Mac build adds them as it uploads its step, since a test keeps that file the same as the main pipeline's step.

Priority alone would not be enough. It never interrupts a running job, so stacked jobs that started while agents were free could hold all of them. They would also hold them for longer than the medians above: their remote actions run at -1, so while the build machines are busy each can wait minutes behind other work, up to the 60 minutes at which a step is cut off. An ordinary job would then wait until one of them finished. Keeping three workers free does not bound this, because a build outlives the run that pushed it, and restacks after a landing start builds with no run at all. The two limits are the agents that the busiest moment in the table left over, 28 − 23 and 24 − 17, so what stacked builds cannot take is as much as all builds used at once at any time that night. That is one night's sample, so both numbers are recommended constants, not proven values. A limit that is too low only delays stacked PRs. Other pipelines that use the Mac agents, such as release builds, also have priority 0 and so go ahead of waiting stacked builds.

Both uploads read the `merge-requested` label in the same way as above and leave out the priority and the limit when it is there. Jobs already uploaded when Merge is pressed keep both. Buildkite fixes a job's group when it creates the job; only the priority [can be changed](https://buildkite.com/docs/apis/rest-api/jobs) afterwards. Little depends on that, because a PR cannot merge before its ancestor, and the restack after the landing pushes a new head whose build is an ordinary one. The one effect is on [landing several PRs together](#landing-several-prs-together): a descendant whose job is still held when the PRs below it are sent does not land with them, and follows after its restack.

**When builds are backed up.** The limit above protects the agents, not the remote build machines, and there priority alone does not protect other work from a large amount of stacked work. A remote action that has waited 240 seconds goes ahead of all newer work, whatever its priority (`max_priority_bypass_s` in `tools/remote-execution/nativelink/hub.json5`). Once stacked actions wait that long, they go ahead of what the owner's build has just sent. So stacked work also has to stop being added.

- **Signal.** The check results the merge poller reads. It does not read them for every open PR. A PR is probed in full, checks included, when it is blocked, has a merge in flight, or is in review in a product selected in the app or named by dispatch focus (in any product when neither is set). Otherwise, parked PRs, dormant PRs, PRs held for an AI review and PRs of other products are probed every five minutes without their checks (`merge-poller/src/probe_tier.rs`). On the full probes alone the stop would rarely fire: with another product selected, most mono PRs would not count, and a new PR would not be seen during its first CI run.
- **Which PRs are covered.** So while a stacked run is waiting to start, the poller reads the checks of every open PR that the engine tracks for a work item in that run's repository. Those it would otherwise probe without checks are read in full at most once every five minutes. The run is not started on an older read, so after a quiet spell it waits for the next pass, and if the poller cannot read at all, for instance with its GitHub budget spent, no stacked run starts. Three kinds of PR are not counted: a dormant one, which GitHub has not touched for 14 days, because a check left unfinished that long is stuck rather than waiting in a queue; one whose reads are failing, until they succeed again; and one the engine does not track, such as a PR a person opened by hand.
- **Timing.** The 45 minutes are counted from GitHub's timestamp for the check, never from the pass that first saw it. Buildkite posts a pending status when it creates a job and another when the job starts, and a read returns only the latest. So the engine keeps the earliest time it has read for that check on the PR's current head, until the check finishes or the head changes. When the first read comes after the job has started, as it can after an engine restart, the count begins at the start of the job, which can only delay the stop. Checks that wait for a person are left out, as the poller's existing notice about stalled CI does. That notice cannot be the signal itself: it is off by default, and it fires only when no check has moved for 30 minutes.
- **Threshold.** No stacked run starts, neither a first run nor a repair, while **two or more open PRs in its repository have had a required build check unfinished for more than 45 minutes**. Stacked PRs count too: their builds are served last and held to the limit above, so a backlog shows there first and a long queue of them stops more being added. Starts resume when fewer than two PRs are that late. The held run says so in its wait reason.
- **What it does not touch.** Stacked runs that are already going continue, and all other work starts as usual. A stuck check can only hold back early starts, and not for long: a CI step that has started is cut off after at most 60 minutes.

Why 45 minutes and two PRs: in the same 300 builds, `bazel-build-test` on a PR that passed took 15 minutes at the median and 43 minutes at the 90th percentile, from the creation of the job to its end. Two PRs rule out a single change that rebuilds everything. On that night the rule would have held stacked work for 21 of 418 minutes; 30 minutes instead of 45 would have held it for 132. It is a slow signal: a backlog can last most of an hour before it acts, and until then priority and the free workers are the protection. Waits were below the 240-second rule when last measured, in the four busiest hours of 2026-12-21 and 2026-12-22: Linux actions of PR builds waited 44 seconds at the median and 123 at the 99th percentile (`.buildkite/README.md`). Those figures are from before builds had priorities. Now that merge queue and main builds go first, the build machines' configuration estimates about 195 seconds at the 99th percentile for PR work on Linux (`tools/remote-execution/nativelink/hub.json5`). Stacked actions rank below ordinary PR builds, so they are likely to wait longer than that, which leaves less room under 240 seconds than the measurement suggests.

What confirms it: the engine logs when the stop goes on and off. After two weeks those times are compared with how long remote actions waited, which the build machines already record for Linux and macOS separately (`nativelink_workload_queue_wait_seconds`). If the 90th percentile of the waits passes 180 seconds on either platform while the stop is off, lower the 45 minutes. If the stop is on while the waits stay under a minute, raise it.

The direct signal would be the age of the oldest waiting action, `nativelink_workload_queue_oldest_age_seconds`. Only the machine that runs the build hub can read it today, so the engine cannot. Opening it to the engine is a change to the shared hub and a decision for the owner. This design does not need it; if the comparison shows that check times are a poor guide, it is the thing to ask for.

### Releasing the dependent

The decision is made in one place and recorded, so that no other code needs to know what "ready" means.

It runs where dependents are already re-examined: `maybe_engine_unblock_dependent` (`work-db/src/dep_helpers.rs:1055`), which the existing cascade already calls when a prerequisite reaches `in_review` and on each review and CI result, with the 30-second `dep_unblock_sweep` behind it. No new trigger is needed.

When the switch is on and a dependent has exactly one unsatisfied gating dependency that is eligible and whose prerequisite is ready, then in one transaction the engine:

1. inserts the link in state `planned`;
2. changes that dependency's relation from `blocks` to a new non-gating relation, `stacked`;
3. runs the existing unblock.

Every dependent of a ready prerequisite is released, and releasing takes no worker. The dispatch rules in [Stacked work never holds up other work](#stacked-work-never-holds-up-other-work) decide when each one starts. If the ancestor lands first, the link closes and the dependent is ordinary work. If the ancestor, or any PR below it, stops being ready first, the run waits until all of them are ready again. When a dependent's own PR becomes ready, this same code releases its dependents, which is how a stack gets deeper.

Every gate in the engine, the CLI and the app filters on the `blocks` relation, so they all see the dependency as gone without being changed. Only the places that already recognise the other non-gating relation, `merge_order`, need to know the new one; there are eight such files under `tools/boss`. Four companion changes keep this safe:

- Cycle detection reads `stacked` relations together with `blocks`, so a cycle cannot be built through a link.
- Adding a `blocks` dependency for a pair that has an open `stacked` one is a no-op, so a plan re-applied later does not re-block a running descendant.
- When the link closes, as `landed` or `detached`, the relation returns to `blocks` in the same transaction. After a landing the prerequisite is `done`, so the dependency reads as satisfied and history looks like any other finished dependency. After a detach the owner's answer decides what the dependency means (see [Ancestor closed without merging](#ancestor-closed-without-merging)).
- Displays that list dependencies show a stacked one from the link summary (see [What the app shows](#what-the-app-shows)).

### Starting the run and opening the PR

The worker never chooses a base.

1. **Dispatch.** For a work item with a `planned` link, the coordinator positions the workspace on the ancestor's current head (`GotoTarget::Revision`), records that head as the sits-on commit, and creates the Cube change with a recorded stack parent: the ancestor's branch and the sits-on commit. If the ancestor has landed in the meantime, the link closes as `landed` and the run starts on the default branch as an ordinary one.
2. **Instructions.** A stacked run's prompt replaces the "stacked changes are not supported" text with: this work starts on top of PR #A, which has not merged; build on it without changing or repeating it; open the PR with `cube pr create` as usual. Every other run keeps the prohibition, and starting a stack by hand stays forbidden.
3. **`cube pr create`.** Takes the base from the recorded stack parent. It asks the engine, through the `boss pr status --json` call it already makes for the history policy (`tools/cube/src/app/fix_history.rs:105`), whether the link is still open, and uses the default branch if the ancestor has landed or was closed.
4. **Pre-push rebase.** `cube workspace local-rebase` for a stacked change restacks (rule 4) onto the ancestor's branch, or onto the default branch once the ancestor has landed, and updates the recorded sits-on commit. Unlike the ordinary case it also runs when GitHub calls the PR mergeable, whenever the ancestor's branch no longer contains the sits-on commit, because GitHub's mergeable flag says nothing about staleness: a stale descendant only sometimes conflicts (row 6).
5. **Push gate.** Passes `--base-ref` with the recorded parent to checkleft while the ancestor has not landed, so the file-count limit and changed-line checks see the PR's own files. CI needs no change: in a PR build checkleft already compares with the PR's base.
6. **Binding.** `propose pr-created` and the other binding paths accept the PR because its base is the link's ancestor branch (rule 1). The link becomes `open`.

Cube keeps the stack parent per workspace because it describes unpublished local commits, which only Cube sees. The engine's sits-on commit describes the published PR. They agree after every push, because Cube records the commit it restacked onto and the engine's upkeep rule ([The stack link](#the-stack-link)) arrives at the same commit. The engine's value wins when a workspace is recreated.

### Registering the GitHub stack

When the descendant's PR is bound, the engine registers it: `POST …/stacks` with the ancestor and descendant when the ancestor is in no stack, or `POST …/stacks/{n}/add` when the ancestor is the top of one, even if that stack's lowest PR is already queued (row 25). It makes no call when the ancestor already has a registered descendant, or when the ancestor is itself unregistered and not yet on the default branch; the link then stays unregistered. Draft PRs can be registered (row 2), so this does not wait for the descendant to be marked ready.

If GitHub refuses, the link stays open and unregistered. The engine retries on the merge poller's existing pass while the link is open and the ancestor is not queued, at most once per pass and five times per link. After an ancestor lands, a deeper pair whose lower PR now targets the default branch can be registered in the same way (row 16).

Workers must not call these endpoints. The worker-session GitHub guard (`driver/src/github_repo_admin_guard.py`) gains `stacks` and `merge-async` as refused writes.

### Delta everywhere in Boss

Rule 3 is implemented by giving a linked PR one definition of "base", the sits-on commit, in the three places that fetch a PR's change:

| Surface      | Today                                                                               | For a linked PR                                                                                                                                                    |
| ------------ | ----------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| AI review    | `gh pr diff <url>` (`worker_spawn.rs:291`)                                          | Compare sits-on...head. Prompt text names the ancestor PR instead of `main`.                                                                                       |
| Review guide | Source packet pinned to the PR's observed base (`pr-review-sources/src/lib.rs:697`) | Pinned to the sits-on commit. Because the guide's key includes the base commit, a push to the ancestor no longer produces a new guide for an unchanged descendant. |
| Diff view    | `PrDiffService::get_pr_diff`, cached by PR and head, validated against the base     | Base is the sits-on commit. The view also carries the base branch and ancestor PR so the app can title it "Changes relative to #A".                                |

The sits-on commit is always an ancestor of the descendant's head, so fetching the head brings it along even after the ancestor's branch was rewritten. For an ordinary PR nothing changes.

GitHub's own page is outside Boss's control. It shows the descendant's change correctly while the ancestor's branch only moves forward (row 5) and incorrectly while the link is stale (row 6); the restack rules below bound how long that lasts.

### When the ancestor changes

An ancestor's ordinary fix commits are appended, not rewritten: Cube's history policy keeps the published head while the PR is mergeable. Appended commits do nothing to a descendant (row 5). The ancestor's history is rewritten only by a conflict rebase, a revision that requires a rebase, the engine's mechanical conflict repair, and the freshness update just before it is queued.

The descendant is restacked at these moments and no others:

| Moment                                                                                                                               | Who                                                                                            | Why then                                                                                                                                             |
| ------------------------------------------------------------------------------------------------------------------------------------ | ---------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------- |
| The descendant's own worker pushes                                                                                                   | That worker, through `cube workspace local-rebase`                                             | It is pushing anyway; no extra CI run                                                                                                                |
| The ancestor is ready again after a change that left the descendant stale or conflicting, and no worker is running on the descendant | The engine, one PR at a time (see [What happens above a change](#what-happens-above-a-change)) | Once per round of changes to the ancestor, not once per push. Conflict work then overlaps the ancestor's wait, which is the point of starting early. |
| The ancestor lands                                                                                                                   | GitHub, or the engine where GitHub does not                                                    | See [After the ancestor lands](#after-the-ancestor-lands)                                                                                            |

Nothing is restacked because the ancestor was freshness-rebased on its way into the queue: that rewrite preserves content, and GitHub's landing restack handles it (row 9).

Repeated reviews are avoided by rule 3 and by carry-over: a push to the ancestor changes neither the descendant's head nor its sits-on commit, so nothing is re-reviewed; when the descendant's worker later restacks onto the ancestor's newer commits, the sits-on commit advances with it (case 1 of the upkeep rule), so those commits stay out of the descendant's change; a restack that leaves the descendant's own change the same carries its review and guide (see [Reviews after a restack](#reviews-after-a-restack)).

"Substantially reworked" needs no definition of its own. If the restack applies, nobody has anything to do. If it conflicts, a worker resolves it with the conflict loaded and a diagnosis in its brief, and the descendant is reviewed again because its change is different. A rework that applies cleanly but changes meaning is caught by CI on the restacked head and by the merge queue, as it is for any rebase today.

### What happens above a change

A change to one PR can reach every PR above it, so the cost must not grow all at once. Two rules contain it, at any depth:

- **The engine starts nothing on a PR while any PR below it is not ready.** That covers first runs, restacks, and review, CI and conflict repairs. A revision the owner asks for still runs.
- **Restacks go from the bottom up, one at a time.** A PR is restacked only when the PR below it is ready again and up to date. Among everything stacked on the changed PR, other dependents included, at most one restack or conflict run is active. If the PR below changes again meanwhile, the ones above have not been touched yet.

| What happens low in the stack                                         | The PR directly above                                                                                                     | Everything above that                                                                                                                                              |
| --------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------ |
| A new commit is added and the PR above still applies                  | Nothing                                                                                                                   | Nothing                                                                                                                                                            |
| Its history is rewritten, or a new commit conflicts with the PR above | Restacked once the changed PR is ready again. If that conflicts, one worker run resolves it and the PR is reviewed again. | Waits with no runs, then the same, one PR after another                                                                                                            |
| It fails in the merge queue                                           | Leaves the queue with it and stays open (row 21). Its merge request stands.                                               | The same                                                                                                                                                           |
| It is closed without merging                                          | Moved to the default branch, held, and the owner is asked what to do                                                      | Stays open with no runs until the owner answers. If the PR above is kept, the rest are restacked one at a time. If it is closed too, the question moves up one PR. |

**What is lost.** A restack that applies costs one low-priority CI run for each PR above, and no review when the PR's own change is unchanged. Each conflict costs one worker run and one review. When a PR is rejected, the worst case is every run above it. That is the price of working ahead: nothing prevents it, but those runs used workers that had nothing else to do, and the links count them.

### Who rebases

One owner per situation (rule 5):

| Situation                                                                                            | Owner of the descendant's branch                                                                                                                                                                                                                                                        |
| ---------------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| A worker run is live on the descendant                                                               | The worker. The engine does not push; this extends the existing live-writer rule (`engine_rebase_hold.rs`) from one revision chain to the link.                                                                                                                                         |
| A PR lower in the same GitHub stack has just landed                                                  | GitHub, for one poller pass, for every registered PR above the landing, because it force-pushes all of them (row 7). The direct descendant's link is in state `landing`; the others stay `open` with the same push hold. The engine neither pushes nor dispatches a run on any of them. |
| GitHub did not restack, the link is unregistered, or the link is stale or conflicting before landing | The engine, in a workspace it leases, under the same hold.                                                                                                                                                                                                                              |
| The engine's restack conflicts                                                                       | A worker, handed the engine's workspace.                                                                                                                                                                                                                                                |

Two guards make the hand-offs safe. Every push is compare-and-swap against the head the writer last fetched, and is verified on GitHub afterwards (`verify_push_reached_github`; `cube pr update` confirms the head). And Cube adopts a rewritten remote head: when the PR's branch was force-pushed by GitHub or the engine, `local-rebase` moves only the local commits that were never published onto the new head instead of pushing the old history back.

Attempts are bounded, as in the superseded design. For each PR the engine makes one mechanical attempt per round of changes to its ancestor and one at landing. A push rejected because the branch moved is retried once against the new head and then left to the next pass. Red CI after a restack gets no special reaction; the PR's ordinary CI handling applies.

GitHub's restack and Boss's pushes carry the same account name (row 7), so the engine recognises GitHub's restack by what happened (base retargeted, head moved, own change unchanged), not by who did it.

### After the ancestor lands

```mermaid
sequenceDiagram
    participant Q as Merge queue
    participant G as GitHub
    participant E as Engine
    participant C as Cube workspace
    Q->>G: ancestor squash-merged, branch deleted
    G->>G: retarget descendant, force-push if clean
    E->>G: poller pass sees ancestor landed
    E->>E: link to landing, hold the branch
    E->>G: probe descendant
    alt head moved and only its own commits remain
        E->>E: adopt, update sits-on, carry review if same
    else head did not move
        E->>C: restack own commits onto the default branch
        C->>G: compare-and-swap push
    else restack conflicts
        E->>C: hand workspace to a conflict worker
    end
    E->>E: link to landed, dependency back to blocks
```

1. **Detect.** The poller's existing merged transition for the ancestor (rule 2) moves each of its links in state `open` to `landing`; a `planned` one closes as `landed`, and its dependent is ordinary work. When the descendant landed in the same group, its link closes as `landed` at once and nothing is restacked. Several landings found in one pass are handled from the bottom up.
2. **Wait one pass.** GitHub's restack took about four seconds in every observation. The next pass probes the descendant once.
3. **Adopt.** If the head moved, the base is the default branch and the PR's commits are its own, the engine records the new sits-on commit by the upkeep rule. It makes no decision about reviews: the new head is then handled like any newly observed head, and whether its review and guide carry over is decided there (see [Reviews after a restack](#reviews-after-a-restack)). Every PR further up the stack is adopted the same way in the same pass, because GitHub force-pushes all of them (row 7).
4. **Restack.** If the head did not move, which is what happens on a conflict, a changed-content rewrite or an unregistered link (rows 10, 11), the engine restacks from the recorded sits-on commit onto the default branch in a leased workspace and pushes. This is the ordinary path for every dependent that shares its prerequisite with a registered one; they are restacked one at a time. The mechanical conflict path (`conflict_ladder.rs:903`) is taught the stacked form so that it never replays the ancestor.
5. **Escalate.** A real conflict goes to a worker through the existing conflict path, with the workspace and the conflict loaded.
6. **Close.** When the descendant sits on the default branch with only its own commits, the link is `landed`, the dependency returns to `blocks`, the hold is released, and a remembered merge request becomes eligible.

Red CI on a restacked head is not auto-repaired by this path; the existing CI handling applies to it as to any head.

### Holding the merge

The hold is in the engine (rule 6): the merge flow's readiness check (`core/src/merge_orchestration.rs`) treats an open link that has not landed as not ready, with the reason "waiting for #A". A `detached` link whose question to the owner is unanswered blocks the merge in the same way, because the PR may still contain the rejected change. The only exception is a descendant that can land together with its ancestor; see [Landing several PRs together](#landing-several-prs-together). The same fact feeds `can_request_merge`, the server-side admission of a merge request, and the popover.

With question 1 answered yes, pressing Merge on a descendant records the request as today and the card says "Will merge after #A lands". It follows the precedent of "Will merge when checks pass": an approved head waiting for a condition. It is carried out together with #A when the owner has asked for both, and otherwise after #A has landed. After a landing it is carried out only if the restacked change equals the approved one, using the existing comparison of an approved head with a repaired one, with the "before" side read against the sits-on commit recorded at approval. It ends, with the reason shown, if the ancestor is closed unmerged or the descendant needed a worker to restack. With question 1 answered no, the button is disabled with the same reason; the gate is identical.

On github.com the owner can still merge a descendant. For a registered stack GitHub lands everything below it first (row 14), so the requirement holds, and rule 2 records both landings. For an unregistered link GitHub's button would merge the descendant into the ancestor's branch; Boss refuses to count that as landed, exactly as it does since mono#3656, and raises the existing attention.

### Merging a PR that is in a stack

Once a descendant is registered, **the ancestor is in a stack too**, and Boss's current merge command is refused for it (row 13). The merge executor is therefore chosen by what the probe reports, not by the switch: a PR with a `stack` is merged through `PUT …/pulls/{n}/merge-async` with the approved head and `merge_action: "merge_queue"`, and no merge method (the earlier probe found that naming one is refused on a queue-required branch). It is sent at the same moment and under the same conditions as today's command. On the lowest open PR of a stack it queues only that PR (row 14).

If the asynchronous merge of the lowest open PR fails in a way not seen in the probes, and that PR is based on the default branch, the fallback is to unstack and use the existing command (row 13). A moved head or a check still running (row 28) is a known failure: the stack is kept and the request waits for the next pass. A descendant never uses the fallback, because its base is still the ancestor's branch and the existing command would merge it there; it waits for the landing below it. Unstacking dissolves the whole stack (row 16); its links become unregistered and the engine does their restacks. This keeps rule 7: a registration can never leave the ancestor unmergeable.

### Landing several PRs together

Merging one PR at a time repeats CI on everything above each landing. PRs of one stack that are in the queue at the same time land at the same moment and need no extra CI (rows 19, 22).

| PRs in the stack | Extra PR CI runs, one landing at a time | Extra PR CI runs, landing together in groups of five |
| ---------------- | --------------------------------------- | ---------------------------------------------------- |
| 3                | 3                                       | 0                                                    |
| 5                | 10                                      | 0                                                    |
| 8                | 28                                      | 3                                                    |
| 10               | 45                                      | 5                                                    |

Each PR still has its own CI run in the merge queue, as every PR does today.

**How it works.** When the owner has asked to merge several PRs of a stack, the engine sends one asynchronous merge for each, from the bottom up, each with its own approved head. It sends a descendant only when all of these hold:

1. The owner has asked to merge it, and it is ready apart from the hold: checks green, review clean, link registered and not stale.
2. Every PR below it has landed, or is in the merge queue on its own request. If one is not, GitHub would queue it without the owner's request (row 23).
3. The PR directly below it is the last entry in the queue. With an unrelated PR in between, it would fall out again (row 24).
4. With it, the queue holds no more entries than it merges at once. That is five in mono, read from the queue's settings in the lookup the engine already makes. This keeps a stack from being split between two groups.
5. Every PR of the stack in the queue is still being checked. One that has already passed would have to wait for the newcomer (row 22). This limits the delay a later request can cause to one queue CI run in total.

Conditions 2 to 5 come from one read of the queue just before sending. If any of them fails, the PR waits for the landing below it, exactly as it would without this section. A stack of ten that is approved all at once therefore lands as five and then five.

**An ancestor the owner has not approved is never merged.** Condition 2 is checked just before sending, but an ancestor could leave the queue in the second between the check and the call, and GitHub would then put it back. So the engine reads the queue again as soon as the call returns, and once more on the next poller pass. It records the request before the call, so a restart in between does not skip the check. If an ancestor's entry is newer than the call, it takes that ancestor out of the queue, with the call it already uses to withdraw a merge (`core/src/merge_disarm.rs`), and everything above leaves with it. Even the later read comes within about a minute of the call; an entry cannot land before its queue CI has passed, which takes minutes.

**When one of them fails in the queue**, the PRs below it land, and it and the PRs above it leave the queue and stay open (row 21). Only the lowest failed PR counts as failed. The requests for the PRs above it stand, and continue after it is repaired if their own changes are still the approved ones.

The freshness update, which rewrites an ancestor just before it is queued, is skipped when the PR above it also has a merge request. The rewrite would make that PR stale and force the two to land separately.

### Ancestor closed without merging

Deleting a closed ancestor's branch closes the descendant for good (row 15), so order matters. When the poller sees the ancestor's PR closed unmerged, before its existing handling, the engine:

1. unstacks, if it is in a stack;
2. changes the base of every PR directly above it to the default branch; the PRs further up keep their bases;
3. registers the remaining parts again, in one call each: the PRs above the closed one, and the PRs below it, where there are at least two (row 16);
4. marks the links of the PRs directly above as `detached` and returns those dependencies to `blocks`;
5. holds each of those PRs and asks the owner (question 3): rework it without the ancestor's change, keep the ancestor's change in this PR, or close it. The hold stops both runs and merging until the answer.

A dependent that has no PR yet has a link in state `planned`. That link is marked `detached` and its dependency returns to `blocks` too. If no run has started, the dependent is ordinary work again and nobody is asked. If a worker is already running, it finishes: `cube pr create` uses the default branch because the link is closed, and the new PR is held and the owner asked, as in step 5.

**When the descendant's own PR is closed without merging, or its task is archived,** its link to the PR below also closes as `detached`, with no question, and any push hold ends. The PRs above it are handled by the steps above, with this PR as the closed ancestor.

Nothing in Boss or Cube deletes a branch on GitHub today: Cube's cleanup forgets local bookmarks only, and GitHub's delete-on-merge does not apply to a PR closed unmerged. Any branch deletion added later must refuse a branch that an open link names. A person can still delete the branch on github.com inside the poll interval. If that happens the descendant's PR is closed but its branch survives, and the engine opens a replacement PR for it against the default branch (the same recovery serves a PR that GitHub closes when it splits a queued stack), reusing the sweep that already opens a PR for a published branch that has none (`abandoned_branch_pr_sweep.rs`).

The ancestor's task becoming `done` through the closed-unmerged path does not land the link (rule 2). The same steps apply when the ancestor's task is archived or its PR is replaced. An archived prerequisite satisfies `blocks`. A prerequisite whose PR was replaced is not `done`, so the restored `blocks` relation would gate the descendant's next run. The owner's answer settles it: an answer that keeps the descendant's PR removes the dependency, because that PR no longer builds on the ancestor's, and closing it leaves the task waiting on its prerequisite like a dependent that never started.

### Reviews after a restack

A restack changes the descendant's head, and today a new head means a new review and a new guide. They carry over when the descendant's own change is the same. The comparison runs where the engine already decides what a newly observed head needs (`completion/src/observed_head_review.rs`), so it covers every restack alike, whether GitHub, the engine or a worker did it. It reads the sits-on commit that the upkeep rule recorded for the new head. Until the carry-over task lands, a restacked head is re-reviewed as any new head is today.

**Sameness** is defined on the lines the PR itself adds and removes, per file, ignoring context lines and generated lockfiles. That is the comparison the merge flow already uses to decide that a repaired head is the approved change (`contributions_match` over `authored_lines`, `merge-intent-review/src/rename.rs:15`, `patch.rs:21`), which is stricter about what matters and more tolerant of moved context than the diff signature used by the pure-rebase skip. The old side is old sits-on...old head and the new side is new sits-on...new head.

A digest of those lines is stored with each review verdict and each guide, together with the sits-on commit used. After a restack the engine fetches the new diff, which the diff view needs anyway, computes the digest and compares. Equal: the verdict and the guide are re-keyed to the new head without a review run and without using one of the three review cycles. Different: the normal delta re-review runs.

The accepted risk is the one the pure-rebase skip already takes: the PR's lines are unchanged but the code around them is not. CI runs on every restacked head (row 7) and the merge queue builds the final combination.

### What the app shows

The app displays engine state; it decides nothing. The protocol gains a small stack summary on a task (ancestor PR and title, position and size, state, registered or not, stale or not, and for an ancestor the PRs stacked on it) and one merge popover stage, which says whether the PR waits for #A to land or will merge together with it. The engine builds the summary in both directions in the task that holds the merge; the app task only displays it. Swift parses unknown stages tolerantly, following the existing `unknown(String)` pattern, so an older app keeps working.

| Place                     | Before                                                  | After                                                                                                                                                                                                                      |
| ------------------------- | ------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Board card and detail     | Nothing says a PR is based on another                   | "Stacked on #A · 4 of 6", linking to the ancestor                                                                                                                                                                          |
| Merge control and popover | Merge offered as for any PR; no mention of the ancestor | "Waiting for #A to merge" with the ancestor as the blocker, and "Will merge after #A lands" once requested, or "Will merge with #A" while both are in the queue; the board card keeps the control visible with that reason |
| Diff view                 | Header names the PR only                                | "Changes relative to #A"; a note while GitHub's own page is stale                                                                                                                                                          |
| Dependencies list         | The dependency disappears when released                 | Shown as "stacked on", from the link                                                                                                                                                                                       |
| Ancestor's card           | Nothing                                                 | "#D and #E are stacked on this" in the popover, so the owner knows what a merge unblocks                                                                                                                                   |

The same summary is shown in the iOS detail sheet. The app task captures before and after images with the component-capture tool (`bazel run //tools/boss/app-macos:component_capture`), extending the `work-card-merge-status` and `wait-blocker-popover` scenes and the board card scene with a stacked variant, and attaches them to its run. Images are not committed.

This is a small display change on existing surfaces, with no new screen, so it is specified here in words and the task supplies the pictures.

### Kill switch

`stacked_dependent_work` is a typed `KillSwitch`, category `work`, declared in the new crate's `flags.rs` and added to the engine's declarations. It ships **off**. The last task makes it on by default, which starts the usual seven-day removal clock. Two things come first. The end-to-end scenarios must pass, which the plan enforces with a dependency. And one real stack must have landed in mono with the switch turned on by hand. No dependency can express that, so it is enforced at the merge: the last task opens its PR when its prerequisites have landed, the PR's description says it must not be merged until the trial is done and lists the checks below, and the owner's Merge is the gate.

**The hand trial.** The owner runs it, because only the owner can change a switch on the live engine: turn `stacked_dependent_work` on, let one two-PR stack form from ordinary work in mono, and land it. What is checked:

1. The dependent was released while its prerequisite's PR was still open, and its run started on the ancestor's head.
2. GitHub shows the two PRs as one stack.
3. mono's required Buildkite checks ran and were reported on the descendant's PR while its base was the ancestor's branch. This is the one behaviour the sandbox could not show (see [Not verified](#not-verified)).
4. The descendant's Merge was held, and its card named the ancestor.
5. After the ancestor landed through the merge queue, the descendant was restacked without the owner, its review carried over, and it then merged.

If check 3 fails, a descendant's CI first runs when its PR is retargeted at the landing. Nothing unsafe follows, because a descendant is merged only after that. There are two effects: a stack never grows past two PRs, since a middle PR never becomes ready, and PRs no longer land together, since a descendant has no green checks before the landing. Making CI run on a base other than the default branch would then be a follow-up.

| With the switch off                                | Still works, because it is keyed on the link                                      |
| -------------------------------------------------- | --------------------------------------------------------------------------------- |
| No dependent is released early                     | An open link's PR is accepted on its ancestor's branch                            |
| No link is created                                 | The merge hold                                                                    |
| No extra check reads for the backed-up-builds stop | The asynchronous merge for any PR GitHub reports as stacked, and landing together |
|                                                    | Adoption, restack, conflict escalation and the closed-ancestor steps              |
|                                                    | Display of existing links, and their place behind all other work                  |

Turning it off therefore stops new stacks and lets existing ones finish. The manual way out of any single stack is to unstack it on github.com; its links then finish as unregistered ones.

### GitHub call rates

No new polling loop. The merge poller's cadence is unchanged (full pass every 60 s; hot PRs every 40 s, cold every 180 s), and its budget rule stands (stop above 3,500 of 5,000 GraphQL points used per hour). The stop for backed-up builds needs checks that some of those probes leave out, so while a stacked run waits to start they are read too, at the cost in the first row below. These reads happen only with `stacked_dependent_work` on.

| Call                                        | When                                                               | Rate                                                                                                            |
| ------------------------------------------- | ------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------- |
| Checks of PRs otherwise probed without them | While a stacked run waits to start in their repository             | At most once every 5 minutes: 1 point for each 25 such PRs instead of 100, so at most 48 points an hour for 100 |
| `stack` and `stackEntry` in the PR probe    | Every existing probe                                               | 0 extra points (row 17)                                                                                         |
| Queue-capability lookup for a stacked base  | Skipped; the default branch's lookup gains one field               | One fewer call per stacked base                                                                                 |
| Register a stack or add to one              | Once when a descendant's PR is bound; retries only after a refusal | 1 REST call, at most 6 per link                                                                                 |
| Sits-on upkeep                              | When the head of a linked PR or of its base branch changes         | 1 compare when the merge base is unchanged; 2 or 3 when it moved                                                |
| Landed check by merge commit                | Only for a merged PR whose base name is not the default branch     | 1 compare per such PR, once                                                                                     |
| Probe after a landing                       | Once per descendant per landing                                    | Within the existing limit of 2 targeted probes per pass                                                         |
| Own-change digest                           | Once per restacked head                                            | 0 extra when the diff view fetches the same diff; otherwise 1 compare                                           |
| Asynchronous merge                          | Once per merge of a stacked PR                                     | 1 REST call, replacing today's merge call, and 1 to read its result                                             |
| Queue read around a descendant's merge      | Only for a descendant sent while its ancestor is queued            | 2 GraphQL reads of one point each                                                                               |
| Closed ancestor                             | Once per closed PR                                                 | 1 REST call to unstack, 1 for each PR directly above, and 1 for each part registered again                      |

A stacked PR therefore costs roughly three to seven REST calls over its life on top of an ordinary PR, against an hourly allowance of 5,000. At ten stacked PRs a day that is at most seventy calls a day.

### Cost, and how the time saved is measured

What can be wasted when an ancestor changes after a dependent has started:

- **A conflict run**, when the rework collides with the descendant.
- **The whole run of every PR above**, when a PR is closed unmerged and the owner closes those too.
- **One CI run per descendant per separate landing**, because the head changes. [Landing several PRs together](#landing-several-prs-together) gives the numbers.
- **Agent quota.** Working ahead spends tokens that idle workers would not have used, which is what the owner asked for. Boss paces the short quota window but not the weekly one, so a long idle stretch can use up a week's allowance sooner.
- **A review and a guide**, when a restack changes the descendant's own change.

What is gained is the head start: the time between the dependent's early release and the moment its prerequisite lands.

Both sides are recorded on the link. Its times give the head start; its counters give the restacks by who did them, the conflict runs, and the reviews carried and regenerated. No command is added to read them. They are read twice, each time with a read-only query against a copy of the engine's database, run by the owner:

- **Before the switch is turned on:** how long finished PRs waited to land, split into waiting for the owner and waiting in the queue; how many dependents were waiting on a finished prerequisite, and for how long; and how often a finished PR changed again. All three come from the dependency and PR history the engine already keeps. This is the wait an early start replaces.
- **Two weeks after it is turned on:** per link, from `stack_links`: head start (median and total), restacks by who did them, conflict runs, reviews carried and regenerated, links detached and what the owner chose, and links that stayed unregistered. Also the two numbers that confirm how many workers to keep free, and the comparison that confirms when to stop for backed-up builds (see [Stacked work never holds up other work](#stacked-work-never-holds-up-other-work)). The comparison needs no query: it uses the engine's log and the build machines' existing dashboard.

The task that turns the switch on writes both queries into its operational doc. If the comparison turns out to be wanted regularly, a command for it is a later and separate decision.

The design is working if the median head start is well above the time of one CI run and fewer than about one link in five needs a conflict run. Those two thresholds are starting points for the owner to adjust after two weeks of data, not measured values.

### Tests

There is no harness today that combines a real repository, a bare origin, PRs with bases, squash merges and the poller. One task builds it as a test-only library: a stateful fake GitHub behind the existing `GhRunner` and probe seams that reproduces each observed behaviour in the table above (stack creation and its refusals, legacy merge refusal, asynchronous merge, retarget and force-push on landing, retarget without rebase, closing on base deletion, unstack, landing as a group, a failure inside a group, queueing the ancestors of a requested PR, falling out behind an unrelated PR), driving real jj repositories with a bare origin, as Cube's push-collapse tests already do. Each fake behaviour cites the row it models, so a future change in GitHub's behaviour has one place to update. The scenarios live in their own test crate.

Required scenarios, all with the switch on unless stated:

1. **Normal landing.** Prerequisite ready, dependent released and run on its head, PR based on the ancestor, stack registered, merge held, ancestor lands, GitHub restacks, review carried, descendant merges.
2. **Ancestor revised.** Four variants: an appended commit that the descendant does not pick up (nothing happens to the descendant, and its sits-on commit does not move); an appended commit that the descendant is then restacked onto (the sits-on commit advances to it, and the review, guide, diff view and digest all leave the ancestor's new commit out); a content-preserving rewrite (clean restack at landing); a changed-content rewrite (engine restack, review regenerated).
3. **Ancestor closed.** Unstack, retarget, hold and question; the descendant's PR survives deletion of the ancestor's branch; an early branch deletion produces a replacement PR.
4. **Conflict on rebase.** Landing with a colliding descendant: engine restack fails, a worker gets the workspace, the descendant is reviewed again, a remembered merge request ends.
5. **Six-deep stack.** Six tasks in a row with workers idle: each starts as soon as the one below it is ready, and nothing refuses the depth. The lowest PR lands alone and the five above are adopted. Then the lowest remaining PR is reworked: the four above it are restacked one at a time from the bottom up, never two at once, and not before it is ready again.
6. **Landing together.** The owner asks for four PRs of a six-deep stack: they land at the same moment, and the two above are restacked once. Variants: one PR in the middle has no request, so nothing above it is sent; an unrelated PR is queued in between; the queue has room for only some of them; one fails in the queue; an ancestor leaves the queue between the check and the call and is taken out again.
7. **Several dependents on one prerequisite.** Three start early, one is registered, and the ancestor lands: GitHub restacks one and the engine restacks the other two, one after the other. Variant: the ancestor is closed, and each of the three is moved, held and asked about.
8. **The owner asks for something while stacked work runs.** Long stacked runs fill every worker they may use, and more are waiting. A new request starts at once. A review repair on a stacked PR waits behind an ordinary new task, and a revision the owner asked for on the same PR does not. Variant, backed-up builds: two open PRs, one of them in a product that is not selected in the app, have had a required build check unfinished for more than 45 minutes by the fake GitHub's timestamps, and one of the two checks has since reported a later time, as Buildkite does when a job starts. No further stacked run starts although workers are free, its wait reason says why, and the owner's request still starts at once; stacked runs start again when a read shows that one of the two checks has finished. With no stacked run waiting, the PR of the unselected product is probed without its checks. The build priorities and the limit on stacked jobs are covered by the shell tests under `.buildkite/steps/tests`: stacked builds uploaded first carry priority -1 and, on each long step, the group and its limit; an ordinary build uploaded while they run carries neither, so the agents outside the limit are open to it; and with Merge pressed a stacked build carries neither.

Also: the ancestor queued before the descendant's PR is bound (unregistered link); the switch turned off with a link open; a stack nobody recorded still refused; a worker pushing during a landing adopts the rewritten head.

**Tests that pin the rule being relaxed.** mono#3656 and its follow-ups are pinned by tests in `tools/boss/github/src/pr_base.rs`, `work-db/src/pr_state.rs`, `completion/src/tests/` (about two dozen), `merge-poller/src/tests/sweep_tests.rs`, `core/src/abandoned_branch_pr_sweep.rs`, `core/src/pr_binding_repair_sweep.rs`, the prompt and golden tests under `worker-settings` and `core/src/conformance/goldens/`, and `tools/cube/src/app/tests/pr_tests.rs`. Their premise, that no base other than the default branch is ever acceptable, becomes "unless the engine recorded the link". The task that relaxes each guard reviews the tests for that guard in the same PR: each keeps asserting the refusal for an unrecorded stack and gains a recorded-link case. None is deleted or weakened to make the change pass.

### Reused from the superseded design

[Auto-Rebase Stacked PRs on Base Merge](auto-rebase-stacked-prs.md) was written before GitHub had stacks, for any PR whose base was another PR's branch.

| Kept                                                                                                                                        | Dropped, and why                                                                                         |
| ------------------------------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------- |
| Trigger on the merge poller's "just merged" moment instead of a new watcher                                                                 | Discovery by listing PRs on a base branch: it adopts stacks nobody recorded, which mono#3656 forbids     |
| Try mechanically in an engine-leased workspace; use a worker only on conflict, handing it the workspace with the conflict loaded            | Retargeting with `gh pr edit --base`: GitHub does it, and refuses a base change on a stacked PR (row 15) |
| A bounded number of mechanical attempts: one per round of changes to the ancestor and one at landing, where the old design had one per pair | Rebasing the whole branch onto `main`: it replays the squash-merged ancestor (rule 4)                    |
| A structured conflict diagnosis in the worker's brief, and its stop conditions                                                              | The `rebase_attempts` table, product columns, CLI and app tab it proposed: never created in production   |
| Chains handled one landing at a time, for PRs the owner has not asked to merge together                                                     | Per-PR label opt-out: replaced by the per-dependency setting                                             |
| No automatic reaction to red CI after a rebase; retry a rejected push once, then stop                                                       | Its module layout, which predates the current crates                                                     |

It did not cover early start, native stacks, delta review or the merge hold. A few guarded reads of the never-created table remain in the engine (`work-db/src/blocking.rs:1588-1668`, `work-db/src/conflict/conflict_res.rs:67-98`, `core/src/conflict_watch.rs:635-660`); removing them is tidying that no part of this design needs, so it is not in the breakdown.

### Order of work

Two tasks have no prerequisites and can start together: the link and its rules, and Cube's stacked mechanics. Six more need only the link: the wait-for-merge setting, the base guard, the poller, the early release, the review sources, and keeping stacked work behind other work. The rest build on those in the order the breakdown's dependencies give. The switch stays off throughout, so each task can merge when it is ready; nothing takes effect until a link exists, and no link is created while the switch is off. The one exception is the asynchronous merge route, which follows GitHub's stack field and so also applies to a PR that a person put in a stack.

The task that registers stacks lands before the task that merges through the asynchronous API: with the switch turned on by hand in between, a registered ancestor could not be merged by Boss. The last task, which turns the switch on, depends on the end-to-end scenarios, which depend on both, and on the task that keeps stacked work behind other work.

## Risks / open questions

The owner's decisions are at the top under [Open questions for the owner](#open-questions-for-the-owner). The remaining risks:

| Risk                                                                                 | Why it is open                                                                                                                                                                      | What limits it                                                                                                                                                                                                                           |
| ------------------------------------------------------------------------------------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| mono's Buildkite checks may not be reported as required on a mid-stack PR            | Only a ruleset check was probed; mono uses classic branch-protection checks                                                                                                         | Readiness reads the engine's own required-check state. Check 3 of the hand trial ([Kill switch](#kill-switch)) settles it before the default changes. If the checks are not reported, stacks stop at two PRs and nothing unsafe follows. |
| A worker pushes inside GitHub's four-second restack window                           | Not observed                                                                                                                                                                        | Compare-and-swap pushes, and `cube pr update` confirms the head GitHub holds after a push. At adoption the engine compares the own change with the one reviewed, so an unexpected difference is reviewed again instead of carried.       |
| GitHub changes stack behaviour                                                       | The feature has been generally available for three months                                                                                                                           | Every behaviour relied on is a numbered row and a fake-GitHub case, so a change has one place to update. A script that replays the probes against a sandbox would notice a change sooner; it is not in the breakdown.                    |
| The asynchronous merge fails in a way not seen                                       | Success, a moved head, a named merge method, a running check, a failure in the group and an unrelated PR in between were observed (the second and third in the earlier merge probe) | Unstack and the existing command (row 13).                                                                                                                                                                                               |
| A planned move of mono to the Trunk queue                                            | `tools/boss/docs/runbooks/mono-trunk-cutover.md`                                                                                                                                    | Trunk products are ineligible (Decision S5); the design would need revisiting, since GitHub's restack is tied to GitHub's merge.                                                                                                         |
| A clean restack that changes meaning                                                 | Inherent in any rebase                                                                                                                                                              | CI on the restacked head; the merge queue.                                                                                                                                                                                               |
| The owner merges an unregistered descendant on github.com into the ancestor's branch | GitHub allows it; there is no queue on that branch                                                                                                                                  | Not counted as landed (rule 2); existing attention. The window is the unregistered case only.                                                                                                                                            |
| A prerequisite link made by a running worker cannot use a stack                      | The dependent has already started on the default branch                                                                                                                             | Out of scope; restaging existing work onto an ancestor is the recovery machinery's job and could be a later project.                                                                                                                     |
| Wasted work outweighs the head start                                                 | Depends on how often ready PRs change                                                                                                                                               | The head start and the rework are recorded on every link and compared two weeks after the switch goes on; the switch turns it off.                                                                                                       |
| Three free workers may be too few or too many                                        | Live data could not be read                                                                                                                                                         | It is a constant that a later PR can change. Two measurements after two weeks settle it. Owner requests beyond the third still go ahead of all waiting stacked work.                                                                     |
| The stop for backed-up builds may come too late or too often                         | It is based on how long checks take, because the engine cannot read the build queue                                                                                                 | It is a constant beside the three free workers. The comparison after two weeks settles it. Stopping too often only pauses early starts.                                                                                                  |
| The limit on stacked jobs may be too low or too high                                 | The numbers come from one night's builds, and no concurrency group was run                                                                                                          | They are constants in the pipeline upload. Too low only delays stacked PRs; the agent waits that Buildkite records for ordinary jobs show whether it is too high.                                                                        |
| A deep stack is lost when a low PR is rejected                                       | Inherent in working ahead                                                                                                                                                           | Each PR is started only on a finished one; nothing above a rejected PR runs until the owner answers; the loss is counted on the links.                                                                                                   |
| Idle stretches use up the weekly agent quota                                         | Boss paces only the short quota window                                                                                                                                              | The switch turns early starts off. Pacing the weekly window would serve all work and is not part of this design.                                                                                                                         |
| GitHub splits a queued stack and closes a PR                                         | Reported by users with settings like mono's; not seen here, even with eight PRs                                                                                                     | Boss never sends more than fits in one group. A closed PR is replaced by the recovery in [Ancestor closed without merging](#ancestor-closed-without-merging).                                                                            |

## Proposed implementation task breakdown

Breakdown size: 20 entries (20 in-scope, 0 deferred) — Twenty in-scope entries, the same number as the first version of this breakdown. One entry was added, for keeping stacked work behind all other work, which includes the stop for backed-up builds and the return to normal CI priority when Merge is pressed, and the two small GitHub entries (the client calls and the registration that first uses them) became one. Working ahead at any depth, several dependents on one prerequisite, landing together and one restack at a time are changes inside entries that existed. The number is above ten because the change crosses six subsystems that each assume the default branch or an ordinary PR today (dependency gating, dispatch and CI priority, the PR base guard, Cube, the merge flow and review) and each entry is one capability sized for one PR. Nothing is deferred. The last entry's PR is merged only after the owner has landed one real stack in mono with the switch turned on by hand; that trial is a condition on the merge, not an entry.

### Stack link record with kill switch and eligibility rules

Foundation for "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge." A new focused crate, `tools/boss/engine/stacked-changes`, holds the stack link (one record per ancestor and descendant pair: both work items, PRs and branches, the sits-on commit, the state `planned`, `open`, `landing`, `landed` or `detached`, whether GitHub registered it, stale-since, the push hold and counters), the `stacked_dependent_work` kill switch, and the rules as pure functions: readiness, eligibility, when a link is stale and which restack in a stack may run next. Several links may name the same ancestor, and nothing limits how deep links chain. It adds the `stack_links` table, the per-dependency `requires_landing` setting and the non-gating `stacked` relation value. Nothing calls it yet, so behaviour is unchanged.

Task kind: project_task

Major deliverables:

1. `boss-engine-stacked-changes` crate: link type, state machine, and the readiness, eligibility, staleness and next-restack rules as pure functions with unit tests; no depth or breadth limit
2. `stack_links` table, `requires_landing` dependency column and `stacked` relation value in one migration, with work-db accessors
3. `stacked_dependent_work` KillSwitch, default off, declared in the new crate's `flags.rs`

Likely changed files:

- `tools/boss/engine/stacked-changes/BUILD.bazel`
- `tools/boss/engine/stacked-changes/Cargo.toml`
- `tools/boss/engine/stacked-changes/src/lib.rs`
- `tools/boss/engine/stacked-changes/src/flags.rs`
- `tools/boss/engine/stacked-changes/src/link.rs`
- `tools/boss/engine/stacked-changes/src/readiness.rs`
- `tools/boss/engine/stacked-changes/src/eligibility.rs`
- `Cargo.toml`
- `Cargo.lock`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `tools/boss/engine/work-db/src/work_dependencies.rs`
- `tools/boss/engine/work-db/BUILD.bazel`
- `tools/boss/engine/work-db/Cargo.toml`
- `tools/boss/engine/storage-values/src/`

Estimated size: ~18 files / ~1100 changed lines

Reasoning: Every other entry reads or writes the link, so it comes first and alone. Keeping the rules pure and in their own crate means the definition of "ready" is tested without a database and is not added to `engine/core` or `engine/app`.

Scope: in-scope

Effort: medium

Dependencies: none

### Cube: recorded stack parent for a change

Branch mechanics for "The dependent PR is a native GitHub stacked PR" and "Boss rebases it automatically afterwards". Cube records a stack parent on a change: the parent branch and the sits-on commit. `cube pr create` opens the PR on that branch, or on the default branch once the engine reports that the ancestor landed or was closed. `cube workspace local-rebase` and `cube workspace rebase` restack only the change's own commits (sits-on to head) onto the parent branch or the default branch, so a squash-merged ancestor's commits are dropped instead of replayed, and they adopt a head that GitHub rewrote. A change without a stack parent behaves exactly as today.

Task kind: project_task

Major deliverables:

1. `cube change create` records a stack parent; `cube pr create` takes the PR base from it
2. `local-rebase` and `workspace rebase` restack only the change's own commits and adopt a rewritten remote head
3. Push gate passes the recorded parent to checkleft as the base, so file-count and changed-line checks see only the change's own files

Likely changed files:

- `tools/cube/src/cli.rs`
- `tools/cube/src/app/change.rs`
- `tools/cube/src/app/pr.rs`
- `tools/cube/src/app/workspace_local_rebase.rs`
- `tools/cube/src/app/workspace_ops.rs`
- `tools/cube/src/app/jj.rs`
- `tools/cube/src/app/checkleft_gate.rs`
- `tools/cube/src/app/fix_history.rs`
- `tools/cube/src/app/tests/pr_tests.rs`
- `tools/cube/src/app/tests/`

Estimated size: ~16 files / ~1400 changed lines

Reasoning: Cube owns workspaces and branch mechanics, so the base of a PR and the shape of a rebase are decided there from recorded data and never by a worker. It has no engine prerequisite: the engine field it reads is optional and absent means "not stacked".

Scope: in-scope

Effort: large

Dependencies: none

### Accept a recorded ancestor branch as a pull request base

Needed for "The dependent PR is a native GitHub stacked PR": today a PR may be bound or completed only when its base is the default branch (mono#3656). One shared verdict replaces the scattered checks: the base is acceptable when it is the default branch, or when it is the ancestor branch of this work item's own open link. Binding moves the link from `planned` to `open`. A non-default base that no link records is refused exactly as before.

Task kind: project_task

Major deliverables:

1. One base verdict used by every binding and completion path
2. Binding, done declaration, recheck, repair sweep and abandoned-branch sweep use it; binding opens the link
3. The tests that pin the default-branch-only rule keep their refusal case and gain a recorded-link case

Likely changed files:

- `tools/boss/github/src/pr_base.rs`
- `tools/boss/engine/work-db/src/pr_state.rs`
- `tools/boss/engine/work-db/src/published_pr.rs`
- `tools/boss/engine/completion/src/pr_binding_guard.rs`
- `tools/boss/engine/completion/src/pr_transition.rs`
- `tools/boss/engine/completion/src/run_done_declaration.rs`
- `tools/boss/engine/completion/src/pending_finalize.rs`
- `tools/boss/engine/completion/src/recheck.rs`
- `tools/boss/engine/completion/src/tests/`
- `tools/boss/engine/app/src/app/proposals.rs`
- `tools/boss/engine/app/src/app/work_items.rs`
- `tools/boss/engine/core/src/pr_binding_repair_sweep.rs`
- `tools/boss/engine/core/src/abandoned_branch_pr_sweep.rs`

Estimated size: ~22 files / ~1000 changed lines

Reasoning: The protection for unplanned stacks must survive, so the exception is keyed on a link the engine itself recorded and on nothing a worker can supply. Doing all binding paths in one PR avoids a window where some accept the base and others refuse it.

Scope: in-scope

Effort: medium

Dependencies: Stack link record with kill switch and eligibility rules

### Merge poller follows stacked pull requests and counts only landings on the default branch

Needed for "it cannot merge until the ancestor has merged". Today the poller stops at a PR whose base is not the default branch. For a PR with an open link it keeps going, reads GitHub's stack fields in the probe it already sends (no extra cost observed), and keeps the link current with the design's upkeep rule whenever the head of the PR or of its base branch changes: the sits-on commit advances when the descendant has been moved onto newer commits of its ancestor, so those commits never count as the descendant's change, and it is kept, with the link marked stale, while the base has been rewritten and the descendant has not moved. A merge counts as landed only when the merge commit is on the default branch, so a merge into an ancestor's branch never completes a task or closes a link.

Task kind: project_task

Major deliverables:

1. The poller follows a linked PR past the base check and reads the stack fields in the existing probe
2. Landed means on the default branch, for task completion and for the link
3. Sits-on upkeep and stale detection on each observed head or base change: the recorded commit advances when the descendant is restacked onto commits appended to its ancestor, and is kept while the link is stale; one to three compare calls per change

Likely changed files:

- `tools/boss/engine/merge-poller/src/probe.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/merge-poller/src/sweep/terminal.rs`
- `tools/boss/engine/merge-poller/src/merged_transition.rs`
- `tools/boss/engine/merge-poller/src/tests/sweep_tests.rs`
- `tools/boss/engine/merge-poller-fixture-recipes/src/`
- `tools/boss/github-graphql-schema/`
- `tools/boss/engine/stacked-changes/src/upkeep.rs`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `tools/boss/engine/core/src/merge_when_ready.rs`

Estimated size: ~18 files / ~1200 changed lines

Reasoning: The poller is the engine's only view of GitHub, so the hold, the restack and the review sources all depend on it seeing a stacked PR. Keeping "landed" tied to the default branch is what stops the failure that led to mono#3656 from returning.

Scope: in-scope

Effort: large

Dependencies: Stack link record with kill switch and eligibility rules

### Wait-for-merge setting on a dependency: plan edges and the dependency command

Keeps the held half of "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge." in the hands of the planner and the owner. A dependent that needs its prerequisite installed, deployed or applied to live data, not just written, must still wait for the merge, and that cannot be inferred. The `requires_landing` setting on a dependency (the column comes with the link record) gets its two entry points here. A project plan's edge may carry it as an optional field, which is validated with the plan, stored with it, shown in the rendered breakdown and copied to the dependency when the plan's tasks are created. `boss task depend add --wait-for-merge`, with its chore and project forms, sets it by hand, and dependency listings show it. The planning instructions say when to set it. A prerequisite created from a worker's question needs no setting, because its dependent has already started. With the switch off the setting is stored and has no effect.

Task kind: project_task

Major deliverables:

1. Optional wait-for-merge field on a plan edge: schema, validation, storage, the rendered breakdown, and the dependency created from it
2. `boss task depend add --wait-for-merge` and its chore and project forms, shown in dependency listings
3. Planning instructions that say when to set it: the prerequisite must be installed, deployed or applied to live data

Likely changed files:

- `tools/boss/protocol/src/planner.rs`
- `tools/boss/engine/planner-validation/src/project_plan.rs`
- `tools/boss/engine/work-db/src/project_plans.rs`
- `tools/boss/engine/core/src/materializer.rs`
- `tools/boss/engine/core/src/populator/stored_plan.rs`
- `tools/boss/engine/work-db/src/dep_helpers.rs`
- `tools/boss/engine/work-db/src/work_dependencies.rs`
- `tools/boss/cli/src/commands.rs`
- `tools/boss/cli/src/work_cmds.rs`
- `tools/boss/cli/src/project_deps.rs`
- `tools/boss/cli/src/dependency_filter_args.rs`
- `tools/boss/cli/tests/project_plan_render.rs`
- `tools/boss/protocol/src/types/`
- `tools/boss/engine/coordinator-prompt/src/`
- `tools/boss/engine/execution-runner/src/runner/prompt/design.rs`

Estimated size: ~20 files / ~900 changed lines

Reasoning: A setting needs a way to be set, and the early-release entry is already large, so the setting's entry points are one PR of their own. It needs only the column that comes with the link record. The switch must not go on before it lands, because it is the only way to keep a task that needs a deployed prerequisite from starting early.

Scope: in-scope

Effort: medium

Dependencies: Stack link record with kill switch and eligibility rules

### Release a dependent when its prerequisite is ready

Delivers "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge." Where dependents are already re-examined, the engine applies the readiness and eligibility rules and, with the switch on, in one transaction creates the link, changes the dependency's relation from `blocks` to the non-gating `stacked`, and runs the existing unblock. Every dependent of a ready prerequisite is released, at any depth; releasing takes no worker, and a released run waits while any PR below it is not ready. Because every gate filters on `blocks`, no other gate changes. A dependent that needs external input stays held: work driven by a person, an unanswered question, a design or investigation prerequisite, and any dependency marked as needing the merge.

Task kind: project_task

Major deliverables:

1. The link, the relation change and the unblock in one transaction, for every eligible dependent, only with the switch on
2. Safety around the new relation: cycle detection reads it, re-adding the same dependency is a no-op, and it reverts when the link closes
3. Held cases: work driven by a person, an unanswered question, a design or investigation prerequisite, and a dependency marked as needing the merge

Likely changed files:

- `tools/boss/engine/work-db/src/dep_helpers.rs`
- `tools/boss/engine/work-db/src/work_dependencies.rs`
- `tools/boss/engine/work-db/src/work_dependencies/cycle.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/work-db/src/queued_wait.rs`
- `tools/boss/engine/work-db/src/blocking.rs`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `tools/boss/engine/stacked-changes/src/release.rs`

Estimated size: ~18 files / ~1000 changed lines

Reasoning: About fifty files restate the rule "a dependency gates until its prerequisite is done". Recording the decision as a relation change leaves all of them untouched and makes the release visible, reversible and auditable in one row.

Scope: in-scope

Effort: large

Dependencies: Stack link record with kill switch and eligibility rules

### Keep stacked work behind all other work in dispatch and CI

Delivers the repo owner's requirement of 2027-01-02: "if I'm asking for things interactively, it's bad if I'm starved because the engine is chocked up doing stacked work", together with "Why not work ahead during those times?". Order: a new lowest dispatch class holds an early-started dependent's first run and the repairs the engine makes to it until its ancestor lands; nothing in that class starts while any PR below is not ready, which covers review, CI and conflict repairs as well as first runs; a revision the owner asks for, critical work and work started by hand keep their rank. Free workers: a run in that class starts only while more than three workers are free, under the overall limit and under the limit for its agent, and its AI reviews take only spare review slots. Backed-up builds: a remote action that has waited 240 seconds goes ahead of all newer work whatever its priority, so priority alone does not protect other work; nothing in that class starts while two or more open PRs in its repository have had a required build check unfinished for more than 45 minutes, counted from GitHub's timestamps. The poller's short probe leaves checks out for parked, dormant and review-held PRs and for products not selected in the app, so while a run in that class waits, the checks of the repository's other open PRs are read too, dormant ones aside, at most once every five minutes and only with the switch on. CI: a build for a PR whose ancestor has not landed, and the worker building it, send remote actions at priority -1, and the build's Buildkite jobs get priority -1 on the main queue and on the Mac queue. Priority never interrupts a running job, so at most five stacked `bazel-build-test` jobs and seven stacked Mac app builds also run at once, through Buildkite concurrency groups. Both CI priorities return to normal, and the limit is left off, when the ancestor lands or the owner presses Merge on that PR, read from the `merge-requested` label that CI steps already check when they start (mono#5970). A branch's first build, which has no PR yet, is recognised by one of its commits being the head of another `boss/` branch. Everything is worked out from the link or the PR's base, so it ends when the ancestor lands.

Task kind: project_task

Major deliverables:

1. A lowest dispatch class for stacked work, used by the queue order, by admission and when ready work gives up its place, with the exceptions for the owner's own requests; nothing in it starts, repairs included, while any PR below is not ready
2. Two limits on starting stacked work, each a constant in the stacked-changes crate with its own wait reason: three workers kept free under the overall and the per-agent limit, with stacked PR reviews on spare slots only; and no start while two or more open PRs have had a required build check unfinished for more than 45 minutes, timed from GitHub's timestamp for the check, with a log line when this stop goes on and off
3. Check reads for that stop: while a stacked run waits to start, the merge poller reads the checks of the repository's open PRs that it would otherwise probe without them, dormant ones aside, at most once every five minutes, and no stacked run starts on an older read; a check keeps the earliest time read for it on the current head
4. Remote execution priority -1 and Buildkite job priority -1 for stacked builds on the main and the Mac queue, and a Buildkite concurrency limit of five stacked `bazel-build-test` jobs and seven stacked Mac app builds, all until the ancestor lands or the PR carries `merge-requested`, including a branch's first build and the separate Mac upload, with a new row in the priority table of `.buildkite/README.md` and shell tests for each case, among them stacked builds uploaded first and an ordinary build uploaded while they run

Likely changed files:

- `tools/boss/engine/work-db/src/dispatch/dispatch_class.rs`
- `tools/boss/engine/work-db/src/dispatch/dispatch_admission.rs`
- `tools/boss/engine/work-db/src/driver/driver_dispatch.rs`
- `tools/boss/engine/work-db/src/review/review_batch_solo.rs`
- `tools/boss/engine/dispatch/src/coordinator/scheduler.rs`
- `tools/boss/engine/storage-values/src/dispatch_wait.rs`
- `tools/boss/engine/stacked-changes/src/priority.rs`
- `tools/boss/engine/worker-bin/src/agent_bazelrc.rs`
- `tools/boss/engine/core/src/spawn_flow.rs`
- `.buildkite/steps/remote-execution.sh`
- `.buildkite/steps/tests/remote_execution_test.sh`
- `.buildkite/steps/nativelink_pipeline.py`
- `.buildkite/hooks/post-checkout`
- `.buildkite/steps/mac-app-build-decide.sh`
- `.buildkite/README.md`
- `tools/boss/engine/stacked-changes/src/build_backlog.rs`
- `tools/boss/engine/merge-poller/src/ci_stall.rs`
- `tools/boss/engine/merge-poller/src/walk_order.rs`
- `.buildkite/steps/tests/nativelink_pipeline_test.py`
- `tools/boss/engine/merge-poller/src/probe_tier.rs`
- `tools/boss/engine/merge-poller/src/probe_ci.rs`
- `tools/boss/engine/merge-poller/src/pass.rs`
- `tools/boss/engine/merge-poller/src/host.rs`
- `tools/boss/engine/core/src/merge_poller_adapters.rs`
- `tools/boss/engine/observation-contracts/src/ci_observations.rs`
- `tools/boss/engine/core/src/conflict_ladder_tests.rs`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `.buildkite/steps/tests/mac_app_build_decide_test.sh`

Estimated size: ~32 files / ~1450 changed lines

Reasoning: Running workers are never stopped, so ranking last is not enough: a full set of long stacked runs would still leave the next request waiting. The parts share one rule, "is this stacked work", and only together keep the promise, so they are one entry. Each is one more rule in an existing order, capacity check or probe, not a new scheduler or setting.

Scope: in-scope

Effort: large

Dependencies: Stack link record with kill switch and eligibility rules

### Run stacked work on the ancestor's head with stacked-run worker instructions

Completes "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge." for the run itself. For a work item with a planned link, dispatch positions the workspace on the ancestor's current head, records that head as the sits-on commit and creates the Cube change with its stack parent; if the ancestor has landed in the meantime the link closes and the run is an ordinary one. That run's prompt replaces the "stacked changes are not supported" text with instructions to build on the ancestor's PR; every other run keeps the prohibition. The same wording change covers the worker rules, the question and turn-end text, the rebase instructions, the `boss propose` help and the file-count protocol doc, which all say today that a PR's base is the default branch; they name the PR's recorded base instead and say that only the engine starts a stack. `boss pr status --json` reports the link so Cube can ask whether the link is still open.

Task kind: project_task

Major deliverables:

1. Dispatch positions a stacked run on the ancestor's head and records the sits-on commit and stack parent
2. Stacked-run wording for that run only, in the prompt, worker rules, question, turn-end and rebase text, the `boss propose` help and the file-count protocol doc, with goldens and prompt tests updated in the same change
3. `boss pr status --json` carries the link: ancestor branch and whether it has landed or closed

Likely changed files:

- `tools/boss/engine/dispatch/src/coordinator/execution.rs`
- `tools/boss/engine/worker-settings/src/prompt_fragments.rs`
- `tools/boss/engine/worker-settings/src/worker_rules_sections.rs`
- `tools/boss/engine/worker-settings/src/operator_question.rs`
- `tools/boss/engine/worker-settings/src/turn_end_wording.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/revision_rebase.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/run_done.rs`
- `tools/boss/engine/work-db/src/queue_ci_evidence.rs`
- `tools/boss/cli/src/propose.rs`
- `tools/boss/docs/change-file-count-protocol.md`
- `tools/boss/engine/core/src/conformance/goldens/`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests/slim_worker_brief.rs`
- `tools/boss/engine/execution-runner/src/runner/prompt/compose_prompt_tests/prepush_rebase.rs`
- `tools/boss/engine/core/src/cube_client.rs`
- `tools/boss/cli/src/pr.rs`
- `tools/boss/protocol/src/types/`
- `tools/boss/engine/stacked-changes/src/dispatch.rs`

Estimated size: ~28 files / ~1200 changed lines

Reasoning: The worker must never choose a base: the engine positions the workspace and Cube opens the PR from recorded data. It needs the release (a link to act on), the base guard (so the PR can bind) and Cube's stack parent.

Scope: in-scope

Effort: medium

Dependencies: Accept a recorded ancestor branch as a pull request base, Cube: recorded stack parent for a change, Release a dependent when its prerequisite is ready

### Register the GitHub stack when the descendant's pull request binds

Delivers "The dependent PR is a native GitHub stacked PR". Adds the client calls in `tools/boss/github`, through the existing `gh` runner and retry seams: create a stack, add a PR to one, unstack and read one; request an asynchronous merge and read its result; change a PR's base branch. Refusals seen in the sandbox are typed errors. When a descendant's PR is bound, the engine creates a GitHub stack from the ancestor and descendant, or adds the descendant to the ancestor's stack. The link stays open and unregistered when the ancestor already has a registered descendant, or when GitHub refuses; after a refusal the engine retries on the poller's existing pass, at most once per pass and five times per link. Workers must not call these endpoints, so the worker-session GitHub guard refuses them.

Task kind: project_task

Major deliverables:

1. GitHub client calls for stacks, asynchronous merge and base changes, with typed refusals; the worker-session GitHub guard refuses the same writes from workers
2. Register on binding; a second dependent of the same ancestor, or a refusal, leaves the link open and unregistered
3. Bounded retry on the poller's pass, and registration of a deeper pair after a landing

Likely changed files:

- `tools/boss/github/src/stacks.rs`
- `tools/boss/github/src/merge_async.rs`
- `tools/boss/github/src/pr_base.rs`
- `tools/boss/github/src/lib.rs`
- `tools/boss/github/BUILD.bazel`
- `tools/boss/github/src/gh_runner.rs`
- `tools/boss/github/src/test_fixtures/`
- `tools/boss/engine/stacked-changes/src/register.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `tools/boss/engine/core/src/`
- `tools/boss/engine/driver/src/github_repo_admin_guard.py`
- `tools/boss/engine/driver/src/`
- `tools/boss/engine/app-test-fakes/src/`

Estimated size: ~18 files / ~1400 changed lines

Reasoning: Chained bases alone do not make a stack on GitHub (observed), so registration is its own step, after binding, with its own refusals and retry budget. The client calls are small and this is their first caller, so they are in the same PR; later entries reuse them. Using the existing runner keeps rate accounting and retries in one place.

Scope: in-scope

Effort: medium

Dependencies: Accept a recorded ancestor branch as a pull request base, Merge poller follows stacked pull requests and counts only landings on the default branch

### Hold a descendant's merge until its ancestor lands

Delivers "it cannot merge until the ancestor has merged". A PR with an open link, or with a detached link whose question to the owner is unanswered, is never sent to merge by Boss, whatever its checks and reviews say, and the merge popover names the ancestor PR as what it is waiting for. A Merge request made early is remembered together with the sits-on commit at that moment and carried out after the ancestor lands, provided the descendant's own change is still the approved one: the merge flow's existing comparison of the approved change with the head to be merged reads its "before" side against that commit for a linked PR. The remembered request ends, with the reason shown, if the ancestor closes unmerged or a worker had to restack the descendant. If the owner prefers, the same gate shows Merge as unavailable with the reason instead. The protocol gains a stack summary on a task, in both directions (what it is stacked on, and what is stacked on it), and one popover stage for the app to display.

Task kind: project_task

Major deliverables:

1. Merge gate for linked PRs, with the ancestor as the named blocker, and for a detached PR until the owner has answered
2. An early Merge request is remembered with the sits-on commit at that moment and carried out after the ancestor lands only if the approved-change comparison, read against that commit, finds the descendant's own change unchanged; it ends if the ancestor closes unmerged or a worker had to restack
3. Protocol: stack summary on a task in both directions (what it is stacked on, what is stacked on it) and a waiting-for-ancestor popover stage

Likely changed files:

- `tools/boss/engine/core/src/merge_when_ready.rs`
- `tools/boss/engine/core/src/merge_orchestration.rs`
- `tools/boss/engine/core/src/merge_intent.rs`
- `tools/boss/engine/work-db/src/merge/merge_popover.rs`
- `tools/boss/engine/merge-request/src/`
- `tools/boss/engine/merge-intent-review/src/source.rs`
- `tools/boss/engine/merge-intent-review/src/source/main_snapshot.rs`
- `tools/boss/engine/stacked-changes/src/merge_hold.rs`
- `tools/boss/protocol/src/types/`
- `tools/boss/protocol-client-convert/src/`
- `tools/boss/docs/merge-intent.md`

Estimated size: ~24 files / ~1300 changed lines

Reasoning: Asked to merge a registered descendant, GitHub lands everything below it as well, approved or not, and an unregistered link has no protection at all, so the engine holds the merge itself in every case. It reuses the existing merge-request model with one more thing to wait for. The entry that merges stacked PRs later adds the one exception, landing together.

Scope: in-scope

Effort: large

Dependencies: Merge poller follows stacked pull requests and counts only landings on the default branch

### Merge pull requests in a stack and land approved ones together

Required by "The dependent PR is a native GitHub stacked PR": GitHub refuses the older merge calls for any PR in a stack (observed), including the ancestor. An executor behind the existing direct-merge seam uses the asynchronous merge call whenever the probe says the PR is in a stack and reads its result on the poller's pass. If that call fails in a way not seen in the probes for the lowest open PR, based on the default branch, the engine unstacks and uses the existing command; a descendant never takes that path. When the owner has asked to merge several PRs of a stack, the engine sends one request for each, from the bottom up, so they land as one merge-queue group without repeated CI. A descendant is sent only when every PR below it has landed or is queued on its own request, the PR directly below it is the last queue entry, the group still fits the queue's own maximum, and no PR of the stack in the queue has already passed. The queue is read again right after each call and on the next pass, also after a restart, and an ancestor that GitHub queued without the owner's request is taken out again. Otherwise the descendant waits for the landing. The popover stage says which of the two applies.

Task kind: project_task

Major deliverables:

1. Asynchronous-merge executor chosen from the probe's stack field, with the fallback for the lowest open PR only: unstack, then the existing merge command
2. Landing together: bottom-up requests under the five conditions, with the group maximum read from the queue's settings, a state the app shows as "Will merge with #A", and never for an ancestor the owner has not asked to merge
3. Queue failures in a group: only the lowest failed PR counts as failed, and requests above it stand; the pre-merge freshness update skips an ancestor that can land with the PR above it

Likely changed files:

- `tools/boss/engine/core/src/merge_orchestration.rs`
- `tools/boss/engine/core/src/merge_when_ready.rs`
- `tools/boss/engine/stacked-changes/src/merge_executor.rs`
- `tools/boss/engine/merge-poller/src/queue_capability.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/app-test-fakes/src/`
- `tools/boss/engine/stacked-changes/src/landing_group.rs`
- `tools/boss/engine/core/src/merge_disarm.rs`
- `tools/boss/engine/core/src/merge_freshness_wiring.rs`
- `tools/boss/engine/work-db/src/queue_ci_success.rs`
- `tools/boss/engine/merge-poller/src/queue_ci_contract.rs`
- `tools/boss/engine/merge-poller/src/ci_main_red.rs`

Estimated size: ~17 files / ~1250 changed lines

Reasoning: Without this, registering a stack would leave Boss unable to merge the ancestor. Keying on what GitHub reports, not on the link, also covers a PR that a person put in a stack. Landing together uses the same call and the same read of the queue, and removes the CI cost that grows with the square of the depth.

Scope: in-scope

Effort: medium

Dependencies: Hold a descendant's merge until its ancestor lands, Register the GitHub stack when the descendant's pull request binds

### Adopt GitHub's restack after an ancestor lands

First half of "Boss rebases it automatically afterwards". When an ancestor lands, GitHub retargets a registered descendant to the default branch and force-pushes it without the ancestor's commits within seconds (observed). The engine puts the link in `landing`, holds other pushes to it and to every registered PR further up, which GitHub force-pushes as well, looks for the new base and head with a targeted probe, then records the new sits-on commit, closes the link as landed and restores the dependency relation. The descendant's workspace is synced to the rewritten head so a later run does not push the old history back. Adoption makes no decision about reviews: the adopted head is then handled like any newly observed head.

Task kind: project_task

Major deliverables:

1. `landing` state for the direct descendant, a push hold on every registered PR above the landing, and a targeted probe after the ancestor lands
2. Adopt the new head and base, close the link as landed and restore the dependency relation
3. Sync the descendant's workspace to the rewritten head through Cube

Likely changed files:

- `tools/boss/engine/stacked-changes/src/landing.rs`
- `tools/boss/engine/merge-poller/src/sweep.rs`
- `tools/boss/engine/merge-poller/src/merged_transition.rs`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `tools/boss/engine/work-db/src/engine_rebase_hold.rs`
- `tools/boss/engine/core/src/cube_client.rs`
- `tools/boss/engine/core/src/`

Estimated size: ~16 files / ~1100 changed lines

Reasoning: One owner per operation: where GitHub does the rebase, Boss waits for it and adopts the result instead of racing it with a push of its own.

Scope: in-scope

Effort: large

Dependencies: Cube: recorded stack parent for a change, Merge poller follows stacked pull requests and counts only landings on the default branch

### Restack a descendant when GitHub does not

Second half of "Boss rebases it automatically afterwards". GitHub was observed to retarget without rebasing when the descendant does not apply cleanly and for an unregistered pair, and not to restack a descendant whose ancestor's history was rewritten while both were open. In those cases, at landing or as soon as the ancestor is ready again, the engine restacks through Cube in an engine-leased workspace, moving only the descendant's own commits. A worker is started only when that leaves a real conflict, with the conflict loaded, through the existing conflict ladder. No restack runs while a worker is live on the descendant. After a change low in a stack, PRs are restacked from the bottom up, one at a time, each only when the one below it is ready again, so one change never starts many repairs at once.

Task kind: project_task

Major deliverables:

1. Mechanical restack through Cube for the cases GitHub leaves alone, at landing and before it when the ancestor is ready again, one PR at a time from the bottom up
2. One writer per branch: compare-and-swap pushes, the engine hold, no restack under a live run, and the pre-merge freshness update leaves a linked PR alone
3. A conflict worker only for a real conflict, through the existing ladder, with the PR's recorded base wherever conflict handling names the default branch today

Likely changed files:

- `tools/boss/engine/stacked-changes/src/restack.rs`
- `tools/boss/engine/core/src/conflict_ladder.rs`
- `tools/boss/engine/core/src/conflict_watch.rs`
- `tools/boss/engine/core/src/cube_client.rs`
- `tools/boss/engine/conflict-diagnosis/src/current_base.rs`
- `tools/boss/engine/work-db/src/engine_rebase_hold.rs`
- `tools/boss/engine/work-db/src/conflict/conflict_res.rs`
- `tools/boss/engine/core/src/merge_freshness_wiring.rs`
- `tools/boss/engine/app/src/app/review_ci_rebase.rs`
- `tools/boss/engine/work-db/src/merge/merge_conflict_handoff.rs`
- `tools/boss/engine/work-db/src/blocking.rs`

Estimated size: ~23 files / ~1490 changed lines

Reasoning: The requirement is a rebase without the owner, and GitHub covers only the clean registered case. This entry is what makes the feature safe when GitHub's automation stops short; it builds on the adoption entry's landing state and head checks.

Scope: in-scope

Effort: large

Dependencies: Adopt GitHub's restack after an ancestor lands

### Show only a descendant's own change in Boss review surfaces

Delivers "Boss's AI review, review guide and diff view show only its change relative to its ancestor". For a linked PR, "base" in Boss means the link's sits-on commit: the AI review compares sits-on with head instead of taking GitHub's PR diff, the review guide's source packet is pinned to it, and the diff view uses it and carries the base branch and ancestor PR. All three stay correct while GitHub's own page is stale, and a push to the ancestor no longer produces a new guide for an unchanged descendant. For an ordinary PR nothing changes.

Task kind: project_task

Major deliverables:

1. AI review of a linked PR compares the sits-on commit with the head and names the ancestor PR in its prompt
2. Review guide source packet pinned to the sits-on commit
3. Diff view based on the sits-on commit, carrying the base branch and ancestor PR

Likely changed files:

- `tools/boss/engine/execution-runner/src/runner/worker_spawn.rs`
- `tools/boss/engine/pr-review/src/render.rs`
- `tools/boss/engine/pr-review-sources/src/lib.rs`
- `tools/boss/engine/pr-diff/src/`
- `tools/boss/protocol/src/types/pr_diff.rs`
- `tools/boss/protocol-client-convert/src/`
- `tools/boss/engine/stacked-changes/src/delta.rs`

Estimated size: ~16 files / ~900 changed lines

Reasoning: One definition of base, used in the three places that fetch a PR's change, is smaller and safer than teaching each surface about stacks separately. It needs only the link.

Scope: in-scope

Effort: medium

Dependencies: Stack link record with kill switch and eligibility rules

### Carry reviews and guides across a restack

Completes "Boss's AI review, review guide and diff view show only its change relative to its ancestor" and "Boss rebases it automatically afterwards" without repeated reviews. A restack changes the head, which today means a new review and guide. A digest of the PR's own added and removed lines, using the comparison the merge flow already applies to repaired heads, is stored with each review verdict and guide. After a restack with an equal digest both are re-keyed to the new head without a review run and without using a review cycle; a different digest runs the normal delta re-review. This entry makes that decision, where the engine already decides what a newly observed head needs, so it covers a restack by GitHub, by the engine or by a worker alike. The new side of the comparison uses the sits-on commit that the poller's upkeep recorded for the new head.

Task kind: project_task

Major deliverables:

1. Own-change digest stored with each review verdict and guide, with the sits-on commit used
2. The carry-or-review decision for every newly observed head of a linked PR: verdict and guide carried to the new head when the digest is equal
3. Normal delta re-review when it differs

Likely changed files:

- `tools/boss/engine/work-db/src/review/review_badge.rs`
- `tools/boss/engine/work-db/src/schema_migration_registry.rs`
- `tools/boss/engine/completion/src/lib.rs`
- `tools/boss/engine/completion/src/finalize_passes.rs`
- `tools/boss/engine/completion/src/review_skip.rs`
- `tools/boss/engine/completion/src/observed_head_review.rs`
- `tools/boss/engine/pr-review-sources/src/lib.rs`
- `tools/boss/engine/merge-intent-review/src/rename.rs`
- `tools/boss/engine/merge-intent-review/src/patch.rs`

Estimated size: ~18 files / ~1100 changed lines

Reasoning: Without it every landing re-reviews every descendant, which is the main avoidable cost of stacking. It needs the review-surfaces entry for the definition of a linked PR's base and the poller entry for the sits-on commit of the new head; it does not need the adoption or restack entries, which only produce new heads. It can be deferred for a smaller first version at that price.

Scope: in-scope

Effort: medium

Dependencies: Merge poller follows stacked pull requests and counts only landings on the default branch, Show only a descendant's own change in Boss review surfaces

### Handle an ancestor closed without merging

Keeps "The dependent PR is a native GitHub stacked PR" safe when the ancestor will never merge. GitHub was observed to close a stacked descendant for good when its ancestor's branch is deleted, and to refuse a base change while stacked. So when an ancestor PR closes unmerged the engine unstacks, retargets every PR directly above it to the default branch before any branch deletion, registers the remaining parts of the stack again, marks those links detached, holds those PRs and asks the owner for each: rework without the ancestor, include the ancestor's change, or close it. A dependent with no PR yet becomes ordinary work, or is held the same way if its worker is already running. A descendant whose own PR closes unmerged has its link closed without a question. PRs further up stay open with no runs until the answer. When the prerequisite is still live, an answer that keeps the descendant's PR removes the dependency.

Task kind: project_task

Major deliverables:

1. Unstack, retarget every direct descendant, register the rest again and detach, in the safe order, when an ancestor closes unmerged
2. Hold each direct descendant, runs and merging both, and ask the owner, with three outcomes; nothing further up runs until then
3. Links that end without a question: a dependent that has not started, and a descendant whose own PR closes or whose task is archived; and a replacement PR on the default branch when GitHub closed a descendant anyway

Likely changed files:

- `tools/boss/engine/stacked-changes/src/ancestor_closed.rs`
- `tools/boss/engine/merge-poller/src/sweep/terminal.rs`
- `tools/boss/engine/core/src/abandoned_branch_pr_sweep.rs`
- `tools/boss/engine/work-db/src/pr_flow.rs`
- `tools/boss/engine/storage-values/src/`
- `tools/boss/engine/work-db/src/stack_links.rs`
- `tools/boss/engine/core/src/`

Estimated size: ~20 files / ~1400 changed lines

Reasoning: Finished work on a descendant must not be lost to an automatic close, and a change the owner just rejected must not land by being folded in automatically, so this is a held question with a safe default state.

Scope: in-scope

Effort: large

Dependencies: Hold a descendant's merge until its ancestor lands, Register the GitHub stack when the descendant's pull request binds

### Show the stack in the app

Displays "Boss's AI review, review guide and diff view show only its change relative to its ancestor" and "it cannot merge until the ancestor has merged". The app shows engine state and decides nothing: a "Stacked on #A" line on the board card and detail, the ancestor as the blocker in the merge control and popover ("Waiting for #A to merge", and "Will merge after #A lands" or "Will merge with #A" once requested), "Changes relative to #A" in the diff view header, "stacked on" in the dependencies list, "#D and #E are stacked on this" in the ancestor's merge popover so the owner sees what a merge unblocks, and the same summary in the iOS detail sheet. Before and after images come from the component-capture tool and are attached to the run, not committed.

Task kind: project_task

Major deliverables:

1. macOS: stack line on card and detail, ancestor as merge blocker, every PR stacked on this one in the ancestor's merge popover, stacked entry in the dependencies list
2. Diff view header relative to the ancestor, with the stale note; the summary in the iOS detail sheet
3. Before and after component captures of the card, merge popover and diff header

Likely changed files:

- `tools/boss/app-macos/Sources/Models.swift`
- `tools/boss/app-macos/Sources/`
- `tools/boss/app-macos/Tests/`
- `tools/boss/app-ios/`

Estimated size: ~22 files / ~1100 changed lines

Reasoning: The owner has to see what a descendant is waiting for and why Merge is not offered; the display is small and on existing surfaces, so it is one PR after the protocol fields exist.

Scope: in-scope

Effort: medium

Dependencies: Merge pull requests in a stack and land approved ones together, Show only a descendant's own change in Boss review surfaces

### Stack test fixture: a stateful fake GitHub with real jj

Test support for "The dependent PR is a native GitHub stacked PR" and "Boss rebases it automatically afterwards". A test-only library: a fake GitHub behind the existing runner and probe seams that reproduces each behaviour observed in the sandbox (stack creation and its refusals, legacy merge refusal, asynchronous merge, retarget and force-push on landing, retarget without rebase, closing on base deletion, unstack, landing as a group, a failure inside a group, queueing the ancestors of a requested PR, falling out behind an unrelated PR), driving real jj repositories with a bare origin. Each behaviour cites the observation it models.

Task kind: project_task

Major deliverables:

1. Stateful fake GitHub that models stacks as observed
2. Harness joining it to real jj repositories and an isolated engine state

Likely changed files:

- `tools/boss/engine/stack-test-fixtures/BUILD.bazel`
- `tools/boss/engine/stack-test-fixtures/Cargo.toml`
- `tools/boss/engine/stack-test-fixtures/src/lib.rs`
- `tools/boss/engine/stack-test-fixtures/src/fake_github.rs`
- `tools/boss/engine/stack-test-fixtures/src/repos.rs`
- `Cargo.toml`
- `Cargo.lock`

Estimated size: ~14 files / ~1450 changed lines

Reasoning: No harness today combines a real repository, PR bases, squash merges and the poller, and the scenarios are too large to carry their own. A shared `testonly` library keeps the fake in one place.

Scope: in-scope

Effort: large

Dependencies: Register the GitHub stack when the descendant's pull request binds

### End-to-end stack scenarios

Proves the whole goal together: "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge." through "Boss rebases it automatically afterwards". In its own test crate, on the fixture: normal landing; ancestor revised (an appended commit the descendant does not pick up, an appended commit the descendant is then restacked onto with the ancestor's new commit left out of its review, guide and diff, a content-preserving rewrite, and a changed-content rewrite); ancestor closed; conflict on rebase; a six-deep stack, including a change low down that restacks the PRs above one at a time; several approved PRs landing together, and never an unapproved one; several dependents on one prerequisite; and a request from the owner that starts at once while stacked runs hold every worker they may use, including while builds are backed up and no further stacked run may start. Also the switch turned off with a link open, an unregistered link, a stack nobody recorded still refused, and a worker pushing during a landing.

Task kind: project_task

Major deliverables:

1. The eight required scenarios: normal landing, ancestor revised, ancestor closed, conflict on rebase, six-deep stack, landing together, several dependents on one prerequisite, the owner asks for something while stacked work runs
2. Switch-off with a stack in flight, unregistered link, unrecorded stack refused, push during a landing

Likely changed files:

- `tools/boss/engine/stack-scenarios/BUILD.bazel`
- `tools/boss/engine/stack-scenarios/Cargo.toml`
- `tools/boss/engine/stack-scenarios/tests/`
- `Cargo.toml`
- `Cargo.lock`

Estimated size: ~14 files / ~1490 changed lines

Reasoning: The safety of a stack comes from the parts working together, and the switch must not go on before that is shown. This is the gate for the last entry, and only for it.

Scope: in-scope

Effort: large

Dependencies: Carry reviews and guides across a restack, Handle an ancestor closed without merging, Keep stacked work behind all other work in dispatch and CI, Merge pull requests in a stack and land approved ones together, Restack a descendant when GitHub does not, Run stacked work on the ancestor's head with stacked-run worker instructions, Stack test fixture: a stateful fake GitHub with real jj

### Turn stacked dependent work on by default

Makes "Let a dependent task start once its prerequisite's PR is complete, reviewed and has no unresolved findings, instead of waiting for the merge." the default behaviour. Flips `stacked_dependent_work` to on and adds the operational doc: how to read a stack's state, how to turn the switch off, how stacks already in flight are finished when it is off, and the two read-only queries that measure the waits before stacking and, two weeks after the switch goes on, the head start, the rework and whether three free workers are enough; the doc also says how to compare the times the stop for backed-up builds was on with the recorded waits of remote build actions, and when to change its 45 minutes. The PR is opened once its prerequisites have landed, and it must not be merged until one real two-PR stack has landed in mono with the switch turned on by hand. Its description says so and lists what is checked in that trial: the dependent was released early and its run started on the ancestor's head; GitHub shows the two PRs as a stack; mono's required Buildkite checks were reported on the descendant while its base was the ancestor's branch; the descendant's Merge was held and its card named the ancestor; and after the ancestor landed the descendant was restacked without the owner, its review carried over and it merged. The owner runs the trial, because only the owner can change a switch on the live engine, and the owner's Merge of this PR is the gate.

Task kind: project_task

Major deliverables:

1. `stacked_dependent_work` default changed to on, in a PR whose description carries the hand-trial checklist and says it must not merge before the trial has passed
2. Operational doc for stacks, indexed in `operational-docs.md`, with the hand-trial checklist and the two read-only measurement queries

Likely changed files:

- `tools/boss/engine/stacked-changes/src/flags.rs`
- `tools/boss/docs/stacked-changes.md`
- `tools/boss/docs/operational-docs.md`
- `tools/boss/docs/merge-intent.md`

Estimated size: ~5 files / ~350 changed lines

Reasoning: The switch stays off until every part needed for a safe stack has landed, the scenarios pass and one real stack has landed in mono with the switch turned on by hand, then becomes an ordinary emergency off switch. The trial is something the owner observes on the live engine, so no dependency can stand for it; it is a condition on merging this PR, and the owner's Merge enforces it.

Scope: in-scope

Effort: small

Dependencies: End-to-end stack scenarios, Show the stack in the app, Wait-for-merge setting on a dependency: plan edges and the dependency command

Non-blocking merge-order hints:

- Register the GitHub stack when the descendant's pull request binds / Adopt GitHub's restack after an ancestor lands: Both extend the merge poller's pass for linked PRs.
