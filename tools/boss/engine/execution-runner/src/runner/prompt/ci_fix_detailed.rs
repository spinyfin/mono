//! Treatment CI-fix brief: render the mint-time failure-detail JSON.

use crate::work::CiRemediation;

/// Rendered treated CI-fix failure detail plus structural capabilities used by
/// the prompt composer.
pub(super) struct RenderedDetailedFailure {
    pub markdown: String,
    pub has_usable_evidence: bool,
    pub has_bazel_targets: bool,
}

/// Markdown for the treated CI-fix brief, or `None` when the snapshot is
/// missing or malformed — the caller then keeps today's
/// check list and log tail.
pub(super) fn try_render_detailed_failure(attempt: &CiRemediation) -> Option<RenderedDetailedFailure> {
    let detail = crate::ci_log_reader::FailureDetail::from_json(attempt.failure_detail.as_deref()?)?;
    Some(RenderedDetailedFailure {
        has_usable_evidence: detail.has_usable_evidence(),
        has_bazel_targets: detail.has_bazel_targets(),
        markdown: crate::ci_log_reader::format_detailed_brief_from_detail(&detail),
    })
}

/// True when any failing check in `failed_checks_json` declares a
/// `BOSS_CI_VERIFICATION.json` verification contract.
pub(super) fn has_declared_contract(failed_checks_json: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Entry {
        #[serde(default)]
        verification: Vec<crate::queue_ci_contract::RequiredRun>,
    }
    serde_json::from_str::<Vec<Entry>>(failed_checks_json)
        .is_ok_and(|entries| entries.iter().any(|e| !e.verification.is_empty()))
}

/// Step 2 evidence: point at the detailed failure when it carries usable job
/// evidence, otherwise embed the engine-collected log tail (or say none was
/// produced).
pub(super) fn push_failure_evidence(
    out: &mut String,
    attempt: &CiRemediation,
    detailed: Option<&RenderedDetailedFailure>,
) {
    if detailed.is_some_and(|d| d.has_usable_evidence) {
        out.push_str(
            "The gathered failure detail is in **Detailed failure** above. Classify from that \
             evidence; fetch a fuller log only if the excerpt is not decisive.\n\n",
        );
        return;
    }
    let excerpt = attempt.log_excerpt.as_deref().map(str::trim);
    if excerpt.is_some_and(|e| e.starts_with(crate::ci_log_reader::FAILING_TESTS_HEADING)) {
        out.push_str(
            "Engine-collected log excerpt. The engine read the full logs of the failing jobs, so you \
             do not need CI provider access to see which tests failed:\n\n",
        );
    } else {
        out.push_str("Engine-collected log excerpt (failing job tail):\n\n");
    }
    match excerpt {
        Some(tail) if !tail.is_empty() => {
            out.push_str("```\n");
            out.push_str(tail);
            out.push_str("\n```\n\n");
        }
        _ => {
            out.push_str(
                "_The engine's pre-spawn log fetch did not produce an excerpt for this attempt. \
                 Read it with `boss ci log` as described above; failing that, use the \
                 ready-to-run `bk job log` commands or `gh run view --log-failed --job <job-id>` \
                 (job id from the failing check URL)._\n\n",
            );
        }
    }
}

/// Render the `failed_checks` JSON blob (one entry per failing required
/// check at trigger time) as a small bulleted list for the worker
/// prompt. Returns `None` when the blob is missing or malformed — the
/// caller falls back to a generic instruction.
pub(super) fn render_failed_checks_markdown(failed_checks_json: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct Entry {
        name: String,
        conclusion: String,
        target_url: String,
        provider: String,
        #[serde(default)]
        provider_job_id: Option<String>,
        #[serde(default)]
        verification: Vec<crate::queue_ci_contract::RequiredRun>,
    }
    let entries: Vec<Entry> = serde_json::from_str(failed_checks_json).ok()?;
    if entries.is_empty() {
        return None;
    }
    let mut out = String::new();
    for e in &entries {
        out.push_str(&format!(
            "- `{name}` — {conclusion} ({provider}): {url}",
            name = e.name,
            conclusion = e.conclusion,
            provider = e.provider,
            url = e.target_url,
        ));
        if let Some(job_id) = e.provider_job_id.as_deref() {
            out.push_str(&format!(" (job `{job_id}`)"));
        }
        out.push('\n');
        for run in &e.verification {
            out.push_str(&format!(
                "  Required {:?} verification ({:?}): `{}`\n",
                run.kind, run.tool, run.command
            ));
        }
    }
    Some(out)
}

/// Durable flake failures override the generic retry playbook.
pub(super) fn push_durable_flake_guidance(out: &mut String, attempt: &CiRemediation) {
    let durable_flakes = boss_work_db::failed_flaky_changed_tests(&attempt.failed_checks);
    if !durable_flakes.is_empty() {
        out.push_str(&format!(
            "### A new commit is required\n\n{}\n\nThese failed `flaky-changed-test:` statuses are durable records on the head commit. Re-running the same commit cannot help, even if Bazel reports a cached pass. Classify this as `tractable`, not `flaky_or_infra`, and fix the flaky test. An empty commit or weakening the check is not a fix. If the test is unrelated to this PR and already fixed on `main`, bring that fix into a new head commit and validate it. This rule overrides the retrigger playbook below.\n\n",
            durable_flakes.iter().map(|name| format!("- `{name}`")).collect::<Vec<_>>().join("\n"),
        ));
    }
}
