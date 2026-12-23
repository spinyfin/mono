//! Lossless current-check details beside the existing lifecycle classification.

use boss_observation_contracts::ci_observations::{CheckRole, CiCheck, CiChecks, CiCompleteness};
use serde_json::Value;

use crate::classify::{
    latest_check_leaves, leaf_check_name, leaf_details_url, leaf_matches_check_name, review_signal_checks_for_owner,
};
use crate::{OpenPrCiStatus, TRUNK_QUEUE_CHECK_NAME_PREFIX};

pub(crate) fn capture_checks(root: &Value, owner: &str, status: OpenPrCiStatus) -> CiChecks {
    let leaves = root["statusCheckRollup"].as_array();
    let completeness = match leaves {
        None => CiCompleteness::Missing,
        Some(leaves) if leaves.is_empty() => CiCompleteness::Missing,
        Some(leaves) if leaves.iter().any(|leaf| leaf_check_name(leaf).is_none()) => CiCompleteness::Incomplete {
            reason: "rollup contains unnamed or malformed checks".to_owned(),
        },
        Some(_) if root["ciRollupComplete"] != true => CiCompleteness::Incomplete {
            reason: "rollup pagination or head identity did not prove completeness".to_owned(),
        },
        Some(_) => CiCompleteness::Complete,
    };
    let checks: Vec<CiCheck> = latest_check_leaves(leaves.map(Vec::as_slice).unwrap_or_default())
        .into_iter()
        .map(|(name, leaf)| {
            let role = if leaf_matches_check_name(leaf, review_signal_checks_for_owner(owner)) {
                CheckRole::Review
            } else if name.starts_with(TRUNK_QUEUE_CHECK_NAME_PREFIX) {
                CheckRole::MergeQueue
            } else {
                CheckRole::Ci
            };
            CiCheck::builder()
                .name(name)
                .verdict(boss_github::classify_rollup_leaf(leaf))
                .maybe_details_url(leaf_details_url(leaf))
                .required(leaf["isRequired"].as_bool().unwrap_or(true))
                .role(role)
                .maybe_status(
                    leaf["status"]
                        .as_str()
                        .or_else(|| leaf["state"].as_str())
                        .map(str::to_owned),
                )
                .maybe_conclusion(boss_github::leaf_verdict_token(leaf).map(str::to_owned))
                .build()
        })
        .collect();
    let has_ci_leaf = checks.iter().any(|c| c.role == CheckRole::Ci);
    // Observation consumers must not treat an incomplete rollup or a
    // review/queue-only page as successful CI. Lifecycle `ci` keeps the
    // classified status; this field is the stricter observation view.
    let required_status =
        if status == OpenPrCiStatus::Clean && (completeness != CiCompleteness::Complete || !has_ci_leaf) {
            OpenPrCiStatus::InFlight
        } else {
            status
        };
    CiChecks {
        checks,
        completeness,
        required_status,
    }
}

/// Completeness is established by the connection, not by a short page or a
/// green aggregate. A missing pageInfo/totalCount/head stays unverified.
pub(crate) fn rollup_complete(node: &Value) -> bool {
    let commit = &node["commits"]["nodes"][0]["commit"];
    let contexts = &commit["statusCheckRollup"]["contexts"];
    let count_matches = match (contexts["nodes"].as_array(), contexts["totalCount"].as_u64()) {
        (Some(nodes), Some(total)) => nodes.len() as u64 == total,
        _ => false,
    };
    count_matches
        && contexts["pageInfo"]["hasNextPage"] == false
        && commit["oid"]
            .as_str()
            .is_some_and(|sha| !sha.is_empty() && node["headRefOid"] == sha)
}

/// [`rollup_complete`] for a connection whose continuation pages were followed
/// to the end on the same head: `flat` must then hold every context the first
/// page counted.
pub(crate) fn paginated_rollup_complete(node: &Value, flat: &Value) -> bool {
    let commit = &node["commits"]["nodes"][0]["commit"];
    let total = commit["statusCheckRollup"]["contexts"]["totalCount"].as_u64();
    let listed = flat["statusCheckRollup"].as_array().map(|leaves| leaves.len() as u64);
    total.is_some()
        && total == listed
        && commit["oid"]
            .as_str()
            .is_some_and(|sha| !sha.is_empty() && node["headRefOid"] == sha)
}
