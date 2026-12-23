//! Typed experiment keys.
//!
//! The build generates one [`ExperimentKey`] associated constant per
//! registered experiment, from the `pub const EXPERIMENT` declaration in its
//! `src/flags/<key>.rs` file, and one [`RetiredExperimentKey`] associated
//! constant per `src/retired/<key>.rs` file. Registering an experiment defines
//! its key and retiring it removes the key, so a reference to a retired
//! experiment fails to compile instead of failing a lookup at run time:
//!
//! ```compile_fail,E0599
//! // `revision_gate_bar` was retired; it has no registered key.
//! let _ = boss_feature_flags::ExperimentKey::REVISION_GATE_BAR;
//! ```
//!
//! A retired experiment keeps read-only access for historical reports through
//! its own type, which does not convert into a registered key:
//!
//! ```
//! use boss_feature_flags::RetiredExperimentKey;
//! assert_eq!(RetiredExperimentKey::REVISION_GATE_BAR.as_str(), "revision_gate_bar");
//! ```
//!
//! ```compile_fail,E0308
//! use boss_feature_flags::{ExperimentKey, RetiredExperimentKey};
//! let _: ExperimentKey = RetiredExperimentKey::REVISION_GATE_BAR;
//! ```
//!
//! Text from outside the engine (CLI arguments, recorded arm sets, protocol
//! input) becomes a key through [`ExperimentKey::parse`],
//! [`RetiredExperimentKey::parse`] or [`KnownExperimentKey::parse`], each of
//! which returns [`UnknownExperimentKey`] for a key it does not know.

use std::fmt;
use std::hash::{Hash, Hasher};

use crate::{EXPERIMENT_REGISTRY, ExperimentSpec, RETIRED_EXPERIMENTS, RetiredExperiment};

/// The key of a currently registered experiment.
///
/// Only the build constructs one, as an associated constant named after the
/// experiment's file (`ExperimentKey::CI_FIX_STANDARD_TIER_V2`), or
/// [`Self::parse`] at an external boundary. It carries the experiment's
/// registry entry, so [`Self::spec`] needs no lookup.
#[derive(Clone, Copy)]
pub struct ExperimentKey(&'static ExperimentSpec);

impl ExperimentKey {
    /// Build-generated constructor. Fails const evaluation, and so the build,
    /// when the registered key differs from the name of the file declaring it:
    /// the generated constant is named after the file.
    pub(crate) const fn registered(spec: &'static ExperimentSpec, file_stem: &str) -> Self {
        assert!(
            !spec.description.trim_ascii().is_empty(),
            "an experiment needs a treatment-versus-control description"
        );
        assert!(
            const_str_eq(spec.key, file_stem),
            "a registered experiment's key must equal its src/flags/<key>.rs file name"
        );
        Self(spec)
    }

    /// The stable key text, as recorded in arm sets and used as the flag name.
    pub const fn as_str(self) -> &'static str {
        self.0.key
    }

    /// The experiment's registry entry.
    pub const fn spec(self) -> &'static ExperimentSpec {
        self.0
    }

    /// The registered experiment named `key`, for text from outside the
    /// engine. A retired or unknown key is an error.
    pub fn parse(key: &str) -> Result<Self, UnknownExperimentKey> {
        EXPERIMENT_REGISTRY
            .iter()
            .find(|spec| spec.key == key)
            .map(Self)
            .ok_or_else(|| UnknownExperimentKey::new(key))
    }
}

/// The key of a retired (adopted, dropped or restarted) experiment, for
/// historical reports only. It never assigns arms, holds a lane or names a
/// flag.
#[derive(Clone, Copy)]
pub struct RetiredExperimentKey(&'static RetiredExperiment);

impl RetiredExperimentKey {
    /// Build-generated constructor; see [`ExperimentKey::registered`].
    pub(crate) const fn retired(entry: &'static RetiredExperiment, file_stem: &str) -> Self {
        assert!(
            const_str_eq(entry.key, file_stem),
            "a retired experiment's key must equal its src/retired/<key>.rs file name"
        );
        Self(entry)
    }

    /// The stable key text recorded in historical arm sets.
    pub const fn as_str(self) -> &'static str {
        self.0.key
    }

    /// The retirement record.
    pub const fn record(self) -> &'static RetiredExperiment {
        self.0
    }

    /// The retired experiment named `key`, for text from outside the engine.
    /// A registered or unknown key is an error.
    pub fn parse(key: &str) -> Result<Self, UnknownExperimentKey> {
        RETIRED_EXPERIMENTS
            .iter()
            .find(|entry| entry.key == key)
            .map(Self)
            .ok_or_else(|| UnknownExperimentKey::new(key))
    }
}

/// A key a report can read recorded arms for: a registered or a retired
/// experiment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KnownExperimentKey {
    Registered(ExperimentKey),
    Retired(RetiredExperimentKey),
}

impl KnownExperimentKey {
    /// The registered or retired experiment named `key`, for text from
    /// outside the engine such as `boss cost experiment <key>`.
    pub fn parse(key: &str) -> Result<Self, UnknownExperimentKey> {
        ExperimentKey::parse(key)
            .map(Self::Registered)
            .or_else(|_| RetiredExperimentKey::parse(key).map(Self::Retired))
    }

    /// The stable key text.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Registered(key) => key.as_str(),
            Self::Retired(key) => key.as_str(),
        }
    }
}

/// Text that names no experiment of the kind asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownExperimentKey {
    key: String,
}

impl UnknownExperimentKey {
    fn new(key: &str) -> Self {
        Self { key: key.to_owned() }
    }

    /// The text that failed to parse.
    pub fn key(&self) -> &str {
        &self.key
    }
}

impl fmt::Display for UnknownExperimentKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown experiment key {:?}", self.key)
    }
}

impl std::error::Error for UnknownExperimentKey {}

macro_rules! key_identity {
    ($ty:ty) => {
        impl PartialEq for $ty {
            fn eq(&self, other: &Self) -> bool {
                self.as_str() == other.as_str()
            }
        }

        impl Eq for $ty {}

        impl Hash for $ty {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.as_str().hash(state);
            }
        }

        impl PartialOrd for $ty {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                Some(self.cmp(other))
            }
        }

        impl Ord for $ty {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                self.as_str().cmp(other.as_str())
            }
        }

        impl fmt::Debug for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.debug_tuple(stringify!($ty)).field(&self.as_str()).finish()
            }
        }

        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl AsRef<str> for $ty {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }
    };
}

key_identity!(ExperimentKey);
key_identity!(RetiredExperimentKey);

/// `a == b` in a const context.
pub(crate) const fn const_str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut index = 0;
    while index < a.len() {
        if a[index] != b[index] {
            return false;
        }
        index += 1;
    }
    true
}

#[cfg(test)]
mod tests;
