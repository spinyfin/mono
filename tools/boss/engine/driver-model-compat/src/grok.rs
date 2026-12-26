//! Grok model vocabulary.

/// Returns `true` iff `model` names a Grok model (`"grok-*"`). Case-insensitive.
/// Guards against a Claude/Codex family alias (e.g. `"opus"`) reaching the
/// Grok CLI verbatim.
pub fn accepts_model(model: &str) -> bool {
    model.to_ascii_lowercase().starts_with("grok-")
}
