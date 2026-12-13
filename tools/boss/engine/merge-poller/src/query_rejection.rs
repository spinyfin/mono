//! GraphQL request errors: a probe query GitHub refused to execute at all.
//!
//! A query that fails validation (a field selected directly on a union, a
//! field or argument that does not exist, a parse error) fails identically on
//! every retry, whatever the batch size. Retrying it in halves and then per
//! PR turns one bad query into thousands of failed calls an hour, which is
//! what tripped GitHub's secondary rate limits once before. The batched probe
//! therefore reads such a response as final for the pass: it logs GitHub's
//! message at error level, counts it in `merge_poller.probe_query_rejected`
//! and returns an error for every PR in the batch.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::metrics::Registry;

crate::register_counter!(
    PROBE_QUERY_REJECTED,
    "merge_poller.probe_query_rejected",
    "Merge-poller GraphQL queries GitHub rejected as invalid before executing them; the probe is skipped for that pass, not retried."
);

/// Prefix of the per-PR error a rejected probe query leaves.
pub(crate) const QUERY_REJECTED: &str = "GitHub rejected the merge-poller GraphQL query as invalid";

/// Rejections not yet published to the registry. The probe has no registry
/// of its own; [`publish_rejections`] moves this into
/// [`PROBE_QUERY_REJECTED`] at the end of each detection pass.
static UNPUBLISHED_REJECTIONS: AtomicU64 = AtomicU64::new(0);

/// GitHub's messages, when `body` is a GraphQL *request error*: the server
/// rejected the document before executing it, so it carries no `data` key at
/// all (GraphQL spec, "Response Format"), and every error is a validation or
/// parse failure.
///
/// Validation failures carry an `extensions.code` (`selectionMismatch`,
/// `undefinedField`, `missingRequiredArguments`, …); parse failures say
/// "Parse error". Errors GitHub types with a top-level `type`
/// (`RATE_LIMITED`, `MAX_NODE_LIMIT_EXCEEDED`, …) are not validation
/// failures: they depend on quota or on the batch's size, so they keep the
/// existing retry handling. A response with `data`, even `null`, reached
/// execution (a timeout, an unresolvable alias) and is not a request error.
pub(crate) fn request_error_messages(body: &serde_json::Value) -> Option<Vec<String>> {
    let object = body.as_object()?;
    if object.contains_key("data") {
        return None;
    }
    let errors = object.get("errors")?.as_array().filter(|errors| !errors.is_empty())?;
    let mut messages = Vec::with_capacity(errors.len());
    for error in errors {
        if error.get("type").is_some() {
            return None;
        }
        let message = error.get("message").and_then(|m| m.as_str()).unwrap_or_default();
        let has_code = error
            .get("extensions")
            .and_then(|extensions| extensions.get("code"))
            .is_some_and(|code| code.is_string());
        if !has_code && !message.starts_with("Parse error") {
            return None;
        }
        messages.push(message.to_owned());
    }
    Some(messages)
}

/// Fail `urls` loudly for this pass because GitHub rejected `query_kind`'s
/// query: one error-level log with GitHub's messages, one count toward
/// [`PROBE_QUERY_REJECTED`], and an error result per PR so none of them is
/// read as observed.
pub(crate) fn reject(
    query_kind: &'static str,
    messages: &[String],
    urls: &[String],
) -> std::collections::HashMap<String, std::result::Result<boss_observation_contracts::PrLifecycleProbe, String>> {
    record(query_kind, messages, urls.len());
    let error = format!("{QUERY_REJECTED}: {}; not retried this pass", messages.join("; "));
    urls.iter().map(|url| (url.clone(), Err(error.clone()))).collect()
}

/// Log and count one rejected query covering `pr_count` PRs.
pub(crate) fn record(query_kind: &'static str, messages: &[String], pr_count: usize) {
    tracing::error!(
        query_kind,
        pr_count,
        errors = %messages.join("; "),
        "merge poller: GitHub rejected the GraphQL query as invalid; the query is wrong, not the PRs, so it is \
         not retried in halves or per PR — these PRs stay unobserved until the query is fixed",
    );
    UNPUBLISHED_REJECTIONS.fetch_add(1, Ordering::Relaxed);
    let _ = crate::probe_budget::CONTEXT.try_with(|context| {
        context
            .trace
            .record_probe_work("probe_query_rejected", Default::default(), 1, 0, pr_count)
    });
}

/// Move the rejections counted since the last call into `registry`.
pub(crate) fn publish_rejections(registry: &Registry) {
    let count = UNPUBLISHED_REJECTIONS.swap(0, Ordering::Relaxed);
    if count > 0 {
        PROBE_QUERY_REJECTED.inc_by(registry, count);
    }
}

pub(crate) fn register(registry: &Registry) {
    registry.register_counter(&PROBE_QUERY_REJECTED);
}
