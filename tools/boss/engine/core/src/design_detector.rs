//! Design-doc auto-population from PR file scans.
//!
//! When a `kind=design` task's worker opens a PR, or that PR merges,
//! the engine scans the PR's changed files for a single markdown file
//! under any product's `docs/designs/` OR `docs/design-docs/` directory
//! (e.g. `tools/boss/docs/designs/`, `tools/checkleft/docs/designs/`, or
//! flunge's `docs/design-docs/` — repos vary in which of the two directory
//! names they use for the same convention, and both are treated as
//! equivalent). If exactly one match is found, it becomes the project's
//! design-doc pointer. Zero matches or multiple matches skip
//! auto-population with a logged warning and an operator-visible
//! `[doc-detector]` line appended to the task's description.
//!
//! Two entry points, called from their respective trigger modules:
//!
//! - [`on_design_pr_detected`] — fired when `tasks.pr_url` is set for
//!   a `kind=design` task (the `in_review` transition). Populates the
//!   project's design-doc pointer when it is unset, or updates only
//!   `design_doc_branch` when it is already set. Uses the PR's **head**
//!   branch (e.g. `boss/exec_*`) so the viewer can fetch the doc while
//!   the PR is still open. The `raw_content_url` builder percent-encodes
//!   `/` as `%2F` in the branch's own path segment so slashed branch
//!   names round-trip correctly through `raw.githubusercontent.com`.
//! - [`on_design_pr_merged`] — fired when `mark_chore_pr_merged`
//!   transitions a `kind=design` task to `done`. If the project
//!   already has a path, only the branch is updated to the PR's base
//!   branch (typically `main`). If the project has no path yet, the
//!   full pointer is written.

use anyhow::Result;

use crate::work::WorkDb;
use boss_protocol::SetProjectDesignDocInput;

/// Metadata extracted from `gh pr view --json files,headRefName,baseRefName`.
#[derive(Default)]
pub(crate) struct PrScanResult {
    /// The single design-doc path found in the PR, or `None` if zero
    /// or multiple design docs were present.
    pub(crate) doc_path: Option<String>,
    /// The primary changed document when the PR is doc-only: every changed
    /// file is documentation per [`boss_work_db::is_doc_only_change_set`], the
    /// same classification that skips the automatic review guide. `None` for
    /// any PR that also changes a non-document file. See
    /// [`doc_only_primary_path`] for how one file is chosen when several
    /// changed. A per-task consumer
    /// uses it only when [`Self::doc_path`] found nothing and the
    /// `doc_link_doc_only_prs` flag is on; see [`Self::task_doc_path`].
    pub(crate) doc_only_path: Option<String>,
    /// Head branch name (e.g. `boss/exec_18b07a506d2518d0_1b`).
    pub(crate) head_ref_name: Option<String>,
    /// Base branch name (e.g. `main`).
    pub(crate) base_ref_name: Option<String>,
}

impl PrScanResult {
    /// The doc to attach to a work item's own pointer: the doc matched by
    /// path convention, else (when `doc_only_enabled`) the primary changed
    /// document of a doc-only PR. A mixed code + doc PR never takes the
    /// second branch because `doc_only_path` is `None` for it.
    pub(crate) fn task_doc_path(&self, doc_only_enabled: bool) -> Option<String> {
        self.doc_path
            .clone()
            .or_else(|| doc_only_enabled.then(|| self.doc_only_path.clone()).flatten())
    }
}

/// Whether the doc-only doc-link rule is on. The flag is mirrored into the
/// database so the detector, which only holds a [`WorkDb`], can read it;
/// the rule defaults on when the mirror cannot be read.
fn doc_only_link_enabled(work_db: &WorkDb) -> bool {
    work_db.doc_link_doc_only_prs_enabled().unwrap_or_else(|err| {
        tracing::warn!(
            ?err,
            "doc detector: failed to read doc_link_doc_only_prs; assuming enabled"
        );
        true
    })
}

/// Fired by `completion::finalize_pr_transition` (target = `InReview`)
/// when the work item is `kind=design` with a `project_id`.
///
/// Scans the PR's changed files for a design-doc markdown file under any
/// product's `docs/designs/` or `docs/design-docs/` directory. On a single
/// match, populates (or updates) the project's design-doc pointer using the PR's **head** branch so
/// the in-app viewer can fetch the doc from the PR branch while the PR
/// is still open. The `raw_content_url` builder percent-encodes `/` as
/// `%2F` in the branch's own path segment so slashed branch names like
/// `boss/exec_*` round-trip correctly through `raw.githubusercontent.com`,
/// which takes the ref as a path segment rather than a query parameter.
///
/// [`WorkDb::sync_project_design_doc_from_detector`] is used for the
/// initial (pointer-is-NULL) case; it is a no-op when the path is already
/// set, at which point only `design_doc_branch` is updated.
pub async fn on_design_pr_detected(work_db: &WorkDb, task_id: &str, product_id: &str, project_id: &str, pr_url: &str) {
    let scan = match scan_pr(
        task_id,
        pr_url,
        work_db.doc_only_manifest_pairing_enabled().unwrap_or(true),
    )
    .await
    {
        Some(s) => s,
        None => return,
    };
    let Some(path) = scan.doc_path else {
        // doc_path could not be determined (zero or ambiguous matches in the PR).
        // The underlying WARN is trace-only, so append an operator-visible
        // note to the task's description (same mechanism as the
        // `[engine-reconcile]` audit lines) — otherwise this class of miss
        // is invisible outside engine logs.
        if let Err(err) = crate::reconcile_audit::append_description_line(
            work_db,
            task_id,
            &format!(
                "\n{} no design-doc pointer auto-populated for this PR — zero or ambiguous \
             docs/designs/*.md or docs/design-docs/*.md matches among the changed files. Add/rename \
             the doc file and re-push, or set the pointer manually with `boss project set-design-doc`.",
                crate::reconcile_audit::DOC_DETECTOR_MARKER,
            ),
        ) {
            tracing::warn!(
                task_id,
                project_id,
                pr_url,
                ?err,
                "design detector: failed to append doc-detector miss note to task description"
            );
        }
        // Still update design_doc_branch to the PR head branch so the in-app
        // viewer fetches from the live PR branch while it is open — provided
        // the project already has a path set. set_project_design_doc with
        // design_doc_path=None is a branch-only update and leaves an existing
        // NULL path as NULL, so it is safe to call unconditionally here.
        if let Some(head_branch) = scan.head_ref_name {
            let input = SetProjectDesignDocInput {
                project_id: project_id.to_owned(),
                design_doc_path: None,
                design_doc_branch: Some(head_branch.clone()),
                design_doc_repo_remote_url: None,
                unset: false,
            };
            match work_db.set_project_design_doc(input) {
                Ok(_) => tracing::debug!(
                    task_id,
                    project_id,
                    pr_url,
                    branch = head_branch,
                    "design detector: doc path not determined from PR; \
                     updated design_doc_branch to PR head (in_review)"
                ),
                Err(err) => tracing::warn!(
                    task_id,
                    project_id,
                    pr_url,
                    ?err,
                    "design detector: doc path not determined from PR; \
                     failed to update design_doc_branch to PR head"
                ),
            }
        } else {
            tracing::debug!(
                task_id,
                project_id,
                pr_url,
                "design detector: doc path not determined from PR and head ref unknown; \
                 skipping (in_review)"
            );
        }
        return;
    };
    let repo_remote_url = resolve_product_repo(work_db, task_id, product_id);
    // Use the head branch (e.g. `boss/exec_*`) so the in-app viewer can
    // fetch the doc from the PR branch while the PR is still open. The
    // raw_content_url builder encodes `/` as `%2F` in the branch's own
    // path segment so slashed branch names round-trip correctly.
    let head_ref_name = scan.head_ref_name;
    let branch = head_ref_name.as_deref();
    // Captured for the cross-doc comment migration below; the Ok(false)
    // arm of the match moves `head_ref_name`.
    let migration_branch = head_ref_name.clone();
    let migration_repo = repo_remote_url.clone();
    let migration_path = path.clone();
    match work_db.sync_project_design_doc_from_detector(project_id, repo_remote_url.as_deref(), branch, &path) {
        Ok(true) => {
            tracing::info!(
                task_id,
                project_id,
                pr_url,
                path,
                branch,
                "design detector: populated project design-doc pointer (in_review)"
            );
        }
        Ok(false) => {
            // Path was already set — update design_doc_branch to the PR head
            // branch so the in-app viewer fetches from the live PR branch
            // while the PR is still open.
            if let Some(head_branch) = head_ref_name {
                let input = SetProjectDesignDocInput {
                    project_id: project_id.to_owned(),
                    design_doc_path: None,
                    design_doc_branch: Some(head_branch.clone()),
                    design_doc_repo_remote_url: None,
                    unset: false,
                };
                match work_db.set_project_design_doc(input) {
                    Ok(_) => {
                        tracing::info!(
                            task_id,
                            project_id,
                            pr_url,
                            branch = head_branch,
                            "design detector: updated design-doc branch to PR head branch (in_review)"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            task_id,
                            project_id,
                            pr_url,
                            ?err,
                            "design detector: failed to update design-doc branch to PR head branch"
                        );
                    }
                }
            } else {
                tracing::debug!(
                    task_id,
                    project_id,
                    pr_url,
                    "design detector: project already has a design-doc pointer, head branch unknown; skipping (in_review)"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                task_id,
                project_id,
                pr_url,
                ?err,
                "design detector: failed to write design-doc pointer (in_review)"
            );
        }
    }

    // Cross-doc comment migration (design § "Comments on PR-backed docs").
    // Re-key the work item's active comments to the new
    // `pr_doc:<repo>:<branch>:<path>` artifact so they travel with the doc;
    // the originals are soft-resolved for the trail. Re-anchoring against the
    // PR's doc text is deferred to the renderer's next load (the engine can't
    // render markdown to plain text), so `new_plain_text` is `None`. No-op
    // when the work item has no active comments. Idempotent on repeated
    // `in_review` polls: once migrated the originals are `resolved`, so a
    // later call finds nothing active to migrate.
    if let (Some(repo), Some(branch)) = (migration_repo.as_deref(), migration_branch.as_deref()) {
        let artifact_id = format!("pr_doc:{repo}:{branch}:{migration_path}");
        let config = crate::comments_anchor::CommentFuzzyConfig::from_env();
        match work_db.migrate_work_item_comments_to_pr_doc(task_id, &artifact_id, None, 0, &config) {
            Ok(n) if n > 0 => tracing::info!(
                task_id,
                project_id,
                artifact_id,
                migrated = n,
                "design detector: migrated work-item comments to pr_doc artifact (in_review)"
            ),
            Ok(_) => {}
            Err(err) => tracing::warn!(
                task_id,
                project_id,
                ?err,
                "design detector: failed to migrate work-item comments to pr_doc artifact"
            ),
        }
    }
}

/// Fired by `merge_poller::mark_merged` when the work item is
/// `kind=design` with a `project_id`.
///
/// Behaviour depends on whether the project's `design_doc_path` is
/// already set:
///
/// - **Path already set** (from the in_review detector or a prior
///   manual edit): update only `design_doc_branch` to `base_ref_name`
///   (typically `"main"`), so consumers know the doc is now on the
///   default branch. The path and repo URL are left unchanged.
/// - **Path not yet set**: scan the PR files and write the full
///   pointer with `branch = base_ref_name`.
///
/// Uses [`WorkDb::set_project_design_doc`] (last-writer-wins) in both
/// branches because the doc is now on main — this is authoritative.
pub async fn on_design_pr_merged(
    work_db: &WorkDb,
    task_id: &str,
    product_id: &str,
    project_id: &str,
    pr_url: &str,
    base_ref_name: Option<&str>,
) {
    // Check whether the project already has a design-doc path set.
    let existing_path = match work_db.get_project(project_id) {
        Ok(project) => project.design_doc_path,
        Err(err) => {
            tracing::warn!(
                task_id,
                project_id,
                ?err,
                "design detector: failed to fetch project for merge update"
            );
            return;
        }
    };

    if let Some(path) = existing_path {
        // Path already set — update only the branch to main.
        let input = SetProjectDesignDocInput {
            project_id: project_id.to_owned(),
            design_doc_path: None, // keep existing path
            design_doc_branch: base_ref_name.map(str::to_owned),
            design_doc_repo_remote_url: None, // keep existing repo
            unset: false,
        };
        match work_db.set_project_design_doc(input) {
            Ok(_) => {
                tracing::info!(
                    task_id,
                    project_id,
                    pr_url,
                    path,
                    branch = base_ref_name,
                    "design detector: updated design-doc branch to main after merge"
                );
            }
            Err(err) => {
                tracing::warn!(
                    task_id,
                    project_id,
                    pr_url,
                    ?err,
                    "design detector: failed to update design-doc branch after merge"
                );
            }
        }
        return;
    }

    // Path not set — scan the PR files and write the full pointer.
    let scan = match scan_pr(
        task_id,
        pr_url,
        work_db.doc_only_manifest_pairing_enabled().unwrap_or(true),
    )
    .await
    {
        Some(s) => s,
        None => return,
    };
    let Some(path) = scan.doc_path else {
        return;
    };
    let repo_remote_url = resolve_product_repo(work_db, task_id, product_id);
    let effective_branch = base_ref_name.or(scan.base_ref_name.as_deref()).map(str::to_owned);

    let input = SetProjectDesignDocInput {
        project_id: project_id.to_owned(),
        design_doc_path: Some(path.clone()),
        design_doc_branch: effective_branch.clone(),
        design_doc_repo_remote_url: repo_remote_url,
        unset: false,
    };
    match work_db.set_project_design_doc(input) {
        Ok(_) => {
            tracing::info!(
                task_id,
                project_id,
                pr_url,
                path,
                branch = effective_branch.as_deref(),
                "design detector: populated project design-doc pointer after merge"
            );
        }
        Err(err) => {
            tracing::warn!(
                task_id,
                project_id,
                pr_url,
                ?err,
                "design detector: failed to write design-doc pointer after merge"
            );
        }
    }
}

/// Per-task analogue of [`on_design_pr_detected`]. Fired on the
/// `in_review` transition for **every** work-item kind. Scans the PR's
/// changed files for a single `docs/designs/*.md`, `docs/design-docs/*.md`,
/// `docs/investigations/*.md`, or `docs/postmortems/*.md` and populates
/// the task's own `doc_*` columns (or, when already set, updates
/// `doc_branch` to the PR **head** branch so the in-app viewer can fetch
/// the doc while the PR is open). When the PR changes only documentation
/// and no such conventional doc is found, the PR's primary changed document
/// is attached instead (see [`PrScanResult::doc_only_path`]).
pub async fn on_task_doc_pr_detected(work_db: &WorkDb, task_id: &str, product_id: &str, pr_url: &str) {
    let scan = match scan_pr_for_task_doc(
        task_id,
        pr_url,
        work_db.doc_only_manifest_pairing_enabled().unwrap_or(true),
    )
    .await
    {
        Some(s) => s,
        None => return,
    };
    apply_task_doc_scan(work_db, task_id, product_id, pr_url, scan);
}

pub(crate) fn apply_task_doc_scan(work_db: &WorkDb, task_id: &str, product_id: &str, pr_url: &str, scan: PrScanResult) {
    let Some(path) = scan.task_doc_path(doc_only_link_enabled(work_db)) else {
        // doc_path could not be determined. The underlying WARN is
        // trace-only, so append an operator-visible note to the task's
        // description (same mechanism as the `[engine-reconcile]` audit
        // lines).
        if let Err(err) = crate::reconcile_audit::append_description_line(
            work_db,
            task_id,
            &format!(
                "\n{} no doc pointer auto-populated for this PR — zero or ambiguous \
             docs/designs/*.md, docs/design-docs/*.md, docs/investigations/*.md, or \
             docs/postmortems/*.md matches among the changed files. Add/rename the doc file and \
             re-push, or set the pointer manually with `boss task set-doc`.",
                crate::reconcile_audit::DOC_DETECTOR_MARKER,
            ),
        ) {
            tracing::warn!(
                task_id,
                product_id,
                pr_url,
                ?err,
                "doc detector: failed to append doc-detector miss note to task description"
            );
        }
        // Still update doc_branch to the PR head so the viewer fetches from
        // the live branch while the PR is open.
        if let Some(head_branch) = scan.head_ref_name {
            match work_db.set_task_doc_pointer(task_id, None, Some(&head_branch), None) {
                Ok(_) => tracing::debug!(
                    task_id,
                    product_id,
                    pr_url,
                    branch = head_branch,
                    "doc detector: doc path not determined from PR; \
                     updated doc_branch to PR head (in_review)"
                ),
                Err(err) => tracing::warn!(
                    task_id,
                    product_id,
                    pr_url,
                    ?err,
                    "doc detector: doc path not determined from PR; \
                     failed to update doc_branch to PR head"
                ),
            }
        } else {
            tracing::debug!(
                task_id,
                product_id,
                pr_url,
                "doc detector: doc path not determined from PR and head ref unknown; \
                 skipping (in_review)"
            );
        }
        return;
    };
    let repo_remote_url = resolve_product_repo(work_db, task_id, product_id);
    let head_ref_name = scan.head_ref_name;
    let branch = head_ref_name.as_deref();
    match work_db.sync_task_doc_pointer_from_detector(task_id, repo_remote_url.as_deref(), branch, &path) {
        Ok(true) => {
            tracing::info!(
                task_id,
                product_id,
                pr_url,
                path,
                branch,
                "doc detector: populated task doc pointer (in_review)"
            );
        }
        Ok(false) => {
            // Path already set — update the branch to the PR head branch so
            // the in-app viewer fetches from the live PR branch while open.
            if let Some(head_branch) = head_ref_name {
                match work_db.set_task_doc_pointer(task_id, None, Some(&head_branch), None) {
                    Ok(_) => tracing::info!(
                        task_id,
                        product_id,
                        pr_url,
                        branch = head_branch,
                        "doc detector: updated task doc branch to PR head branch (in_review)"
                    ),
                    Err(err) => tracing::warn!(
                        task_id,
                        product_id,
                        pr_url,
                        ?err,
                        "doc detector: failed to update task doc branch to PR head branch"
                    ),
                }
            } else {
                tracing::debug!(
                    task_id,
                    product_id,
                    pr_url,
                    "doc detector: task already has a doc pointer, head branch unknown; skipping (in_review)"
                );
            }
        }
        Err(err) => {
            tracing::warn!(
                task_id,
                product_id,
                pr_url,
                ?err,
                "doc detector: failed to write task doc pointer (in_review)"
            );
        }
    }
}

/// Per-task analogue of [`on_design_pr_merged`]. Fired when any work
/// item's PR merges. If the task already has a `doc_path`, only
/// `doc_branch` is updated to the PR's base branch (typically `"main"`);
/// otherwise the PR is scanned and the full pointer written.
pub async fn on_task_doc_pr_merged(
    work_db: &WorkDb,
    task_id: &str,
    product_id: &str,
    pr_url: &str,
    base_ref_name: Option<&str>,
) {
    let existing_path = match work_db.task_doc_path(task_id) {
        Ok(path) => path,
        Err(err) => {
            tracing::warn!(
                task_id,
                product_id,
                ?err,
                "doc detector: failed to read task doc pointer for merge update"
            );
            return;
        }
    };

    if existing_path.is_some() {
        match work_db.set_task_doc_pointer(task_id, None, base_ref_name, None) {
            Ok(_) => tracing::info!(
                task_id,
                product_id,
                pr_url,
                branch = base_ref_name,
                "doc detector: updated task doc branch to main after merge"
            ),
            Err(err) => tracing::warn!(
                task_id,
                product_id,
                pr_url,
                ?err,
                "doc detector: failed to update task doc branch after merge"
            ),
        }
        return;
    }

    let scan = match scan_pr_for_task_doc(
        task_id,
        pr_url,
        work_db.doc_only_manifest_pairing_enabled().unwrap_or(true),
    )
    .await
    {
        Some(s) => s,
        None => return,
    };
    let Some(path) = scan.task_doc_path(doc_only_link_enabled(work_db)) else {
        return;
    };
    let repo_remote_url = resolve_product_repo(work_db, task_id, product_id);
    let effective_branch = base_ref_name.or(scan.base_ref_name.as_deref());
    match work_db.set_task_doc_pointer(task_id, repo_remote_url.as_deref(), effective_branch, Some(&path)) {
        Ok(_) => tracing::info!(
            task_id,
            product_id,
            pr_url,
            path,
            branch = effective_branch,
            "doc detector: populated task doc pointer after merge"
        ),
        Err(err) => tracing::warn!(
            task_id,
            product_id,
            pr_url,
            ?err,
            "doc detector: failed to write task doc pointer after merge"
        ),
    }
}

/// Resolve the repo_remote_url for a product, returning `None` if the
/// product is not found or has no repo (causes the design-doc pointer
/// to fall back to the product default on resolution).
fn resolve_product_repo(work_db: &WorkDb, task_id: &str, product_id: &str) -> Option<String> {
    match work_db.get_product(product_id) {
        Ok(Some(product)) => product.repo_remote_url,
        Ok(None) => {
            tracing::warn!(
                task_id,
                product_id,
                "design detector: product not found; design-doc repo_remote_url will be null"
            );
            None
        }
        Err(err) => {
            tracing::warn!(
                task_id,
                product_id,
                ?err,
                "design detector: failed to fetch product; design-doc repo_remote_url will be null"
            );
            None
        }
    }
}

/// Call `gh pr view <pr_url> --json files,headRefName,baseRefName` and
/// parse the result. `head_ref_name` carries the PR branch for open PRs;
/// `base_ref_name` carries the target branch used on merge. Returns `None`
/// on tool failures; warnings are logged internally.
pub(crate) async fn scan_pr(task_id: &str, pr_url: &str, pairing: bool) -> Option<PrScanResult> {
    match do_scan_pr(pr_url, pairing).await {
        Ok(result) => Some(result),
        Err(err) => {
            tracing::warn!(task_id, pr_url, ?err, "design detector: failed to scan PR files");
            None
        }
    }
}

/// Like [`scan_pr`] but selects the doc among the PR's changed files with
/// the per-task matcher (`docs/designs/*.md`, `docs/investigations/*.md`,
/// OR `docs/postmortems/*.md`). Used by the per-task detector, which
/// runs for every work-item kind.
pub(crate) async fn scan_pr_for_task_doc(task_id: &str, pr_url: &str, pairing: bool) -> Option<PrScanResult> {
    match fetch_pr_view_json(pr_url).await {
        Ok(root) => Some(parse_pr_scan_matching_with_pairing(
            &root,
            is_per_task_doc_path,
            "docs/designs/*.md, docs/design-docs/*.md, docs/investigations/*.md, or docs/postmortems/*.md",
            pairing,
        )),
        Err(err) => {
            tracing::warn!(task_id, pr_url, ?err, "doc detector: failed to scan PR files");
            None
        }
    }
}

async fn do_scan_pr(pr_url: &str, pairing: bool) -> Result<PrScanResult> {
    let root = fetch_pr_view_json(pr_url).await?;
    Ok(if pairing {
        parse_pr_scan(&root)
    } else {
        parse_pr_scan_matching_with_pairing(&root, is_design_doc_path, "design document", false)
    })
}

/// Run `gh pr view <pr_url> --json files,headRefName,baseRefName` and
/// parse stdout into a JSON value. Shared by the design and per-task doc
/// scans so the gh shell-out lives in exactly one place; the doc-selection
/// logic differs only in which [`parse_pr_scan_matching`] matcher each
/// caller applies. Delegates the shellout/parse boilerplate to
/// [`boss_github::pr_files::fetch_pr_view_json`], shared with `runner.rs`.
async fn fetch_pr_view_json(pr_url: &str) -> Result<serde_json::Value> {
    boss_gh_telemetry::scope(
        boss_gh_telemetry::callers::DESIGN_DETECTOR,
        boss_github::pr_files::fetch_pr_view_json(pr_url, "files,headRefName,baseRefName"),
    )
    .await
}

/// Pure parse of the `gh pr view --json files,headRefName,baseRefName`
/// JSON into a [`PrScanResult`]. Kept separate from [`do_scan_pr`] so the
/// gh shell-out stays in `do_scan_pr` and the selection/extraction logic
/// is unit-testable without invoking `gh`.
///
/// - `head_ref_name`/`base_ref_name`: the corresponding string fields, with
///   missing keys and empty strings both mapped to `None`.
/// - `doc_path`: the single design-doc path among `files[].path` (per
///   [`is_design_doc_path`]). Zero or multiple matches yield `None`. A
///   missing or non-array `files` key is treated as zero matches.
pub(crate) fn parse_pr_scan(root: &serde_json::Value) -> PrScanResult {
    parse_pr_scan_matching(root, is_design_doc_path, "docs/designs/*.md or docs/design-docs/*.md")
}

/// Generic core of [`parse_pr_scan`]: extract the head/base ref names and
/// select the single doc among `files[].path` that satisfies `matcher`.
/// `doc_label` names the matched shape in the zero/multiple-match
/// warnings so the design path and the project-less (investigation) path
/// log an accurate hint. Zero or multiple matches yield `doc_path =
/// None`; a missing/non-array `files` key is treated as zero matches.
///
/// When a PR contains multiple matching files (e.g. a newly-added design
/// doc alongside a modified `main.md` index), the ambiguity is resolved
/// by preferring files with `changeType = "ADDED"`. If exactly one ADDED
/// file matches, it is selected. If multiple ADDED files match, or if no
/// ADDED file matches among the multiple candidates, `doc_path` is `None`.
pub(crate) fn parse_pr_scan_matching(
    root: &serde_json::Value,
    matcher: impl Fn(&str) -> bool,
    doc_label: &str,
) -> PrScanResult {
    parse_pr_scan_matching_with_pairing(root, matcher, doc_label, true)
}

fn parse_pr_scan_matching_with_pairing(
    root: &serde_json::Value,
    matcher: impl Fn(&str) -> bool,
    doc_label: &str,
    pairing: bool,
) -> PrScanResult {
    let head_ref_name = root
        .get("headRefName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let base_ref_name = root
        .get("baseRefName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    // Collect (path, is_added) pairs for every file that satisfies `matcher`.
    // `is_added` is true when the file's `changeType` field is "ADDED"; this
    // lets us disambiguate newly-created design docs from pre-existing files
    // that were only incidentally modified in the same PR.
    let all_paths: Vec<&str> = root
        .get("files")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| f.get("path").and_then(|p| p.as_str()))
                .collect()
        })
        .unwrap_or_default();
    let matches: Vec<(String, bool)> = root
        .get("files")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|f| {
                    let path = f.get("path").and_then(|p| p.as_str()).map(str::to_owned)?;
                    if !matcher(&path) {
                        return None;
                    }
                    let is_added = f.get("changeType").and_then(|ct| ct.as_str()) == Some("ADDED");
                    Some((path, is_added))
                })
                .collect()
        })
        .unwrap_or_default();

    let doc_path = match matches.len() {
        1 => Some(matches.into_iter().next().unwrap().0),
        0 => {
            tracing::warn!(
                doc_label,
                "doc detector: no matching doc file in PR changed files; \
                 doc pointer not updated — add the file and re-push"
            );
            None
        }
        n => {
            let mut paired: Vec<String> = matches
                .iter()
                .filter(|(p, _)| pairing && boss_work_db::has_sibling_attentions_manifest(p, &all_paths))
                .map(|(p, _)| p.clone())
                .collect();
            if paired.len() == 1 {
                let path = paired.remove(0);
                tracing::info!(
                    doc_label,
                    path,
                    total_matches = n,
                    "doc detector: multiple matching doc files in PR; \
                     disambiguated by sibling questions manifest"
                );
                Some(path)
            } else {
                // Multiple matches. Try to resolve the ambiguity by preferring the
                // single file with changeType="ADDED": in a typical design PR the
                // new design doc is the ADDED file, while any other matching .md
                // (e.g. a main.md index updated to link to it) is MODIFIED.
                let mut added: Vec<String> = matches
                    .into_iter()
                    .filter_map(|(p, is_added)| if is_added { Some(p) } else { None })
                    .collect();
                match added.len() {
                    1 => {
                        let path = added.remove(0);
                        tracing::info!(
                            doc_label,
                            path,
                            total_matches = n,
                            "doc detector: multiple matching doc files in PR; \
                             disambiguated by changeType=ADDED"
                        );
                        Some(path)
                    }
                    _ => {
                        tracing::warn!(
                            count = n,
                            doc_label,
                            "doc detector: multiple matching doc files in PR; \
                             skipping auto-populate"
                        );
                        None
                    }
                }
            }
        }
    };

    PrScanResult {
        doc_path,
        doc_only_path: doc_only_primary_path(root, &matcher, pairing),
        head_ref_name,
        base_ref_name,
    }
}

/// `gh pr view --json files` returns at most this many files; a list that
/// long may be truncated, so it cannot prove the PR is doc-only.
const GH_PR_FILES_LIMIT: usize = 100;

/// The primary changed document of a doc-only PR, or `None` when the PR is
/// not doc-only. A PR is doc-only when it changed files and every one is
/// documentation per [`boss_work_db::is_doc_only_change_set`] — the review
/// guide's classification, including a `<stem>.attentions.json` questions
/// manifest paired with a changed Markdown document of the same base name —
/// and the file list is known to be complete. Questions manifests are never
/// candidates for the document link themselves. This is the only gate: the
/// task's kind, its title, and the doc's directory are never consulted.
///
/// A work item's doc link holds one document, so when several documents
/// changed one is chosen by a fixed rule:
/// 1. documents accompanied by their sibling questions manifest are preferred,
///    so the link follows the design whose open questions changed with it;
/// 2. documents under a conventional location (`matcher`: designs,
///    investigations, postmortems) are preferred over other documents;
/// 3. among the candidates, a newly added document wins over a modified one;
/// 4. then the document with the most changed lines (additions + deletions);
/// 5. then the lexicographically first path, so the choice is deterministic.
fn doc_only_primary_path(root: &serde_json::Value, matcher: impl Fn(&str) -> bool, pairing: bool) -> Option<String> {
    struct Changed<'a> {
        path: &'a str,
        paired: bool,
        conventional: bool,
        added: bool,
        churn: u64,
    }
    let files = root.get("files")?.as_array()?;
    if files.is_empty() || files.len() >= GH_PR_FILES_LIMIT {
        return None;
    }
    let paths: Vec<&str> = files
        .iter()
        .map(|file| file.get("path").and_then(serde_json::Value::as_str))
        .collect::<Option<Vec<_>>>()?;
    if !(if pairing {
        boss_work_db::is_doc_only_change_set(&paths)
    } else {
        paths.iter().all(|path| boss_work_db::is_doc_only_path(path))
    }) {
        return None;
    }
    let mut changed = Vec::with_capacity(files.len());
    for (file, path) in files.iter().zip(paths.iter().copied()) {
        if !boss_work_db::is_doc_only_path(path) {
            continue;
        }
        let lines = |key: &str| file.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0);
        changed.push(Changed {
            path,
            paired: pairing && boss_work_db::has_sibling_attentions_manifest(path, &paths),
            conventional: matcher(path),
            added: file.get("changeType").and_then(|ct| ct.as_str()) == Some("ADDED"),
            churn: lines("additions") + lines("deletions"),
        });
    }
    changed
        .into_iter()
        .min_by(|a, b| {
            b.paired
                .cmp(&a.paired)
                .then(b.conventional.cmp(&a.conventional))
                .then(b.added.cmp(&a.added))
                .then(b.churn.cmp(&a.churn))
                .then(a.path.cmp(b.path))
        })
        .map(|c| c.path.to_owned())
}

/// Return `true` when `path` is a direct-child markdown file of any
/// `docs/<segment>/` directory, regardless of the leading product
/// prefix. For `segment = "designs"`:
/// - `tools/boss/docs/designs/foo.md`        → true
/// - `tools/checkleft/docs/designs/foo.md`   → true
/// - `docs/designs/foo.md`                   → true
/// - `tools/boss/docs/designs/sub/foo.md`    → false (sub-directory)
/// - `tools/boss/docs/other/foo.md`          → false (wrong segment)
fn is_doc_path_under(path: &str, segment: &str) -> bool {
    let prefix = format!("docs/{segment}/");
    let mid = format!("/docs/{segment}/");
    // Locate `docs/<segment>/` preceded by `/` or at the very start.
    let rest = if let Some(rest) = path.strip_prefix(prefix.as_str()) {
        rest
    } else if let Some((_, rest)) = path.split_once(mid.as_str()) {
        rest
    } else {
        return false;
    };
    // Only direct children — no sub-directories.
    !rest.contains('/') && (rest.ends_with(".md") || rest.ends_with(".markdown"))
}

/// Direct-child markdown under any `docs/designs/` or `docs/design-docs/`
/// directory. Repos vary in which of the two directory names they use for
/// their design-doc convention — e.g. `tools/boss` and `tools/checkleft`
/// use `docs/designs/`, while flunge uses `docs/design-docs/` — so both
/// are treated as the same logical design-doc location.
fn is_design_doc_path(path: &str) -> bool {
    is_doc_path_under(path, "designs") || is_doc_path_under(path, "design-docs")
}

/// Direct-child markdown under any `docs/investigations/` directory —
/// where an investigation's deliverable doc lives (e.g.
/// `docs/investigations/foo.md`, `tools/boss/docs/investigations/foo.md`).
fn is_investigation_doc_path(path: &str) -> bool {
    is_doc_path_under(path, "investigations")
}

/// Direct-child markdown under any `docs/postmortems/` directory — where a
/// postmortem's deliverable doc lives (e.g. `docs/postmortems/foo.md`,
/// `tools/boss/docs/postmortems/incident-004-....md`).
fn is_postmortem_doc_path(path: &str) -> bool {
    is_doc_path_under(path, "postmortems")
}

/// Matches a per-task doc deliverable: a single `docs/designs/*.md`,
/// `docs/investigations/*.md`, or `docs/postmortems/*.md`. Used by the
/// per-task detector, which runs for every work-item kind.
fn is_per_task_doc_path(path: &str) -> bool {
    is_design_doc_path(path) || is_investigation_doc_path(path) || is_postmortem_doc_path(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_doc_path_matches_direct_child() {
        // Boss product directory.
        assert!(is_design_doc_path("tools/boss/docs/designs/my-feature.md"));
        assert!(is_design_doc_path(
            "tools/boss/docs/designs/boss-ci-buildkite-pipeline-mirroring-flunge.md"
        ));
        assert!(is_design_doc_path("tools/boss/docs/designs/x.markdown"));
        // Regression: non-boss product directories are also accepted.
        assert!(is_design_doc_path(
            "tools/checkleft/docs/designs/robust-change-detection-in-checkleft.md"
        ));
        assert!(is_design_doc_path("tools/flunge/docs/designs/flunge-auth.md"));
        // Root-level docs/designs/ (no product prefix).
        assert!(is_design_doc_path("docs/designs/top-level.md"));
    }

    /// Regression: flunge's repo convention is `docs/design-docs/`, not
    /// `docs/designs/`. Both directory names must resolve to the same
    /// logical design-doc location.
    #[test]
    fn design_doc_path_matches_design_docs_convention() {
        assert!(is_design_doc_path(
            "docs/design-docs/plan-recommendations-full-usefulness-pass.md"
        ));
        assert!(is_design_doc_path("tools/flunge/docs/design-docs/flunge-auth.md"));
        assert!(is_design_doc_path("docs/design-docs/x.markdown"));
    }

    #[test]
    fn design_doc_path_rejects_subdirectory() {
        // Only direct children of designs/ (or design-docs/) are matched.
        assert!(!is_design_doc_path("tools/boss/docs/designs/sub/doc.md"));
        assert!(!is_design_doc_path("tools/checkleft/docs/designs/sub/doc.md"));
        assert!(!is_design_doc_path("docs/design-docs/sub/doc.md"));
    }

    #[test]
    fn design_doc_path_rejects_wrong_segment() {
        assert!(!is_design_doc_path("tools/boss/docs/other/doc.md"));
        assert!(!is_design_doc_path("README.md"));
        // `prodocs/designs/` does NOT contain `/docs/designs/` as a
        // proper segment, so it must be rejected.
        assert!(!is_design_doc_path("prodocs/designs/doc.md"));
    }

    #[test]
    fn design_doc_path_rejects_non_markdown() {
        assert!(!is_design_doc_path("tools/boss/docs/designs/doc.txt"));
        assert!(!is_design_doc_path("tools/boss/docs/designs/doc.rs"));
        assert!(!is_design_doc_path("tools/checkleft/docs/designs/doc.txt"));
        assert!(!is_design_doc_path("docs/design-docs/doc.txt"));
    }

    /// Build a `files` array value from a list of paths, shaped like
    /// `gh pr view --json files` output (`[{"path": "..."}, ...]`).
    fn files_json(paths: &[&str]) -> serde_json::Value {
        serde_json::Value::Array(paths.iter().map(|p| serde_json::json!({ "path": p })).collect())
    }

    #[test]
    fn parse_pr_scan_single_design_doc_is_adopted() {
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/src/main.rs",
                "tools/boss/docs/designs/my-feature.md",
                "README.md",
            ]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path.as_deref(), Some("tools/boss/docs/designs/my-feature.md"));
    }

    #[test]
    fn parse_pr_scan_zero_design_docs_yields_none() {
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/src/main.rs",
                "README.md",
                "tools/boss/docs/other/notes.md",
            ]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
    }

    #[test]
    fn parse_pr_scan_multiple_design_docs_is_ambiguous_none() {
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/docs/designs/feature-a.md",
                "tools/checkleft/docs/designs/feature-b.md",
            ]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
    }

    /// Regression: the exact PR #794 changed-files shape — a
    /// flunge design PR using the repo's `docs/design-docs/` convention
    /// (not `docs/designs/`). Before this fix, `is_design_doc_path` never
    /// matched any of these paths, so the pointer was silently never
    /// populated no matter how the ADDED/MODIFIED disambiguation ran.
    #[test]
    fn parse_pr_scan_matches_flunge_design_docs_convention() {
        let root = serde_json::json!({
            "files": [
                {
                    "path": "docs/design-docs/plan-recommendations-full-usefulness-pass.md",
                    "changeType": "ADDED",
                },
                {
                    "path": "docs/design-docs/plan-recommendations-full-usefulness-pass.attentions.json",
                    "changeType": "ADDED",
                },
                {"path": "docs/design-docs/index.md", "changeType": "MODIFIED"},
            ],
            "headRefName": "boss/exec_18c16af0ccd3c140_164",
            "baseRefName": "main",
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(
            scan.doc_path.as_deref(),
            Some("docs/design-docs/plan-recommendations-full-usefulness-pass.md"),
            "should pick the single ADDED .md under docs/design-docs/, not the MODIFIED index.md"
        );
    }

    /// Regression: a design PR that adds a new doc AND modifies an
    /// existing main.md index. The ADDED file is the new design doc; the
    /// MODIFIED file is just the index being updated. Before this fix the
    /// scanner found two matches and returned None, preventing the pointer
    /// from being populated. With the fix, the single ADDED file wins.
    #[test]
    fn parse_pr_scan_prefers_added_file_over_modified_when_ambiguous() {
        let root = serde_json::json!({
            "files": [
                {"path": "tools/checkleft/docs/designs/checkleft-extensibility.attentions.json", "changeType": "ADDED"},
                {"path": "tools/checkleft/docs/designs/checkleft-extensibility.md", "changeType": "ADDED"},
                {"path": "tools/checkleft/docs/designs/main.md", "changeType": "MODIFIED"},
            ],
            "headRefName": "boss/exec_18b98cf64218f0a0_20e",
            "baseRefName": "main",
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(
            scan.doc_path.as_deref(),
            Some("tools/checkleft/docs/designs/checkleft-extensibility.md"),
            "should pick the single ADDED .md, not the MODIFIED main.md"
        );
        assert_eq!(scan.head_ref_name.as_deref(), Some("boss/exec_18b98cf64218f0a0_20e"));
    }

    /// Two ADDED design docs: still ambiguous even with changeType
    /// disambiguation — returns None so auto-populate is skipped.
    #[test]
    fn parse_pr_scan_two_added_design_docs_remain_ambiguous() {
        let root = serde_json::json!({
            "files": [
                {"path": "tools/boss/docs/designs/feature-a.md", "changeType": "ADDED"},
                {"path": "tools/boss/docs/designs/feature-b.md", "changeType": "ADDED"},
            ],
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None, "two ADDED docs → still ambiguous");
    }

    /// One ADDED and one MODIFIED without changeType (pre-API shape):
    /// no changeType key → treated as non-ADDED → picks the file with ADDED.
    #[test]
    fn parse_pr_scan_added_plus_untyped_picks_added() {
        let root = serde_json::json!({
            "files": [
                {"path": "tools/boss/docs/designs/new-feature.md", "changeType": "ADDED"},
                {"path": "tools/boss/docs/designs/main.md"},
            ],
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path.as_deref(), Some("tools/boss/docs/designs/new-feature.md"));
    }

    #[test]
    fn parse_pr_scan_excludes_subdir_and_non_markdown_from_match_set() {
        // A subdirectory entry and a non-markdown entry under docs/designs/
        // must NOT count toward the match set, so the single direct-child
        // markdown file remains the unambiguous adoption.
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/docs/designs/sub/nested.md",
                "tools/boss/docs/designs/diagram.png",
                "tools/boss/docs/designs/real-doc.md",
            ]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path.as_deref(), Some("tools/boss/docs/designs/real-doc.md"));
    }

    #[test]
    fn parse_pr_scan_excludes_count_make_match_unambiguous() {
        // With only excluded (subdir / non-markdown) entries present and no
        // direct-child markdown, the match set is empty -> None.
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/docs/designs/sub/nested.md",
                "tools/boss/docs/designs/diagram.png",
            ]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
    }

    #[test]
    fn parse_pr_scan_extracts_present_ref_names() {
        let root = serde_json::json!({
            "files": files_json(&[]),
            "headRefName": "boss/exec_18b07a506d2518d0_1b",
            "baseRefName": "main",
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.head_ref_name.as_deref(), Some("boss/exec_18b07a506d2518d0_1b"));
        assert_eq!(scan.base_ref_name.as_deref(), Some("main"));
    }

    #[test]
    fn parse_pr_scan_missing_ref_keys_yield_none() {
        let root = serde_json::json!({
            "files": files_json(&[]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.head_ref_name, None);
        assert_eq!(scan.base_ref_name, None);
    }

    #[test]
    fn parse_pr_scan_empty_ref_strings_are_filtered_to_none() {
        let root = serde_json::json!({
            "files": files_json(&[]),
            "headRefName": "",
            "baseRefName": "",
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.head_ref_name, None);
        assert_eq!(scan.base_ref_name, None);
    }

    #[test]
    fn parse_pr_scan_missing_files_key_yields_none_without_panic() {
        let root = serde_json::json!({
            "headRefName": "feature",
            "baseRefName": "main",
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
        // Ref extraction still works with files absent.
        assert_eq!(scan.head_ref_name.as_deref(), Some("feature"));
        assert_eq!(scan.base_ref_name.as_deref(), Some("main"));
    }

    #[test]
    fn parse_pr_scan_non_array_files_key_yields_none_without_panic() {
        // `files` present but not an array -> treated as zero matches.
        let root = serde_json::json!({
            "files": "not-an-array",
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
    }

    // ---- investigation / project-less doc matchers -------------------

    #[test]
    fn investigation_doc_path_matches_direct_child() {
        assert!(is_investigation_doc_path(
            "docs/investigations/checkleft-lib-test-wasm-compile-timeout.md"
        ));
        assert!(is_investigation_doc_path(
            "tools/boss/docs/investigations/markdown-render-slowness-2026-05-18.md"
        ));
        assert!(is_investigation_doc_path("docs/investigations/x.markdown"));
        // Not a design doc, and not a sub-directory / wrong segment / non-md.
        assert!(!is_design_doc_path("docs/investigations/foo.md"));
        assert!(!is_investigation_doc_path("docs/investigations/sub/foo.md"));
        assert!(!is_investigation_doc_path("tools/boss/docs/designs/foo.md"));
        assert!(!is_investigation_doc_path("docs/investigations/foo.txt"));
    }

    #[test]
    fn project_less_matcher_accepts_designs_and_investigations() {
        assert!(is_per_task_doc_path("tools/boss/docs/designs/foo.md"));
        assert!(is_per_task_doc_path("docs/design-docs/foo.md"));
        assert!(is_per_task_doc_path("docs/investigations/foo.md"));
        assert!(is_per_task_doc_path("docs/postmortems/foo.md"));
        assert!(!is_per_task_doc_path("README.md"));
        assert!(!is_per_task_doc_path("docs/other/foo.md"));
    }

    /// Regression: `tools/boss/docs/postmortems/` is an established
    /// convention (README.md plus three prior incidents on `main`) that the
    /// detector never recognised. Confirms the nested doc-root case (not
    /// only a repo-root `docs/postmortems/`) works the same way the other
    /// two directories already do.
    #[test]
    fn postmortem_doc_path_matches_direct_child_including_nested_root() {
        assert!(is_postmortem_doc_path(
            "tools/boss/docs/postmortems/incident-004-live-revision-workers-reaped-mid-turn.md"
        ));
        assert!(is_postmortem_doc_path("docs/postmortems/top-level.md"));
        assert!(is_postmortem_doc_path("docs/postmortems/x.markdown"));
        assert!(!is_postmortem_doc_path("tools/boss/docs/postmortems/sub/doc.md"));
        assert!(!is_postmortem_doc_path("tools/boss/docs/postmortems/doc.txt"));
        assert!(!is_postmortem_doc_path("tools/boss/docs/other/doc.md"));
        // A postmortem doc must not be picked up by the design/investigation
        // matchers — each directory stays its own logical location.
        assert!(!is_design_doc_path("tools/boss/docs/postmortems/foo.md"));
        assert!(!is_investigation_doc_path("tools/boss/docs/postmortems/foo.md"));
    }

    /// A PR whose only doc-shaped file is a postmortem must resolve
    /// unambiguously through the per-task scanner (the real PR #2684 shape:
    /// code files plus one direct-child `docs/postmortems/*.md`).
    #[test]
    fn parse_pr_scan_matching_selects_single_postmortem_doc() {
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/engine/core/src/runner.rs",
                "tools/boss/docs/postmortems/incident-004-live-revision-workers-reaped-mid-turn.md",
            ]),
            "headRefName": "boss/exec_postmortem_1",
            "baseRefName": "main",
        });
        let scan = parse_pr_scan_matching(&root, is_per_task_doc_path, "label");
        assert_eq!(
            scan.doc_path.as_deref(),
            Some("tools/boss/docs/postmortems/incident-004-live-revision-workers-reaped-mid-turn.md")
        );
    }

    /// If a repo happens to have matching files under both `docs/designs/`
    /// and `docs/design-docs/` in the same PR, that is still two matches —
    /// the OR'd matcher must not silently prefer one convention over the
    /// other; it stays ambiguous (None) same as two same-convention matches.
    #[test]
    fn parse_pr_scan_cross_convention_match_is_ambiguous_none() {
        let root = serde_json::json!({
            "files": files_json(&["docs/designs/feature-a.md", "docs/design-docs/feature-b.md"]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
    }

    #[test]
    fn parse_pr_scan_matching_selects_single_investigation_doc() {
        // The reported repro shape: one investigation doc among code files.
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/checkleft/runtime/tests.rs",
                "docs/investigations/checkleft-lib-test-wasm-compile-timeout.md",
            ]),
            "headRefName": "boss/exec_abc_1",
            "baseRefName": "main",
        });
        let scan = parse_pr_scan_matching(&root, is_per_task_doc_path, "label");
        assert_eq!(
            scan.doc_path.as_deref(),
            Some("docs/investigations/checkleft-lib-test-wasm-compile-timeout.md")
        );
        assert_eq!(scan.head_ref_name.as_deref(), Some("boss/exec_abc_1"));
    }

    #[test]
    fn parse_pr_scan_matching_ambiguous_design_plus_investigation_is_none() {
        // A design doc AND an investigation doc -> two matches -> ambiguous.
        let root = serde_json::json!({
            "files": files_json(&[
                "tools/boss/docs/designs/feature.md",
                "docs/investigations/probe.md",
            ]),
        });
        let scan = parse_pr_scan_matching(&root, is_per_task_doc_path, "label");
        assert_eq!(scan.doc_path, None);
    }

    #[test]
    fn parse_pr_scan_design_path_ignores_investigation_doc() {
        // The design path must NOT adopt an investigation doc.
        let root = serde_json::json!({
            "files": files_json(&["docs/investigations/probe.md"]),
        });
        let scan = parse_pr_scan(&root);
        assert_eq!(scan.doc_path, None);
    }

    /// `files` entries shaped like `gh pr view --json files`, with the line
    /// counts and change type the primary-doc rule reads.
    fn changed_files_json(files: &[(&str, &str, u64, u64)]) -> serde_json::Value {
        serde_json::json!({
            "files": files
                .iter()
                .map(|(path, change_type, additions, deletions)| serde_json::json!({
                    "path": path,
                    "changeType": change_type,
                    "additions": additions,
                    "deletions": deletions,
                }))
                .collect::<Vec<_>>(),
            "headRefName": "boss/exec_docs_1",
            "baseRefName": "main",
        })
    }

    fn scan_task_doc(root: &serde_json::Value) -> PrScanResult {
        parse_pr_scan_matching(root, is_per_task_doc_path, "label")
    }

    #[test]
    fn doc_only_pr_with_one_conventional_doc_links_it_directly() {
        // The shape of the reported card: one design doc and nothing else.
        let root = changed_files_json(&[(
            "tools/boss/docs/designs/human-attention-getting-the-operator-s-attention-well.md",
            "ADDED",
            120,
            0,
        )]);
        let scan = scan_task_doc(&root);
        let expected = "tools/boss/docs/designs/human-attention-getting-the-operator-s-attention-well.md";
        assert_eq!(scan.doc_path.as_deref(), Some(expected));
        assert_eq!(scan.task_doc_path(true).as_deref(), Some(expected));
        assert_eq!(scan.task_doc_path(false).as_deref(), Some(expected));
    }

    #[test]
    fn doc_only_pr_with_an_unconventional_doc_links_it_only_when_enabled() {
        let root = changed_files_json(&[("tools/boss/docs/operator-notes.md", "MODIFIED", 4, 1)]);
        let scan = scan_task_doc(&root);
        assert_eq!(scan.doc_path, None, "the path convention alone does not match");
        assert_eq!(
            scan.task_doc_path(true).as_deref(),
            Some("tools/boss/docs/operator-notes.md")
        );
        assert_eq!(
            scan.task_doc_path(false),
            None,
            "kill switch restores the old behaviour"
        );
    }

    #[test]
    fn doc_only_pr_with_several_docs_picks_the_primary_by_the_stated_rule() {
        // No conventional doc: an added document beats a larger modified one.
        let root = changed_files_json(&[
            ("README.md", "MODIFIED", 90, 10),
            ("tools/boss/docs/new-topic.md", "ADDED", 5, 0),
        ]);
        assert_eq!(
            scan_task_doc(&root).task_doc_path(true).as_deref(),
            Some("tools/boss/docs/new-topic.md")
        );

        // Both modified: the one with more changed lines wins.
        let root = changed_files_json(&[("docs/a.md", "MODIFIED", 2, 1), ("docs/b.md", "MODIFIED", 30, 4)]);
        assert_eq!(scan_task_doc(&root).task_doc_path(true).as_deref(), Some("docs/b.md"));

        // Equal size: the lexicographically first path, deterministically.
        let root = changed_files_json(&[("docs/z.md", "MODIFIED", 3, 3), ("docs/m.md", "MODIFIED", 3, 3)]);
        assert_eq!(scan_task_doc(&root).task_doc_path(true).as_deref(), Some("docs/m.md"));

        // A conventional doc is preferred over a bigger, newer plain doc.
        let root = changed_files_json(&[
            ("tools/boss/docs/designs/feature.md", "MODIFIED", 1, 1),
            ("docs/overview.md", "ADDED", 500, 0),
        ]);
        assert_eq!(
            scan_task_doc(&root).task_doc_path(true).as_deref(),
            Some("tools/boss/docs/designs/feature.md")
        );
    }

    #[test]
    fn doc_only_design_pr_with_questions_manifest_links_the_paired_document() {
        let root = changed_files_json(&[
            ("tools/boss/docs/designs/feature.md", "MODIFIED", 5, 1),
            ("tools/boss/docs/designs/attentions.md", "ADDED", 500, 0),
            ("tools/boss/docs/designs/feature.attentions.json", "ADDED", 40, 0),
        ]);
        let scan = scan_task_doc(&root);
        assert_eq!(
            scan.doc_path.as_deref(),
            Some("tools/boss/docs/designs/feature.md"),
            "the paired design wins over the other changed Markdown file"
        );
        assert_eq!(
            scan.doc_only_path.as_deref(),
            Some("tools/boss/docs/designs/feature.md"),
            "the paired design wins over the other changed Markdown file"
        );
        assert_eq!(
            scan.task_doc_path(true).as_deref(),
            Some("tools/boss/docs/designs/feature.md")
        );
    }

    #[test]
    fn doc_only_manifest_switch_restores_previous_document_selection() {
        let root = changed_files_json(&[
            ("docs/designs/plan.md", "MODIFIED", 5, 1),
            ("docs/designs/index.md", "ADDED", 500, 0),
            ("docs/designs/plan.attentions.json", "ADDED", 40, 0),
        ]);
        let on = parse_pr_scan_matching_with_pairing(&root, is_per_task_doc_path, "document", true);
        let off = parse_pr_scan_matching_with_pairing(&root, is_per_task_doc_path, "document", false);
        assert_eq!(on.doc_path.as_deref(), Some("docs/designs/plan.md"));
        assert_eq!(off.doc_path.as_deref(), Some("docs/designs/index.md"));
        assert!(off.doc_only_path.is_none());
        let plain = changed_files_json(&[("docs/guide.md", "MODIFIED", 1, 0)]);
        assert_eq!(
            parse_pr_scan_matching_with_pairing(&plain, is_per_task_doc_path, "document", false)
                .doc_only_path
                .as_deref(),
            Some("docs/guide.md")
        );
    }

    #[test]
    fn questions_manifest_alone_or_paired_with_other_json_is_not_doc_only() {
        let alone = changed_files_json(&[("tools/boss/docs/designs/feature.attentions.json", "ADDED", 40, 0)]);
        assert_eq!(scan_task_doc(&alone).doc_only_path, None);
        let other_json = changed_files_json(&[
            ("tools/boss/docs/designs/feature.md", "MODIFIED", 5, 1),
            ("tools/boss/docs/designs/feature.questions.json", "ADDED", 1, 0),
        ]);
        assert_eq!(scan_task_doc(&other_json).doc_only_path, None);
    }

    #[test]
    fn mixed_code_and_doc_pr_gets_no_doc_only_link() {
        let root = changed_files_json(&[
            ("tools/boss/docs/operator-notes.md", "MODIFIED", 4, 1),
            ("tools/boss/engine/core/src/lib.rs", "MODIFIED", 10, 2),
        ]);
        let scan = scan_task_doc(&root);
        assert_eq!(scan.doc_only_path, None);
        assert_eq!(scan.task_doc_path(true), None);
    }

    #[test]
    fn mixed_pr_still_links_its_conventional_design_doc() {
        // The pre-existing behaviour for code + one design doc is unchanged.
        let root = changed_files_json(&[
            ("tools/boss/docs/designs/feature.md", "ADDED", 80, 0),
            ("tools/boss/engine/core/src/lib.rs", "MODIFIED", 10, 2),
        ]);
        let scan = scan_task_doc(&root);
        assert_eq!(scan.doc_only_path, None);
        assert_eq!(
            scan.task_doc_path(false).as_deref(),
            Some("tools/boss/docs/designs/feature.md")
        );
    }

    #[test]
    fn unknown_or_truncated_file_lists_never_count_as_doc_only() {
        assert_eq!(scan_task_doc(&serde_json::json!({})).doc_only_path, None);
        assert_eq!(scan_task_doc(&serde_json::json!({ "files": [] })).doc_only_path, None);
        let many: Vec<_> = (0..GH_PR_FILES_LIMIT).map(|i| format!("docs/n{i}.md")).collect();
        let refs: Vec<_> = many.iter().map(|p| (p.as_str(), "ADDED", 1, 0)).collect();
        assert_eq!(scan_task_doc(&changed_files_json(&refs)).doc_only_path, None);
    }

    mod stored_pointer {
        use boss_protocol::{CreateChoreInput, CreateProjectInput, CreateTaskInput, ProjectDesignDocState, WorkItem};
        use boss_work_db::WorkDbTestCreators;

        use super::*;
        use crate::test_support::{create_test_product_with_repo, open_db};

        const PR: &str = "https://github.com/acme/widget/pull/42";

        /// Apply `root` as the scan of a PR bound to a fresh work item and
        /// return the `(path, branch)` of the doc link the card would show.
        /// `project_task` selects the item's shape: a project task (the
        /// reported card) or a standalone chore; neither may matter.
        fn doc_link_after_scan(
            root: &serde_json::Value,
            doc_only_enabled: bool,
            project_task: bool,
        ) -> Option<(String, String)> {
            let (_dir, db) = open_db();
            db.set_doc_link_doc_only_prs(doc_only_enabled).unwrap();
            let product = create_test_product_with_repo(&db, "widget", Some("git@github.com:acme/widget.git"));
            let item = if project_task {
                let project = db
                    .create_project(
                        CreateProjectInput::builder()
                            .product_id(product.id.clone())
                            .name("operator-docs")
                            .no_design_task(true)
                            .build(),
                    )
                    .unwrap();
                db.create_task(
                    CreateTaskInput::builder()
                        .product_id(product.id.clone())
                        .project_id(project.id)
                        .name("Document the operator flow")
                        .autostart(false)
                        .build(),
                )
                .unwrap()
            } else {
                db.create_chore(
                    CreateChoreInput::builder()
                        .product_id(product.id.clone())
                        .name("Document the operator flow")
                        .autostart(false)
                        .build(),
                )
                .unwrap()
            };
            apply_task_doc_scan(&db, &item.id, &product.id, PR, scan_task_doc(root));
            let (WorkItem::Task(item) | WorkItem::Chore(item)) = db.get_work_item(&item.id).unwrap() else {
                panic!("task or chore expected")
            };
            match item.doc_link_state {
                Some(ProjectDesignDocState::Resolved { resolved, .. }) => Some((resolved.path, resolved.branch)),
                _ => None,
            }
        }

        #[test]
        fn doc_only_pr_stores_the_doc_on_the_pr_head_branch() {
            let root = changed_files_json(&[("tools/boss/docs/operator-notes.md", "MODIFIED", 4, 1)]);
            let expected = Some((
                "tools/boss/docs/operator-notes.md".to_owned(),
                "boss/exec_docs_1".to_owned(),
            ));
            assert_eq!(doc_link_after_scan(&root, true, true), expected, "project task");
            assert_eq!(doc_link_after_scan(&root, true, false), expected, "chore");
        }

        #[test]
        fn doc_only_pr_with_several_docs_stores_the_primary_doc() {
            let root = changed_files_json(&[
                ("README.md", "MODIFIED", 90, 10),
                ("tools/boss/docs/new-topic.md", "ADDED", 5, 0),
            ]);
            assert_eq!(
                doc_link_after_scan(&root, true, true),
                Some(("tools/boss/docs/new-topic.md".to_owned(), "boss/exec_docs_1".to_owned()))
            );
        }

        #[test]
        fn mixed_pr_stores_no_doc_link() {
            let root = changed_files_json(&[
                ("tools/boss/docs/operator-notes.md", "MODIFIED", 4, 1),
                ("tools/boss/engine/core/src/lib.rs", "MODIFIED", 10, 2),
            ]);
            assert_eq!(doc_link_after_scan(&root, true, true), None);
        }

        #[test]
        fn disabled_flag_stores_no_doc_only_link() {
            let root = changed_files_json(&[("tools/boss/docs/operator-notes.md", "MODIFIED", 4, 1)]);
            assert_eq!(doc_link_after_scan(&root, false, true), None);
        }
    }
}
