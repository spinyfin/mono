//! Evaluation of non-secret Apple signing facts (`apple_signing_files`).
//!
//! `Boss.app` parses `.p12` and `.mobileprovision` files in memory via
//! `Security.framework`, zeroes secret buffers, and submits only public
//! X.509/CMS metadata ([`LocalSigningFacts`]). This module evaluates those
//! facts against the step's `runbook-check` rules and re-checks expiry
//! against `now_ms` after the `.p12` has been deleted from disk.

use std::time::Duration;

use boss_engine_storage_values::runbook::{LocalSigningFacts, StepEvidenceDetail};
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_runbook_format::CheckSpec;

use crate::CheckEvaluation;

/// Default timeout for `apple_signing_files` checks.
pub const DEFAULT_APPLE_SIGNING_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum timeout for `apple_signing_files` checks.
pub const MAX_APPLE_SIGNING_TIMEOUT: Duration = Duration::from_secs(15);

/// Declarative expectations extracted from an `apple_signing_files` `CheckSpec`.
#[derive(Debug, Clone, Default)]
pub struct AppleSigningExpectations {
    pub team_id: Option<String>,
    pub app_id: Option<String>,
    pub cert_subject_prefix: Option<String>,
    pub require_app_store: bool,
}

impl AppleSigningExpectations {
    pub fn from_spec(spec: &CheckSpec) -> Self {
        let str_param = |keys: &[&str]| -> Option<String> {
            keys.iter()
                .find_map(|k| spec.parameters.get(*k).and_then(|v| v.as_str()).map(str::to_owned))
        };
        let require_app_store = spec
            .parameters
            .get("distribution_profile")
            .or_else(|| spec.parameters.get("require_app_store"))
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        Self {
            team_id: str_param(&["team_id", "expected_team_id"]),
            app_id: str_param(&["app_id", "expected_app_id"]),
            cert_subject_prefix: str_param(&["cert_subject_prefix"]),
            require_app_store,
        }
    }
}

/// Evaluator for persisted or newly submitted [`LocalSigningFacts`].
#[derive(Debug, Clone, Default)]
pub struct AppleSigningEvaluator;

impl AppleSigningEvaluator {
    pub fn evaluate(&self, spec: &CheckSpec, facts: Option<&LocalSigningFacts>, now_ms: i64) -> CheckEvaluation {
        let Some(facts) = facts else {
            return CheckEvaluation::not_yet_present("Select .p12 and .mobileprovision to verify");
        };
        let expected = AppleSigningExpectations::from_spec(spec);
        evaluate_signing_facts(facts, &expected, now_ms)
    }
}

/// Validate `facts` against `expected` and `now_ms`.
///
/// Returns `Pass` carrying the non-secret `facts` in `detail` so later checks
/// continue verifying expiry after the `.p12` file is deleted. Returns
/// `FailMalformed` on any mismatch or expiration (which transitions a
/// previously `CHECKED` step to `REGRESSED` in `WorkDb`).
pub fn evaluate_signing_facts(
    facts: &LocalSigningFacts,
    expected: &AppleSigningExpectations,
    now_ms: i64,
) -> CheckEvaluation {
    if let Some(prefix) = expected.cert_subject_prefix.as_deref()
        && !facts.cert_subject_cn.starts_with(prefix)
    {
        return CheckEvaluation::fail_malformed(format!(
            "Certificate CN \"{}\" does not start with \"{prefix}\"",
            facts.cert_subject_cn
        ));
    }

    if let Some(team_id) = expected.team_id.as_deref() {
        if facts.cert_team_id != team_id {
            return CheckEvaluation::fail_malformed(format!(
                "Certificate Team ID \"{}\" does not match expected \"{team_id}\"",
                facts.cert_team_id
            ));
        }
        if facts.profile_team_id != team_id {
            return CheckEvaluation::fail_malformed(format!(
                "Profile Team ID \"{}\" does not match expected \"{team_id}\"",
                facts.profile_team_id
            ));
        }
    } else if facts.cert_team_id != facts.profile_team_id {
        return CheckEvaluation::fail_malformed(format!(
            "Certificate Team ID \"{}\" does not match profile Team ID \"{}\"",
            facts.cert_team_id, facts.profile_team_id
        ));
    }

    if let Some(app_id) = expected.app_id.as_deref()
        && facts.profile_app_id != app_id
    {
        return CheckEvaluation::fail_malformed(format!(
            "Profile App ID \"{}\" does not match expected \"{app_id}\"",
            facts.profile_app_id
        ));
    }

    if expected.require_app_store {
        if facts.profile_get_task_allow {
            return CheckEvaluation::fail_malformed(
                "Provisioning profile has get-task-allow=true (Development profile); an App Store profile is required",
            );
        }
        if facts.profile_device_count > 0 {
            return CheckEvaluation::fail_malformed(format!(
                "Provisioning profile lists {} device(s); an App Store profile must have 0 devices",
                facts.profile_device_count
            ));
        }
    }

    let cert_sha1 = facts.cert_sha1_hex.trim();
    if cert_sha1.is_empty()
        || !facts
            .profile_cert_sha1s
            .iter()
            .any(|candidate| candidate.trim().eq_ignore_ascii_case(cert_sha1))
    {
        return CheckEvaluation::fail_malformed(
            "Provisioning profile does not include the selected certificate SHA-1 fingerprint",
        );
    }

    if now_ms >= facts.cert_not_after_ms {
        let expired_at = format_epoch_iso8601(facts.cert_not_after_ms.div_euclid(1000));
        return CheckEvaluation::fail_malformed(format!(
            "Signing certificate expired at {expired_at}; export and verify a new pair"
        ));
    }
    if now_ms >= facts.profile_expires_at_ms {
        let expired_at = format_epoch_iso8601(facts.profile_expires_at_ms.div_euclid(1000));
        return CheckEvaluation::fail_malformed(format!(
            "Provisioning profile expired at {expired_at}; export and verify a new pair"
        ));
    }

    let earliest_expiry_ms = facts.cert_not_after_ms.min(facts.profile_expires_at_ms);
    let valid_until = format_epoch_iso8601(earliest_expiry_ms.div_euclid(1000));
    CheckEvaluation::pass_with_detail(
        format!(
            "Cert & profile match (team {}, app {}, sha1 {}) · valid until {valid_until}",
            facts.cert_team_id,
            facts.profile_app_id,
            short_sha1(cert_sha1)
        ),
        StepEvidenceDetail {
            signing: Some(facts.clone()),
            verified_build: None,
        },
    )
}

fn short_sha1(sha1: &str) -> String {
    let clean: String = sha1.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() > 12 {
        clean[..12].to_ascii_uppercase()
    } else {
        clean.to_ascii_uppercase()
    }
}
