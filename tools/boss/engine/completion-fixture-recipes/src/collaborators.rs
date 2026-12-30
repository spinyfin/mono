//! Inert engine-host collaborators, built from the completion crate's public seams.

/// A `CompletionCollaborators` value that detects nothing and refuses to
/// validate review guides.
///
/// Requires in scope: `Arc`, `Result` (anyhow), `WorkDb`, `SourcePacket`,
/// `ConciseCheckPolicy`, `ReviewGuideValidation`, `CompletionCollaborators`,
/// `EmptyOccupancy`; the expanding crate depends on `boss_review_guide` and
/// `boss_observation_contracts`.
#[macro_export]
macro_rules! noop_completion_collaborators {
    () => {{
        struct RefuseGuides;
        impl ReviewGuideValidation for RefuseGuides {
            fn validate_at_workspace(
                &self,
                _: &WorkDb,
                _: &str,
                _: &str,
                _: &SourcePacket,
                _: ConciseCheckPolicy,
            ) -> Result<::boss_review_guide::ValidatedGuide> {
                ::anyhow::bail!("review-guide validation is not wired in this fixture")
            }
        }
        let detection = Arc::new(::boss_observation_contracts::NoopDocDetection);
        CompletionCollaborators::new(
            detection.clone(),
            detection,
            Arc::new(RefuseGuides),
            Arc::new(EmptyOccupancy),
        )
    }};
}
