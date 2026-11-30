//! What a conflict-resolution worker has to establish before it may decide
//! whether its conflict still exists, and how the conflict came about.
//!
//! Which evidence counts depends on who reported the conflict. GitHub reports
//! one on the PR head and withdraws it when the head becomes mergeable, so
//! GitHub is the authority for that kind. The merge queue reports one against
//! its own merge base — the target branch plus whatever is queued ahead — and
//! GitHub can call that same head `MERGEABLE` throughout, so for that kind a
//! mergeable reading proves nothing and only a rebase onto the latest base
//! moves the PR forward.

use crate::work::{CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION, ConflictResolution};

fn reported_by_merge_queue(attempt: &ConflictResolution) -> bool {
    attempt.event_source == CONFLICT_EVENT_SOURCE_TRUNK_QUEUE_EVICTION
}

/// How the prompt names the branch to rebase onto. The attempt's base is
/// copied from a GitHub read that can come back without one.
fn base_label(attempt: &ConflictResolution) -> String {
    match attempt.base_branch.trim() {
        "" => "the PR's base branch".to_owned(),
        base => format!("`{base}`"),
    }
}

/// The paragraph that tells the worker why this PR needs a conflict
/// resolution at all.
pub(super) fn conflict_origin(attempt: &ConflictResolution) -> String {
    if reported_by_merge_queue(attempt) {
        return format!(
            "The merge queue evicted this PR because it could not merge it: the PR conflicts with a\n\
             change that merged, or was queued, just ahead of it. GitHub may still report the PR as\n\
             mergeable. Your task in step 3 above is to rebase the PR onto the latest {base} and\n\
             resolve the conflicts — **you are not adding new work to this PR.**\n\n",
            base = base_label(attempt),
        );
    }
    "This PR was in code review when `main` moved under it. The PR's diff against\n\
     the current `main` does not apply cleanly. Your task in step 3 above is to\n\
     resolve the conflicts — **you are not adding new work to this PR.**\n\n"
        .to_owned()
}

/// The hazards of reasoning from local `jj` state, whoever reported the
/// conflict.
const LOCAL_STATE_HAZARDS: &str = "\
     **4. Divergent change ids make local revsets lie.** Cube workspaces share one `jj` \
     object store, so the same change id can name several commits. If any `jj` output \
     marks a change id as divergent (a `??` suffix such as `qtltpmoy??` before jj 0.37; \
     a `/0` or `/1` suffix such as `qtltpmoy/1` and the label `(divergent)` from 0.37), \
     or `jj bookmark list` reports the \
     branch \"ahead by N commits, behind by M commits\" against `@git`, that change is \
     **DIVERGENT**: change-id revsets resolve to an arbitrary copy, so every \
     `conflicts=` and `descendants()` answer you get is unsound, and two revsets in the \
     same session can silently answer about two different commits. Re-run every check \
     using **full commit ids**, never change ids; `jj edit <change-id>` will also \
     hard-fail with \"resolved to more than one revision\" (\"is divergent\" on newer jj). \
     Do not `jj abandon` a commit \
     you did not create in this run — every `mono-agent-*` workspace shares one `jj` \
     object store, so a duplicate you did not make may be another worker's live \
     in-progress commit.\n\n\
     **5. A non-zero exit from any `jj` or `gh` command in this section invalidates \
     whatever conclusion you were gathering.** Do not fall back to reasoning from stale \
     output, a partial result, or local state alone — re-run the command (after fixing \
     the underlying cause, if the failure is not transient) and only draw a conclusion \
     from a command that actually exited 0.\n\n";

/// The two commands a conflict-resolution worker must run, in order,
/// before it is allowed to form any opinion about whether the conflict
/// still exists — plus the `jj` divergence hazard that makes local
/// reasoning unsound in a shared cube object store.
///
/// Exists because a worker gave up 26 seconds into its run, asserting
/// "this conflict was already resolved and pushed in a prior attempt",
/// having run neither of these commands (incident 2026-07-23,
/// spinyfin/mono#2070). GitHub reported `mergeable: CONFLICTING` /
/// `mergeStateStatus: DIRTY` the whole time. Divergent `jj` change ids
/// made two diagnostic revsets resolve to two *different* commits — one
/// conflict-free but stacked on stale `main`, one on current `main` but
/// conflicted — and the worker ANDed the two answers into a conclusion no
/// single commit supported. `jj` flagged the hazard with a `??` suffix
/// from its first line of output; nothing in the prompt this function
/// composes told the worker what that meant.
///
/// At the Stop boundary, the engine enforces GitHub `MERGEABLE` for every
/// conflict attempt ([`crate::conflict_stop_gate`]). For
/// `trunk_queue_eviction` attempts, where GitHub already reported `MERGEABLE`
/// at trigger time, the Stop boundary also requires the PR head to have moved
/// from `head_sha_before` on delivery (and rejects a bare Stop or an
/// explicit `no-changes-needed` when the base branch has advanced). When the
/// base branch has not moved since the eviction probe, the Stop boundary
/// allows an explicit `no-changes-needed` without a git ancestry check, so
/// this fragment remains the cooperative half for the unchanged-base case.
pub(super) fn compose_conflict_ground_truth_fragment(attempt: &ConflictResolution) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    if reported_by_merge_queue(attempt) {
        return merge_queue_ground_truth(attempt);
    }
    format!(
        "### Ground truth: run these FIRST, in this order (HARD GATE)\n\n\
         After inspecting the preserved work, before forming any opinion about whether this \
         conflict still exists:\n\n\
         **1. Ask GitHub — it is the only authority on whether this PR conflicts:**\n\n\
         ```\n\
         gh pr view {pr_url} --json mergeable,mergeStateStatus,headRefOid\n\
         ```\n\n\
         `mergeable: CONFLICTING` means the conflict is real and unresolved, no matter what \
         your local `jj` state suggests. `mergeable: UNKNOWN` means GitHub is still \
         recomputing — it is **not** a clean bill of health; re-run the query after the \
         rebase below. Only `mergeable: MERGEABLE` supports a claim that the conflict is \
         already resolved.\n\n\
         **2. Rebase — this is step 3 of these instructions and it is not optional:**\n\n\
         ```\n\
         {cube} workspace local-rebase --pr {pr_number}\n\
         ```\n\n\
         Inspect every rebased commit for conflicts and quote the rebase result in your final response. Do not push until the build gate passes.\n\n\
         **3. You may NOT conclude \"already resolved\" from local `jj` state alone.** \
         `conflicts=false` on some revset, \"the branch is a descendant of `main@origin`\", \
         and `jj git fetch` reporting \"Nothing changed\" are **not** evidence the conflict \
         is gone — a branch can satisfy all three while GitHub still reports `CONFLICTING`. \
         If you believe there is nothing to do, you must show the `gh pr view` output saying \
         `MERGEABLE` and a conflict-free rebased branch. Without \
         both, keep working.\n\n\
         {hazards}",
        pr_url = attempt.pr_url,
        pr_number = attempt.pr_number,
        hazards = LOCAL_STATE_HAZARDS,
    )
}

/// Ground truth for a conflict the merge queue reported. The rebase is the
/// evidence here: the worker is told outright that GitHub calling the PR
/// mergeable settles nothing, because that is what GitHub said while the
/// queue was rejecting it.
fn merge_queue_ground_truth(attempt: &ConflictResolution) -> String {
    let cube = boss_engine_worker_bin::WORKER_CUBE_INVOCATION;
    format!(
        "### Ground truth: the merge queue reported this conflict (HARD GATE)\n\n\
         The merge queue builds its merge commit from {base} **plus the changes queued ahead \
         of this PR**, and it could not build one for this PR. A PR can conflict there while \
         GitHub reports it `MERGEABLE` with every check green — which is what GitHub reported \
         when the queue evicted this one. **`mergeable: MERGEABLE` is therefore NOT evidence \
         that this conflict is resolved, and it is not a reason to stop.**\n\n\
         **1. Rebase onto the latest {base} — this is step 3 of these instructions and it is \
         not optional:**\n\n\
         ```\n\
         {cube} workspace local-rebase --pr {pr_number}\n\
         ```\n\n\
         The change this PR conflicted with has usually merged by now, so the rebase is what \
         surfaces the conflict. Inspect every rebased commit for conflicts, resolve them, and \
         quote the rebase result in your final response. Do not push until the build gate passes.\n\n\
         **2. Push the rebased branch whenever the rebase moved it, even when no commit \
         conflicted.** The queue rejected the head as it stood; a PR resubmitted with that same \
         head is evicted again.\n\n\
         **3. If the rebase leaves the branch exactly where it was** — it already contained the \
         latest {base} and nothing conflicted — there is nothing to push: the change this PR \
         conflicts with is still waiting in the queue. Finish with `\"$BOSS_BIN\" propose done \
         --outcome no-changes-needed --summary \"<why nothing needs pushing>\"` — it is the only \
         exit accepted for an unmoved head, and a plain stop or a `delivered` declaration is \
         refused. Quote the rebase result and the output of:\n\n\
         ```\n\
         gh pr view {pr_url} --json mergeable,mergeStateStatus,headRefOid\n\
         ```\n\n\
         Do not invent a change to have something to push. After a push, run the same query \
         until it reports the new head `MERGEABLE` (`UNKNOWN` means GitHub is still \
         recomputing). Do not requeue the PR yourself: the engine resubmits it to the merge \
         queue when this revision lands.\n\n\
         {hazards}",
        base = base_label(attempt),
        pr_url = attempt.pr_url,
        pr_number = attempt.pr_number,
        hazards = LOCAL_STATE_HAZARDS,
    )
}
