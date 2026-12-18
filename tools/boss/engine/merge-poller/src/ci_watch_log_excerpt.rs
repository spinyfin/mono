//! Pre-spawn log excerpt: the CI evidence stored on a remediation attempt for
//! the fix worker's brief.

use super::try_task_ci_log_reader_factory;
use crate::RequiredCheckFailure;
use crate::work::{CiRemediation, WorkDb};

/// Time allowed for reading the failing jobs' logs for an excerpt. Shorter
/// than the grant path's overall gather timeout, so the logs that did arrive
/// are still stored.
const EXCERPT_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(40);

/// Name of the first failing check that has a job log to read.
pub(super) fn first_job_name(failures: &[RequiredCheckFailure]) -> String {
    failures
        .iter()
        .find(|f| f.provider_job_id.is_some())
        .map(|f| f.name.clone())
        .unwrap_or_default()
}

/// Best-effort: store an excerpt of the failing jobs' logs on the
/// `ci_remediations` row so the worker revision directive can embed concrete
/// evidence. Skips silently when no job id is available or no log can be read;
/// because CI-fix workers may lack CI provider credentials, without an excerpt
/// the worker may have no CI log evidence.
///
/// With `failing_test_lines` the excerpt names the failing test cases found in
/// the full logs; without it, it is the last 100 lines of the first failing
/// job's log.
///
/// `make_reader` is the injectable factory (production:
/// [`crate::ci_log_reader::reader_for`]; tests: no-op or a recording fake).
/// Callers must not hardcode CLI binary paths here — the factory owns
/// provider dispatch and any test doubles.
pub(super) async fn fetch_and_store_log_excerpt(
    work_db: &WorkDb,
    attempt: &CiRemediation,
    failures: &[RequiredCheckFailure],
    make_reader: crate::ci_log_reader::CiLogReaderFactory,
    failing_test_lines: bool,
) {
    // `BuildkiteLogReader` needs pipeline + build number to avoid `bk`
    // resolving its pipeline from cwd (which fails outside a repo
    // checkout — the engine never runs with cwd inside one). The factory
    // (`reader_for` in production) parses both out of `target_url`
    // internally and falls back to a reader that errors cleanly if either
    // is unparseable.
    let task_factory = try_task_ci_log_reader_factory();
    let make_reader = |provider: crate::ci_log_reader::CiProvider, url: &str| match &task_factory {
        Some(factory) => factory(provider, url),
        None => make_reader(provider, url),
    };
    let excerpt = if failing_test_lines {
        crate::ci_log_reader::gather_brief_excerpt(failures, make_reader, EXCERPT_READ_DEADLINE).await
    } else {
        let Some((first_with_job, job_id)) = failures
            .iter()
            .find_map(|f| f.provider_job_id.as_deref().map(|id| (f, id)))
        else {
            return;
        };
        let reader = make_reader(first_with_job.provider, &first_with_job.target_url);
        match reader.read_log_tail(job_id, 100).await {
            Ok(log) => log,
            Err(err) => {
                tracing::debug!(
                    attempt_id = %attempt.id,
                    ?err,
                    "ci_watch: pre-spawn log fetch failed; excerpt will be absent",
                );
                return;
            }
        }
    };
    if !excerpt.is_empty()
        && let Err(err) = work_db.set_ci_remediation_log_excerpt(&attempt.id, &excerpt)
    {
        tracing::debug!(
            attempt_id = %attempt.id,
            ?err,
            "ci_watch: failed to store pre-spawn log excerpt",
        );
    }
}
