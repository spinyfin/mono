//! Kiro model / effort menu tables.
//!
//! Qualified against authenticated `kiro-cli chat --list-models` and private
//! no-tool inferences on CLI 3.8.1 / KAS 0.66.145. Catalogue snapshot of the
//! models Boss may dispatch through this driver:
//!
//! ```text
//! amazon-ergo          Amazon Ergo (primary standard work; no effort picker)
//! claude-sonnet-5.5    Claude Sonnet 5.5 (qualified standard alternative)
//! claude-opus-5.5      Claude Opus 5.5 (investigation and every review role)
//! ```
//!
//! Kiro's catalogue default is `auto`. Boss never admits it: an unobserved
//! mid-session switch would leave the run's credits unattributable to a model.
//!
//! Amazon Ergo advertises no effort ladder. A headless `--effort` launch
//! does not fail closed: CLI 3.8.1 warns
//! `failed to set effort '<rung>': model 'amazon-ergo' offers no effort levels`
//! and still infers. Terminal `/effort` reports that effort is unavailable.
//! Boss therefore strips mapped Boss effort rungs in
//! [`resolve_model_effort`] so engine-path Standard work launches without a
//! fabricated level, and spawn refuses an explicit Ergo+effort combination
//! rather than relying on that warning. Effective effort is recorded as
//! unsupported (`None`).
//!
//! Claude Sonnet 5.5 and Opus 5.5 advertise `low|medium|high|xhigh|max`.
//! A launch flag does not establish the effective effort: the session starts
//! at `high` until `/effort <rung>` is sent. The driver sets that rung in
//! session and observes `session.json` before releasing the brief, and again
//! after resume.
//!
//! # Refresh path
//!
//! `ModelMenu` is static function pointers today, so this is a baked snapshot
//! rather than a live `list-models` parse. Refresh source is authenticated
//! `kiro-cli chat --list-models --format json` on an admitted CLI/KAS pair.
//! When the catalogue changes, update the qualified ids and role choices
//! below together with `engine_default`.
//!
//! Evidence: `tools/boss/docs/investigations/kiro-driver-artifacts/ergo-model-evidence.json`.

use boss_protocol::{EffortLevel, ReasoningMode, ReviewModelTier};

/// Primary standard-work model. Offers no effort picker.
pub const KIRO_ERGO_MODEL: &str = "amazon-ergo";
/// Qualified standard alternative with a five-rung effort ladder.
pub const KIRO_SONNET_MODEL: &str = "claude-sonnet-5.5";
/// Investigation and every review role; five-rung effort ladder.
pub const KIRO_OPUS_MODEL: &str = "claude-opus-5.5";

/// Claude 5.5 effort rungs advertised on CLI 3.8.1. Ergo is not in this set.
pub const KIRO_EFFORT_VALUES: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Qualified catalogue ids in display order (primary, alternative, investigation).
pub const QUALIFIED_KIRO_MODELS: [&str; 3] = [KIRO_ERGO_MODEL, KIRO_SONNET_MODEL, KIRO_OPUS_MODEL];

pub(super) fn is_auto_model(model: &str) -> bool {
    model.eq_ignore_ascii_case("auto")
}

pub(super) fn canonicalize_model(model: &str) -> Option<&'static str> {
    match model.to_ascii_lowercase().as_str() {
        "amazon-ergo" => Some(KIRO_ERGO_MODEL),
        "claude-sonnet-5.5" => Some(KIRO_SONNET_MODEL),
        "claude-opus-5.5" => Some(KIRO_OPUS_MODEL),
        _ => None,
    }
}

pub(super) fn model_offers_effort(model: &str) -> bool {
    matches!(canonicalize_model(model), Some(KIRO_SONNET_MODEL | KIRO_OPUS_MODEL))
}

/// Map a Boss effort level onto Claude 5.5's five-rung `/effort` vocabulary.
///
/// Family-blind: Ergo has no picker, so [`resolve_model_effort`] strips this
/// mapped rung to `None` rather than fabricating a level. Spawn refuses an
/// explicit Ergo+effort combination instead of lowering it.
///
/// | Boss [`EffortLevel`] | Claude `/effort` |
/// | -------------------- | ---------------- |
/// | `Trivial`            | `low`            |
/// | `Small`              | `medium`         |
/// | `Medium`             | `high`           |
/// | `Large`              | `xhigh`          |
/// | `Max`                | `max`            |
pub(super) fn effort_value_for_level(level: EffortLevel) -> Option<&'static str> {
    Some(match level {
        EffortLevel::Trivial => "low",
        EffortLevel::Small => "medium",
        EffortLevel::Medium => "high",
        EffortLevel::Large => "xhigh",
        EffortLevel::Max => "max",
    })
}

/// Resolve recorded spawn fields from a catalogue id and a mapped effort rung.
///
/// Ergo always records effort as unsupported (`None`), including when the
/// engine mapped a Boss level onto Claude's ladder. Claude 5.5 keeps a rung
/// that appears in [`KIRO_EFFORT_VALUES`]; an unknown rung is dropped here
/// because this resolver cannot fail. Only direct spawn callers that preserve
/// the unknown rung are rejected by spawn admission.
pub(super) fn resolve_model_effort(model: &str, effort: Option<&str>) -> (String, Option<&'static str>) {
    let Some(canonical) = canonicalize_model(model) else {
        return (model.to_owned(), None);
    };
    if canonical == KIRO_ERGO_MODEL {
        return (canonical.to_owned(), None);
    }
    let rung = effort.and_then(|value| KIRO_EFFORT_VALUES.into_iter().find(|known| *known == value));
    (canonical.to_owned(), rung)
}

pub(super) fn model_for_reasoning(reasoning: ReasoningMode) -> &'static str {
    match reasoning {
        ReasoningMode::Standard => KIRO_ERGO_MODEL,
        ReasoningMode::Investigation => KIRO_OPUS_MODEL,
    }
}

pub(super) fn review_model_for_tier(_tier: ReviewModelTier) -> &'static str {
    KIRO_OPUS_MODEL
}

/// Legacy size-derived table. Every Boss effort level runs Ergo identically.
pub(super) fn default_model_for_level(_level: EffortLevel) -> &'static str {
    KIRO_ERGO_MODEL
}

pub(super) fn design_investigation_model() -> &'static str {
    KIRO_OPUS_MODEL
}

pub(super) fn prompt_addendum_for_level(level: EffortLevel) -> Option<&'static str> {
    match level {
        EffortLevel::Trivial | EffortLevel::Small => None,
        EffortLevel::Medium => Some("Sketch a brief plan before you start editing."),
        EffortLevel::Large | EffortLevel::Max => Some(crate::LARGE_EFFORT_PROMPT_ADDENDUM),
    }
}

pub(super) fn model_requires_auto_permissions(_model: &str) -> bool {
    false
}

/// Returns `true` iff `model` is one of the three qualified Kiro catalogue ids.
/// Case-insensitive. `auto` is rejected.
pub fn model_belongs_to_driver(model: &str) -> bool {
    canonicalize_model(model).is_some()
}
