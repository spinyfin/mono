//! In-process read-only `engine_state` checks against `WorkDb`.
//!
//! `paired_device_connected` binds TestFlight phone verification (S8) to the
//! verified release build recorded by S7. It parses `paired_clients.last_client_version`
//! strictly as `BossFullVersion` (`"<version> (<build>)"`) stamped by
//! `sign-boss-ios.sh` and sent in `HandshakeRequest.client_version` by
//! `AppModel.currentIdentity`, rejecting unstamped cable-installed builds and
//! older TestFlight build numbers.

use std::time::Duration;

use anyhow::Result;
use boss_engine_storage_values::runbook::{RunbookRun, RunbookStepState, VerifiedBuild};
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_runbook_format::CheckSpec;
use boss_work_db::{PairedClient, WorkDb};

use crate::CheckEvaluation;

/// Default timeout for `engine_state` checks.
pub const DEFAULT_ENGINE_STATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum timeout for `engine_state` checks.
pub const MAX_ENGINE_STATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Parsed `BossFullVersion` stamped by `sign-boss-ios.sh` as `"<version> (<build>)"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BossFullVersion {
    pub marketing_version: String,
    pub build_number: u64,
}

/// Strictly parse `"<version> (<build>)"` into a [`BossFullVersion`].
///
/// Rejects cable-installed unstamped builds (`"0.0.0-dev-unstamped"`), bare
/// marketing versions (`"1.0.0"`), non-positive or non-numeric build numbers,
/// leading/trailing junk, and whitespace inside `<version>`.
pub fn parse_boss_full_version(raw: &str) -> Option<BossFullVersion> {
    let (version, rest) = raw.split_once(" (")?;
    let build_str = rest.strip_suffix(')')?;
    if version.is_empty() || version.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    if build_str.is_empty() || !build_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let build_number = build_str.parse::<u64>().ok()?;
    if build_number == 0 {
        return None;
    }
    Some(BossFullVersion {
        marketing_version: version.to_owned(),
        build_number,
    })
}

/// Parse a persisted `WorkDb` timestamp (epoch seconds integer or RFC 3339).
pub(crate) fn parse_timestamp_epoch_s(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if let Ok(epoch) = trimmed.parse::<i64>() {
        return Some(epoch);
    }
    chrono::DateTime::parse_from_rfc3339(trimmed)
        .ok()
        .map(|dt| dt.timestamp())
}

/// Read-only evaluator for `engine_state` checks.
#[derive(Debug, Clone, Default)]
pub struct EngineStateAdapter;

impl EngineStateAdapter {
    pub fn evaluate(&self, work_db: &WorkDb, run: &RunbookRun, spec: &CheckSpec) -> Result<CheckEvaluation> {
        let query = spec
            .parameters
            .get("query")
            .or_else(|| spec.parameters.get("check"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        match query {
            "paired_device_connected" => self.check_paired_device_connected(work_db, run, spec),
            "" => Ok(CheckEvaluation::fail_malformed(
                "engine_state check requires a 'query' field",
            )),
            other => Ok(CheckEvaluation::fail_malformed(format!(
                "unsupported engine_state query: {other}"
            ))),
        }
    }

    fn check_paired_device_connected(
        &self,
        work_db: &WorkDb,
        run: &RunbookRun,
        spec: &CheckSpec,
    ) -> Result<CheckEvaluation> {
        let platform = spec
            .parameters
            .get("platform")
            .and_then(|v| v.as_str())
            .unwrap_or("ios");
        let source_step_id = spec.parameters.get("from_step_evidence").and_then(|v| v.as_str());

        let (expected_version, min_build, not_before_epoch_s) = match source_step_id {
            Some(step_id) => {
                let Some(source_step) = run.steps.iter().find(|s| s.active && s.step_id == step_id) else {
                    return Ok(CheckEvaluation::not_yet_present(format!(
                        "Waiting for source step `{step_id}` to be active"
                    )));
                };
                match extract_source_build_requirement(source_step) {
                    Ok(req) => req,
                    Err(waiting) => return Ok(CheckEvaluation::not_yet_present(waiting)),
                }
            }
            None => {
                let version = spec
                    .parameters
                    .get("marketing_version")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
                let build = spec
                    .parameters
                    .get("min_build_number")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(1);
                (version, build, None)
            }
        };

        let clients = work_db.list_paired_clients(false)?;
        Ok(match_paired_device(
            &clients,
            platform,
            expected_version.as_deref(),
            min_build,
            not_before_epoch_s,
        ))
    }
}

fn extract_source_build_requirement(
    source_step: &RunbookStepState,
) -> std::result::Result<(Option<String>, u64, Option<i64>), String> {
    let Some(satisfied_raw) = source_step.satisfied_at.as_deref() else {
        return Err(format!(
            "Waiting for step `{}` to pass verification first",
            source_step.step_id
        ));
    };
    let Some(satisfied_at) = parse_timestamp_epoch_s(satisfied_raw) else {
        return Err(format!(
            "Step `{}` has unreadable satisfied_at timestamp",
            source_step.step_id
        ));
    };
    let Some(verified) = source_step
        .evidence_detail
        .as_ref()
        .and_then(|detail| detail.verified_build.as_ref())
    else {
        return Err(format!(
            "Waiting for step `{}` to record verified_build_number",
            source_step.step_id
        ));
    };
    let required_build = required_build_number(verified);
    Ok((
        Some(verified.marketing_version.clone()),
        required_build,
        Some(satisfied_at),
    ))
}

fn required_build_number(verified: &VerifiedBuild) -> u64 {
    if verified.buildkite_build_number > 0 {
        verified.buildkite_build_number
    } else {
        verified
            .testflight_build_numbers
            .iter()
            .filter_map(|s| s.parse::<u64>().ok())
            .max()
            .unwrap_or(1)
    }
}

fn match_paired_device(
    clients: &[PairedClient],
    platform: &str,
    expected_version: Option<&str>,
    min_build: u64,
    not_before_epoch_s: Option<i64>,
) -> CheckEvaluation {
    let mut best_match: Option<(&PairedClient, BossFullVersion, i64)> = None;
    let mut rejection_note: Option<String> = None;

    for client in clients {
        if client.revoked_at.is_some() || !client.platform.eq_ignore_ascii_case(platform) {
            continue;
        }
        let Some(seen_at) = client.last_seen_at else {
            continue;
        };
        if let Some(cutoff) = not_before_epoch_s
            && seen_at < cutoff
        {
            rejection_note.get_or_insert_with(|| {
                format!(
                    "{} was last seen before the verified build finished ({})",
                    client.device_name,
                    format_epoch_iso8601(seen_at)
                )
            });
            continue;
        }
        let raw_version = client.last_client_version.as_deref().unwrap_or("");
        let Some(parsed) = parse_boss_full_version(raw_version) else {
            rejection_note.get_or_insert_with(|| {
                format!(
                    "{} connected with non-TestFlight version \"{}\" (expected \"<version> (<build>)\")",
                    client.device_name, raw_version
                )
            });
            continue;
        };
        if let Some(want_version) = expected_version
            && parsed.marketing_version != want_version
        {
            rejection_note.get_or_insert_with(|| {
                format!(
                    "{} connected with version \"{}\" (expected marketing version \"{want_version}\")",
                    client.device_name, raw_version
                )
            });
            continue;
        }
        if parsed.build_number < min_build {
            rejection_note.get_or_insert_with(|| {
                format!(
                    "{} connected with older build \"{}\" (expected build >= {min_build})",
                    client.device_name, raw_version
                )
            });
            continue;
        }
        if best_match.as_ref().is_none_or(|(_, _, prev_seen)| seen_at > *prev_seen) {
            best_match = Some((client, parsed, seen_at));
        }
    }

    if let Some((client, parsed, seen_at)) = best_match {
        let seen_iso = format_epoch_iso8601(seen_at);
        return CheckEvaluation::pass(format!(
            "{} ({}) · Boss {} ({}) connected at {seen_iso}",
            client.device_name, client.platform, parsed.marketing_version, parsed.build_number
        ));
    }

    match rejection_note {
        Some(note) => CheckEvaluation::not_yet_present(note),
        None => CheckEvaluation::not_yet_present(format!(
            "No unrevoked {platform} device has connected with a matching TestFlight build yet"
        )),
    }
}
