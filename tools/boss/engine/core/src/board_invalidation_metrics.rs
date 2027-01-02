//! Counters for board invalidation traffic and the work it causes
//! (hub-and-spoke design §2.4).
//!
//! Measures pushes by source and class, full board assemblies, and runtime
//! patches served, both on a live engine and in invalidation fixtures.
//!
//! Fixture readers (`__fixture_pushes`, `__fixture_pushes_of_class`,
//! `__fixture_full_assemblies`, `__fixture_runtime_patches`) share one
//! always-compiled implementation with the cfg-gated test helpers.
//!
//! Names are keyed by source and class, so they are registered on first use
//! ([`Registry::counter_inc_by_dynamic`]) rather than as static handles;
//! "already registered" is the steady state, and no startup ordering exists to
//! get wrong.

use boss_protocol::InvalidationClass;

use crate::metrics::Registry;

/// Publishers a push can come from. Matches the `source` field of the
/// `work invalidation fanout` tracing record.
pub const SOURCE_MUTATION: &str = "mutation";
pub const SOURCE_BATCH_MUTATION: &str = "batch_mutation";
pub const SOURCE_EXECUTION: &str = "execution";

pub const FULL_ASSEMBLIES: &str = "board.assembly.full";
pub const RUNTIME_PATCHES: &str = "board.assembly.runtime_patch";
pub const RUNTIME_PATCH_CARDS: &str = "board.assembly.runtime_patch_cards";

/// Counter name for pushes from `source` of `class`.
pub fn push_counter(source: &str, class: InvalidationClass) -> String {
    format!("board.invalidation.{source}.{}", class.as_str())
}

/// Count one `WorkInvalidated` push (once per publish, not per subscriber).
pub fn record_push(registry: &Registry, source: &str, class: InvalidationClass) {
    registry.counter_inc_by_dynamic(
        &push_counter(source, class),
        "Board invalidation pushes published by this source with this class, since engine start.",
        1,
    );
}

/// Count one product-wide board assembly (`GetWorkTree` load that ran).
pub fn record_full_assembly(registry: &Registry) {
    registry.counter_inc_by_dynamic(
        FULL_ASSEMBLIES,
        "Product-wide board assemblies performed (single-flight loads that ran), since engine start.",
        1,
    );
}

/// Count one runtime patch served and the cards it re-read.
pub fn record_runtime_patch(registry: &Registry, cards: usize) {
    registry.counter_inc_by_dynamic(
        RUNTIME_PATCHES,
        "Runtime patches served in place of a board assembly, since engine start.",
        1,
    );
    registry.counter_inc_by_dynamic(
        RUNTIME_PATCH_CARDS,
        "Cards re-read across all runtime patches served, since engine start.",
        cards as u64,
    );
}

/// Pushes recorded for `(source, class)`, or zero.
#[cfg(any(test, feature = "test-support"))]
pub fn pushes(registry: &Registry, source: &str, class: InvalidationClass) -> u64 {
    __fixture_pushes(registry, source, class)
}

/// Fixture-only reader for pushes recorded for `(source, class)`, or zero.
///
/// Production callers must never call this; repository boundary checks
/// restrict access to `testonly` fixture adapters.
#[doc(hidden)]
#[doc(alias = "fixture_control")]
pub fn __fixture_pushes(registry: &Registry, source: &str, class: InvalidationClass) -> u64 {
    registry.counter_value(&push_counter(source, class)).unwrap_or(0)
}

/// Pushes recorded for `class` across every source, or zero.
#[cfg(any(test, feature = "test-support"))]
pub fn pushes_of_class(registry: &Registry, class: InvalidationClass) -> u64 {
    __fixture_pushes_of_class(registry, class)
}

/// Fixture-only reader for pushes recorded for `class` across every source.
///
/// Source counting lives in [`__fixture_pushes`]. Production callers must
/// never call this; repository boundary checks restrict access to `testonly`
/// fixture adapters.
#[doc(hidden)]
#[doc(alias = "fixture_control")]
pub fn __fixture_pushes_of_class(registry: &Registry, class: InvalidationClass) -> u64 {
    [SOURCE_MUTATION, SOURCE_BATCH_MUTATION, SOURCE_EXECUTION]
        .into_iter()
        .map(|source| __fixture_pushes(registry, source, class))
        .sum()
}

#[cfg(any(test, feature = "test-support"))]
pub fn full_assemblies(registry: &Registry) -> u64 {
    __fixture_full_assemblies(registry)
}

/// Fixture-only reader for product-wide board assemblies.
///
/// Production callers must never call this; repository boundary checks
/// restrict access to `testonly` fixture adapters.
#[doc(hidden)]
#[doc(alias = "fixture_control")]
pub fn __fixture_full_assemblies(registry: &Registry) -> u64 {
    registry.counter_value(FULL_ASSEMBLIES).unwrap_or(0)
}

#[cfg(any(test, feature = "test-support"))]
pub fn runtime_patches(registry: &Registry) -> u64 {
    __fixture_runtime_patches(registry)
}

/// Fixture-only reader for runtime patches served in place of a board assembly.
///
/// Production callers must never call this; repository boundary checks
/// restrict access to `testonly` fixture adapters.
#[doc(hidden)]
#[doc(alias = "fixture_control")]
pub fn __fixture_runtime_patches(registry: &Registry) -> u64 {
    registry.counter_value(RUNTIME_PATCHES).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_pushes_by_source_and_class_and_assemblies_separately() {
        let registry = Registry::new();
        record_push(&registry, SOURCE_EXECUTION, InvalidationClass::Runtime);
        record_push(&registry, SOURCE_EXECUTION, InvalidationClass::Runtime);
        record_push(&registry, SOURCE_EXECUTION, InvalidationClass::Structural);
        record_push(&registry, SOURCE_MUTATION, InvalidationClass::Structural);
        record_full_assembly(&registry);
        record_runtime_patch(&registry, 3);
        record_runtime_patch(&registry, 1);

        assert_eq!(pushes(&registry, SOURCE_EXECUTION, InvalidationClass::Runtime), 2);
        assert_eq!(pushes(&registry, SOURCE_EXECUTION, InvalidationClass::Structural), 1);
        assert_eq!(pushes_of_class(&registry, InvalidationClass::Structural), 2);
        assert_eq!(pushes_of_class(&registry, InvalidationClass::Runtime), 2);
        assert_eq!(full_assemblies(&registry), 1);
        assert_eq!(runtime_patches(&registry), 2);
        assert_eq!(registry.counter_value(RUNTIME_PATCH_CARDS), Some(4));
        assert_eq!(pushes(&registry, SOURCE_BATCH_MUTATION, InvalidationClass::Runtime), 0);
    }
}
