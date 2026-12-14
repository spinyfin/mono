//! Engine-side "submit to Trunk's merge queue" verb — the `trunk_queue`
//! sibling of `merge_when_ready::gh_merge_when_ready`. Called by
//! `app::review::handle_merge_when_ready` once the task's product resolves
//! to `MergeMechanism::TrunkQueue`.
//!
//! Unlike the `Direct` path, this module owns no retry/HTTP logic itself —
//! that lives in `boss_trunk_client::TrunkClient` — it only derives the
//! `(owner, repo, number)` Trunk needs from the task's PR URL.

use anyhow::{Result, anyhow};
use boss_trunk_client::TrunkPrState;

use crate::work::WorkDb;

/// The `host` every `TrunkRepoRef` Boss builds carries. Boss only ever
/// tracks GitHub-hosted PRs (`parse_trunk_pr_coordinates` rejects anything
/// else outright), so this is a constant rather than a product setting.
pub const TRUNK_REPO_HOST: &str = "github.com";

// ── Boss-synthesized `trunk_merge_intents.last_trunk_state` sentinels ──────
//
// Trunk's own PR states (`not_ready`/`pending`/…/`failed`/`cancelled`) are
// the only values the `getQueue`/`getSubmittedPullRequest` transport ever
// writes into this column. The constants below are never sent by Trunk —
// they are Boss's own bookkeeping, namespaced with a `boss:` prefix so they
// can never collide with a real (or future/unknown) Trunk state string.
//
// State flow for an intent that needs Boss-driven remediation:
//
//   `failed` / `pending_failure`  (eviction, ci_watch owns the fix)  ─┐
//   `TRUNK_INTENT_SUPERSEDED_BY_CONFLICT` (conflict mid-queue,       ─┼─▶ TRUNK_INTENT_AWAITING_RESUBMIT ─▶ submitPullRequest ─▶ (cleared; live tracking resumes)
//    conflict_watch owns the fix, poller cancels the entry)          ─┘
pub use crate::work::{
    TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_SUBMIT_FAILED, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT,
    TRUNK_INTENT_WITHDRAW,
};

/// Whether an active intent's `last_trunk_state` marks it as needing a
/// Boss-driven transition before it can be considered live or resubmitted:
/// evicted (an active `ci_watch::on_trunk_queue_eviction_detected` episode
/// owns it), superseded by a mid-queue conflict (`conflict_watch` owns it),
/// or withdrawn after a red rebased head ([`TRUNK_INTENT_WITHDRAW`], waiting
/// for the poller to cancel and retire it).
fn needs_remediation(last_trunk_state: Option<&str>) -> bool {
    matches!(
        last_trunk_state,
        Some("failed")
            | Some("pending_failure")
            | Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            | Some(TRUNK_INTENT_WITHDRAW)
    )
}

/// Whether an observed Trunk PR state is one the entry never leaves — the
/// states that resolve an intent rather than describing a live entry.
/// [`TrunkPrState::Unknown`] is deliberately non-terminal: a new state
/// Trunk introduces is kept live so tracking degrades gracefully.
pub(crate) fn is_terminal_trunk_state(state: &TrunkPrState) -> bool {
    matches!(
        state,
        TrunkPrState::Merged | TrunkPrState::Cancelled | TrunkPrState::Failed | TrunkPrState::PendingFailure
    )
}

/// Whether a duplicate Merge click may honestly report "already in the
/// Trunk queue" without calling `submitPullRequest`.
///
/// Classification matches the queue poller:
///
/// - `None` is live: the intent was just submitted (or just resubmitted)
///   and the poller has not observed a state yet.
/// - Any `boss:` sentinel is not live, including
///   [`TRUNK_INTENT_AWAITING_RESUBMIT`], [`TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`],
///   and [`TRUNK_INTENT_SUBMIT_FAILED`]. The last of those is the stamp
///   written when `submitPullRequest` failed and rolling the intent row
///   back also failed — without it, that row would look identical to the
///   just-submitted `None` case and a later click would claim the PR was
///   already in the queue.
/// - Any other stored string is parsed as [`TrunkPrState`] and is live
///   iff it is not [`is_terminal_trunk_state`]. Unknown future Trunk
///   states are therefore live, matching the poller, rather than reported
///   as "not in the queue".
pub fn intent_is_live_in_queue(last_trunk_state: Option<&str>) -> bool {
    match last_trunk_state {
        None => true,
        Some(state) if state.starts_with("boss:") => false,
        Some(state) => !is_terminal_trunk_state(&TrunkPrState::from(state.to_owned())),
    }
}

/// Called once the fix for an evicted or conflict-superseded Trunk intent
/// has genuinely landed. Flips the intent's `last_trunk_state` sentinel to
/// [`TRUNK_INTENT_AWAITING_RESUBMIT`] so the next `TrunkQueueProbe` pass
/// calls `submitPullRequest` again.
///
/// `allowed_from` scopes which sub-state this caller is entitled to advance
/// out of: an eviction episode (`ci_watch::on_ci_resolved`, gated on the
/// spawned revision coming to rest at `in_review`/`done` *and* head CI
/// reading green — both observable while the PR is still open) and a
/// conflict episode
/// (`conflict_watch::on_resolved`, gated on GitHub reporting the PR
/// mergeable again) can both be live on the same work item at once — see
/// `on_conflict_detected`'s takeover of a `blocked: ci_failure` row — so
/// each caller must only ever advance the sub-state it actually owns the
/// fix for. Without this, an unrelated conflict resolution could resubmit a
/// PR whose eviction fix hasn't landed yet, or vice versa. Callers pass
/// exactly the state(s) they own:
/// `clear_resolved_signal_in_tx` (CI retire, `["failed", "pending_failure"]`;
/// conflict retire, `&[TRUNK_INTENT_SUPERSEDED_BY_CONFLICT]`).
///
/// A no-op — not an error — when the work item has no active Trunk merge
/// intent (not a `trunk_queue` product, or the intent already retired) or
/// the intent's current state isn't one of `allowed_from` (e.g. it's still
/// live in the queue, a resubmit is already in flight, or a different
/// episode owns it). Best-effort: failures are logged, not propagated,
/// mirroring every other side-table write in the `ci_watch`/`conflict_watch`
/// retire paths.
pub fn mark_trunk_intent_awaiting_resubmit(work_db: &WorkDb, work_item_id: &str, allowed_from: &[&str]) {
    if let Ok(Some(intent)) = work_db.get_active_trunk_merge_intent(work_item_id)
        && work_db
            .is_automatic_trunk_merge(work_item_id, &intent.pr_url)
            .unwrap_or(false)
    {
        // Automatic-origin Trunk submissions are never auto-resubmitted after
        // an eviction or conflict; withdraw/retire instead so a fresh
        // qualification pass decides on the new head.
        let _ = work_db.mark_automatic_trunk_intent_withdraw(
            work_item_id,
            &intent.pr_url,
            "automatic_trunk_resubmit_disallowed",
        );
        return;
    }
    if let Err(err) = work_db.mark_active_trunk_intent_awaiting_resubmit(work_item_id, allowed_from) {
        tracing::warn!(
            work_item_id,
            ?err,
            "trunk_merge: failed to mark intent awaiting_resubmit",
        );
    }
}

/// Called from `conflict_watch::on_conflict_detected` when a PR with a live
/// Trunk merge intent goes `CONFLICTING` while still enqueued. Marks the
/// intent [`TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`] so the next
/// `TrunkQueueProbe` pass calls `cancelPullRequest` — the conflict resolver
/// owns the slot, per the design's "conflict pre-empts CI" precedence; no
/// eviction remediation is spawned for this exit.
///
/// A no-op when there is no active intent, or the intent is already in a
/// [`needs_remediation`] or [`TRUNK_INTENT_AWAITING_RESUBMIT`] sub-state —
/// an eviction or an already-superseded/awaiting-resubmit episode must not
/// be clobbered by a second conflict detection racing the same sweep.
pub fn mark_trunk_intent_superseded_by_conflict(work_db: &WorkDb, work_item_id: &str) {
    let intent = match work_db.get_active_trunk_merge_intent(work_item_id) {
        Ok(Some(intent)) => intent,
        Ok(None) => return,
        Err(err) => {
            tracing::warn!(
                work_item_id,
                ?err,
                "trunk_merge: failed to look up active trunk merge intent",
            );
            return;
        }
    };
    if work_db
        .is_automatic_trunk_merge(work_item_id, &intent.pr_url)
        .unwrap_or(false)
    {
        // Automatic-origin Trunk submissions must withdraw and end on conflict
        // rather than entering human conflict-resubmit continuation.
        let _ = work_db.invalidate_auto_merge_for_pr(
            &intent.pr_url,
            "trunk_conflict",
            Some("Automatic merge ended: the PR conflicted in Trunk's queue."),
        );
        let _ = work_db.mark_automatic_trunk_intent_withdraw(work_item_id, &intent.pr_url, "trunk_conflict");
        return;
    }
    let live = !needs_remediation(intent.last_trunk_state.as_deref())
        && intent.last_trunk_state.as_deref() != Some(TRUNK_INTENT_AWAITING_RESUBMIT);
    if !live {
        return;
    }
    if let Err(err) = work_db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT) {
        tracing::warn!(
            intent_id = %intent.id,
            work_item_id,
            ?err,
            "trunk_merge: failed to mark intent superseded_by_conflict",
        );
    }
}

/// Whether `url` is a specific Trunk merge-queue page URL
/// (`https://app.trunk.io/<org>/merge-queue/<uuid>`).
///
/// Trunk's `getQueue` API does not return the org slug or queue UUID, so a
/// cold engine cannot construct this URL from repo/branch identity alone.
/// Callers must omit `queue_url` until a `"Trunk Merge Queue (<branch>)"`
/// check run (on any PR in that repo/branch) has been observed and cached.
pub fn is_specific_trunk_queue_url(url: &str) -> bool {
    url.contains("/merge-queue/")
}

/// Resolve the best-known Trunk merge-queue URL for a task:
/// 1. A specific queue URL cached in `work_db` for `(repo, target_branch)`
///    (populated whenever any PR in that GitHub repo/branch observes a Trunk
///    check run). A miss does not borrow another repo or branch's URL.
/// 2. If `repo` or `target_branch` is unknown, a specific URL already stored
///    on `work_item_id`'s own `merge_queue_detail`, provided any embedded
///    `repo`/`target_branch` identity matches the request.
///
/// Returns `None` when no repo/branch-addressable queue page is known.
/// Never substitutes `https://app.trunk.io`.
pub fn resolve_trunk_queue_url(
    work_db: &WorkDb,
    work_item_id: &str,
    repo: Option<&str>,
    target_branch: Option<&str>,
) -> Option<String> {
    let repo = repo.map(str::trim).filter(|s| !s.is_empty());
    let branch = target_branch.map(str::trim).filter(|s| !s.is_empty());
    if let (Some(repo), Some(branch)) = (repo, branch)
        && let Ok(Some(url)) = work_db.get_trunk_queue_url(repo, branch)
        && is_specific_trunk_queue_url(&url)
    {
        return Some(url);
    }
    if repo.is_some() && branch.is_some() {
        // Known queue identity with a cache miss: do not reuse a stale
        // per-task URL that may belong to a previous target branch or repo.
        return None;
    }
    if let Ok(Some(raw)) = work_db.get_task_merge_queue_detail(work_item_id)
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw)
        && parsed.get("source").and_then(|v| v.as_str()) == Some("trunk")
        && let Some(url) = parsed.get("queue_url").and_then(|v| v.as_str())
        && is_specific_trunk_queue_url(url)
    {
        let blob_repo = parsed.get("repo").and_then(|v| v.as_str());
        let blob_branch = parsed.get("target_branch").and_then(|v| v.as_str());
        if let (Some(want), Some(have)) = (repo, blob_repo)
            && !want.eq_ignore_ascii_case(have)
        {
            return None;
        }
        if let (Some(want), Some(have)) = (branch, blob_branch)
            && want != have
        {
            return None;
        }
        return Some(url.to_owned());
    }
    None
}

/// The `merge_queue_detail` JSON written for an optimistic "just submitted,
/// haven't heard back from `getQueue` yet" card placement — used both by
/// `app::review::handle_merge_when_ready`'s initial submit and by
/// `trunk_queue_poller::resubmit_intent`'s auto-resubmit, so the
/// `{source, state, queue_url}` shape can only drift in one place.
///
/// `queue_url` is omitted when no specific Trunk queue page is known.
pub fn optimistic_pending_detail_json_with_url(queue_url: Option<&str>) -> String {
    let url = queue_url
        .map(str::trim)
        .filter(|s| !s.is_empty() && is_specific_trunk_queue_url(s));
    match url {
        Some(url) => serde_json::json!({
            "source": "trunk",
            "state": "pending",
            "queue_url": url,
        }),
        None => serde_json::json!({
            "source": "trunk",
            "state": "pending",
        }),
    }
    .to_string()
}

/// Like [`optimistic_pending_detail_json_with_url`], resolving the best-known
/// Trunk queue URL for `(work_item_id, repo, target_branch)` from `work_db`.
pub fn optimistic_pending_detail_json_for_task(
    work_db: &WorkDb,
    work_item_id: &str,
    repo: Option<&str>,
    target_branch: Option<&str>,
) -> String {
    let url = resolve_trunk_queue_url(work_db, work_item_id, repo, target_branch);
    optimistic_pending_detail_json_with_url(url.as_deref())
}

/// Repo/PR coordinates Trunk's queue API addresses, parsed from a task's
/// canonical GitHub PR URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrunkPrCoordinates {
    pub owner: String,
    pub repo: String,
    pub number: u64,
}

/// Parse `pr_url` (`https://github.com/<owner>/<repo>/pull/<N>`) into the
/// coordinates a `submitPullRequest` call needs. Errs loudly — no silent
/// fallback — when the URL isn't a canonical GitHub PR URL, since a
/// `trunk_queue` product's merge click has nothing else to fall back to.
pub fn parse_trunk_pr_coordinates(pr_url: &str) -> Result<TrunkPrCoordinates> {
    let (owner, repo, number) = boss_github::pr_url::parse_pr_url_parts(pr_url)
        .ok_or_else(|| anyhow!("not a canonical GitHub PR URL: {pr_url}"))?;
    Ok(TrunkPrCoordinates {
        owner: owner.to_owned(),
        repo: repo.to_owned(),
        number,
    })
}

/// Build the `{host, owner, name}` repo reference Trunk's API expects from
/// a `trunk_merge_intents.repo` value (`"<owner>/<name>"`).
///
/// Returns `None` for anything that isn't exactly one `owner/name` pair.
/// The queue poller treats that as "this intent's coordinates are
/// unusable" and parks the queue rather than issuing a request Trunk would
/// reject anyway — the column is written by
/// `app::review::handle_trunk_queue_merge` from already-parsed
/// [`TrunkPrCoordinates`], so a malformed value means data corruption, not
/// a user typo.
pub fn trunk_repo_ref(repo: &str) -> Option<boss_trunk_client::TrunkRepoRef> {
    let (owner, name) = repo.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(boss_trunk_client::TrunkRepoRef::new(TRUNK_REPO_HOST, owner, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_a_repo_ref_from_an_owner_name_slug() {
        let repo_ref = trunk_repo_ref("brianduff/flunge").unwrap();
        assert_eq!(repo_ref.host, TRUNK_REPO_HOST);
        assert_eq!(repo_ref.owner, "brianduff");
        assert_eq!(repo_ref.name, "flunge");
    }

    #[test]
    fn rejects_repo_slugs_that_are_not_exactly_owner_slash_name() {
        for bad in ["flunge", "", "/flunge", "brianduff/", "a/b/c"] {
            assert!(trunk_repo_ref(bad).is_none(), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn parses_a_canonical_pr_url() {
        let coords = parse_trunk_pr_coordinates("https://github.com/brianduff/flunge/pull/978").unwrap();
        assert_eq!(
            coords,
            TrunkPrCoordinates {
                owner: "brianduff".to_owned(),
                repo: "flunge".to_owned(),
                number: 978,
            }
        );
    }

    #[test]
    fn rejects_a_non_github_url() {
        let err = parse_trunk_pr_coordinates("https://gitlab.com/o/r/-/merge_requests/1").unwrap_err();
        assert!(err.to_string().contains("not a canonical GitHub PR URL"), "{err}");
    }

    #[test]
    fn rejects_a_malformed_url() {
        assert!(parse_trunk_pr_coordinates("not a url").is_err());
    }

    #[test]
    fn live_in_queue_covers_observed_and_just_submitted_states() {
        for state in [
            None,
            Some("not_ready"),
            Some("pending"),
            Some("testing"),
            Some("tests_passed"),
        ] {
            assert!(
                intent_is_live_in_queue(state),
                "{state:?} must count as live in the queue",
            );
        }
    }

    #[test]
    fn live_in_queue_treats_unknown_trunk_states_as_live() {
        // Matches `is_terminal_trunk_state`: Unknown is non-terminal, so
        // a new wire value Trunk introduces stays tracked as in-queue.
        assert!(
            intent_is_live_in_queue(Some("some_future_trunk_state")),
            "an unrecognized Trunk state must count as live, matching the poller",
        );
        assert!(!is_terminal_trunk_state(&TrunkPrState::from(
            "some_future_trunk_state".to_owned()
        )));
    }

    #[test]
    fn live_in_queue_rejects_terminal_states_and_boss_sentinels() {
        for state in [
            Some("failed"),
            Some("pending_failure"),
            Some("cancelled"),
            Some("merged"),
            Some(TRUNK_INTENT_AWAITING_RESUBMIT),
            Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT),
            Some(TRUNK_INTENT_SUBMIT_FAILED),
            Some(TRUNK_INTENT_WITHDRAW),
        ] {
            assert!(
                !intent_is_live_in_queue(state),
                "{state:?} must not be reported as already enqueued",
            );
        }
    }

    // ── awaiting_resubmit / superseded_by_conflict sentinel transitions ────

    fn test_db() -> WorkDb {
        WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap()
    }

    fn seed_active_intent(db: &WorkDb, name: &str) -> String {
        let product = crate::test_support::create_test_product_named(db, name);
        let task = crate::test_support::create_test_chore_manual(db, product.id.clone(), name);
        db.insert_trunk_merge_intent(
            crate::work::TrunkMergeIntentInsertInput::builder()
                .work_item_id(task.id.clone())
                .pr_url("https://github.com/brianduff/flunge/pull/1")
                .pr_number(1)
                .repo("brianduff/flunge")
                .target_branch("main")
                .build(),
        )
        .unwrap()
        .unwrap();
        task.id
    }

    fn last_trunk_state(db: &WorkDb, work_item_id: &str) -> Option<String> {
        db.get_active_trunk_merge_intent(work_item_id)
            .unwrap()
            .unwrap()
            .last_trunk_state
    }

    #[test]
    fn awaiting_resubmit_flips_an_evicted_intent() {
        let db = test_db();
        let work_item_id = seed_active_intent(&db, "evicted");
        let intent = db.get_active_trunk_merge_intent(&work_item_id).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        mark_trunk_intent_awaiting_resubmit(&db, &work_item_id, &["failed", "pending_failure"]);

        assert_eq!(
            last_trunk_state(&db, &work_item_id).as_deref(),
            Some(TRUNK_INTENT_AWAITING_RESUBMIT)
        );
    }

    #[test]
    fn awaiting_resubmit_flips_a_conflict_superseded_intent() {
        let db = test_db();
        let work_item_id = seed_active_intent(&db, "conflicted");
        let intent = db.get_active_trunk_merge_intent(&work_item_id).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .unwrap();

        mark_trunk_intent_awaiting_resubmit(&db, &work_item_id, &[TRUNK_INTENT_SUPERSEDED_BY_CONFLICT]);

        assert_eq!(
            last_trunk_state(&db, &work_item_id).as_deref(),
            Some(TRUNK_INTENT_AWAITING_RESUBMIT)
        );
    }

    /// Regression guard: a caller must not be able to advance a sub-state it
    /// doesn't own — e.g. `conflict_watch::on_resolved`'s call (scoped to
    /// `TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`) must not clobber an active
    /// eviction episode, and vice versa. Without the `allowed_from` scoping
    /// this would resubmit a PR whose eviction fix hasn't landed yet.
    #[test]
    fn awaiting_resubmit_does_not_advance_a_sub_state_the_caller_does_not_own() {
        let db = test_db();
        let work_item_id = seed_active_intent(&db, "eviction-owned");
        let intent = db.get_active_trunk_merge_intent(&work_item_id).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        // conflict_watch::on_resolved's call — scoped to the conflict
        // sub-state only, so it must not touch an eviction-owned intent.
        mark_trunk_intent_awaiting_resubmit(&db, &work_item_id, &[TRUNK_INTENT_SUPERSEDED_BY_CONFLICT]);

        assert_eq!(
            last_trunk_state(&db, &work_item_id).as_deref(),
            Some("failed"),
            "an unrelated conflict resolution must not resubmit a PR whose eviction fix hasn't landed",
        );
    }

    #[test]
    fn awaiting_resubmit_is_a_no_op_for_a_live_or_missing_intent() {
        let db = test_db();
        let work_item_id = seed_active_intent(&db, "live");
        let intent = db.get_active_trunk_merge_intent(&work_item_id).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "testing").unwrap();

        mark_trunk_intent_awaiting_resubmit(&db, &work_item_id, &["failed", "pending_failure"]);
        assert_eq!(last_trunk_state(&db, &work_item_id).as_deref(), Some("testing"));

        // No active intent at all — must not panic or error.
        mark_trunk_intent_awaiting_resubmit(&db, "no_such_work_item", &["failed", "pending_failure"]);
    }

    #[test]
    fn superseded_by_conflict_flips_a_live_intent() {
        let db = test_db();
        let work_item_id = seed_active_intent(&db, "queued");

        mark_trunk_intent_superseded_by_conflict(&db, &work_item_id);

        assert_eq!(
            last_trunk_state(&db, &work_item_id).as_deref(),
            Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
        );
    }

    #[test]
    fn superseded_by_conflict_does_not_clobber_an_eviction_or_a_pending_resubmit() {
        let db = test_db();
        for state in ["failed", "pending_failure", TRUNK_INTENT_AWAITING_RESUBMIT] {
            let work_item_id = seed_active_intent(&db, &format!("guarded-{state}"));
            let intent = db.get_active_trunk_merge_intent(&work_item_id).unwrap().unwrap();
            db.record_trunk_merge_intent_state(&intent.id, state).unwrap();

            mark_trunk_intent_superseded_by_conflict(&db, &work_item_id);

            assert_eq!(
                last_trunk_state(&db, &work_item_id).as_deref(),
                Some(state),
                "state {state:?} must not be overwritten by a conflict detection",
            );
        }
    }
}
