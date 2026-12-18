//! Claude Code 2.1.348 omits credits from print-mode /usage. Read the same
//! OAuth usage endpoint, without logging credentials or response bodies.
use boss_protocol::{ClaudeUsageCredits, DriverCreditState};
use serde_json::Value;
use std::time::Duration;

/// Longest a credit read may take, counted from the start of the probe.
pub(super) const READ_BUDGET: Duration = Duration::from_secs(10);

/// Plan and optional credits share the cache deadline without serial latency.
/// A slow or unreadable credit endpoint must not discard a successful plan read:
/// the credit read is cut off at `budget` whatever its source does, and a read
/// that is cut off is reported as unreadable credit state beside the plan
/// reading. The caller keeps `budget` within the plan read's own deadline, so
/// waiting for credits never outlasts the probe.
pub(super) async fn with_plan(
    plan: impl std::future::Future<Output = boss_protocol::DriverQuotaOutcome>,
    credits: impl std::future::Future<Output = DriverCreditState>,
    enabled: &(dyn Fn() -> bool + Send + Sync),
    budget: Duration,
) -> boss_protocol::DriverQuotaOutcome {
    if !enabled() {
        return plan.await;
    }
    let credits = async {
        match tokio::time::timeout(budget, credits).await {
            Ok(credits) => credits,
            Err(_) => observation(Err("credit probe timed out")),
        }
    };
    let (mut outcome, credits) = tokio::join!(plan, credits);
    if enabled()
        && let boss_protocol::DriverQuotaOutcome::Reading(reading) = &mut outcome
    {
        reading.credits = Some(credits);
    }
    outcome
}

/// One credit observation. Unbounded on its own: [`with_plan`] applies the
/// deadline, so the bound holds for any source.
pub(super) async fn read() -> DriverCreditState {
    match fetch().await {
        Ok(body) => parse_usage_credits(&body),
        Err(reason) => observation(Err(reason)),
    }
}

/// Normalize an OAuth usage response, preserving unreadable credit state.
pub fn parse_usage_credits(body: &Value) -> DriverCreditState {
    observation(Ok(body.clone()))
}

fn observation(result: Result<Value, &'static str>) -> DriverCreditState {
    match result.and_then(|body| parse(&body)) {
        Ok(state) => state,
        Err(reason) => {
            tracing::warn!(reason, "Claude usage credits unreadable; retaining plan quota holds");
            DriverCreditState {
                codex: None,
                enabled: None,
                remaining_credits: None,
                claude: Some(ClaudeUsageCredits::default()),
            }
        }
    }
}

async fn fetch() -> Result<Value, &'static str> {
    let token = access_token().await?;
    let response = boss_http_retry::http_client()
        .get("https://api.anthropic.com/api/oauth/usage")
        .bearer_auth(token)
        .header("anthropic-beta", "oauth-2025-04-20")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|_| "usage endpoint transport failed")?;
    if !response.status().is_success() {
        return Err("usage endpoint returned an unsuccessful status");
    }
    response
        .json()
        .await
        .map_err(|_| "usage endpoint returned invalid JSON")
}

async fn access_token() -> Result<String, &'static str> {
    if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        return (!token.trim().is_empty())
            .then_some(token)
            .ok_or("OAuth token is empty");
    }
    // A custom config directory changes Claude's keychain service name. Do not
    // accidentally query a different account with the default credential.
    if std::env::var_os("CLAUDE_CONFIG_DIR").is_some() {
        return Err("custom Claude config directory is not supported by the credit probe");
    }
    #[cfg(target_os = "macos")]
    let bytes = {
        let output = tokio::process::Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", "Claude Code-credentials", "-w"])
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|_| "could not read Claude OAuth credential")?;
        if !output.status.success() {
            return Err("Claude OAuth credential unavailable");
        }
        output.stdout
    };
    #[cfg(not(target_os = "macos"))]
    let bytes = {
        let home = std::env::var_os("HOME").ok_or("Claude credential home unavailable")?;
        tokio::task::spawn_blocking(move || {
            std::fs::read(std::path::PathBuf::from(home).join(".claude/.credentials.json"))
        })
        .await
        .map_err(|_| "Claude credential read failed")?
        .map_err(|_| "Claude OAuth credential unavailable")?
    };
    let credential: Value = serde_json::from_slice(&bytes).map_err(|_| "Claude credential is invalid JSON")?;
    credential
        .pointer("/claudeAiOauth/accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or("Claude OAuth access token unavailable")
}

fn parse(body: &Value) -> Result<DriverCreditState, &'static str> {
    let extra = body
        .get("extra_usage")
        .filter(|v| v.is_object())
        .ok_or("extra_usage missing")?;
    let enabled = extra
        .get("is_enabled")
        .and_then(Value::as_bool)
        .ok_or("extra_usage enabled state missing")?;
    let mut state = DriverCreditState {
        codex: None,
        enabled: Some(enabled),
        remaining_credits: None,
        claude: Some(ClaudeUsageCredits {
            remaining_usd_cents: None,
            payable: Some(false),
        }),
    };
    if !enabled {
        return Ok(state);
    }
    if extra.get("currency").and_then(Value::as_str) != Some("USD")
        || extra.get("decimal_places").and_then(Value::as_u64) != Some(2)
    {
        return Err("extra_usage monetary unit unrecognized");
    }
    let amount = |key| {
        extra
            .get(key)
            .and_then(Value::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0 && *n < u64::MAX as f64)
            .ok_or("extra_usage spending headroom unreadable")
    };
    let remaining = (amount("monthly_limit")? - amount("used_credits")?).max(0.0).floor() as u64;
    let can_pay = match extra.get("credits_can_pay").and_then(Value::as_str) {
        Some("yes") => true,
        Some("no") => false,
        _ => return Err("extra_usage payable state unreadable"),
    };
    let capped = extra
        .get("spend_limit_reached")
        .and_then(Value::as_bool)
        .ok_or("extra_usage spend cap state unreadable")?;
    let disabled = extra
        .get("user_disabled")
        .and_then(Value::as_bool)
        .ok_or("extra_usage user preference unreadable")?;
    // Additional spend windows require their own confirmed headroom. Never
    // silently ignore a newly introduced daily or weekly restriction.
    if ["daily", "weekly"]
        .iter()
        .any(|key| extra.get(key).is_some_and(|v| !v.is_null()))
    {
        return Err("extra_usage has an unrecognized additional spend window");
    }
    state.claude = Some(ClaudeUsageCredits {
        remaining_usd_cents: Some(remaining),
        payable: Some(can_pay && !capped && !disabled && extra.get("disabled_reason").is_none_or(Value::is_null)),
    });
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unreadable_credit_state_warns_and_never_grants_capacity() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        struct Warnings(Arc<AtomicBool>);
        impl tracing::Subscriber for Warnings {
            fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
                true
            }
            fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
                tracing::span::Id::from_u64(1)
            }
            fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
            fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
            fn event(&self, event: &tracing::Event<'_>) {
                if *event.metadata().level() == tracing::Level::WARN {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
            fn enter(&self, _: &tracing::span::Id) {}
            fn exit(&self, _: &tracing::span::Id) {}
        }
        for result in [Ok(serde_json::json!({})), Err("usage endpoint transport failed")] {
            let warned = Arc::new(AtomicBool::new(false));
            let state = tracing::subscriber::with_default(Warnings(warned.clone()), || observation(result));
            assert!(warned.load(Ordering::SeqCst));
            assert!(!state.claude_available());
            assert_eq!(state.enabled, None);
        }
    }

    // Sanitized extra_usage object from the live OAuth /usage response,
    // obtained through the credential used by Claude Code 2.1.348.
    fn fixture() -> Value {
        serde_json::json!({"extra_usage": {
            "is_enabled": true, "monthly_limit": 500000, "used_credits": 278995.0,
            "utilization": 55.799, "currency": "USD", "decimal_places": 2,
            "disabled_reason": null, "user_disabled": false, "spend_limit_reached": false,
            "credits_can_pay": "yes", "credits_ever_enabled": true, "daily": null, "weekly": null
        }})
    }

    #[test]
    fn live_shape_preserves_headroom_without_confusing_it_with_ai_credits() {
        let state = parse(&fixture()).unwrap();
        assert!(state.claude_available());
        assert_eq!(state.claude.unwrap().remaining_usd_cents, Some(221005));
        assert_eq!(state.remaining_credits, None);
        assert!(state.claude_evidence().contains("$2210.05 USD monthly headroom"));
    }

    #[test]
    fn exhausted_disabled_and_unpayable_never_authorize_dispatch() {
        for (key, value) in [
            ("used_credits", serde_json::json!(500000)),
            ("is_enabled", serde_json::json!(false)),
            ("credits_can_pay", serde_json::json!("no")),
            ("spend_limit_reached", serde_json::json!(true)),
            ("user_disabled", serde_json::json!(true)),
            ("disabled_reason", serde_json::json!("out_of_credits")),
        ] {
            let mut body = fixture();
            body["extra_usage"][key] = value;
            assert!(!parse(&body).unwrap().claude_available(), "{key}");
        }
    }

    #[test]
    fn missing_malformed_and_unsupported_fields_are_unreadable() {
        for (key, value) in [
            ("monthly_limit", Value::Null),
            ("used_credits", serde_json::json!(-1)),
            ("is_enabled", serde_json::json!("true")),
            ("currency", serde_json::json!("EUR")),
            ("decimal_places", serde_json::json!(3)),
            ("credits_can_pay", Value::Null),
            ("daily", serde_json::json!({"remaining": 0})),
        ] {
            let mut body = fixture();
            body["extra_usage"][key] = value;
            assert!(parse(&body).is_err(), "{key}");
        }
        assert!(parse(&serde_json::json!({})).is_err());
        let mut body = fixture();
        body["extra_usage"]["used_credits"] = serde_json::json!(499999.9);
        assert!(!parse(&body).unwrap().claude_available(), "fractional cents round down");
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use boss_protocol::{DriverQuotaOutcome, DriverQuotaReading};

    #[tokio::test]
    async fn credit_read_and_plan_read_share_the_deadline_concurrently() {
        let barrier = tokio::sync::Barrier::new(2);
        let plan = async {
            barrier.wait().await;
            DriverQuotaOutcome::Reading(
                DriverQuotaReading::builder()
                    .used_percent(20.0)
                    .window(boss_protocol::DriverQuotaWindow::Weekly)
                    .source("fixture")
                    .build(),
            )
        };
        let credit = async {
            barrier.wait().await;
            observation(Err("credit probe timed out"))
        };
        let outcome = tokio::time::timeout(Duration::from_secs(1), with_plan(plan, credit, &|| true, READ_BUDGET))
            .await
            .expect("plan and credit probes must run concurrently");
        let DriverQuotaOutcome::Reading(reading) = outcome else {
            panic!("retain the plan reading")
        };
        assert!(!reading.credits.unwrap().claude_available());
    }

    #[tokio::test]
    async fn flag_off_skips_credit_io_and_in_flight_rollback_discards_credits() {
        let enabled = std::sync::atomic::AtomicBool::new(false);
        let plan = || async {
            DriverQuotaOutcome::Reading(
                DriverQuotaReading::builder()
                    .used_percent(20.0)
                    .window(boss_protocol::DriverQuotaWindow::Weekly)
                    .source("fixture")
                    .build(),
            )
        };
        let policy = || enabled.load(std::sync::atomic::Ordering::SeqCst);
        let credit = async { panic!("flag off must not poll credit IO") };
        let outcome = with_plan(plan(), credit, &policy, READ_BUDGET).await;
        let DriverQuotaOutcome::Reading(reading) = outcome else {
            panic!()
        };
        assert!(reading.credits.is_none());
        enabled.store(true, std::sync::atomic::Ordering::SeqCst);
        let credit = async {
            enabled.store(false, std::sync::atomic::Ordering::SeqCst);
            observation(Err("fixture"))
        };
        let outcome = with_plan(plan(), credit, &policy, READ_BUDGET).await;
        let DriverQuotaOutcome::Reading(reading) = outcome else {
            panic!()
        };
        assert!(reading.credits.is_none());
    }

    fn reading(used_percent: f64) -> DriverQuotaOutcome {
        DriverQuotaOutcome::Reading(
            DriverQuotaReading::builder()
                .used_percent(used_percent)
                .window(boss_protocol::DriverQuotaWindow::Weekly)
                .source("fixture")
                .build(),
        )
    }

    /// The credit source never answers at all. The plan reading must still be
    /// returned, inside the probe deadline, with credits marked unreadable
    /// rather than the whole probe timing out.
    #[tokio::test(start_paused = true)]
    async fn a_credit_read_that_never_answers_cannot_discard_the_plan_reading() {
        let started = tokio::time::Instant::now();
        let plan = async { reading(31.0) };
        let outcome = tokio::time::timeout(
            crate::DEFAULT_PROBE_TIMEOUT,
            with_plan(plan, std::future::pending(), &|| true, READ_BUDGET),
        )
        .await
        .expect("a stuck credit read must not consume the probe deadline");
        let waited = started.elapsed();
        assert!(
            waited >= READ_BUDGET && waited < READ_BUDGET + Duration::from_secs(1),
            "the credit wait ends at its own budget, not the probe deadline: {waited:?}"
        );
        let DriverQuotaOutcome::Reading(reading) = outcome else {
            panic!("retain the plan reading")
        };
        assert_eq!(reading.used_percent, 31.0);
        let credits = reading.credits.expect("a failed credit read is still an observation");
        assert!(
            !credits.claude_available(),
            "an unanswered credit read grants no capacity"
        );
    }

    /// A plan read that lands late, after the credit budget has already run
    /// out, is returned as soon as it lands: the two waits overlap, they do
    /// not add up.
    #[tokio::test(start_paused = true)]
    async fn a_late_plan_reading_does_not_wait_for_credits_a_second_time() {
        let started = tokio::time::Instant::now();
        let late = crate::DEFAULT_PROBE_TIMEOUT - Duration::from_secs(1);
        let plan = async {
            tokio::time::sleep(late).await;
            reading(47.0)
        };
        let outcome = tokio::time::timeout(
            crate::DEFAULT_PROBE_TIMEOUT,
            with_plan(plan, std::future::pending(), &|| true, READ_BUDGET),
        )
        .await
        .expect("a plan reading inside the deadline must be returned");
        let waited = started.elapsed();
        assert!(waited >= late && waited < crate::DEFAULT_PROBE_TIMEOUT, "{waited:?}");
        assert!(matches!(outcome, DriverQuotaOutcome::Reading(reading) if reading.used_percent == 47.0));
    }

    /// A plan failure stays a failure: a healthy credit read cannot turn it
    /// into a reading.
    #[tokio::test]
    async fn a_failed_plan_read_is_reported_as_failed_whatever_credits_say() {
        let plan = async {
            crate::parse::unavailable(
                boss_protocol::DriverQuotaFailureKind::Timeout,
                "no answer within 25s: claude started but printed nothing",
            )
        };
        let credit = async { observation(Err("fixture")) };
        let outcome = with_plan(plan, credit, &|| true, READ_BUDGET).await;
        assert!(matches!(
            outcome,
            DriverQuotaOutcome::Unavailable {
                kind: boss_protocol::DriverQuotaFailureKind::Timeout,
                ..
            }
        ));
    }
}
