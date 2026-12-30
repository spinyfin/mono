//! Fixed merge and descendant probes.

/// `FixedStateProbe`, `FixedDescendantProbe`, `FixedMergeabilityProbe` and
/// `MergeableInFlightProbe`.
///
/// Requires in scope: `async_trait`, `MergeProbe`, `PrLifecycleProbe`,
/// `PrLifecycleState`, `BackgroundActivityProbe`, `OpenPrMergeability`,
/// `OpenPrCiStatus`; the expanding crate depends on `boss_observation_contracts`.
#[macro_export]
macro_rules! fixed_completion_probes {
    () => {
        /// Configurable [`MergeProbe`] returning a fixed lifecycle state for
        /// any PR url. Drives the bound-PR-health check in the metadata-fix
        /// finalize path.
        pub struct FixedStateProbe(pub boss_observation_contracts::PrLifecycleState);
        #[async_trait]
        impl MergeProbe for FixedStateProbe {
            async fn probe(&self, _pr_url: &str) -> anyhow::Result<boss_observation_contracts::PrLifecycleProbe> {
                Ok(boss_observation_contracts::PrLifecycleProbe::builder()
                    .url(String::new())
                    .state(self.0.clone())
                    .labels(Vec::new())
                    .review(boss_observation_contracts::PrReviewState::Unknown)
                    .build())
            }
        }

        /// Reports a fixed live-descendant count for every execution, regardless
        /// of id — enough to exercise `nudge_or_park`'s background-children
        /// suppression branch without a real process tree. Shared by t02 (the
        /// suppression tests themselves) and t08 (the satisfied-deliverable gate's
        /// "still working" arm).
        pub struct FixedDescendantProbe(pub usize);
        impl BackgroundActivityProbe for FixedDescendantProbe {
            fn live_delegated_descendant_count(&self, _execution_id: &str) -> std::result::Result<usize, String> {
                Ok(self.0)
            }
        }

        /// [`MergeProbe`] reporting an open PR with a fixed mergeability and
        /// the raw GitHub strings the probe text quotes back at the worker.
        pub struct FixedMergeabilityProbe {
            pub mergeability: boss_observation_contracts::OpenPrMergeability,
        }

        /// Successful mergeability does not imply CI has completed or that a
        /// metadata-only revision can skip the contribution check.
        pub struct MergeableInFlightProbe;

        #[async_trait]
        impl MergeProbe for MergeableInFlightProbe {
            async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
                let mut probe = FixedMergeabilityProbe {
                    mergeability: OpenPrMergeability::Clean,
                }
                .probe(url)
                .await?;
                if let PrLifecycleState::Open(open) = &mut probe.state {
                    open.ci = OpenPrCiStatus::InFlight;
                }
                Ok(probe)
            }
        }

        #[async_trait]
        impl MergeProbe for FixedMergeabilityProbe {
            async fn probe(&self, url: &str) -> anyhow::Result<PrLifecycleProbe> {
                use boss_observation_contracts::{OpenPrMergeability, OpenPrStatus};
                let (status, raw_mergeable, raw_state) = match self.mergeability {
                    OpenPrMergeability::Conflict => (OpenPrStatus::conflict_only(), "CONFLICTING", "DIRTY"),
                    OpenPrMergeability::Unknown => (OpenPrStatus::unknown_mergeability(), "UNKNOWN", "UNKNOWN"),
                    OpenPrMergeability::Clean => (OpenPrStatus::clean(), "MERGEABLE", "CLEAN"),
                };
                Ok(PrLifecycleProbe::builder()
                    .url(url.to_owned())
                    .state(PrLifecycleState::Open(status))
                    .labels(Vec::new())
                    .review(boss_observation_contracts::PrReviewState::Unknown)
                    .raw_mergeable(raw_mergeable)
                    .raw_merge_state_status(raw_state)
                    .build())
            }
        }
    };
}
