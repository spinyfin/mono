# Cube: stacked pull requests

- **Date:** 2027-01-02
- **Status:** proposed
- **Asked for by:** the repo owner, 2027-01-02
- **Related:** mono#6006 (stacked changes: start dependent work before its prerequisite merges), mono#3656 (managed work must target the default branch), `tools/cube/docs/main.md`, `tools/cube/docs/jj-compatibility.md`
- **Division of ownership:** this design owns the cube operations. mono#6006 owns when Boss uses them.

Anyone who wants a pull request on top of another from a jj workspace has to do it by hand today: jj has no notion of a GitHub stack, `cube pr create` always targets the default branch, and cube's rebase replays a lower PR's commits once that PR is squash-merged. This design adds a recorded link between a branch and the PR it sits on, and teaches cube's existing create, update, rebase and pre-push commands to honour it, plus one small command group to set, report and cut the link. When it is built, a person or Boss can open a PR on another PR, have GitHub show the two as a native stack, keep the upper one correct while the lower one changes or lands, and take it out again, using only cube for the workspace and stack steps.

## Scope vs. the ask

### 1. What was asked

> Add to cube the GitHub stack support that jj does not have. Someone working in a jj workspace, with or without Boss, should be able to open a pull request on top of another, have GitHub recognise the two as a native stack, keep the upper one correct as the lower one changes or lands, and take a PR out of a stack.

> 1. Record that a change sits on another PR's branch, and the exact commit it sits on.
> 2. Open the PR with that branch as its base, and register or extend the GitHub stack. Opening still succeeds as an ordinary PR on that branch when GitHub refuses to register it, and the result says so.
> 3. Restack only the PR's own commits onto the moved lower branch, or onto the default branch once the lower PR has landed, so a squash-merged ancestor's commits are never replayed. Conflicts are reported in the form cube already uses.
> 4. Adopt a head that GitHub rewrote after a landing, without losing commits that were never pushed.
> 5. Report a PR's stack state in `--json`, and take a PR out of a stack.
> 6. Run the pre-push checks against the recorded lower branch, so size limits count only the PR's own files.
>
> A change with no recorded parent behaves exactly as today.

> Success looks like this: two real stacked PRs opened, restacked and landed from cube workspaces using only cube commands.

Also asked: cube must work without Boss running; merging, polling, merge holds, reviews, dispatch, build priority and app screens stay with the engine; Boss workers must still be unable to stack on their own; jj 0.26 and the range cube already supports; no `gh stack` extension; no more than about five PRs; prefer extending existing commands.

### 2. What this design solves

All six operations, for one recorded link per branch, by extending `cube pr create`, `cube pr update`, `cube workspace local-rebase`, `cube workspace rebase` and the pre-push check, and adding `cube pr stack set | status | leave`. A branch with no link takes exactly the code paths it takes today.

### 3. Scope changes

- **Decision S1: the success run lands its PRs with GitHub's own merge, not a cube command.** The ask says both "landed … using only cube commands" and that merging and the asynchronous merge call are out of scope. This design follows the second: cube gets no merge command. In the proof run every workspace and stack step is a cube command, and the merge itself is requested from GitHub directly (merge button, or the asynchronous merge call that mono#6006 gives the engine). Approve reading the success sentence this way.
- **Decision S2: one new command group, `cube pr stack`, with three verbs.** The ask prefers extending existing commands. Recording, reporting and leaving have no existing command to extend: `cube change create` needs a leased workspace and stores nothing (see "Where the link is stored"), and cube has no PR status command. Everything else extends existing commands. Approve adding the group.

### 4. Not delivered

- Merging, the asynchronous merge call, and anything that decides when to restack, adopt or leave. Those stay with the engine (mono#6006) or the person.
- Stacks across forks. The lower PR's branch must be in the same repository.
- Links to a branch that has no PR.
- Any abstraction for code hosts other than GitHub.
- Leaving a stack while keeping the lower PR's commits in the PR. `leave` always ends, after one restack, with the PR's own commits on the default branch. mono#6006's "keep the ancestor's change in this PR" answer needs more than that; it is listed under "Options not taken".

## Verdict

Build it as five PRs: a link record with a status report, a test fixture, open-and-register, restack-and-adopt, and leave with the recorded proof run. The link lives in cube's own store, keyed by repository and branch, and holds the lower PR, the exact sits-on commit and the last head cube published. Cube learns whether the lower PR landed from GitHub's REST API, never from the engine.

One question needed a new check and got it without a write: GitHub's REST API reports stack membership on the ordinary PR object, so cube stays on REST, as it already is for every PR lookup.

This study chooses the design. It validates nothing that is already built.

## Goals

1. A link from a branch to the PR it sits on, with the exact sits-on commit, that survives workspace recycling and every jj rewrite.
2. `cube pr create` opens the PR on the lower branch and registers or extends the GitHub stack. A refusal to register is reported and is not a failure.
3. A restack moves only the PR's own commits. A lower PR's commits are never replayed, whether that PR was appended to, rewritten, or squash-merged.
4. After GitHub rewrites the PR's head, cube adopts it and carries commits that were never pushed. No local commit is ever dropped.
5. Stack state in `--json`, and a way to cut the link below a PR.
6. Pre-push checks see only the PR's own change.
7. A branch with no link behaves exactly as today, byte for byte in command output.
8. No engine needed. No newer jj needed.

## Non-goals

- Deciding when to restack, adopt, register again, or leave. Cube acts when a command is run.
- Polling. Cube reads GitHub only inside a command.
- Letting Boss workers stack on their own initiative.
- Restoring cube's original change-graph design (see Alternatives).
- Changing workspace reset, reuse, salvage or bookmark cleanup. They forget local bookmarks only and never delete a branch on GitHub, as mono#6006's Cube table records.

## What is known

### From mono#6006's sandbox experiments

mono#6006 records 28 observations of GitHub's behaviour, made in `spinyfin/merge-probe-gh` on 2027-01-02 (its "Observed" table). This design relies on these rows and does not repeat them:

| Row    | What it says                                                                                                                                                                                                                               | Used for                                                                   |
| ------ | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------------------- |
| 1      | A chain of bases is not a stack until registered.                                                                                                                                                                                          | Registration is a separate step.                                           |
| 2      | `POST …/stacks` with two or more PRs creates a stack; `POST …/stacks/{n}/add` extends it. Drafts can be stacked.                                                                                                                           | Register and extend.                                                       |
| 3      | A second child of one PR, or a second stack on one PR, is refused (422).                                                                                                                                                                   | Refusals that leave a PR unregistered.                                     |
| 5      | The lower PR gets a new commit: nothing happens to the upper one.                                                                                                                                                                          | Upper PR becomes stale; cube restacks.                                     |
| 6      | The lower PR's history is rewritten: GitHub does not restack; the upper PR lists the lower one's old commits as its own.                                                                                                                   | Why only own commits may move.                                             |
| 7      | The lower PR is squash-merged: about four seconds later GitHub retargets the upper PR to the default branch and force-pushes it without the lower PR's commits. The stack stays registered.                                                | Adoption.                                                                  |
| 8      | A push to the upper PR while the lower one is queued is kept by the landing restack.                                                                                                                                                       | Pushes need not wait for a landing.                                        |
| 10     | The lower PR lands and the upper one does not apply cleanly: GitHub retargets and stops, with no force-push.                                                                                                                               | Cube restacks onto the default branch and reports conflicts.               |
| 11, 26 | An unregistered pair is retargeted when the lower PR lands, never rebased.                                                                                                                                                                 | Unregistered links are restacked by cube.                                  |
| 12, 25 | A stack cannot be created with a queued PR, but a PR can be added to a stack whose lowest PR is queued.                                                                                                                                    | Refusal handling.                                                          |
| 13, 14 | A stacked PR cannot be merged with the older merge calls. A merged PR keeps its old base name.                                                                                                                                             | Cube has no merge; "landed" is read from `merged`, not from the base name. |
| 15, 16 | While stacked, a base change is refused. Deleting a closed lower PR's branch closes the upper PR for good. The safe order is unstack, retarget, then the branch may go. Unstacking dissolves the stack; the parts can be registered again. | Leave.                                                                     |

Two things mono#6006 lists as not verified matter here and stay unverified: a push inside the four-second gap between GitHub's retarget and its force-push, and how GitHub decides which commits to drop. Neither is load-bearing for this design (see Risks).

### Checked for this design

Read-only calls against `spinyfin/merge-probe-gh`, 2027-01-02, and GitHub's REST reference for stacks. Nothing was written to the sandbox.

| Question                                                               | Result                                                                                                                                                                                                                                          |
| ---------------------------------------------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Does REST report stack membership, or only GraphQL (mono#6006 row 17)? | REST does. `GET /repos/{o}/{r}/pulls/{n}` carries `stack: {id, number, position, size, base: {ref, sha}}` for a PR in a stack (seen on #93: number 95, position 3, size 3) and `stack: null` otherwise (#94).                                   |
| Can a stack's members be listed over REST?                             | Yes. `GET …/stacks/{n}` returns `pull_requests` bottom to top, each with number, state, draft, `merged_at` and head. `GET …/stacks?pull_request={n}` finds the stack that holds a PR.                                                           |
| What is the unstack call?                                              | `POST …/stacks/{n}/unstack`, no body. It removes every unmerged PR; PRs queued for merge stay. 200 with the remaining stack, or 204 when it dissolved. 409 when another request is modifying the stack. Documented, and consistent with row 16. |
| Can one PR be removed from a stack?                                    | Not documented; the only removal is the whole-stack unstack. Leave therefore unstacks and registers the remaining parts again.                                                                                                                  |
| How does cube tell a landed lower PR from a closed one?                | `merged: true` and `merge_commit_sha` on the lower PR's REST object (#87). Its `base.ref` still names the old lower branch, as row 14 says, so the base name is not evidence.                                                                   |

Three jj behaviours the adoption rules rest on were checked with jj 0.26.0 in a throwaway local repository, 2027-01-02:

| Question                                                            | Result                                                                                                                                                                                                               |
| ------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Is a commit still readable by its commit id after it was rewritten? | Yes. The old commit is hidden, and `jj log -r <commit id>` still resolves it.                                                                                                                                        |
| Can jj tell a commit that was only moved from one that was edited?  | Yes. `jj interdiff --from <old> --to <new> --summary` prints nothing for a commit rebased onto another parent, including when the move left conflicts in it, and lists the changed paths once the commit is amended. |
| Can chosen commits be moved without the commits between them?       | Yes. `jj rebase -r '<set>' -d <destination>` moved two commits onto the destination in their order and left their old parent where it was.                                                                           |

What a fetch does to local commits when a remote head is rewritten was not checked here. The adoption rules do not depend on it, and the restack PR's tests build both outcomes (see "jj versions").

### Where cube assumes the default branch today

mono#6006's "Cube" table lists these; they were re-read at `main` commit `67932805`.

| Place                                                                                  | Today                                                                  | With a link                                  |
| -------------------------------------------------------------------------------------- | ---------------------------------------------------------------------- | -------------------------------------------- |
| `gh_create_pr` in `tools/cube/src/app/pr.rs`                                           | Base is always the live default branch. There is no base option.       | Base is the link's lower branch.             |
| `pr_create` in `app/pr.rs`, existing-PR path                                           | An open PR for the branch is returned without looking at its base.     | Its base is compared with the link.          |
| `local_rebase` in `app/workspace_local_rebase.rs`, `rebase_branch_onto` in `app/jj.rs` | `jj rebase -b @ -d <base>`: everything between the base and `@` moves. | Only the PR's own commits move.              |
| `rebase_workspace_branch` in `app/workspace_ops.rs`                                    | Destination is the repository's default branch.                        | Destination comes from the link and GitHub.  |
| `run_checkleft_gate_impl` in `app/checkleft_gate.rs`                                   | `checkleft run` with no base.                                          | `checkleft run --base-ref <sits-on commit>`. |
| `run_change` in `app/change.rs`                                                        | Builds a change record with an always-empty parent and returns it.     | Unchanged. See below.                        |
| `app/tests/pr_tests.rs`                                                                | Pins the default-branch base.                                          | Keeps pinning it for branches with no link.  |
| `app/reset.rs`, `reuse_guard.rs`, `salvage.rs`, `squash_bookmark_gc.rs`                | Start fresh work on, and clean up against, the default branch.         | Unchanged.                                   |

One finding differs from what mono#6006 assumed. It planned to record the stack parent on `cube change create`. That command stores nothing: it builds a record and prints it, and the `changes` table is no longer in cube's schema (`Store::migrate` in `tools/cube/src/store.rs` creates `repos`, `workspaces`, `workspace_setup`, `pool_metadata` and `repo_lease_generations` only). `cube pr create` and `cube pr update` do not open the store at all. So where the link lives is a decision this design has to make.

## Vocabulary

Terms are mono#6006's, restated for cube.

- **Lower PR / upper PR.** The PR a branch sits on, and the PR opened from that branch. mono#6006 says ancestor and descendant.
- **Link.** Cube's record that a branch sits on a lower PR.
- **Sits-on commit.** The exact commit of the lower branch that the upper branch's first own commit was made on.
- **Own commits.** The upper PR's change: everything after the sits-on commit.
- **Published head.** The commit cube last confirmed as the branch's head on GitHub.
- **Published commits.** The own commits of the published head, each recorded as its jj change id and its commit id.
- **Never-pushed commit.** An own commit whose change id is not a published commit's.
- **Registered.** GitHub shows the two PRs as one native stack.
- **Landed.** The lower PR is merged.

## Alternatives considered

### A. Keep the GitHub stack calls in the engine, with cube recording only the parent

This is mono#6006 before the split: cube records the parent; the engine registers stacks, detects landings and tells cube when the lower PR landed.

Rejected because the owner asked for the opposite ("cube would basically add the missing jj support for stacks, and boss would use it"), and because it fails the stated boundary: a person without Boss running could open a PR on another branch but could not register it, and cube could not choose a restack target without the engine reporting the landing. Check: the ask's boundary "it cannot need an engine to know whether a lower PR has landed".

### B. Restore cube's original change graph

`tools/cube/docs/main.md` describes a stored graph of changes with parent ids, `cube stack rebase`, `cube pr sync` and `cube pr merge --stack`. `tools/cube/docs/remaining-work.md` lists them as not built and not required.

Rejected because it is larger than the ask on every axis: a graph where one link per branch is enough (GitHub refuses a second child, row 3, so a stack is a chain), a merge command the ask puts out of scope, and a sync loop where cube is meant to act only when run. Check: every operation in the ask is expressible with "this branch sits on that PR at this commit"; none needs a node that is not a branch with a PR.

### C. Keep the link in jj, as a bookmark on the sits-on commit

Cube already treats a bookmarked ancestor as a stacked-PR boundary in its conflict-collapse guard (`workspace_ops.rs`), and a bookmark is visible from every workspace of the repository.

Rejected because a jj bookmark follows its commit when that commit is rewritten or abandoned, and a fetch can do both. The record must hold an exact commit id that never moves on its own. A bookmark also cannot hold the lower PR's number or the published head. Check: goal 1 and operation 1 ("the exact commit it sits on").

### D. Derive everything from GitHub, with no record

The lower branch is the PR's base on GitHub, and the sits-on commit could be taken as the merge base of the two heads.

Rejected on row 6. Once the lower PR's history is rewritten, the merge base of the two heads falls below the lower PR's old commits, and those commits are then counted as the upper PR's own. GitHub makes the same mistake in that row. It also has no answer before the upper PR exists. Check: rewrite the lower branch, then compute the merge base.

### E. Use the `gh stack` extension

Rejected because cube workspaces have no `.git` directory, which the extension needs, and it needs a newer `gh` than cube requires. Plain `gh api` calls work in a cube workspace, as `app/gh_pr.rs` already makes them.

## Chosen approach

### Rules

These are the properties the design must keep. Each names what breaks if it is dropped.

1. **A link is the only thing that makes a non-default base acceptable to cube.** Without one, `cube pr create` targets the default branch, as today.
2. **A PR's change is its own commits.** Every operation on a linked branch (restack, pre-push check, report) uses the own commits, never "everything above the base branch".
3. **A restack moves own commits and nothing else.** Dropping this replays a squash-merged lower PR (row 7) or a rewritten one (row 6).
4. **Cube never pushes over a remote head it has not seen, and never drops a local commit.** Adoption either carries local work onto the new head or stops and says why.
5. **The sits-on commit changes only when cube moves the own commits or adopts a head.** Nothing else updates it.
6. **GitHub is the source for what GitHub knows.** Whether the lower PR is open, merged or closed, the upper PR's base, and stack membership are read, not cached.
7. **In a Boss worker session cube does not create, change or remove a link.** It uses a link that already exists.

### Where the link is stored

A new table in cube's existing SQLite store, created the way the store already adds tables (`CREATE TABLE IF NOT EXISTS` in `Store::migrate`, additive only).

| Column                     | Meaning                                                                                                                                                          |
| -------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `repo`                     | GitHub `owner/name`, as `resolve_pr_context` already derives it from the jj remote. Not a key into `repos`, so it works in any jj checkout with a GitHub remote. |
| `branch`                   | The upper branch. With `repo`, the primary key: one link per branch.                                                                                             |
| `lower_pr`                 | The lower PR's number.                                                                                                                                           |
| `lower_branch`             | Its head branch when recorded.                                                                                                                                   |
| `sits_on`                  | Full commit id.                                                                                                                                                  |
| `published_head`           | Full commit id, empty until the first push.                                                                                                                      |
| `published_commits`        | The own commits at the last push, each as its jj change id and its commit id.                                                                                    |
| `state`                    | `open`, or `left` from a leave until the PR sits on the default branch.                                                                                          |
| `created_at`, `updated_at` | Epoch seconds.                                                                                                                                                   |

The store is per machine and shared by every workspace of a repository, so a link survives a workspace being recycled and is seen when work resumes in another workspace. It is not shared between machines. On a machine without the record, `cube pr stack status` reports the PR's non-default base as `unrecorded`, and `cube pr stack set --sits-on <commit>` recreates the link.

Registration is not stored. GitHub reports it on the PR object.

A link row is deleted when it has nothing left to say: when the upper PR is merged or closed; or when the lower PR has merged or the link is in state `left`, the PR's base is the default branch, and the published head no longer sits on the lower PR's commits. That last test runs after every confirmed push and every adoption, so it does not matter whether cube pushed that head or adopted it from GitHub. From then on the branch is an ordinary one.

`cube change create` is left alone. It keeps returning its unstored record.

### Commands

| Command                                                                 | Change                                                                | Operation |
| ----------------------------------------------------------------------- | --------------------------------------------------------------------- | --------- |
| `cube pr stack set --parent-pr <n> [--branch <b>] [--sits-on <commit>]` | New. Records the link.                                                | 1         |
| `cube pr create`                                                        | Base from the link; registers; result has a `stack` object.           | 2         |
| `cube pr update`                                                        | Records the published head; tries registration again if unregistered. | 2, 4      |
| `cube workspace local-rebase`, `cube workspace rebase`                  | Own-commit restack; adoption.                                         | 3, 4      |
| pre-push check inside `pr create` / `pr update`                         | Base is the sits-on commit.                                           | 6         |
| `cube pr stack status [--branch <b>] --json`                            | New. Read-only report.                                                | 5         |
| `cube pr stack leave [--branch <b>]`                                    | New. Cuts the link below the PR.                                      | 5         |

`--branch` defaults the way `cube pr update` already resolves the current branch.

### 1. Recording the link

`cube pr stack set --parent-pr <n>` reads the lower PR from GitHub, fetches, and records the link. It refuses when:

- the lower PR is not open, or its head branch is in another repository;
- the sits-on commit is not an ancestor of the working copy. By default the sits-on commit is the lower PR's head as just fetched, so the usual sequence is `cube workspace goto --pr <n>`, then `set`, then work. `--sits-on` names another commit of the lower branch when the work was started earlier;
- the branch already has a link to a different PR (run `leave` first);
- the branch's own PR already exists with a base that is not the lower branch;
- it runs in a Boss worker session (rule 7).

Running it again with the same values is a no-op. Running it again for the same lower PR with another `--sits-on` replaces the sits-on commit, under the same ancestor check; this is how a caller that keeps its own record, such as the engine, restores a link after the machine's record is lost.

The branch does not have to exist yet. The link is keyed by its name, so it can be recorded when work starts, before the first commit.

### 2. Opening and registering

`cube pr create` on a linked branch reads the lower PR's state first.

- **The link is in state `left`, whatever the lower PR's state:** the PR is an ordinary PR on the default branch, and its commits must no longer sit on the lower PR's commits. If they still do, create refuses and names the fix (`cube workspace local-rebase`), because create never moves commits and a PR opened as it stands would contain the lower PR's change a second time.
- **Open:** push, then `gh pr create --base <lower branch>`. Then register.
- **Merged:** as for a link in state `left`.
- **Closed without merging:** refuse and name `cube pr stack leave`.

If an open PR already exists for the branch, its base is compared with the base the link calls for. A mismatch is an error that names both. Today's silent return stays for branches with no link.

**Registration** follows mono#6006's rule, which moves here from the engine:

| Lower PR on GitHub                                                                    | Call                                                                                             | Result                                          |
| ------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------ | ----------------------------------------------- |
| In no stack, and based on the default branch                                          | `POST …/stacks` with `[lower, upper]`                                                            | registered                                      |
| Top of stack `n`                                                                      | `POST …/stacks/{n}/add` with `[upper]` (works even when the stack's lowest PR is queued, row 25) | registered                                      |
| In a stack but not its top                                                            | none (row 3)                                                                                     | unregistered: `lower_has_registered_upper`      |
| In no stack, and based on another PR's branch                                         | none, so the pair below registers first                                                          | unregistered: `lower_unregistered`              |
| GitHub refuses because the lower PR is queued (row 12)                                | as sent                                                                                          | unregistered: `lower_queued`                    |
| GitHub refuses because a PR is already in a stack, or the PRs are not a chain (row 3) | as sent                                                                                          | unregistered: `already_in_stack`, `not_a_chain` |
| Any other refusal or error                                                            | as sent                                                                                          | unregistered: `refused`                         |

An unregistered PR is still opened on the lower branch and the command still exits 0. The result's `stack` object says `"registered": false` with the reason code from the table and GitHub's own message. The codes are a fixed set, so a caller can branch on them.

`cube pr create` on a branch whose PR already exists, and `cube pr update`, try once more each time they run while the PR is unregistered. The first of these pushes nothing, so it is the way to ask again without a new commit. There is no loop and no timer in cube.

Result shape, added to what `pr create` prints today and absent for a branch with no link:

```json
"stack": {
  "lower_pr": 812,
  "base": "feature-a",
  "sits_on": "4f0c…",
  "registered": true,
  "stack_number": 815,
  "position": 2,
  "size": 2,
  "reason": null,
  "message": null
}
```

After every confirmed push, create and update record the published head and the published commits: the change id and commit id of each own commit.

### 3. Restacking own commits

Both rebase commands go through one function when the branch has a link. The `jj rebase -b @` path cannot be reached for a linked branch.

**Target.** Read the lower PR and, if it exists, the upper PR from GitHub. The rules are tried in order and the first that applies decides.

| Rule | Link state | Lower PR               | Upper PR's base on GitHub                          | Target                                                                             |
| ---- | ---------- | ---------------------- | -------------------------------------------------- | ---------------------------------------------------------------------------------- |
| 1    | `left`     | any                    | default branch, or no PR yet                       | the default branch's fetched head                                                  |
| 2    | `left`     | any                    | anything else                                      | none: stop with `base_mismatch` and name `leave`, whose base change did not finish |
| 3    | `open`     | any                    | neither the lower branch nor the default branch    | none: stop with `base_mismatch`                                                    |
| 4    | `open`     | closed without merging | the lower branch, the default branch, or no PR yet | none: stop with `lower_closed` and name `leave`                                    |
| 5    | `open`     | merged                 | the lower branch, the default branch, or no PR yet | the default branch's fetched head                                                  |
| 6    | `open`     | open                   | the lower branch, or no PR yet                     | the lower branch's fetched head                                                    |
| 7    | `open`     | open                   | default branch                                     | none: stop with `base_mismatch` and name `leave`                                   |

A link in state `left` is decided first, and the lower PR's state is not consulted for it. So a PR taken out from above a lower PR that closed without merging restacks onto the default branch and does not stop with `lower_closed`. Rule 1 also covers a branch that left before it had a PR: its link stays `left`, the restack moves its commits onto the default branch, and create then opens an ordinary PR.

"Merged" is the lower PR's `merged` field (row 14). This is the only place cube decides that a lower PR has landed, and it asks GitHub each time.

In every observed landing GitHub retargeted the upper PR itself (rows 7, 10, 11); the sandbox deletes a branch on merge. If the upper PR's base is still the lower branch after the lower PR merged, `cube pr update` changes the base to the default branch after its push. A refusal of that change is reported in the result and does not fail the push.

**Own commits.** The revset, in jj 0.26 vocabulary:

```text
(present(<sits_on>) | present(<lower branch>@<remote>) | <default branch>@<remote>)..@
```

That is: every ancestor of the working copy that is not reachable from the sits-on commit, from the lower branch as now fetched, or from the default branch. Three exclusions are used, not one, so the set stays right in each of these states:

| State                                                                                       | Why the set is still the own commits                                                                       |
| ------------------------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------- |
| Lower branch got new commits; upper not yet moved.                                          | Own commits are still the ones after the sits-on commit.                                                   |
| Lower branch was rewritten; upper still on the old commits (row 6).                         | The old commits are excluded through the sits-on commit.                                                   |
| Lower PR was squash-merged and its branch deleted (row 7, 10).                              | The old commits are excluded through the sits-on commit; the squash on the default branch is excluded too. |
| A fetch abandoned the lower PR's old commits and moved the upper commits onto their parent. | The upper commits now sit on an ancestor of the sits-on commit, which is excluded.                         |
| A fetch or a person already moved the upper commits onto the lower branch's new head.       | That head is excluded through the fetched lower branch.                                                    |

`present()` makes a deleted lower branch, or a sits-on commit that no longer exists, an empty term. A sits-on commit can only be missing when it is no longer an ancestor of the working copy, and then its exclusion is not needed.

**Move.** If the first own commit's parent is already the target head, nothing moves. Otherwise `jj rebase -s <first own commit> -d <target> --ignore-immutable`, and the sits-on commit becomes the target head. `-s` and `-d` exist in jj 0.26 and pass through `jj_compat` unchanged.

**Report.** The result keeps today's keys and values (`base_branch`, `remote`, `destination`, `rebased`, `rebase_output`, `commits` with one `<commit> conflicts=<bool>` line per own commit, `mechanical_resolution`) and adds a `stack` object with the lower PR, its state, the old and new sits-on commit, and the number of commits moved. `cube workspace rebase` keeps its `REBASED_CLEAN` and `REBASED_WITH_CONFLICTS` signals. In a worker session the mechanical conflict resolvers run as they do today, over the own commits only.

### 4. Adopting a rewritten head

Adoption runs at the start of both rebase commands on a linked branch, after the fetch and before the restack. Let `R` be the branch's head on GitHub as fetched and `P` the published head. The link holds the **published commits**: the own commits of `P`, each as its jj change id and its commit id.

The **local commits** are the own commits of the working copy that `R` does not contain. Each is exactly one of three kinds:

| Kind                  | Test                                                                                                                                                                                                                                                          | In an adoption                                                |
| --------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------- |
| Never pushed          | Its change id is not a published commit's.                                                                                                                                                                                                                    | Carried onto `R`.                                             |
| Published, unmodified | Its commit id is a published commit's. Or its change id is a published commit's, its description is the same, and `jj interdiff --from <published commit> --to <it>` is empty: the same change on another parent, which is what a fetch or a rebase leaves.   | Left where it is and never replayed. `R` has taken its place. |
| Published, rewritten  | Its change id is a published commit's and it is not unmodified. An edit made in the working copy of a published commit is this kind, because jj amends that commit and keeps its change id. So is a published commit that cube can no longer read to compare. | Stops the adoption.                                           |

The steps, in order:

1. `R` equals `P`: nothing to adopt.
2. `R` is an ancestor of the working copy: the local work is already built on `R`. Nothing moves, and the link is updated as in step 6.
3. Any local commit is published and rewritten: stop with `diverged`. Nothing moves, whether or not there are never-pushed commits, so the edit is not left behind. The result names `P`, `R` and each rewritten commit. The person settles it with jj, keeping the edit as a commit on `R` or abandoning it, and runs the command again.
4. No local commit was never pushed: the local bookmark and the working copy move to `R`.
5. Otherwise `jj rebase -r <the never-pushed commits> -d <R> --ignore-immutable` moves exactly those commits onto `R`, in their order. The local bookmark is set to `R`, unless it pointed at a carried commit, which it follows. Conflicts are reported in the same form as a restack.
6. After adopting, the published head is `R`, the published commits are `R`'s own commits, and the sits-on commit is the merge base of `R` and the target.

Step 3 comes before step 4 on purpose. A published commit amended in place, with no new commit beside it, is not a never-pushed commit, and moving to `R` would leave the amendment behind.

The ordinary landing ends in step 5. GitHub force-pushes the upper PR while the working copy holds the published commit and one commit made since. The published commit still has its published commit id, or a fetch has already abandoned it, so it is unmodified or absent and is not replayed. The newer commit is carried onto `R`.

Cube abandons no commit in any step. An unmodified published commit that is still present is left unreferenced.

Change ids and commit ids are used, not positions, because a fetch may already have moved the local commits off the old published head onto an older commit. A commit keeps its change id through that, and an unchanged one has an empty interdiff against its published version.

Adoption protects commits and edits. It does not keep the removal of a published commit: cube cannot tell a commit the person abandoned from one a fetch abandoned, so `R`'s version of a published commit returns.

Cube recognises a rewritten head by what it sees, not by who pushed it, as mono#6006 requires.

Pushes stay compare-and-swap as today: `jj git push` refuses when the remote is not where jj last saw it, and `publish_protected` reads GitHub's head first. On a linked branch `cube pr update` also refuses when GitHub's head is neither the published head nor an ancestor of the local head, and names the rebase command that adopts it.

### 5. Reporting and leaving

`cube pr stack status --json` makes at most two REST reads (the upper PR, the lower PR), does not fetch, and changes nothing:

```json
{
  "branch": "feature-b",
  "pr": 813,
  "link": {
    "lower_pr": 812,
    "lower_branch": "feature-a",
    "sits_on": "4f0c…",
    "published_head": "9a1e…"
  },
  "github": {
    "base": "feature-a",
    "head": "9a1e…",
    "lower_state": "OPEN",
    "lower_head": "77b2…",
    "stack": { "number": 815, "position": 2, "size": 2 }
  },
  "registered": true,
  "state": "stale",
  "needs_restack": true,
  "needs_adopt": false
}
```

`state` is the first of these that applies, in this order. Several can be true at once, so `needs_restack` and `needs_adopt` are reported on their own: a caller that must know both, as after a landing that GitHub also restacked, reads the flags.

| Order | State           | Applies when                                                                                                    |
| ----- | --------------- | --------------------------------------------------------------------------------------------------------------- |
| 1     | `none`          | No link, and the PR is on the default branch or does not exist.                                                 |
| 2     | `unrecorded`    | No link, but the PR's base is not the default branch.                                                           |
| 3     | `base_mismatch` | The PR's base on GitHub is one the target rules refuse for this link (rules 2, 3 and 7).                        |
| 4     | `left`          | The link is in state `left`: one restack onto the default branch is due. The lower PR's state is not consulted. |
| 5     | `lower_closed`  | The lower PR was closed without merging.                                                                        |
| 6     | `rewritten`     | GitHub's head for this PR is not the published head: an adoption is due.                                        |
| 7     | `landed`        | The lower PR is merged: a restack onto the default branch is due.                                               |
| 8     | `stale`         | The lower PR's head is no longer the sits-on commit.                                                            |
| 9     | `current`       | Sits on the lower PR's present head.                                                                            |

`needs_adopt` is true whenever GitHub's head for the PR is not the published head, in any state with a link. `needs_restack` is true in `left`, `landed` and `stale`, and in `rewritten` when the lower PR has merged or moved.

`cube pr stack leave` cuts the link below a PR, in the order row 16 found safe. Each step reads GitHub first and is skipped when already done, so a failed run can be run again.

1. If the PR is in a stack, read its members, then `POST …/stacks/{n}/unstack`.
2. Change the PR's base to the default branch (`PATCH …/pulls/{n}`). Row 15 is why this comes after the unstack.
3. Register again each remaining run of two or more open PRs: the PRs that were below this one, and this PR with the PRs that were above it.
4. Set the link's state to `left`. The next restack moves the own commits onto the default branch, so the PR stays the same change, and the link is deleted once that head is published.

Leave never moves a commit and never deletes a branch. With no PR yet, it skips steps 1 to 3. PRs above keep their own links, which still name this PR.

On the lowest PR of a stack, which has no link, leave does step 1 only. That PR is then an ordinary PR again, which is what the older merge calls need (row 13). The PRs above it stay on their bases and unregistered, by the registration rule, until it lands.

The result lists what was done: `unstacked`, `retargeted`, and for each group `registered` or the refusal.

### 6. Pre-push checks

On a linked branch the push gate runs `checkleft run --base-ref <commit>`, where the commit is the parent of the first own commit. That is the sits-on commit in every state where the branch has been restacked, and the right boundary in the others. Checkleft's jj mode diffs from that revision to `@`, so file-count and size limits see the PR's own files.

The lower branch's name is not passed: its head may be ahead of the sits-on commit, and a diff from there would count the lower PR's newer changes, reversed, as this PR's.

### Boss workers

Today Boss refuses a stack it did not plan in two places: `cube pr create` can only target the default branch, and the engine refuses to complete a PR whose base is another branch (`require_default_branch` in `tools/boss/github/src/pr_base.rs`, mono#3656).

After this ships:

- In a worker session (`BOSS_RUN_ID` and `BOSS_BIN` set, the test `worker_session_conflict_resolver` already uses), `cube pr stack set` and `cube pr stack leave` refuse with a message that says stacks are planned by the engine. Create, update, rebase and status work, and honour a link that exists.
- Nothing records a link for a worker's branch. The engine does not call `set` until mono#6006's work does so, behind its own `stacked_dependent_work` switch, from the engine process, which is not a worker session.
- The engine's base check is not touched by this project. A worker that got around cube's refusal would still have its PR refused at completion. Relaxing that check for links the engine recorded is mono#6006's.

So a worker cannot start a stack, and a person at a terminal can. No Boss setting, engine call or flag is involved for the person.

The worker GitHub guard is a hook on the worker's own shell commands, so it does not see the `gh api` calls cube makes. mono#6006 adds the stack endpoints to that guard as refused writes, so a worker cannot call them by hand; cube's side of the same rule is the refusal above. The two do not depend on each other.

This ships inert for Boss: no worker behaviour changes until the engine records a link.

### jj versions

Every jj invocation stays in 0.26 vocabulary and goes through `jj_compat`, which already respells arguments for newer versions up to 0.46. The new invocations are `jj rebase -s … -d …`, `jj log` with the revsets above, and `jj bookmark set`, all present in 0.26. `tools/cube/docs/jj-compatibility.md` gains them in its inventory.

A fetch may rewrite local commits: it can abandon commits that a moved or deleted remote bookmark left unreachable and rebase their descendants. The design does not depend on which versions do this. It depends on three properties, each tested by building the after-fetch state directly:

- the own-commit revset does not need the sits-on commit to be an ancestor of the working copy, or to exist;
- a never-pushed commit is found by change id, which survives a rebase;
- an unmodified published commit is recognised whether the fetch left it in place (same commit id), moved it (empty interdiff against the published commit), or abandoned it (absent).

### Code layout

The stack logic goes in a new crate, `tools/cube/stack`: the link type, the GitHub stack calls, the registration and target decisions, the revsets, the state classification. It depends on nothing in cube's main crate and reaches `gh` and `jj` through two narrow traits that the main crate implements over its `CommandRunner`. The main crate gets thin wiring: the CLI verbs, the store table, and the branch points in `pr.rs`, `workspace_local_rebase.rs`, `workspace_ops.rs` and `checkleft_gate.rs`. `tools/cube/index-gc` is the precedent for a cube sub-crate.

The GitHub calls are made with `gh api` against REST, through `app/gh_pr.rs`'s pattern, so they draw on the REST quota like cube's other PR lookups.

### Cost

Per command on a linked branch: status, two reads. Create, two or three reads and one write. Update, one or two reads, plus one write while unregistered. A rebase, two reads. Leave, up to three reads and four writes. Nothing for a branch with no link.

### Testing

One PR builds a test-only fixture: a fake GitHub that holds PRs, bases and stacks and answers the `gh api` calls cube makes, joined to real jj repositories with a bare origin, as cube's push-collapse tests already use. It reproduces the observed rows this design relies on (2, 3, 5, 6, 7, 10, 11, 12, 15, 16, 25), each citing its row, and the landing behaviours act on the real origin: retarget, and force-push without the lower PR's commits. mono#6006's "Stack test fixture" task builds on it for the merge and queue behaviours the engine needs, so the two designs share one model of GitHub.

Tests that pin today's behaviour stay and keep asserting it for a branch with no link. Each PR adds the linked case beside them.

### How success is measured

The measure is a recorded run in `spinyfin/merge-probe-gh`: two real PRs, the upper opened on the lower with `cube pr create` and shown by GitHub as one stack; the lower changed and the upper restacked with `cube workspace rebase`; the lower landed through the sandbox's merge queue; the upper adopted or restacked onto the default branch and landed. Every workspace and stack step is a cube command (Decision S1 covers the merge request). It is recorded in `tools/cube/docs/stacked-pull-requests.md` with the commands and their `--json` results.

The run is made with no engine involved and outside a worker session, as a person would make it. If a Boss worker makes it, it clears the two session variables for the sandbox commands only and says so in its PR; the sandbox is not managed work, and rule 7 is about a worker's own PR.

This is not met today: `cube pr create` cannot open a PR on any base but the default branch.

### Rollout

There is no switch. Cube is not the engine and has no flag registry, and the new paths are reached only for a branch with a link. No link exists until someone runs `cube pr stack set`, and `cube pr stack leave` followed by one restack returns a branch to today's behaviour. For Boss the switch is mono#6006's `stacked_dependent_work`, which decides whether the engine ever records a link.

### Consistency with mono#6006

| mono#6006 task                                                    | Here                                                                                                                                                                                                                                                                                                                                                                                                                                   |
| ----------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Cube: recorded stack parent for a change                          | The link, in cube's store, set with `cube pr stack set`, not `cube change create`. The engine no longer has to report landings to cube.                                                                                                                                                                                                                                                                                                |
| Record a stack parent on a change                                 | `cube pr stack set --parent-pr <n> --branch <b> --sits-on <commit>`, after the engine has positioned the workspace. The engine's own record wins: running `set` again restores cube's.                                                                                                                                                                                                                                                 |
| Open a PR from that parent; create or extend a GitHub stack       | `cube pr create` does both and returns the stack number or a typed reason. The engine asks again with `cube pr create` on the existing PR. No stack client is needed in `tools/boss/github`; the merge call and the base guard stay there.                                                                                                                                                                                             |
| "`cube pr create` asks the engine whether the link is still open" | It asks GitHub, so it needs no engine. Once the lower PR is merged, or the link was left, the base is the default branch after the due restack.                                                                                                                                                                                                                                                                                        |
| Adopt GitHub's restack after an ancestor lands                    | `cube workspace local-rebase` and `cube workspace rebase` adopt. The engine decides when to run them.                                                                                                                                                                                                                                                                                                                                  |
| Restack a descendant when GitHub does not                         | The same two commands. The engine decides when, and handles the worker's history policy.                                                                                                                                                                                                                                                                                                                                               |
| Stack test fixture                                                | The GitHub model is built here; the engine task adds merge and queue behaviour.                                                                                                                                                                                                                                                                                                                                                        |
| Ancestor closed unmerged; retarget to the default branch          | `cube pr stack leave`, run for each PR directly above the closed one, is the unstack, retarget, register-again sequence. The engine decides when and asks the owner. "Rework it without the ancestor's change" is the restack that follows a leave. "Keep the ancestor's change in this PR" is not covered by these five PRs (see "Options not taken"); mono#6006's task for a closed ancestor adds it if the owner keeps that answer. |
| Unstack before the older merge command (fallback)                 | `cube pr stack leave` on the lowest PR.                                                                                                                                                                                                                                                                                                                                                                                                |
| Worker guard refuses the stack endpoints                          | mono#6006 changes the guard. Cube refuses `set` and `leave` in a worker session.                                                                                                                                                                                                                                                                                                                                                       |

## Risks / open questions

| Risk                                                                                                                | Why it is acceptable, or what limits it                                                                                                                                                                                                                              |
| ------------------------------------------------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| The stack API may change.                                                                                           | The calls are in one module of one crate. A refused or unknown response leaves the PR unregistered, which is a supported state.                                                                                                                                      |
| A push lands inside the gap between GitHub's retarget and its force-push (not verified in mono#6006).               | jj's push is compare-and-swap, so the later writer fails and does not overwrite. Cube then adopts on the next rebase. Row 8 shows the nearby case is safe.                                                                                                           |
| The link is per machine.                                                                                            | `status` reports `unrecorded`; `set --sits-on` recreates it. Boss runs on one machine.                                                                                                                                                                               |
| Someone rebases a linked branch with raw jj onto a lower head that is later rewritten, before any cube command ran. | The own-commit set would then include the lower PR's commits from between. The restack result lists every commit it moved, so it is visible. Cube refreshes the sits-on commit on every restack and adoption, which closes the gap for anyone using cube's commands. |
| `diverged` needs a person.                                                                                          | It arises when a published commit was edited locally and the remote was rewritten too, or when the published commit can no longer be read to compare. Stopping is the side of rule 4 that loses nothing. Boss fix runs are append-only, so they do not reach it.     |
| Adoption brings back a published commit that was removed locally.                                                   | Cube cannot tell that removal from a fetch's. Only never-pushed commits and edits are protected; the result lists the head that was adopted.                                                                                                                         |
| Checkleft in CI compares against the PR's base branch, not the sits-on commit.                                      | That is checkleft's PR-build path and outside cube. A stale upper PR can look larger in CI until restacked. mono#6006 owns CI behaviour for stacked PRs.                                                                                                             |
| mono's own branch-protection checks on a mid-stack PR (not verified in mono#6006).                                  | Not needed by cube. The proof run uses the sandbox.                                                                                                                                                                                                                  |
| A leave fails between unstack and re-registration.                                                                  | Every PR is then an ordinary PR on its recorded base, which is a supported state, and running leave again continues.                                                                                                                                                 |

One detail is settled here so the command's shape does not change: `cube workspace local-rebase` keeps today's rule of exactly one of `--pr` and `--base`. On a linked branch `--base` must name the lower branch or the default branch, and the target is always the one the link and GitHub give; the result's `base_branch` says which was used. A caller that named the lower branch just as it landed is therefore not refused.

No question in this design needs the owner beyond Decisions S1 and S2.

## Options not taken

- `cube pr merge` using the asynchronous merge call: out of scope by the ask.
- `cube pr create --parent-pr <n>` to record and open in one step.
- A `cube pr stack list` across branches.
- Syncing links between machines through a PR body marker.
- Restacking every PR above the current one in one command.
- Registering a whole unregistered chain bottom-up in one call.
- `cube pr stack leave --keep-lower-commits`: delete the link at once so the PR keeps the lower PR's commits. mono#6006's "keep the ancestor's change in this PR" answer would use it.
- Carrying a locally edited published commit onto a rewritten head automatically, in place of the `diverged` stop.

## Proposed implementation task breakdown

Breakdown size: 5 entries (5 in-scope, 0 deferred) — The entries follow cube's real seams (the link record and its report, the test model of GitHub, opening and registering in the PR commands, restacking and adopting in the two rebase commands, leaving with the recorded run), and success is measured against the goal "Cube can open, track, restack and leave native GitHub stacked PRs from a jj workspace, usable with or without Boss" by a recorded run in spinyfin/merge-probe-gh of two real stacked PRs opened, restacked and landed from cube workspaces with no engine running, which is not possible today because `cube pr create` cannot open a PR on any base but the default branch.

### Cube stack link: record with `cube pr stack set`, report with `cube pr stack status`

Delivers the "track" part of the goal "Cube can open, track, restack and leave native GitHub stacked PRs from a jj workspace, usable with or without Boss". Follow `tools/boss/docs/designs/cube-stacked-pull-requests.md`, sections "Where the link is stored", "1. Recording the link", "5. Reporting and leaving" (status only), "Boss workers" and "Code layout". Create the focused crate `tools/cube/stack` with the link type, the REST reads of a PR's stack membership, and the pure state classification, which returns the first state that applies in the design's fixed order (none, unrecorded, base_mismatch, left, lower_closed, rewritten, landed, stale, current) and reports `needs_restack` and `needs_adopt` separately, and the pure restack target decision (the seven ordered rules of section "3. Restacking own commits"), which the classification uses for `base_mismatch` and the restack PR calls. Add the additive link table to cube's store, keyed by GitHub `owner/name` and branch. Add `cube pr stack set --parent-pr <n> [--branch] [--sits-on]` with the refusals the design lists, including the refusal inside a Boss worker session, and `cube pr stack status [--branch] --json`, which makes at most two REST reads, does not fetch and changes nothing. No other command changes behaviour in this PR: a branch with or without a link still opens, pushes and rebases exactly as today. Tests: unit tests of the classification in the new crate, including the cases where several states are true at once (a `left` link above a closed lower PR; a landed lower PR with a rewritten head), and one test per target rule; command tests for set and status with cube's scripted runner.

Task kind: project_task

Major deliverables:

1. Crate `tools/cube/stack`: link type, REST stack reads, ordered state classification and target rules, with unit tests
2. Link table in cube's store and `cube pr stack set`, refused in a Boss worker session
3. `cube pr stack status --json`

Likely changed files:

- `tools/cube/stack/BUILD.bazel`
- `tools/cube/stack/Cargo.toml`
- `tools/cube/stack/src/lib.rs`
- `tools/cube/stack/src/link.rs`
- `tools/cube/stack/src/github.rs`
- `tools/cube/stack/src/state.rs`
- `tools/cube/stack/src/target.rs`
- `Cargo.toml`
- `Cargo.lock`
- `tools/cube/BUILD.bazel`
- `tools/cube/Cargo.toml`
- `tools/cube/src/store.rs`
- `tools/cube/src/cli.rs`
- `tools/cube/src/app/change.rs`
- `tools/cube/src/app/pr_stack.rs`
- `tools/cube/src/app/gh_pr.rs`
- `tools/cube/src/app/tests/pr_stack_tests.rs`
- `tools/cube/docs/stacked-pull-requests.md`

Estimated size: ~19 files / ~1420 changed lines

Reasoning: Every other operation reads this record, so it lands first. It is useful alone: `status` already tells a person or the engine whether a PR on another PR's branch is stale, landed or rewritten, which nothing reports today. Goal quote: "track ... native GitHub stacked PRs from a jj workspace, usable with or without Boss".

Scope: in-scope

Effort: large

Dependencies: none

### Stack test fixture: a stateful fake GitHub with real jj repositories

Test support for the goal "Cube can open, track, restack and leave native GitHub stacked PRs from a jj workspace": the three PRs after this one cannot be tested against real GitHub. Follow `tools/boss/docs/designs/cube-stacked-pull-requests.md`, section "Testing". Build a test-only library `tools/cube/stack-fixture`: a model of GitHub that holds PRs, bases and stacks and answers the `gh api` and `gh pr create` calls cube makes, joined to real jj repositories with a bare origin, as cube's push-collapse tests already build them. It reproduces the observed rows the design relies on (2, 3, 5, 6, 7, 10, 11, 12, 15, 16, 25 of the table in mono#6006), and the landing behaviours act on the real origin: retarget the upper PR, and force-push it without the lower PR's commits when it applies cleanly. Each behaviour has a test of its own that cites its row. Include helpers that build the after-fetch states the design names (lower commits abandoned and upper commits moved; never-pushed commits detached from the published head). The library depends on no cube crate, so the engine's scenario tests can reuse the model later. It does not model merging, the merge queue's ordering or the asynchronous merge call.

Task kind: project_task

Major deliverables:

1. Fake GitHub model for PRs, bases and stacks that answers cube's `gh` calls
2. Real-jj repository harness with a bare origin and landing, retarget and force-push actions
3. One test per reproduced observation row

Likely changed files:

- `tools/cube/stack-fixture/BUILD.bazel`
- `tools/cube/stack-fixture/Cargo.toml`
- `tools/cube/stack-fixture/src/lib.rs`
- `tools/cube/stack-fixture/src/github.rs`
- `tools/cube/stack-fixture/src/stacks.rs`
- `tools/cube/stack-fixture/src/landing.rs`
- `tools/cube/stack-fixture/src/jj_repo.rs`
- `tools/cube/stack-fixture/src/gh_dispatch.rs`
- `tools/cube/stack-fixture/src/tests.rs`
- `Cargo.toml`
- `Cargo.lock`

Estimated size: ~11 files / ~1400 changed lines

Reasoning: One model of GitHub's stack behaviour, with each behaviour tied to an observed row, keeps the three behavioural PRs testable on their own and stops each from inventing its own scripted responses. It shares no files with the link PR, so the two can be built in parallel. Goal quote: "open, track, restack and leave native GitHub stacked PRs" are the behaviours it stands in for.

Scope: in-scope

Effort: large

Dependencies: none

### Open a PR on the recorded lower branch, register the GitHub stack, and check only the PR's own files

Delivers the "open ... native GitHub stacked PRs" part of the goal "Cube can open, track, restack and leave native GitHub stacked PRs from a jj workspace, usable with or without Boss". Follow `tools/boss/docs/designs/cube-stacked-pull-requests.md`, sections "2. Opening and registering" and "6. Pre-push checks". For a branch with a link, `cube pr create` opens the PR with the lower branch as base, then creates or extends the GitHub stack by the registration table; a refusal leaves an ordinary PR on that branch, exits 0 and reports a typed reason. The result gains the `stack` object. The existing-PR path compares the PR's base with the link and retries registration without pushing. `cube pr update` records the published head and the published commits (the change id and commit id of each own commit) after a confirmed push, refuses when GitHub's head is neither the published head nor an ancestor of the local head, and retries registration while unregistered. The push gate passes the parent of the first own commit to `checkleft run --base-ref`. The registration decision and the stack write calls go in `tools/cube/stack`; `pr.rs` and `checkleft_gate.rs` get the branch points only. A branch with no link takes today's path and prints today's output, and the existing tests that pin the default-branch base keep passing unchanged. Tests use the stack fixture: registered, extended, each refusal reason, base mismatch, a merged lower PR, a link in state `left` (decided before the lower PR's state), and the file-count check seeing only own files.

Task kind: project_task

Major deliverables:

1. `cube pr create` on the recorded base with stack registration and typed refusal reasons
2. `cube pr update` records the published head and retries registration
3. Push gate runs checkleft against the sits-on boundary

Likely changed files:

- `tools/cube/stack/src/lib.rs`
- `tools/cube/stack/src/register.rs`
- `tools/cube/stack/src/github.rs`
- `tools/cube/stack/src/own_commits.rs`
- `tools/cube/src/app/pr.rs`
- `tools/cube/src/app/pr_stack.rs`
- `tools/cube/src/app/gh_pr.rs`
- `tools/cube/src/app/checkleft_gate.rs`
- `tools/cube/src/store.rs`
- `tools/cube/BUILD.bazel`
- `tools/cube/src/app/tests/mod.rs`
- `tools/cube/src/app/tests/pr_stack_open_tests.rs`
- `tools/cube/src/app/tests/checkleft_tests.rs`
- `tools/cube/docs/stacked-pull-requests.md`

Estimated size: ~14 files / ~1400 changed lines

Reasoning: This is the first PR after which GitHub shows two PRs opened from cube as one native stack, and it is complete on its own: a stack can be opened and pushed to even before restacking exists. The pre-push base belongs here because without it the first push of an upper PR is measured against the default branch and counts the lower PR's files. Goal quote: "open ... native GitHub stacked PRs from a jj workspace".

Scope: in-scope

Effort: large

Dependencies: Cube stack link: record with `cube pr stack set`, report with `cube pr stack status`, Stack test fixture: a stateful fake GitHub with real jj repositories

### Restack only a PR's own commits and adopt a head GitHub rewrote

Delivers the "restack" part of the goal "Cube can open, track, restack and leave native GitHub stacked PRs from a jj workspace, usable with or without Boss". Follow `tools/boss/docs/designs/cube-stacked-pull-requests.md`, sections "3. Restacking own commits", "4. Adopting a rewritten head" and "jj versions". For a branch with a link, `cube workspace local-rebase` and `cube workspace rebase` go through one function that does three things. (a) It reads the lower and upper PRs from GitHub and chooses the target with the stack crate's ordered target rules, built with the link PR: a link in state `left` is decided first and targets the default branch whatever the lower PR's state and whether or not the upper PR exists; otherwise the lower branch while the lower PR is open, the default branch once it is merged, and a stop with `lower_closed` or `base_mismatch`. (b) It adopts a rewritten remote head. It sorts the local commits that the remote head does not contain into never pushed (change id not published), published and unmodified (the published commit id, or the same change id and description with an empty `jj interdiff` against the published commit), and published and rewritten. Any rewritten commit stops with `diverged` before anything moves, even when there is no other local work. Otherwise only the never-pushed commits are moved onto the remote head with `jj rebase -r`, and an unmodified published commit is never replayed. (c) It moves only the own commits with `jj rebase -s ... -d ...` and updates the sits-on commit. The result keeps today's keys, conflict listing and `REBASED_CLEAN` / `REBASED_WITH_CONFLICTS` signals and adds a `stack` object. The link row is deleted once the PR sits on the default branch after a landing or a leave, whether cube pushed that head or adopted it. If the upper PR's base is still the lower branch after the lower PR merged, `cube pr update` changes it to the default branch after its push. The `jj rebase -b @` path must be unreachable for a linked branch; a branch with no link keeps it unchanged. All jj invocations stay in 0.26 vocabulary through `jj_compat`, and `tools/cube/docs/jj-compatibility.md` lists the new ones. Tests use the stack fixture with real jj: one per state in the design's own-commits table, and end to end for a `left` link above a closed lower PR and for a `left` link with no PR, which both restack onto the default branch. Adoption tests: a squash-landed lower PR is never replayed; GitHub's force-push adopted with no local work; adopted with one unmodified published commit and one never-pushed commit, where the newer commit is carried and the published one is not replayed; the same after a fetch abandoned the published commit; a published commit moved without a content change counts as unmodified; a published commit amended in place with no new commit stops with `diverged` and leaves everything where it was; an amended published commit beside a never-pushed commit also stops; conflicts are reported in the existing form.

Task kind: project_task

Major deliverables:

1. Own-commit restack with the target chosen by ordered rules from GitHub's state, in both rebase commands
2. Adoption of a rewritten remote head that carries never-pushed commits, never replays published ones, and stops on a locally edited published commit
3. Real-jj tests for every after-fetch state and every kind of local commit the design names

Likely changed files:

- `tools/cube/stack/src/lib.rs`
- `tools/cube/stack/src/own_commits.rs`
- `tools/cube/stack/src/adopt.rs`
- `tools/cube/src/app/stack_restack.rs`
- `tools/cube/src/app/workspace_local_rebase.rs`
- `tools/cube/src/app/workspace_ops.rs`
- `tools/cube/src/app/jj.rs`
- `tools/cube/src/app/pr.rs`
- `tools/cube/src/store.rs`
- `tools/cube/src/app/tests/mod.rs`
- `tools/cube/src/app/tests/stack_restack_tests.rs`
- `tools/cube/src/app/tests/stack_adopt_tests.rs`
- `tools/cube/docs/jj-compatibility.md`
- `tools/cube/docs/stacked-pull-requests.md`

Estimated size: ~14 files / ~1480 changed lines

Reasoning: Restack and adoption share the fetch, the target decision and the own-commit set, and both edit the same two rebase commands, so one PR avoids two passes over the same code. The adoption rules are where local work could be lost, so each kind of local commit has a test of its own. It is useful alone: after it, an upper PR stays correct while the lower one changes or lands. Goal quote: "restack ... native GitHub stacked PRs from a jj workspace".

Scope: in-scope

Effort: large

Dependencies: Open a PR on the recorded lower branch, register the GitHub stack, and check only the PR's own files

### `cube pr stack leave`, and a recorded run of two real stacked PRs

Delivers the "leave" part of the goal "Cube can open, track, restack and leave native GitHub stacked PRs from a jj workspace, usable with or without Boss", and measures the whole goal. Follow `tools/boss/docs/designs/cube-stacked-pull-requests.md`, sections "5. Reporting and leaving" and "How success is measured". Add `cube pr stack leave [--branch]`: unstack, change the PR's base to the default branch, register again each remaining run of two or more open PRs, then set the link's state to `left`, which the restack PR's handling of a `left` link finishes by moving the own commits onto the default branch. Each step reads GitHub first and is skipped when already done, so a failed run can be repeated. On the lowest PR of a stack it only unstacks. It never moves a commit or deletes a branch, and it is refused in a Boss worker session. Tests use the stack fixture: middle, top and lowest PR; a run interrupted after each step; a PR queued for merge that GitHub leaves in place; and leave followed by a restack, end to end, ending with an ordinary PR on the default branch and no link. Then make the proof run in `spinyfin/merge-probe-gh` with a cube built from this branch and no engine: open two PRs as a stack, change the lower and restack the upper, land the lower through the merge queue, adopt or restack the upper onto the default branch and land it. Record the commands and their `--json` results in `tools/cube/docs/stacked-pull-requests.md`, and fix anything the run shows to be wrong.

Task kind: project_task

Major deliverables:

1. `cube pr stack leave` with re-registration of the remaining parts
2. Recorded run of two real stacked PRs opened, restacked and landed from cube workspaces
3. User documentation for the stack commands

Likely changed files:

- `tools/cube/stack/src/lib.rs`
- `tools/cube/stack/src/leave.rs`
- `tools/cube/stack/src/github.rs`
- `tools/cube/src/cli.rs`
- `tools/cube/src/app/pr_stack.rs`
- `tools/cube/src/app/gh_pr.rs`
- `tools/cube/src/app/tests/mod.rs`
- `tools/cube/src/app/tests/pr_stack_leave_tests.rs`
- `tools/cube/docs/stacked-pull-requests.md`
- `tools/cube/README.md`

Estimated size: ~10 files / ~900 changed lines

Reasoning: Leave is the last of the six operations, and it comes after the restack PR for three reasons: a leave is only finished by that PR's handling of a `left` link, both PRs edit the stack crate's root module, cube's test module list and the user doc, and the proof run needs every earlier PR, so it belongs with the last one to land. The measure is the one the ask names and is not met today, because `cube pr create` cannot open a PR on any base but the default branch. Goal quote: "leave native GitHub stacked PRs", and for the run, "usable with or without Boss".

Scope: in-scope

Effort: medium

Dependencies: Open a PR on the recorded lower branch, register the GitHub stack, and check only the PR's own files, Restack only a PR's own commits and adopt a head GitHub rewrote

Non-blocking merge-order hints:

- Cube stack link: record with `cube pr stack set`, report with `cube pr stack status` / Stack test fixture: a stateful fake GitHub with real jj repositories: Both add a workspace member to the root Cargo.toml and Cargo.lock; they share no other file and can be built in parallel. Whichever lands second regenerates the lockfile.
