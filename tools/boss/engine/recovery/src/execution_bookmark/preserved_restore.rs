//! Restage preserved changes without manufacturing new change identities.
//!
//! The one exception is a preserved commit whose change was already pushed:
//! a cut-off run that amended a pushed commit leaves the pushed commit
//! visible through its remote bookmark and the amendment under the same
//! change id. Restaging the amendment onto the pushed commit as-is would
//! leave two visible commits for one change, a divergence every later jj
//! command (and both conflict resolvers) refuses. Such a commit is restaged
//! as the pushed commit's successor under a fresh change id instead, or
//! dropped when it holds nothing the pushed commit lacks; see
//! [`boss_jj_divergence::split_from_published`]. The
//! `recovery_divergence_split` feature flag turns this exception off.
use super::preserved::{OP_VIEW_LOAD_LIMIT, RecordedPresence, log, operations, resolve_recorded_presence, unpublished};
use super::*;

async fn recorded_candidates(jj: &dyn Jj, record: &ExecutionBookmark, recorded: &PreservedTip) -> Result<Vec<String>> {
    match resolve_recorded_presence(jj, &record.repo_path, recorded).await? {
        RecordedPresence::Visible(visible) => {
            Ok(visible.lines().filter(|id| !id.is_empty()).map(str::to_owned).collect())
        }
        // Abandoned or squashed: the recorded commit still exists but has no
        // visible successor. Do not restage it.
        RecordedPresence::Hidden => Ok(Vec::new()),
        RecordedPresence::Absent => Err(pointer_integrity_error(format!(
            "{} is missing and recorded commit {} is not visible",
            preserved_name(&record.execution_id),
            recorded.commit_id
        ))),
    }
}

/// Select the tip, then refuse it when it is a content evolution of the
/// recorded tip, whichever path selected it.
pub(super) async fn select_tip(
    jj: &dyn Jj,
    record: &ExecutionBookmark,
    base: &str,
    recorded: Option<&PreservedTip>,
) -> Result<Option<(String, Vec<String>)>> {
    let selected = select_variant(jj, record, base, recorded).await?;
    if let (Some((tip, _)), Some(recorded)) = (selected.as_ref(), recorded) {
        super::preserved::reject_content_evolution(jj, record, tip, recorded).await?;
    }
    Ok(selected)
}

/// Prefer a variant in the PR history, then the newest visible variant in
/// jj's evolution log and operation journal. Unrelated changes are undecidable.
async fn select_variant(
    jj: &dyn Jj,
    record: &ExecutionBookmark,
    base: &str,
    recorded: Option<&PreservedTip>,
) -> Result<Option<(String, Vec<String>)>> {
    let pointer = revision(&preserved_name(&record.execution_id));
    let output = log(jj, &record.repo_path, &pointer, "commit_id ++ \"\\n\"").await?;
    let candidates: Vec<String> = if output.trim().is_empty() {
        let Some(recorded) = recorded else {
            return Ok(None);
        };
        recorded_candidates(jj, record, recorded).await?
    } else {
        output.lines().filter(|id| !id.is_empty()).map(str::to_owned).collect()
    };
    let candidates = super::preserved::safe_candidates(jj, record, candidates).await?;
    match candidates.as_slice() {
        [] => return Ok(None),
        [tip] => return Ok(Some((tip.clone(), candidates))),
        _ => {}
    }
    let candidate_rev = candidates.join("|");
    let ancestors = log(
        jj,
        &record.repo_path,
        &format!("({candidate_rev}) & ::{base}"),
        "commit_id ++ \"\\n\"",
    )
    .await?;
    if let Some(tip) = ancestors.lines().next() {
        return Ok(Some((tip.to_owned(), candidates)));
    }
    let changes = log(
        jj,
        &record.repo_path,
        &format!("({candidate_rev})"),
        "change_id ++ \"\\n\"",
    )
    .await?;
    let changes: std::collections::HashSet<_> = changes.lines().collect();
    if changes.len() == 1 {
        // evolog takes one commit, even for divergent changes. Prefer a
        // variant that evolved from all other sides when that is available.
        for candidate in &candidates {
            let evolution = jj
                .run(
                    &record.repo_path,
                    &[
                        "--ignore-working-copy",
                        "evolog",
                        "--no-graph",
                        "-r",
                        candidate,
                        "-T",
                        "commit_id ++ \"\\n\"",
                    ],
                )
                .await?;
            if candidates.iter().all(|other| evolution.lines().any(|id| id == *other)) {
                return Ok(Some((candidate.clone(), candidates.clone())));
            }
        }
        // Concurrent evolution has multiple roots. The operation journal
        // orders those updates, without trusting author/committer clocks.
        let change = changes.iter().next().unwrap();
        let mut latest: Option<((i64, u32), String)> = None;
        for (loads, (seconds, nanos, operation)) in operations(jj, &record.repo_path).await?.into_iter().enumerate() {
            if latest.as_ref().is_some_and(|(time, _)| *time > (seconds, nanos)) {
                return Ok(latest.map(|(_, selected)| (selected, candidates.clone())));
            }
            // Each iteration loads one operation view. A change that has been
            // divergent for a long time would otherwise spawn a process per
            // store operation on the dispatch path.
            if loads >= OP_VIEW_LOAD_LIMIT {
                return Err(pointer_integrity_error(
                    "preserved variant selection exhausted the operation view limit",
                ));
            }
            let visible = jj
                .run(
                    &record.repo_path,
                    &[
                        "--ignore-working-copy",
                        "--at-op",
                        &operation,
                        "log",
                        "--no-graph",
                        "-r",
                        &format!("present({change})"),
                        "-T",
                        "commit_id ++ \"\\n\"",
                    ],
                )
                .await?;
            let visible: Vec<_> = visible.lines().collect();
            if let [tip] = visible.as_slice()
                && candidates.iter().any(|candidate| candidate == tip)
            {
                if latest.as_ref().is_some_and(|(_, selected)| selected != tip) {
                    break;
                }
                latest = Some(((seconds, nanos), (*tip).to_owned()));
            }
        }
        if let Some((_, tip)) = latest {
            return Ok(Some((tip, candidates)));
        }
    }
    Err(pointer_integrity_error(format!(
        "{} has no decidable preserved variant",
        preserved_name(&record.execution_id)
    )))
}

/// The destination is the PR head or trunk already positioned by cube.
/// When more than one preserved variant exists, this step points
/// `preserved/<exec>` at the selected commit (`jj bookmark set --allow-backwards`)
/// and archives unselected unpublished variants so they remain named.
pub async fn restore_preserved(
    jj: &dyn Jj,
    record: &ExecutionBookmark,
    workspace: &Path,
    recorded: Option<&PreservedTip>,
) -> Result<Option<RestoreReport>> {
    restore_preserved_with(jj, record, workspace, recorded, true).await
}

/// [`restore_preserved`] with the separation of amended pushed commits
/// switched by `split_divergence` (the `recovery_divergence_split` flag).
pub async fn restore_preserved_with(
    jj: &dyn Jj,
    record: &ExecutionBookmark,
    workspace: &Path,
    recorded: Option<&PreservedTip>,
    split_divergence: bool,
) -> Result<Option<RestoreReport>> {
    if jj.shared_repo(workspace).await? != record.repo_path {
        return Err(pointer_integrity_error("preserved work belongs to another store"));
    }
    let positioned = jj
        .run(workspace, &["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .await?;
    let positioned = positioned.trim();
    let empty = log(jj, &record.repo_path, &format!("{positioned} & empty()"), "commit_id").await?;
    let parents = log(jj, &record.repo_path, &format!("{positioned}-"), "commit_id ++ \"\\n\"").await?;
    // Only a single-parent empty commit is a disposable positioning child;
    // an empty merge may itself be the intended destination.
    let discard_positioning = !empty.is_empty() && parents.lines().count() == 1;
    let target = if discard_positioning {
        parents.trim().to_owned()
    } else {
        positioned.to_owned()
    };
    let base = target.trim();
    let Some((tip, candidates)) = select_tip(jj, record, base, recorded).await? else {
        return Ok(None);
    };
    let discarded: Vec<_> = candidates
        .iter()
        .filter(|candidate| *candidate != &tip)
        .cloned()
        .collect();
    for candidate in &discarded {
        let unique = log(
            jj,
            &record.repo_path,
            &format!("{} ~ ::{tip}", unpublished(candidate)),
            "commit_id ++ \"\\n\"",
        )
        .await?;
        if unique.trim().is_empty() {
            continue;
        }
        let archive = variant_archive_name(&record.execution_id, candidate);
        jj.run(
            &record.repo_path,
            &[
                "--ignore-working-copy",
                "bookmark",
                "set",
                &archive,
                "-r",
                candidate,
                "--allow-backwards",
            ],
        )
        .await?;
    }
    if !discarded.is_empty() {
        jj.run(
            &record.repo_path,
            &[
                "--ignore-working-copy",
                "bookmark",
                "set",
                &preserved_name(&record.execution_id),
                "-r",
                &tip,
                "--allow-backwards",
            ],
        )
        .await?;
    }
    let rebased_trunk = resolve_rebased_trunk_base(jj, record, base, &tip).await?;
    let effective_base = rebased_trunk.as_deref().unwrap_or(base);
    let pr_bound = rebased_trunk.is_some();
    let work = format!("({}) ~ ::{effective_base}", unpublished(&tip));
    let split = split_divergence && !log(jj, &record.repo_path, &work, "commit_id").await?.trim().is_empty();
    let (divergence_repairs, tip) = if split {
        let destination = format!("::{effective_base}");
        boss_jj_divergence::split_from_published(
            &WorkspaceJj { jj, workspace },
            &tip,
            // Everything the rebase below moves, empty commits included.
            &|tip| format!("::{tip} ~ (::remote_bookmarks() | {destination})"),
            &format!("::remote_bookmarks() | {destination}"),
            &destination,
        )
        .await
        // The store may be partly rewritten and the same input fails the same
        // way again, so this must not be retried like a transport failure.
        .map_err(|err| {
            pointer_integrity_error(format!(
                "could not separate preserved work from its pushed commits: {err}"
            ))
        })?
    } else {
        (Vec::new(), tip)
    };
    let sources = format!("({}) ~ ::{effective_base}", unpublished(&tip));
    let commits = log(
        jj,
        &record.repo_path,
        &sources,
        "change_id ++ \" \" ++ description.first_line() ++ \"\\n\"",
    )
    .await?;
    let mut selected_tip = tip.clone();
    if !commits.is_empty() {
        let trunk_already_ancestor = pr_bound
            && log(
                jj,
                &record.repo_path,
                &format!("{effective_base} ~ ::{tip}"),
                "commit_id",
            )
            .await?
            .trim()
            .is_empty();
        if trunk_already_ancestor {
            jj.run(workspace, &["edit", &selected_tip]).await?;
        } else {
            let change = log(jj, &record.repo_path, &tip, "change_id").await?;
            let change = super::preserved::change_revset(change.trim());
            // Include empty connectors in the roots; exclude published history.
            let roots = format!("roots(::{tip} ~ (::remote_bookmarks() | ::{effective_base}))");
            jj.run(workspace, &["rebase", "-s", &roots, "-d", effective_base])
                .await?;
            let evolved = log(
                jj,
                &record.repo_path,
                &format!("({change}) & {effective_base}::"),
                "commit_id ++ \"\\n\"",
            )
            .await?;
            let mut selected = None;
            for candidate in evolved.lines() {
                let history = jj
                    .run(
                        &record.repo_path,
                        &[
                            "--ignore-working-copy",
                            "evolog",
                            "--no-graph",
                            "-r",
                            candidate,
                            "-T",
                            "commit_id ++ \"\\n\"",
                        ],
                    )
                    .await?;
                if history.lines().any(|version| version == tip) {
                    selected = Some(candidate);
                    break;
                }
            }
            let selected = selected
                .ok_or_else(|| pointer_integrity_error("rebased preserved change has no identifiable evolution"))?;
            selected_tip = selected.to_owned();
            jj.run(workspace, &["edit", selected]).await?;
        }
        if discard_positioning {
            let remaining = log(
                jj,
                &record.repo_path,
                &format!("present({positioned}) & empty()"),
                "commit_id",
            )
            .await?;
            if !remaining.is_empty() {
                jj.run(workspace, &["abandon", positioned]).await?;
            }
        }
    }
    let conflicts = jj
        .run(
            workspace,
            &[
                "log",
                "--no-graph",
                "-r",
                &format!("({effective_base}..@) & conflicts()"),
                "-T",
                "change_id ++ \" \" ++ description.first_line() ++ \"\\n\"",
            ],
        )
        .await?;
    // Variant-selection provenance is independent of change identity and
    // survives retries. Read actual names after rebase rewrites their targets.
    let archived = jj
        .run(
            &record.repo_path,
            &[
                "--ignore-working-copy",
                "bookmark",
                "list",
                &format!("glob:{}variants/*", preserved_archive_prefix(&record.execution_id)),
                "-T",
                "name ++ \" \" ++ normal_target.commit_id() ++ \"\\n\"",
            ],
        )
        .await?;
    let mut unrestaged = Vec::new();
    for line in archived.lines() {
        let (name, commit) = line.split_once(' ').context("archive listing omitted target")?;
        let unique = log(
            jj,
            &record.repo_path,
            &format!("{} ~ ::{selected_tip}", unpublished(commit)),
            "commit_id",
        )
        .await?;
        if !unique.trim().is_empty() {
            unrestaged.push(format!("{commit} ({name})"));
        }
    }
    Ok(Some(
        RestoreReport::builder()
            .pointer(preserved_name(&record.execution_id))
            .commits(commits)
            .base_sha(effective_base)
            .inherited_base(base)
            .pr_bound(pr_bound)
            .conflicts(conflicts)
            .discarded_tips(discarded.join("\n"))
            .unrestaged_unpublished(unrestaged.join("\n"))
            .divergence_repairs(
                divergence_repairs
                    .iter()
                    .map(|repair| format!("{repair}\n"))
                    .collect::<String>(),
            )
            .build(),
    ))
}

/// Runs divergence repairs in the replacement workspace, so a repair that
/// moves `@` updates that workspace's working copy.
struct WorkspaceJj<'a> {
    jj: &'a dyn Jj,
    workspace: &'a Path,
}

#[async_trait::async_trait]
impl boss_jj_divergence::Runner for WorkspaceJj<'_> {
    async fn run(&self, args: &[&str]) -> std::result::Result<String, String> {
        self.jj
            .run(self.workspace, args)
            .await
            .map_err(|err| format!("{err:#}"))
    }
}

/// When `tip` already incorporates `trunk()` commits beyond the positioned PR
/// head `base` (e.g. a conflict-resolution or ordinary revision worker ran
/// `local-rebase` onto `main` before failing a pre-push gate), restaging onto
/// `base` would undo that rebase and replay the rebased commits on top of the
/// stale PR head. Return the current `trunk()` commit instead whenever the PR
/// head itself has not moved away from the predecessor's floor.
///
/// This applies intentionally to all PR-positioned restores (any revision kind
/// that already rebased onto `trunk()`):
/// - Non-PR workers positioned at `trunk()` short-circuit on `*trunk == base`
///   and keep `pr_bound = false`.
/// - PR-positioned workers whose preserved tip was NOT rebased onto `trunk()`
///   short-circuit on empty `ahead_trunk_in_tip` and restage onto `base` with
///   `pr_bound = false`.
async fn resolve_rebased_trunk_base(
    jj: &dyn Jj,
    record: &ExecutionBookmark,
    base: &str,
    tip: &str,
) -> Result<Option<String>> {
    let trunk_out = log(jj, &record.repo_path, "present(trunk())", "commit_id ++ \"\\n\"").await?;
    let trunk_commits: Vec<_> = trunk_out.lines().filter(|s| !s.is_empty()).collect();
    let [trunk] = trunk_commits.as_slice() else {
        return Ok(None);
    };
    if *trunk == base {
        return Ok(None);
    }
    let same_pr_head = record.base_commit.as_deref() == Some(base)
        || record.pr_head_before.as_deref() == Some(base)
        || log(jj, &record.repo_path, &format!("{base} ~ ::{tip}"), "commit_id")
            .await?
            .trim()
            .is_empty();
    if !same_pr_head {
        return Ok(None);
    }
    let ahead_trunk_in_tip = log(
        jj,
        &record.repo_path,
        &format!("(::{tip} & ::{trunk}) ~ ::{base}"),
        "commit_id",
    )
    .await?;
    if ahead_trunk_in_tip.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some((*trunk).to_owned()))
}

/// Keep variant-selection provenance separate from integrity archives.
pub(super) fn variant_archive_name(execution: &str, commit: &str) -> String {
    format!("{}variants/{commit}", preserved_archive_prefix(execution))
}
