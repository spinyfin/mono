//! Assemble [`ReviewFixEvidence`] from stored `WorkDb` artifacts (and local
//! read-only git object store when no `SourcePacket` was captured for the
//! reviewed commit). Zero network requests.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;

use boss_ci_log_reader::FailureDetail;
use boss_pr_review::{ConsolidatedFinding, SupervisorVerdict, parse_revision_finding_sections};
use boss_pr_review_sources::{ChangeKind, MAX_PINNED_SOURCE_BYTES, SourcePacket};
use boss_protocol::{
    CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX, CREATED_VIA_PR_REVIEW_PREFIX, ExecutionKind, ReviewVerdictProposalPayload,
    Task, WorkItem,
};
use boss_work_db::{
    CREATED_VIA_FOLLOWUP_PREFIX, CREATED_VIA_PREFIX, CiRepairCiResult, RevisionReviewVerdictRecord, TaskHeadSnapshot,
    WorkDb, WorkExecution,
};

use crate::hunks::{is_trusted_repo_path, is_valid_commit_sha, select_affected_file_hunks};
use crate::packet::{
    CheckOutcomeSummary, FileHunkEvidence, FileHunkState, HeadFreshness, PinnedFindingRef, ReviewFixEvidence,
    ReviewFixFallbackReason, TargetOutcomeSummary, TestOutcomeEvidence,
};

/// Inputs required to gather pinned review-fix evidence at worker spawn time.
#[derive(bon::Builder)]
pub struct GatherReviewFixInput<'a> {
    pub work_db: &'a WorkDb,
    pub execution: &'a WorkExecution,
    pub work_item: &'a WorkItem,
    pub workspace_path: &'a Path,
    #[builder(default)]
    pub remote_workspace: bool,
    #[builder(default)]
    pub recovered_local_work: bool,
}

/// True iff `(execution_kind, work_item)` is a pre-merge review-finding revision
/// updating an existing PR (never post-merge follow-up, scope decision, scope
/// standalone follow-up, CI-fix, conflict fix, or filed work).
pub fn is_review_finding_revision(execution_kind: &ExecutionKind, work_item: &WorkItem) -> bool {
    if *execution_kind != ExecutionKind::RevisionImplementation {
        return false;
    }
    let (WorkItem::Task(task) | WorkItem::Chore(task)) = work_item else {
        return false;
    };
    task.created_via.starts_with(CREATED_VIA_PR_REVIEW_PREFIX)
        && !task.created_via.starts_with(CREATED_VIA_PR_REVIEW_POST_MERGE_PREFIX)
        && !task.created_via.starts_with(CREATED_VIA_PREFIX)
        && !task.created_via.starts_with(CREATED_VIA_FOLLOWUP_PREFIX)
}

/// Gather pinned review-fix evidence for a treated review-finding revision.
///
/// Returns `Err(ReviewFixFallbackReason)` when core review provenance (the
/// verdict record, a valid reviewed commit SHA, or the revision's findings) is
/// missing or untrusted, signalling the caller to fall back to today's control
/// prompt and record the reason in `TreatmentApplications`.
pub fn gather_review_fix_evidence(
    input: GatherReviewFixInput<'_>,
) -> Result<ReviewFixEvidence, ReviewFixFallbackReason> {
    if !is_review_finding_revision(&input.execution.kind, input.work_item) {
        return Err(ReviewFixFallbackReason::NotReviewFindingRevision);
    }
    let (WorkItem::Task(revision_task) | WorkItem::Chore(revision_task)) = input.work_item else {
        return Err(ReviewFixFallbackReason::NotReviewFindingRevision);
    };

    let verdict_record = input
        .work_db
        .review_verdict_for_revision_task(&revision_task.id, &revision_task.created_via)
        .map_err(|err| {
            tracing::warn!(
                execution_id = %input.execution.id,
                revision_id = %revision_task.id,
                ?err,
                "review_fix_evidence_v1: failed to read review verdict; falling back to existing prompt"
            );
            ReviewFixFallbackReason::UntrustedReviewEvidence
        })?
        .ok_or(ReviewFixFallbackReason::MissingReviewVerdict)?;

    let (reviewed_sha, supervisor_verdict) = resolve_and_validate_verdict(&verdict_record)?;
    let routed_assignment = input
        .work_db
        .routed_review_finding_assignment(&revision_task.id)
        .map_err(|err| {
            tracing::warn!(
                execution_id = %input.execution.id,
                revision_id = %revision_task.id,
                ?err,
                "review_fix_evidence_v1: failed to read routed finding assignment; falling back to existing prompt"
            );
            ReviewFixFallbackReason::UntrustedReviewEvidence
        })?;
    let supervisor_verdict = supervisor_verdict
        .map(|verdict| scope_verdict_to_routed_findings(verdict, routed_assignment.as_ref().map(|(_, ids)| ids)));

    let findings = extract_assigned_findings(
        &revision_task.description,
        supervisor_verdict.as_ref(),
        routed_assignment.as_ref().map(|(_, ids)| ids),
    );
    if findings.is_empty() {
        return Err(ReviewFixFallbackReason::MissingReviewFindings);
    }

    let cycle_root_id = input.work_db.review_cycle_root_id(&revision_task.id);
    let root_task = match input.work_db.get_work_item(&cycle_root_id) {
        Ok(WorkItem::Task(task) | WorkItem::Chore(task)) => Some(task),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(
                execution_id = %input.execution.id,
                cycle_root_id,
                ?err,
                "review_fix_evidence_v1: could not load cycle root task"
            );
            None
        }
    };

    let root_heads = input.work_db.task_head_snapshot(&cycle_root_id).unwrap_or_default();

    let freshness = determine_head_freshness(
        &reviewed_sha,
        input.execution.pr_head_before.as_deref(),
        root_heads.pr_head_sha.as_deref(),
        input.recovered_local_work,
    );

    let source_capture = input
        .work_db
        .get_pr_review_guide_source_capture_for_head(&cycle_root_id, &reviewed_sha)
        .ok()
        .flatten();

    let local_git = if source_capture.is_none() && !input.remote_workspace && input.workspace_path.exists() {
        prepare_local_git_diff_context(
            input.workspace_path,
            verdict_record.batch_base_sha.as_deref(),
            &reviewed_sha,
        )
    } else {
        None
    };

    let merge_base_sha = source_capture
        .as_ref()
        .map(|capture| capture.packet.merge_base_sha.clone())
        .filter(|sha| is_valid_commit_sha(sha))
        .or_else(|| local_git.as_ref().map(|ctx| ctx.merge_base_sha.clone()));

    let files = gather_file_hunks(
        &findings,
        source_capture.as_ref().map(|c| &c.packet),
        local_git.as_ref(),
        &reviewed_sha,
    );

    let test_outcomes = gather_test_outcomes(
        input.work_db,
        &cycle_root_id,
        root_task.as_ref(),
        &root_heads,
        &reviewed_sha,
    );

    Ok(ReviewFixEvidence {
        reviewed_sha,
        merge_base_sha,
        freshness,
        findings,
        files,
        test_outcomes,
    })
}

/// Restrict structured supervisor findings to the ids assigned to this
/// destination by non-blocking routing. Legacy all-id-less verdicts use the
/// same deterministic `legacy-N` identities as the routing mutation.
fn scope_verdict_to_routed_findings(
    mut verdict: SupervisorVerdict,
    routed_finding_ids: Option<&std::collections::BTreeSet<String>>,
) -> SupervisorVerdict {
    let Some(routed_finding_ids) = routed_finding_ids else {
        return verdict;
    };
    let legacy_identity = verdict
        .findings
        .iter()
        .all(|finding| finding.id.as_deref().is_none_or(|id| id.trim().is_empty()));
    verdict.findings = verdict
        .findings
        .into_iter()
        .enumerate()
        .filter_map(|(idx, finding)| {
            let routed_id = match finding.id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
                Some(id) => Some(id.to_owned()),
                None if legacy_identity => Some(format!("legacy-{}", idx + 1)),
                None => None,
            };
            match routed_id {
                Some(id) => routed_finding_ids.contains(&id).then_some(finding),
                None => Some(finding),
            }
        })
        .collect();
    verdict
}

fn resolve_and_validate_verdict(
    record: &RevisionReviewVerdictRecord,
) -> Result<(String, Option<SupervisorVerdict>), ReviewFixFallbackReason> {
    let parsed_verdict = if record.proposal_id.is_some() {
        let raw = record
            .proposal_payload_json
            .as_deref()
            .ok_or(ReviewFixFallbackReason::UntrustedReviewEvidence)?;
        let payload: ReviewVerdictProposalPayload =
            serde_json::from_str(raw).map_err(|_| ReviewFixFallbackReason::UntrustedReviewEvidence)?;
        let verdict: SupervisorVerdict =
            serde_json::from_value(payload.verdict).map_err(|_| ReviewFixFallbackReason::UntrustedReviewEvidence)?;
        Some(verdict)
    } else {
        None
    };

    let candidates: Vec<&str> = [
        record.verdict.head_sha.as_deref(),
        record.batch_target_sha.as_deref(),
        parsed_verdict.as_ref().map(|v| v.target_sha.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .filter(|sha| !sha.is_empty())
    .collect();

    let Some(&first_sha) = candidates.first() else {
        return Err(ReviewFixFallbackReason::MissingReviewedSha);
    };
    if !is_valid_commit_sha(first_sha) {
        return Err(ReviewFixFallbackReason::UntrustedReviewEvidence);
    }
    if candidates.iter().any(|other| !other.eq_ignore_ascii_case(first_sha)) {
        return Err(ReviewFixFallbackReason::UntrustedReviewEvidence);
    }

    Ok((first_sha.to_owned(), parsed_verdict))
}

fn determine_head_freshness(
    reviewed_sha: &str,
    execution_head_before: Option<&str>,
    root_pr_head_sha: Option<&str>,
    recovered_local_work: bool,
) -> HeadFreshness {
    let live_observed = execution_head_before.map(str::trim).filter(|s| !s.is_empty());
    let cached_observed = root_pr_head_sha.map(str::trim).filter(|s| !s.is_empty());
    let (raw_observed, from_live_snapshot) = match live_observed {
        Some(sha) => (Some(sha), true),
        None => (cached_observed, false),
    };

    let Some(observed) = raw_observed else {
        if recovered_local_work {
            return HeadFreshness::RecoveredLocalWork { observed_head: None };
        }
        return HeadFreshness::Unknown {
            reason: "current PR head was not recorded before launch".to_owned(),
        };
    };

    if !is_valid_commit_sha(observed) {
        return HeadFreshness::Unknown {
            reason: "recorded PR head SHA failed commit-hash validation".to_owned(),
        };
    }

    if !observed.eq_ignore_ascii_case(reviewed_sha) {
        return HeadFreshness::StaleMoved {
            current_head: observed.to_owned(),
            recovered_local_work,
        };
    }

    if recovered_local_work {
        return HeadFreshness::RecoveredLocalWork {
            observed_head: Some(observed.to_owned()),
        };
    }

    if !from_live_snapshot {
        return HeadFreshness::Unknown {
            reason: format!(
                "last recorded PR head matches {reviewed_sha}, but the live PR head was not verified at launch"
            ),
        };
    }

    HeadFreshness::Current
}

/// Parse the compact finding references assigned to THIS revision from its
/// rendered description, enriching with structured fields from `SupervisorVerdict`
/// when available so no prose bodies are duplicated and scope-held or silenced
/// findings omitted from the revision stay excluded.
fn extract_assigned_findings(
    description: &str,
    verdict: Option<&SupervisorVerdict>,
    routed_finding_ids: Option<&std::collections::BTreeSet<String>>,
) -> Vec<PinnedFindingRef> {
    let structured_by_id: HashMap<&str, &ConsolidatedFinding> = verdict
        .map(|v| v.findings.iter().filter_map(|f| Some((f.id.as_deref()?, f))).collect())
        .unwrap_or_default();

    parse_revision_finding_sections(description)
        .into_iter()
        .filter(|sec| !sec.file.is_empty())
        .enumerate()
        .filter(|(idx, sec)| {
            let Some(routed_finding_ids) = routed_finding_ids else {
                return true;
            };
            let legacy_id = format!("legacy-{}", idx + 1);
            sec.id.as_deref().is_some_and(|id| routed_finding_ids.contains(id))
                || (sec.id.is_none() && routed_finding_ids.contains(&legacy_id))
        })
        .map(|(idx, sec)| {
            let structured = sec
                .id
                .as_deref()
                .and_then(|id| structured_by_id.get(id).copied())
                .or_else(|| {
                    verdict.and_then(|v| {
                        v.findings
                            .iter()
                            .find(|f| f.id.is_none() && f.file == sec.file && f.title == sec.title)
                    })
                });

            let label = sec.id.unwrap_or_else(|| format!("#{}", idx + 1));
            if let Some(cf) = structured {
                PinnedFindingRef {
                    label,
                    severity: cf.severity.as_str().to_owned(),
                    category: cf.category.as_str().to_owned(),
                    file: cf.file.clone(),
                    location: cf.location.clone(),
                    title: cf.title.clone(),
                }
            } else {
                PinnedFindingRef {
                    label,
                    severity: sec.severity.as_str().to_owned(),
                    category: sec.category.unwrap_or_else(|| "other".to_owned()),
                    file: sec.file,
                    location: sec.location,
                    title: sec.title,
                }
            }
        })
        .collect()
}

struct LocalGitDiffContext {
    git_dir: std::path::PathBuf,
    merge_base_sha: String,
}

fn prepare_local_git_diff_context(
    workspace_path: &Path,
    batch_base_sha: Option<&str>,
    reviewed_sha: &str,
) -> Option<LocalGitDiffContext> {
    let base_sha = batch_base_sha.map(str::trim).filter(|s| is_valid_commit_sha(s))?;
    let git_dir = boss_conflict_diagnosis::resolve_git_dir(workspace_path).ok()?;
    if !git_dir.exists() {
        return None;
    }
    if !git_commit_exists(&git_dir, base_sha) || !git_commit_exists(&git_dir, reviewed_sha) {
        return None;
    }
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["merge-base", base_sha, reviewed_sha])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let merge_base = String::from_utf8(output.stdout).ok()?;
    let merge_base = merge_base.trim();
    if !is_valid_commit_sha(merge_base) {
        return None;
    }
    Some(LocalGitDiffContext {
        git_dir,
        merge_base_sha: merge_base.to_owned(),
    })
}

fn git_commit_exists(git_dir: &Path, sha: &str) -> bool {
    Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn local_git_file_hunks(
    ctx: &LocalGitDiffContext,
    reviewed_sha: &str,
    path: &str,
    locations: &[Option<&str>],
) -> FileHunkState {
    let Ok(output) = Command::new("git")
        .arg("--git-dir")
        .arg(&ctx.git_dir)
        .args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=3",
            &ctx.merge_base_sha,
            reviewed_sha,
            "--",
            path,
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
    else {
        return FileHunkState::Unavailable {
            reason: "local git object-store read failed".to_owned(),
        };
    };
    if !output.status.success() {
        return FileHunkState::Unavailable {
            reason: "local git diff exited non-zero for reviewed commit".to_owned(),
        };
    }
    if output.stdout.len() as u64 > MAX_PINNED_SOURCE_BYTES {
        return FileHunkState::Unavailable {
            reason: "file diff exceeds pinned source capture byte budget".to_owned(),
        };
    }
    let Ok(raw_diff) = String::from_utf8(output.stdout) else {
        return FileHunkState::Unavailable {
            reason: "diff is binary or non-UTF-8".to_owned(),
        };
    };
    if raw_diff.trim().is_empty() {
        return FileHunkState::Unavailable {
            reason: "file has no diff between merge-base and reviewed commit".to_owned(),
        };
    }
    if raw_diff.lines().any(|line| line.starts_with("Binary files ")) {
        return FileHunkState::Unavailable {
            reason: "binary file has no textual unified diff".to_owned(),
        };
    }
    let deleted_file = raw_diff.lines().any(|line| line == "+++ /dev/null");
    let Some(first_hunk_idx) = raw_diff
        .find("\n@@ ")
        .map(|i| i + 1)
        .or_else(|| raw_diff.starts_with("@@ ").then_some(0))
    else {
        return FileHunkState::Unavailable {
            reason: "file metadata changed without textual diff hunks".to_owned(),
        };
    };
    select_affected_file_hunks(&raw_diff[first_hunk_idx..], deleted_file, locations)
}

fn gather_file_hunks(
    findings: &[PinnedFindingRef],
    packet: Option<&SourcePacket>,
    local_git: Option<&LocalGitDiffContext>,
    reviewed_sha: &str,
) -> Vec<FileHunkEvidence> {
    let mut file_order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<&PinnedFindingRef>> = HashMap::new();
    for finding in findings {
        if !grouped.contains_key(&finding.file) {
            file_order.push(finding.file.clone());
        }
        grouped.entry(finding.file.clone()).or_default().push(finding);
    }

    file_order
        .into_iter()
        .map(|path| {
            let entries = &grouped[&path];
            let finding_labels: Vec<String> = entries.iter().map(|f| f.label.clone()).collect();
            if !is_trusted_repo_path(&path) {
                return FileHunkEvidence {
                    path,
                    finding_labels,
                    state: FileHunkState::Untrusted {
                        reason: "rejected non-repository-relative or control-character file path".to_owned(),
                    },
                };
            }
            let locations: Vec<Option<&str>> = entries.iter().map(|f| f.location.as_deref()).collect();
            let state = if let Some(packet) = packet {
                file_hunks_from_packet(packet, reviewed_sha, &path, &locations)
            } else if let Some(git_ctx) = local_git {
                local_git_file_hunks(git_ctx, reviewed_sha, &path, &locations)
            } else {
                FileHunkState::Unavailable {
                    reason: format!(
                        "no stored source packet or local commit diff available for reviewed commit {reviewed_sha}"
                    ),
                }
            };
            FileHunkEvidence {
                path,
                finding_labels,
                state,
            }
        })
        .collect()
}

fn file_hunks_from_packet(
    packet: &SourcePacket,
    reviewed_sha: &str,
    path: &str,
    locations: &[Option<&str>],
) -> FileHunkState {
    if !packet.head_sha.eq_ignore_ascii_case(reviewed_sha) {
        return FileHunkState::Untrusted {
            reason: "source packet head mismatch".to_owned(),
        };
    }
    let matched_file = packet
        .files
        .iter()
        .find(|file| file.path == path || file.previous_path.as_deref() == Some(path));

    let Some(file) = matched_file else {
        if let Some(omission) = packet.omissions.iter().find(|o| o.path.as_deref() == Some(path)) {
            return FileHunkState::Unavailable {
                reason: format!("omitted in source packet ({})", omission.reason),
            };
        }
        return FileHunkState::Unavailable {
            reason: "file is not in the reviewed commit's changed-file diff".to_owned(),
        };
    };

    let deleted_file = matches!(file.change_kind, ChangeKind::Deleted);
    if let Some(patch) = file.patch.as_deref().filter(|p| !p.trim().is_empty()) {
        return select_affected_file_hunks(patch, deleted_file, locations);
    }

    let omission = file
        .after
        .as_ref()
        .and_then(|s| s.omission.as_deref())
        .or_else(|| file.before.as_ref().and_then(|s| s.omission.as_deref()))
        .or_else(|| {
            packet
                .omissions
                .iter()
                .find(|o| o.path.as_deref() == Some(path))
                .map(|o| o.reason.as_str())
        });

    match omission {
        Some(reason) => FileHunkState::Unavailable {
            reason: format!("patch omitted in stored source packet ({reason})"),
        },
        None => FileHunkState::Unavailable {
            reason: "no textual patch recorded for this file in the stored source packet".to_owned(),
        },
    }
}

fn gather_test_outcomes(
    work_db: &WorkDb,
    cycle_root_id: &str,
    root_task: Option<&Task>,
    root_heads: &TaskHeadSnapshot,
    reviewed_sha: &str,
) -> TestOutcomeEvidence {
    let mut failing_checks: Vec<CheckOutcomeSummary> = Vec::new();
    let mut pending_checks: Vec<CheckOutcomeSummary> = Vec::new();
    let mut passed_check_count = 0usize;
    let mut failing_targets: Vec<TargetOutcomeSummary> = Vec::new();
    let mut untrusted_notes: Vec<&'static str> = Vec::new();
    let mut observed_state: Option<String> = None;

    // 1. Check PR poll state on the chain root iff `ci_observed_head_sha` is
    //    explicitly recorded and matches `reviewed_sha`. Never fall back to
    //    `pr_head_sha`: head-moving writers update `pr_head_sha` without
    //    polling CI, leaving `ci_required_state` / `ci_required_detail` stale.
    let mut other_head_polled: Option<String> = None;
    let polled_head_opt = root_heads
        .ci_observed_head_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let mut polled_state: Option<String> = None;
    if let (Some(root), Some(polled_head)) = (root_task, polled_head_opt) {
        if polled_head.eq_ignore_ascii_case(reviewed_sha) {
            let mut has_queue_override = false;
            let mut raw_pr_head_ci_state: Option<String> = None;
            if let Some(detail_json) = root
                .ci_required_detail
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (queue_override, raw_state) = parse_polled_ci_detail(
                    detail_json,
                    &mut failing_checks,
                    &mut pending_checks,
                    &mut passed_check_count,
                    &mut untrusted_notes,
                );
                has_queue_override = queue_override;
                raw_pr_head_ci_state = raw_state;
            }
            if has_queue_override {
                // `ci_required_state` is forced to `"fail"` while a merge-queue
                // failure is active; use only the raw PR-head CI state carried
                // alongside the queue item, never the queue-overridden rollup.
                polled_state = raw_pr_head_ci_state;
            } else {
                polled_state = root
                    .ci_required_state
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        } else if is_valid_commit_sha(polled_head) {
            other_head_polled = Some(polled_head.to_owned());
        }
    }

    // 2. Check non-queue, non-trunk CI remediation attempts triggered
    //    specifically at `reviewed_sha`. Merge-queue (`mq:...`) rows describe CI
    //    on a synthetic queue commit rather than the PR head, so exclude them.
    //    When a newer poll at `reviewed_sha` already reports a non-failing
    //    state (e.g. a later green rerun), prefer the poll and do not pin the
    //    outcome back to `fail` from an earlier remediation row.
    let poll_is_failing = polled_state
        .as_deref()
        .is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "fail" | "failing" | "failure"));
    let include_remediation = polled_state.is_none() || poll_is_failing;
    let mut remediation_failed = false;
    if include_remediation && let Ok(attempts) = work_db.list_ci_remediations(None, &[], Some(cycle_root_id), None) {
        for attempt in attempts {
            let trigger_raw = attempt.head_sha_at_trigger.trim();
            if trigger_raw.starts_with("trunk:") || trigger_raw.starts_with("mq:") {
                continue;
            }
            if !trigger_raw.eq_ignore_ascii_case(reviewed_sha) {
                continue;
            }
            remediation_failed = true;
            parse_remediation_failed_checks(&attempt.failed_checks, &mut failing_checks, &mut untrusted_notes);
            if let Some(detail_raw) = attempt.failure_detail.as_deref() {
                match FailureDetail::from_json(detail_raw) {
                    Some(detail) => {
                        for job in detail.jobs {
                            for target in job.targets {
                                if !failing_targets.iter().any(|t| t.label == target.label) {
                                    failing_targets.push(TargetOutcomeSummary {
                                        label: target.label,
                                        status: target.status,
                                    });
                                }
                            }
                        }
                    }
                    None => {
                        if !untrusted_notes.contains(&"stored CI failure_detail JSON failed validation") {
                            untrusted_notes.push("stored CI failure_detail JSON failed validation");
                        }
                    }
                }
            }
        }
    }

    if let Some(state) = polled_state {
        observed_state = Some(state);
    } else if remediation_failed {
        observed_state = Some("fail".to_owned());
    }

    // 3. Check durable `(cycle_root_id, reviewed_sha)` first-CI observation table.
    if observed_state.is_none()
        && let Ok(Some(obs)) = work_db.ci_head_first_observation(cycle_root_id, reviewed_sha)
    {
        if let Some(result) = obs.ci_result {
            observed_state = Some(match result {
                CiRepairCiResult::Success => "success".to_owned(),
                CiRepairCiResult::Fail => "fail".to_owned(),
            });
        } else if obs.ci_in_flight {
            observed_state = Some("in_progress".to_owned());
        }
    }

    if let Some(overall_state) = observed_state {
        return TestOutcomeEvidence::Recorded {
            overall_state,
            failing_checks,
            pending_checks,
            passed_check_count,
            failing_targets,
            untrusted_note: (!untrusted_notes.is_empty()).then(|| untrusted_notes.join("; ")),
        };
    }

    if !untrusted_notes.is_empty() {
        return TestOutcomeEvidence::Unavailable {
            reason: format!(
                "stored CI check payload was unreadable ({})",
                untrusted_notes.join("; ")
            ),
        };
    }

    let reason = match other_head_polled {
        Some(other) => format!(
            "no CI/test observation recorded for reviewed commit {reviewed_sha} (latest stored PR poll is at {other})"
        ),
        None => format!("no CI/test observation recorded for reviewed commit {reviewed_sha}"),
    };
    TestOutcomeEvidence::Unavailable { reason }
}

fn parse_remediation_failed_checks(
    raw_json: &str,
    failing_checks: &mut Vec<CheckOutcomeSummary>,
    untrusted_notes: &mut Vec<&'static str>,
) {
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
        #[serde(default)]
        conclusion: String,
    }
    let Ok(entries) = serde_json::from_str::<Vec<Entry>>(raw_json) else {
        if !untrusted_notes.contains(&"stored failed_checks JSON failed validation") {
            untrusted_notes.push("stored failed_checks JSON failed validation");
        }
        return;
    };
    for entry in entries {
        let name = entry.name.trim();
        if name.is_empty() || failing_checks.iter().any(|c| c.name == name) {
            continue;
        }
        let status = if entry.conclusion.trim().is_empty() {
            "FAILURE".to_owned()
        } else {
            entry.conclusion.trim().to_owned()
        };
        failing_checks.push(CheckOutcomeSummary {
            name: name.to_owned(),
            status,
        });
    }
}

enum PolledCheck {
    Passed,
    Failed,
    Pending,
}

/// The stored machine state decides; records without one (the compact
/// `name` / `conclusion` poll shape) are classified by conclusion.
fn classify_polled_check(state: Option<&str>, conclusion: &str) -> PolledCheck {
    match state.map(str::to_ascii_lowercase).as_deref() {
        Some("passed") => PolledCheck::Passed,
        Some("failed") => PolledCheck::Failed,
        Some("pending") => PolledCheck::Pending,
        _ => match conclusion.to_ascii_uppercase().as_str() {
            "SUCCESS" | "NEUTRAL" | "SKIPPED" => PolledCheck::Passed,
            "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE" | "STALE" | "ERROR" => {
                PolledCheck::Failed
            }
            _ => PolledCheck::Pending,
        },
    }
}

fn parse_polled_ci_detail(
    raw_json: &str,
    failing_checks: &mut Vec<CheckOutcomeSummary>,
    pending_checks: &mut Vec<CheckOutcomeSummary>,
    passed_check_count: &mut usize,
    untrusted_notes: &mut Vec<&'static str>,
) -> (bool, Option<String>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        if !untrusted_notes.contains(&"stored ci_required_detail JSON failed validation") {
            untrusted_notes.push("stored ci_required_detail JSON failed validation");
        }
        return (false, None);
    };
    let Some(items) = value.as_array() else {
        if !untrusted_notes.contains(&"stored ci_required_detail JSON is not an array") {
            untrusted_notes.push("stored ci_required_detail JSON is not an array");
        }
        return (false, None);
    };
    let mut has_queue_override = false;
    let mut raw_pr_head_ci_state: Option<String> = None;
    for item in items {
        if item.get("surface").and_then(|v| v.as_str()) == Some("merge_queue") {
            has_queue_override = true;
            if raw_pr_head_ci_state.is_none() {
                raw_pr_head_ci_state = item
                    .get("pr_head_ci_state")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
        }
    }
    for record in boss_work_db::parse_stored_ci_check_records(Some(raw_json)) {
        let check = record.check;
        if check.surface.as_deref() == Some("merge_queue") {
            continue;
        }
        if !check.required.unwrap_or(true) {
            continue;
        }
        let name = check.name;
        let conclusion = check.conclusion.as_deref().unwrap_or("");
        let label = check.status.as_deref().unwrap_or("");
        match classify_polled_check(record.state.as_deref(), conclusion) {
            PolledCheck::Passed => *passed_check_count += 1,
            PolledCheck::Failed => {
                if !failing_checks.iter().any(|c| c.name == name) {
                    let status = if !conclusion.is_empty() { conclusion } else { "failed" };
                    failing_checks.push(CheckOutcomeSummary {
                        name,
                        status: status.to_owned(),
                    });
                }
            }
            PolledCheck::Pending => {
                if !pending_checks.iter().any(|c| c.name == name) {
                    let status = if !label.is_empty() {
                        label
                    } else if !conclusion.is_empty() {
                        conclusion
                    } else {
                        "pending"
                    };
                    pending_checks.push(CheckOutcomeSummary {
                        name,
                        status: status.to_owned(),
                    });
                }
            }
        }
    }
    (has_queue_override, raw_pr_head_ci_state)
}
