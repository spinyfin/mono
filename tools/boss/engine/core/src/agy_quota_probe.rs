//! Composition glue: the driver-quota panel's Antigravity (`agy`) probe.
//!
//! `boss-engine-driver-quota` parses `/usage` JSON but does not know how to
//! run `agy` in a scoped HOME. The driver crate knows the scoped runner but
//! knows nothing about the quota panel. This module is the one place the two
//! meet.

use async_trait::async_trait;
use boss_engine_driver_quota::DriverQuotaProbe;
use boss_protocol::{DriverQuotaFailureKind, DriverQuotaOutcome};

/// [`DriverQuotaProbe`] that runs the driver's scoped `agy --print /usage`.
pub(crate) struct AgyQuotaProbe {
    pub flags: std::sync::Arc<boss_feature_flags::FeatureFlagsStore>,
}

impl AgyQuotaProbe {
    fn credit_aware(&self) -> bool {
        self.flags.is_enabled(boss_feature_flags::AGY_CREDIT_AWARE_FLAG)
    }
}

#[async_trait]
impl DriverQuotaProbe for AgyQuotaProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_AGY
    }

    async fn probe_admission(&self, model: &str) -> boss_engine_driver_quota::admission::AdmissionReport {
        use boss_engine_driver_quota::admission::{AdmissionFailure, AdmissionOutcome, AdmissionReport};
        let started = std::time::Instant::now();
        if !(model.starts_with("gemini-") || model.starts_with("claude-")) {
            return AdmissionReport::new(AdmissionOutcome::Failed(AdmissionFailure::UnsupportedModel), 0, started);
        }
        let flags = self.flags.clone();
        let joined = tokio::task::spawn_blocking(move || {
            boss_engine_driver::agy::quota::quota_json(|| flags.is_enabled(boss_feature_flags::AGY_CREDIT_AWARE_FLAG))
        })
        .await;
        let requests = if matches!(&joined, Ok(Ok(output)) if output.credits_json.is_some()) {
            2
        } else {
            1
        };
        let outcome = admission_from_quota_result(joined, model, self.credit_aware());
        AdmissionReport::new(outcome, requests, started)
    }

    /// `agy --print /usage` is a local command; captured fixtures show
    /// `num_turns: 0`.
    fn spends_model_tokens(&self) -> bool {
        false
    }

    fn timeout(&self) -> Option<std::time::Duration> {
        // Two bounded local commands in one isolated home.
        self.credit_aware().then_some(std::time::Duration::from_secs(50))
    }

    async fn probe(&self) -> DriverQuotaOutcome {
        let flags = self.flags.clone();
        let joined = tokio::task::spawn_blocking(move || {
            boss_engine_driver::agy::quota::quota_json(|| flags.is_enabled(boss_feature_flags::AGY_CREDIT_AWARE_FLAG))
        })
        .await;
        self.outcome_from_quota_result(joined)
    }
}

impl AgyQuotaProbe {
    fn outcome_from_quota_result(
        &self,
        joined: Result<anyhow::Result<boss_engine_driver::agy::quota::QuotaOutput>, tokio::task::JoinError>,
    ) -> DriverQuotaOutcome {
        match joined {
            Ok(Ok(output)) => {
                let outcome = boss_engine_driver_quota::agy::parse_usage_json(&output.usage_json);
                if self.credit_aware() {
                    boss_engine_driver_quota::agy::with_credits(
                        outcome,
                        output.credits_json.as_deref(),
                        output.credits_enabled,
                    )
                } else {
                    outcome
                }
            }
            Ok(Err(err)) => map_runner_error(&err),
            Err(_) => unavailable(DriverQuotaFailureKind::ProbeFailed, "agy quota probe task failed"),
        }
    }
}

fn admission_from_quota_result(
    joined: Result<anyhow::Result<boss_engine_driver::agy::quota::QuotaOutput>, tokio::task::JoinError>,
    model: &str,
    credit_aware: bool,
) -> boss_engine_driver_quota::admission::AdmissionOutcome {
    use boss_engine_driver_quota::admission::{AdmissionFailure, AdmissionOutcome};
    match joined {
        Ok(Ok(output)) => {
            let quota = boss_engine_driver_quota::admission::agy(&output.usage_json, model);
            if credit_aware && matches!(quota, AdmissionOutcome::Exhausted { .. }) {
                let reading = boss_engine_driver_quota::agy::with_credits(
                    boss_engine_driver_quota::agy::parse_usage_json(&output.usage_json),
                    output.credits_json.as_deref(),
                    output.credits_enabled,
                );
                if matches!(reading, DriverQuotaOutcome::Reading(reading) if reading.credits.is_some_and(|c| c.available()))
                {
                    return AdmissionOutcome::Verified;
                }
            }
            quota
        }
        Ok(Err(err)) => admission_runner_error(&err),
        _ => AdmissionOutcome::Failed(AdmissionFailure::Unknown),
    }
}

fn admission_runner_error(error: &anyhow::Error) -> boss_engine_driver_quota::admission::AdmissionOutcome {
    use boss_engine_driver::agy::quota::QuotaProbeError;
    use boss_engine_driver_quota::admission::{AdmissionFailure, AdmissionOutcome};
    if error.chain().any(|cause| {
        cause
            .downcast_ref::<boss_engine_driver::agy::AgyNotInstalled>()
            .is_some()
    }) {
        return AdmissionOutcome::Failed(AdmissionFailure::NotInstalled);
    }
    match error.downcast_ref::<QuotaProbeError>() {
        Some(QuotaProbeError::Authentication) => AdmissionOutcome::Failed(AdmissionFailure::Authentication),
        Some(QuotaProbeError::Network) => AdmissionOutcome::Failed(AdmissionFailure::Network),
        Some(QuotaProbeError::Exhausted { reset_epoch_s }) => AdmissionOutcome::Exhausted {
            resets_at_epoch_s: *reset_epoch_s,
        },
        _ => AdmissionOutcome::Failed(AdmissionFailure::Unknown),
    }
}

fn map_runner_error(err: &anyhow::Error) -> DriverQuotaOutcome {
    if err.chain().any(|cause| {
        cause
            .downcast_ref::<boss_engine_driver::agy::AgyNotInstalled>()
            .is_some()
    }) {
        return unavailable(
            DriverQuotaFailureKind::NotInstalled,
            "agy is not installed or not on PATH",
        );
    }
    unavailable(
        DriverQuotaFailureKind::ProbeFailed,
        user_facing_reason(&format!("{err:#}")),
    )
}

fn user_facing_reason(detail: &str) -> String {
    detail
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .unwrap_or("Could not read agy quota")
        .to_owned()
}

fn unavailable(kind: DriverQuotaFailureKind, reason: impl Into<String>) -> DriverQuotaOutcome {
    DriverQuotaOutcome::Unavailable {
        kind,
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_admission_requires_positive_enabled_observation_and_preserves_real_errors() {
        use boss_engine_driver_quota::admission::AdmissionOutcome;
        for (enabled, balance, flag, available) in [
            (Some(true), Some(20000), true, true),
            (Some(true), Some(0), true, false),
            (Some(false), Some(20000), true, false),
            (None, Some(20000), true, false),
            (Some(true), None, true, false),
            (Some(true), Some(20000), false, false),
        ] {
            for (model, prefix) in [("gemini-4-neon", "gemini"), ("claude-sonnet-5-5", "3p")] {
                let usage = serde_json::json!({"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[{
                    "name":"fixture", "buckets":[
                        {"id":format!("{prefix}-weekly"),"window":"weekly","remaining_fraction":0.0},
                        {"id":format!("{prefix}-5h"),"window":"5h","remaining_fraction":0.9694}
                    ]
                }]}}});
                let output = boss_engine_driver::agy::quota::QuotaOutput {
                    usage_json: usage.to_string(), credits_enabled: enabled,
                    credits_json: balance.map(|balance| serde_json::json!({"status":"SUCCESS","num_turns":0,"command":{"name":"credits","data":{"remaining_credits":balance}}}).to_string()),
                };
                let result = admission_from_quota_result(Ok(Ok(output)), model, flag);
                assert_eq!(result == AdmissionOutcome::Verified, available);
                if !available {
                    assert!(matches!(result, AdmissionOutcome::Exhausted { .. }));
                }
            }
        }
        let error = boss_engine_driver::agy::quota::QuotaProbeError::Exhausted {
            reset_epoch_s: Some(12345),
        };
        assert_eq!(
            admission_from_quota_result(Ok(Err(error.into())), "claude-sonnet-5-5", true),
            AdmissionOutcome::Exhausted {
                resets_at_epoch_s: Some(12345)
            }
        );
    }

    #[test]
    fn successful_output_is_handed_to_the_parser_and_switch_off_strips_credits() {
        let tmp = tempfile::tempdir().unwrap();
        let flags = std::sync::Arc::new(boss_feature_flags::FeatureFlagsStore::new(
            tmp.path().join("flags.toml"),
        ));
        let probe = AgyQuotaProbe { flags: flags.clone() };
        let result = |usage: &str| {
            Ok(Ok(boss_engine_driver::agy::quota::QuotaOutput {
            usage_json: usage.to_owned(),
            credits_json: Some(r#"{"status":"SUCCESS","num_turns":0,"command":{"name":"credits","data":{"remaining_credits":20000}}}"#.to_owned()),
            credits_enabled: Some(true),
        }))
        };
        assert!(matches!(
            probe.outcome_from_quota_result(result("{")),
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::Unparseable,
                ..
            }
        ));
        let usage = r#"{"status":"SUCCESS","num_turns":0,"command":{"name":"usage","data":{"groups":[{"name":"Gemini","buckets":[{"id":"gemini-weekly","window":"weekly","remaining_fraction":0.5}]}]}}}"#;
        let DriverQuotaOutcome::Reading(reading) = probe.outcome_from_quota_result(result(usage)) else {
            panic!("reading")
        };
        assert_eq!(reading.credits.unwrap().remaining_credits, Some(20000));
        flags.set(boss_feature_flags::AGY_CREDIT_AWARE_FLAG, false).unwrap();
        let DriverQuotaOutcome::Reading(reading) = probe.outcome_from_quota_result(result(usage)) else {
            panic!("reading")
        };
        assert_eq!(reading.credits, None);
        assert_eq!(reading.used_percent, 50.0);
        flags.set(boss_feature_flags::AGY_CREDIT_AWARE_FLAG, true).unwrap();
        let DriverQuotaOutcome::Reading(reading) = probe.outcome_from_quota_result(result(usage)) else {
            panic!("reading")
        };
        assert_eq!(reading.credits.unwrap().enabled, Some(true));
    }

    #[test]
    fn binary_resolution_failure_maps_to_not_installed() {
        let err = anyhow::Error::new(boss_engine_driver::agy::AgyNotInstalled(
            "`which agy` failed; install Antigravity CLI or set BOSS_AGY_BIN".into(),
        ));
        match map_runner_error(&err) {
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::NotInstalled,
                ..
            } => {}
            other => panic!("expected NotInstalled, got {other:?}"),
        }
    }

    #[test]
    fn free_text_which_agy_message_does_not_map_to_not_installed() {
        let err = anyhow::anyhow!("`which agy` failed; install Antigravity CLI or set BOSS_AGY_BIN");
        match map_runner_error(&err) {
            DriverQuotaOutcome::Unavailable {
                kind: DriverQuotaFailureKind::ProbeFailed,
                ..
            } => {}
            other => panic!("expected ProbeFailed without a typed error, got {other:?}"),
        }
    }

    #[test]
    fn lock_contention_and_command_failures_map_to_probe_failed() {
        for message in [
            "agy quota check already running",
            "agy quota command failed or timed out",
            "agy quota output was not UTF-8",
            "Could not provision isolated agy quota home",
        ] {
            match map_runner_error(&anyhow::anyhow!("{message}")) {
                DriverQuotaOutcome::Unavailable {
                    kind: DriverQuotaFailureKind::ProbeFailed,
                    ..
                } => {}
                other => panic!("{message}: expected ProbeFailed, got {other:?}"),
            }
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use boss_engine_driver::agy::quota::QuotaProbeError;
    use boss_engine_driver_quota::admission::{AdmissionFailure, AdmissionOutcome};

    #[test]
    fn typed_runner_failures_map_without_leaking_text() {
        for (error, expected) in [
            (
                QuotaProbeError::Authentication,
                AdmissionOutcome::Failed(AdmissionFailure::Authentication),
            ),
            (
                QuotaProbeError::Network,
                AdmissionOutcome::Failed(AdmissionFailure::Network),
            ),
            (
                QuotaProbeError::Unknown,
                AdmissionOutcome::Failed(AdmissionFailure::Unknown),
            ),
            (
                QuotaProbeError::Exhausted {
                    reset_epoch_s: Some(123),
                },
                AdmissionOutcome::Exhausted {
                    resets_at_epoch_s: Some(123),
                },
            ),
            (
                QuotaProbeError::Exhausted { reset_epoch_s: None },
                AdmissionOutcome::Exhausted {
                    resets_at_epoch_s: None,
                },
            ),
        ] {
            assert_eq!(
                admission_runner_error(&anyhow::Error::new(error).context("secret")),
                expected
            );
        }
        assert_eq!(
            admission_runner_error(
                &anyhow::Error::new(boss_engine_driver::agy::AgyNotInstalled("secret".into())).context("wrapper")
            ),
            AdmissionOutcome::Failed(AdmissionFailure::NotInstalled)
        );
        assert_eq!(
            admission_runner_error(&anyhow::anyhow!("secret")),
            AdmissionOutcome::Failed(AdmissionFailure::Unknown)
        );
    }

    #[tokio::test]
    async fn unsupported_model_does_not_spawn_and_join_failure_is_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let probe = AgyQuotaProbe {
            flags: std::sync::Arc::new(boss_feature_flags::FeatureFlagsStore::new(
                tmp.path().join("flags.toml"),
            )),
        };
        assert!(probe.credit_aware());
        assert_eq!(probe.timeout(), Some(std::time::Duration::from_secs(50)));
        probe
            .flags
            .set(boss_feature_flags::AGY_CREDIT_AWARE_FLAG, false)
            .unwrap();
        assert!(!probe.credit_aware());
        assert_eq!(probe.timeout(), None);
        let report = probe.probe_admission("gpt-oss-120b-medium").await;
        assert_eq!(report.requests, 0);
        assert_eq!(
            report.outcome,
            AdmissionOutcome::Failed(AdmissionFailure::UnsupportedModel)
        );
        let joined = tokio::spawn(async {
            panic!("fixture panic");
        })
        .await
        .unwrap_err();
        assert_eq!(
            admission_from_quota_result(Err(joined), "gemini-3-pro", true),
            AdmissionOutcome::Failed(AdmissionFailure::Unknown)
        );
        assert_eq!(
            admission_from_quota_result(
                Ok(Ok(boss_engine_driver::agy::quota::QuotaOutput {
                    usage_json: "{}".into(),
                    credits_json: None,
                    credits_enabled: None
                })),
                "gemini-3-pro",
                true
            ),
            AdmissionOutcome::Failed(AdmissionFailure::Unknown)
        );
    }
}
