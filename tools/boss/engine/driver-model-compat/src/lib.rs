//! Which model slugs each driver's CLI accepts.
//!
//! The driver descriptors in `boss-engine-driver` carry the full model and
//! effort menus. The part that answers "does driver X take model M" is plain
//! string vocabulary, and a client that only needs that answer (the `boss`
//! command line checks an explicit `--driver`/`--model` pair before it files
//! work) should not have to link the whole driver crate. The vocabulary lives
//! here and the descriptors use these same functions, so the two cannot
//! disagree; the driver crate tests that [`driver_accepts_model`] matches every
//! registered descriptor.

pub mod agy;
pub mod agy_third_party;
pub mod claude;
pub mod codex;
pub mod grok;
pub mod kiro;
pub mod opencode;
pub mod openrouter;

use boss_protocol::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    DRIVER_SLUG_KIRO,
};

/// Whether the driver registered under `driver_slug` accepts `model`,
/// independent of which driver natively owns the model. `None` when the slug
/// names no driver, so the caller can leave the decision to the engine.
///
/// `bedrock` answers for the OpenCode harness, which is the only Bedrock
/// driver the engine launches.
pub fn driver_accepts_model(driver_slug: &str, model: &str) -> Option<bool> {
    Some(match driver_slug {
        DRIVER_SLUG_CLAUDE => claude::accepts_model(model),
        DRIVER_SLUG_CODEX => codex::accepts_model(model),
        DRIVER_SLUG_BEDROCK => opencode::accepts_model(model),
        boss_protocol::DRIVER_SLUG_OPENROUTER => openrouter::accepts_model(model),
        DRIVER_SLUG_GROK => grok::accepts_model(model),
        DRIVER_SLUG_AGY => agy::accepts_model(model),
        DRIVER_SLUG_AGY_3P => agy_third_party::accepts_model(model),
        DRIVER_SLUG_KIRO => kiro::accepts_model(model),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::driver_accepts_model;

    #[test]
    fn unknown_driver_slug_is_left_to_the_engine() {
        assert_eq!(driver_accepts_model("missing", "opus"), None);
        assert_eq!(driver_accepts_model("", "opus"), None);
    }

    #[test]
    fn each_driver_accepts_its_own_vocabulary_and_rejects_the_others() {
        let cases = [
            ("claude", "opus", true),
            ("claude", "CLAUDE-OPUS-4-7", true),
            ("claude", "gpt-6-astra", false),
            ("codex", "gpt-6-astra", true),
            ("codex", "codex-auto-review", true),
            ("codex", "opus", false),
            ("grok", "grok-4.6", true),
            ("grok", "opus", false),
            ("bedrock", "global.amazon.ergo-1.0", true),
            ("bedrock", "amazon-bedrock/global.amazon.ergo-1.0", true),
            ("bedrock", "opus", false),
            ("openrouter", super::openrouter::MODEL, true),
            ("openrouter", super::openrouter::MODEL_OPTION, true),
            ("openrouter", super::openrouter::ERGO_MODEL, true),
            ("openrouter", super::openrouter::ERGO_MODEL_OPTION, true),
            ("openrouter", "deepseek/deepseek-v4.1-flash", false),
            ("openrouter", "global.amazon.ergo-1.0", false),
            ("agy", "gemini-helium-xhigh", true),
            ("agy", "claude-opus-5-5-high", false),
            ("agy-3p", "claude-opus-5-5-high", true),
            ("agy-3p", "opus", true),
            ("agy-3p", "claude-opus-5-5-xhigh", false),
            ("kiro", "claude-sonnet-5.5", true),
            ("kiro", "auto", false),
        ];
        for (driver, model, expected) in cases {
            assert_eq!(
                driver_accepts_model(driver, model),
                Some(expected),
                "{driver} / {model}"
            );
        }
    }
}
