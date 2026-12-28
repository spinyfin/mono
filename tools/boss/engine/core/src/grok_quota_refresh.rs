//! Composition glue: the driver-quota panel's Grok credential refresh, backed
//! by the Grok driver's own `grok models` credential pass.
//!
//! `boss-engine-driver-quota` knows *when* a stored Grok token needs the CLI
//! to refresh it but deliberately holds no knowledge of how to run `grok`;
//! `boss-engine-driver` knows how to run `grok` against the shared credential
//! but knows nothing about quota. This module is the one place the two meet,
//! so the quota panel and the worker preflight exercise the credential through
//! the identical command, environment belt, and lock protocol.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_driver::grok::{GrokOauthLiveness, refresh_shared_oauth_credential_blocking, resolve_grok_auth_source};
use boss_engine_driver_quota::{
    CredentialProbeSet, DriverCredentialProbe, GrokCredentialRefresher, GrokRefreshOutcome, QuotaProbeSet,
};

/// Wall-clock budget for one CLI credential pass (lock wait plus `grok
/// models`). `grok models` answers in one to two seconds when healthy; the
/// budget must stay comfortably inside the quota cache's per-probe deadline
/// ([`boss_engine_driver_quota::DEFAULT_PROBE_TIMEOUT`], 25 s) so a slow
/// refresh is reported as a refresh failure rather than as a probe timeout.
const REFRESH_BUDGET: Duration = Duration::from_secs(15);

/// [`GrokCredentialRefresher`] that runs the driver's `grok models` pass
/// against the shared credential on the blocking pool.
pub struct GrokCliCredentialRefresher {
    auth_path: PathBuf,
}

impl GrokCliCredentialRefresher {
    pub fn new(auth_path: PathBuf) -> Self {
        Self { auth_path }
    }
}

#[async_trait]
impl GrokCredentialRefresher for GrokCliCredentialRefresher {
    async fn refresh(&self) -> GrokRefreshOutcome {
        let auth_path = self.auth_path.clone();
        let joined =
            tokio::task::spawn_blocking(move || refresh_shared_oauth_credential_blocking(&auth_path, REFRESH_BUDGET))
                .await;
        match joined {
            Ok(Ok(GrokOauthLiveness::LoggedIn)) => GrokRefreshOutcome::LoggedIn,
            Ok(Ok(GrokOauthLiveness::NotLoggedIn { detail })) => GrokRefreshOutcome::NotLoggedIn { detail },
            // anyhow's Display is the outermost context only; `:#` carries the
            // chain so the panel can say *why* the CLI pass did not run.
            Ok(Err(err)) => GrokRefreshOutcome::Failed {
                detail: format!("{err:#}"),
            },
            Err(err) => GrokRefreshOutcome::Failed {
                detail: format!("grok credential refresh task failed: {err}"),
            },
        }
    }
}

/// The production probe set: every driver, with the Grok probe reading the
/// same `auth.json` the Grok driver reads and refreshing it through the same
/// CLI pass the Grok worker preflight uses.
pub fn production_probes(flags: Arc<boss_feature_flags::FeatureFlagsStore>) -> QuotaProbeSet {
    let auth_path = resolve_grok_auth_source();
    boss_engine_driver_quota::default_probes(
        Arc::new(crate::agy_quota_probe::AgyQuotaProbe { flags: flags.clone() }),
        Arc::new(boss_engine_driver::kiro::quota::KiroQuotaProbe),
        auth_path.clone(),
        Arc::new(GrokCliCredentialRefresher::new(auth_path)),
        boss_engine_driver_quota::probes::claude::ClaudeProbePolicy {
            credits: Arc::new({
                let flags = flags.clone();
                move || flags.is_enabled(boss_feature_flags::CLAUDE_CREDIT_AWARE_FLAG)
            }),
            phased: Arc::new(move || flags.is_enabled(boss_feature_flags::CLAUDE_QUOTA_PHASED_PROBE_FLAG)),
        },
    )
}

struct AgyCredentialProbe;

#[async_trait]
impl DriverCredentialProbe for AgyCredentialProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_AGY
    }

    async fn probe_credentials(&self) -> bool {
        matches!(
            tokio::task::spawn_blocking(boss_engine_driver::agy::quota::probe_credentials).await,
            Ok(Ok(()))
        )
    }
}

struct KiroCredentialProbe;

#[async_trait]
impl DriverCredentialProbe for KiroCredentialProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_KIRO
    }

    async fn probe_credentials(&self) -> bool {
        matches!(
            tokio::task::spawn_blocking(boss_engine_driver::kiro::probe_credentials).await,
            Ok(Ok(()))
        )
    }
}

#[derive(Default)]
struct BedrockCredentialProbe {
    token_file: Option<std::path::PathBuf>,
}

#[async_trait]
impl DriverCredentialProbe for BedrockCredentialProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_BEDROCK
    }

    async fn probe_credentials(&self) -> bool {
        let token_file = self.token_file.clone();
        matches!(
            tokio::task::spawn_blocking(move || match token_file {
                Some(path) => boss_engine_driver::bedrock_credentials::probe_bedrock_credentials_at(&path),
                None => boss_engine_driver::bedrock_credentials::probe_bedrock_credentials(),
            })
            .await,
            Ok(Ok(()))
        )
    }
}

#[derive(Default)]
struct OpenRouterCredentialProbe {
    key_file: Option<std::path::PathBuf>,
}

#[async_trait]
impl DriverCredentialProbe for OpenRouterCredentialProbe {
    fn driver(&self) -> &'static str {
        boss_protocol::DRIVER_SLUG_OPENROUTER
    }

    async fn probe_credentials(&self) -> bool {
        let key_file = self.key_file.clone();
        matches!(
            tokio::task::spawn_blocking(move || match key_file {
                Some(path) => boss_engine_driver::openrouter_credentials::probe_credentials_at(&path),
                None => boss_engine_driver::openrouter_credentials::probe_credentials(),
            })
            .await,
            Ok(Ok(()))
        )
    }
}

/// Dedicated credential-recovery probes for drivers whose launch admission
/// check is separate from the Preferences quota panel (`agy` models/provisioning
/// check, `kiro` `whoami` check, and `bedrock` secret-store token check).
pub fn production_credential_probes() -> CredentialProbeSet {
    vec![
        Arc::new(AgyCredentialProbe),
        Arc::new(KiroCredentialProbe),
        Arc::new(BedrockCredentialProbe::default()),
        Arc::new(OpenRouterCredentialProbe::default()),
    ]
}

#[cfg(test)]
fn credential_probes_with_bedrock_token_file(token_file: std::path::PathBuf) -> CredentialProbeSet {
    vec![
        Arc::new(AgyCredentialProbe),
        Arc::new(KiroCredentialProbe),
        Arc::new(BedrockCredentialProbe {
            token_file: Some(token_file),
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_budget_fits_inside_the_probe_deadline_with_room_for_the_http_read() {
        assert!(
            REFRESH_BUDGET + Duration::from_secs(5) <= boss_engine_driver_quota::DEFAULT_PROBE_TIMEOUT,
            "a refresh that uses its whole budget must still leave time for the billing request"
        );
    }

    /// The Claude probe's kill switch is read from the live flag store on
    /// every probe, so turning it off hands the deadline back to the cache
    /// (the plain run) and turning it on restores the phased run, with no
    /// new probe set.
    #[test]
    fn the_claude_phased_probe_switch_reaches_the_production_probe_at_runtime() {
        let tmp = tempfile::tempdir().unwrap();
        let flags = Arc::new(boss_feature_flags::FeatureFlagsStore::new(
            tmp.path().join("flags.toml"),
        ));
        let probes = production_probes(flags.clone());
        let claude = probes
            .iter()
            .find(|probe| probe.driver() == boss_protocol::DRIVER_SLUG_CLAUDE)
            .expect("the production set has a Claude probe");
        let phased = claude.timeout();
        assert!(
            phased.is_some_and(|deadline| deadline >= boss_engine_driver_quota::DEFAULT_PROBE_TIMEOUT),
            "on by default, and never a shorter answer deadline: {phased:?}"
        );

        flags
            .set(boss_feature_flags::CLAUDE_QUOTA_PHASED_PROBE_FLAG, false)
            .unwrap();
        assert_eq!(claude.timeout(), None, "off: the cache's own deadline applies");

        flags
            .set(boss_feature_flags::CLAUDE_QUOTA_PHASED_PROBE_FLAG, true)
            .unwrap();
        assert_eq!(claude.timeout(), phased);
    }

    #[tokio::test]
    async fn recorded_bedrock_credential_hold_clears_once_token_file_is_populated() {
        let tmp = tempfile::tempdir().unwrap();
        let token_file = tmp.path().join("bedrock-bearer-token");

        let db = boss_work_db::test_support::open_with_cached_schema(tmp.path().join("work.db")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore(&db, &product.id, "bedrock-hold");
        let execution = crate::test_support::create_ready_chore_execution(&db, &task.id);
        let err: anyhow::Error = boss_engine_driver::DriverCredentialsUnavailable::new(
            boss_protocol::DRIVER_SLUG_BEDROCK,
            "Bedrock bearer token is missing",
        )
        .into();
        db.record_credential_launch_failure(&execution.id, &err).unwrap();

        let failures = db.driver_credential_failures().unwrap();
        let hold = failures
            .get(boss_protocol::DRIVER_SLUG_BEDROCK)
            .expect("bedrock credential hold must be recorded");
        let generation = hold.generation.clone();

        let quota = boss_engine_driver_quota::QuotaCache::new(Vec::new())
            .with_credential_probes(credential_probes_with_bedrock_token_file(token_file.clone()));
        assert!(
            !quota
                .cached_snapshot()
                .entries
                .iter()
                .any(|d| d.driver == boss_protocol::DRIVER_SLUG_BEDROCK),
            "dedicated Bedrock credential probe must not appear in the quota list"
        );

        assert!(
            !quota.probe_credentials(boss_protocol::DRIVER_SLUG_BEDROCK).await,
            "missing token file must not clear the hold"
        );
        std::fs::write(&token_file, "   \n\t  ").unwrap();
        assert!(
            !quota.probe_credentials(boss_protocol::DRIVER_SLUG_BEDROCK).await,
            "whitespace-only token file must not clear the hold"
        );

        std::fs::write(&token_file, "  test-bedrock-token\n").unwrap();
        assert!(
            quota.probe_credentials(boss_protocol::DRIVER_SLUG_BEDROCK).await,
            "populated token file must pass the Bedrock credential probe"
        );
        assert!(
            db.clear_driver_credential_failure(boss_protocol::DRIVER_SLUG_BEDROCK, &generation)
                .unwrap(),
            "matching hold generation must clear"
        );
        assert!(
            !db.driver_credential_failures()
                .unwrap()
                .contains_key(boss_protocol::DRIVER_SLUG_BEDROCK),
            "bedrock hold must be absent after recovery"
        );
    }
    #[tokio::test]
    async fn recorded_openrouter_credential_hold_clears_once_token_file_is_populated() {
        let tmp = tempfile::tempdir().unwrap();
        let token_file = tmp.path().join("openrouter-bearer-token");

        let db = boss_work_db::test_support::open_with_cached_schema(tmp.path().join("work.db")).unwrap();
        let product = crate::test_support::create_test_product(&db);
        let task = crate::test_support::create_test_chore(&db, &product.id, "openrouter-hold");
        let execution = crate::test_support::create_ready_chore_execution(&db, &task.id);
        let err: anyhow::Error = boss_engine_driver::DriverCredentialsUnavailable::new(
            boss_protocol::DRIVER_SLUG_OPENROUTER,
            "OpenRouter bearer token is missing",
        )
        .into();
        db.record_credential_launch_failure(&execution.id, &err).unwrap();

        let failures = db.driver_credential_failures().unwrap();
        let hold = failures
            .get(boss_protocol::DRIVER_SLUG_OPENROUTER)
            .expect("openrouter credential hold must be recorded");
        let generation = hold.generation.clone();

        let quota = boss_engine_driver_quota::QuotaCache::new(Vec::new()).with_credential_probes(vec![Arc::new(
            OpenRouterCredentialProbe {
                key_file: Some(token_file.clone()),
            },
        )]);
        assert!(
            !quota
                .cached_snapshot()
                .entries
                .iter()
                .any(|d| d.driver == boss_protocol::DRIVER_SLUG_OPENROUTER),
            "dedicated OpenRouter credential probe must not appear in the quota list"
        );

        assert!(
            !quota.probe_credentials(boss_protocol::DRIVER_SLUG_OPENROUTER).await,
            "missing token file must not clear the hold"
        );
        std::fs::write(&token_file, "   \n\t  ").unwrap();
        assert!(
            !quota.probe_credentials(boss_protocol::DRIVER_SLUG_OPENROUTER).await,
            "whitespace-only token file must not clear the hold"
        );

        std::fs::write(&token_file, "  test-openrouter-token\n").unwrap();
        assert!(
            quota.probe_credentials(boss_protocol::DRIVER_SLUG_OPENROUTER).await,
            "populated token file must pass the OpenRouter credential probe"
        );
        assert!(
            db.clear_driver_credential_failure(boss_protocol::DRIVER_SLUG_OPENROUTER, &generation)
                .unwrap(),
            "matching hold generation must clear"
        );
        assert!(
            !db.driver_credential_failures()
                .unwrap()
                .contains_key(boss_protocol::DRIVER_SLUG_OPENROUTER),
            "openrouter hold must be absent after recovery"
        );
    }
}
