//! Antigravity (`agy`) Gemini catalogue vocabulary.
//!
//! Catalogue verified against authenticated `agy models` on 2026-12-21 (`agy` 1.6.1).
//! Claude, GPT-OSS, and orchestrator entries `agy` also lists are out of scope
//! because Boss already has native drivers for those providers.

pub const FAMILY_HELIUM: &str = "gemini-helium";
pub const FAMILY_HYDROGEN: &str = "gemini-4-hydrogen";
pub const FAMILY_NEON: &str = "gemini-4-neon";
pub const FAMILY_CARBON: &str = "gemini-4-carbon";
pub const FAMILY_FLASH: &str = "gemini-3.8-flash";
pub const FAMILY_ARGON: &str = "gemini-4-argon";

/// Catalogue families this driver accepts, with each family's highest
/// advertised id suffix. Helium, Hydrogen, and Neon reach `xhigh`;
/// Carbon, Argon, and Flash stop at `high`. `max` is a CLI `--effort`
/// value, not a model-id suffix, and is treated as `xhigh` before clamp.
pub const FAMILIES: &[(&str, &str)] = &[
    (FAMILY_HELIUM, "xhigh"),
    (FAMILY_HYDROGEN, "xhigh"),
    (FAMILY_NEON, "xhigh"),
    (FAMILY_CARBON, "high"),
    (FAMILY_ARGON, "high"),
    (FAMILY_FLASH, "high"),
];

/// The catalogue family `model` belongs to (the exact id or a rung-suffixed
/// one), with that family's ceiling. Case-insensitive.
pub fn family_entry(model: &str) -> Option<(&'static str, &'static str)> {
    let lower = model.to_ascii_lowercase();
    FAMILIES
        .iter()
        .copied()
        .find(|(prefix, _)| lower == *prefix || existing_rung(&lower, prefix).is_some())
}

/// The `-low` / `-medium` / `-high` / `-xhigh` suffix `model` carries after
/// `prefix`, if any.
pub fn existing_rung<'a>(model: &'a str, prefix: &str) -> Option<&'a str> {
    model
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_prefix('-'))
        .filter(|suffix| matches!(*suffix, "low" | "medium" | "high" | "xhigh"))
}

/// Returns `true` iff `model` names a Gemini family this driver dispatches
/// (`gemini-helium*`, `gemini-4-hydrogen*`, `gemini-4-neon*`, `gemini-4-carbon*`,
/// `gemini-4-argon*`, `gemini-3.8-flash*`). Case-insensitive. Claude, GPT-OSS,
/// and orchestrator ids that `agy models` also lists are rejected.
pub fn accepts_model(model: &str) -> bool {
    family_entry(model).is_some()
}
