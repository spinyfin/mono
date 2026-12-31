//! Mutable merge-probe recipes instantiated against the caller's poller identity.

#[macro_export]
macro_rules! stub_probe {
    ($poller:path) => {
        pub use fixture_probe::StubProbe;
        mod fixture_probe {
            use anyhow::{Result, anyhow};
            use async_trait::async_trait;
            use poller::{MergeProbe, OpenPrStatus, PrLifecycleProbe, PrLifecycleState, PrReviewState};
            use std::sync::Arc;
            use $poller as poller;
            pub struct StubProbe {
                pub states: std::sync::Mutex<std::collections::HashMap<String, Result<PrLifecycleProbe, String>>>,
                pub calls: std::sync::Mutex<Vec<String>>,
            }

            impl StubProbe {
                pub fn new() -> Arc<Self> {
                    Arc::new(Self {
                        states: std::sync::Mutex::new(Default::default()),
                        calls: std::sync::Mutex::new(Vec::new()),
                    })
                }

                pub fn call_count(&self, url: &str) -> usize {
                    self.calls
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|seen| seen.as_str() == url)
                        .count()
                }

                pub fn set_probe(&self, url: &str, probe: PrLifecycleProbe) {
                    self.states.lock().unwrap().insert(url.to_owned(), Ok(probe));
                }

                pub fn set(&self, url: &str, state: PrLifecycleState) {
                    self.set_with_base(url, state, None);
                }

                pub fn set_with_base(&self, url: &str, state: PrLifecycleState, base_ref_oid: Option<&str>) {
                    self.states.lock().unwrap().insert(
                        url.to_owned(),
                        Ok(PrLifecycleProbe::builder()
                            .url(url.to_owned())
                            .state(state)
                            .maybe_base_ref_oid(base_ref_oid.map(str::to_owned))
                            .labels(Vec::new())
                            .review(PrReviewState::Unknown)
                            .build()),
                    );
                }

                /// Set a probe with both `base_ref_oid` and `head_ref_oid`
                /// populated. The conflict attempt's unique key is keyed on the
                /// base sha; the CI remediation's unique key needs the head sha
                /// (and `on_ci_failure_detected` defers entirely when it is
                /// missing). Stranded-recovery regression tests vary both across
                /// sweeps so a fresh attempt row (and a fresh revision) can be
                /// inserted for the re-conflict / re-failure.
                pub fn set_with_base_head(
                    &self,
                    url: &str,
                    state: PrLifecycleState,
                    base_ref_oid: &str,
                    head_ref_oid: &str,
                ) {
                    self.states.lock().unwrap().insert(
                        url.to_owned(),
                        Ok(PrLifecycleProbe::builder()
                            .url(url.to_owned())
                            .state(state)
                            .base_ref_oid(base_ref_oid.to_owned())
                            .head_ref_oid(head_ref_oid.to_owned())
                            .head_ref_name("feature-branch")
                            .base_ref_name("main")
                            .labels(Vec::new())
                            .review(PrReviewState::Unknown)
                            .build()),
                    );
                }

                pub fn set_with_labels(&self, url: &str, state: PrLifecycleState, labels: &[&str]) {
                    self.states.lock().unwrap().insert(
                        url.to_owned(),
                        Ok(PrLifecycleProbe::builder()
                            .url(url.to_owned())
                            .state(state)
                            .labels(labels.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>())
                            .review(PrReviewState::Unknown)
                            .build()),
                    );
                }

                pub fn set_err(&self, url: &str, msg: &str) {
                    self.states
                        .lock()
                        .unwrap()
                        .insert(url.to_owned(), Err(msg.to_owned()));
                }
            }

            #[async_trait]
            impl MergeProbe for StubProbe {
                async fn probe(&self, pr_url: &str) -> Result<PrLifecycleProbe> {
                    self.calls.lock().unwrap().push(pr_url.to_owned());
                    let map = self.states.lock().unwrap();
                    match map.get(pr_url) {
                        Some(Ok(state)) => Ok(state.clone()),
                        Some(Err(msg)) => Err(anyhow!(msg.clone())),
                        None => Ok(PrLifecycleProbe::builder()
                            .url(pr_url.to_owned())
                            .state(PrLifecycleState::Open(OpenPrStatus::clean()))
                            .labels(Vec::new())
                            .review(PrReviewState::Unknown)
                            .build()),
                    }
                }
            }
        }
    };
}

/// Instantiate deterministic admission helpers with the selected service identities.
#[macro_export]
macro_rules! deferred_admission {
    ($poller:path, $observation:path, $db:path, $publisher:ty) => {
        pub use fixture_admission::{sweep_deferred_review_admission, sweep_deferred_review_admission_routed};
        mod fixture_admission {
            use super::*;
            use $db as database;
            use $observation as observation;
            use $poller as poller;
            pub async fn sweep_deferred_review_admission(
                db: &database::WorkDb,
                enqueuer: &dyn observation::ReviewBatchEnqueuer,
            ) -> poller::SweepOutcome {
                sweep_deferred_review_admission_routed(db, enqueuer, &|_, _| {
                    observation::DeltaRereviewDecision::default()
                })
                .await
            }
            pub async fn sweep_deferred_review_admission_routed(
                db: &database::WorkDb,
                enqueuer: &dyn observation::ReviewBatchEnqueuer,
                route: &(dyn Fn(&database::WorkDb, &str) -> observation::DeltaRereviewDecision + Sync),
            ) -> poller::SweepOutcome {
                poller::__fixture_sweep_deferred_review_admission(db, &<$publisher>::default(), enqueuer, route, 16)
                    .await
            }
        }
    };
}
