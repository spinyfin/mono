//! Kiro catalogue vocabulary.
//!
//! Qualified against authenticated `kiro-cli chat --list-models` on CLI 3.8.1
//! / KAS 0.66.145. Kiro's catalogue default is `auto`; Boss never admits it,
//! because an unobserved mid-session switch would leave the run's credits
//! unattributable to a model.

/// Primary standard-work model. Offers no effort picker.
pub const KIRO_ERGO_MODEL: &str = "amazon-ergo";
/// Qualified standard alternative with a five-rung effort ladder.
pub const KIRO_SONNET_MODEL: &str = "claude-sonnet-5.5";
/// Investigation and every review role; five-rung effort ladder.
pub const KIRO_OPUS_MODEL: &str = "claude-opus-5.5";

/// The qualified catalogue id `model` names, if any. Case-insensitive.
/// `auto` is rejected.
pub fn canonicalize_model(model: &str) -> Option<&'static str> {
    match model.to_ascii_lowercase().as_str() {
        "amazon-ergo" => Some(KIRO_ERGO_MODEL),
        "claude-sonnet-5.5" => Some(KIRO_SONNET_MODEL),
        "claude-opus-5.5" => Some(KIRO_OPUS_MODEL),
        _ => None,
    }
}

/// Returns `true` iff `model` is one of the three qualified Kiro catalogue ids.
/// Case-insensitive. `auto` is rejected.
pub fn accepts_model(model: &str) -> bool {
    canonicalize_model(model).is_some()
}
