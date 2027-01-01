//! Typed declarations owned by the crate implementing the behaviour.
//!
//! Required lifecycle metadata is checked during const evaluation:
//!
//! ```compile_fail
//! use boss_feature_flags::{declare_flags, LastingOption};
//! declare_flags! {
//!     pub const INVALID: LastingOption = LastingOption {
//!         name: "invalid", category: "test", description: "Invalid option",
//!         default_enabled: true, capability_id: None, keep_reason: "short",
//!     };
//! }
//! ```
//!
//! ```compile_fail
//! use boss_feature_flags::{declare_flags, LastingOption};
//! declare_flags! {
//!     pub const INVALID: LastingOption = LastingOption {
//!         name: "invalid", category: "test", description: "Invalid option",
//!         default_enabled: true, capability_id: None,
//!         keep_reason: "TODO explain this lasting option later",
//!     };
//! }
//! ```
//!
//! ```compile_fail
//! use boss_feature_flags::{declare_flags, KillSwitch};
//! declare_flags! {
//!     pub const INVALID: KillSwitch = KillSwitch {
//!         name: "invalid", category: "test", description: "Missing date",
//!         default_enabled: true, capability_id: None,
//!     };
//! }
//! ```
//!
//! ```compile_fail
//! use boss_feature_flags::FlagDate;
//! const INVALID: FlagDate = FlagDate::new(2026, 2, 29);
//! ```
//!
//! ```compile_fail
//! use boss_feature_flags::{declare_flags, ExperimentFlag, test_support};
//! declare_flags! {
//!     pub const INVALID: ExperimentFlag = ExperimentFlag {
//!         spec: test_support::experiment("missing_split_description", None),
//!         description: "Splitting experiment", split_description: None,
//!     };
//! }
//! ```

use crate::{ExperimentSpec, FeatureFlagSpec, RouteTrialSpec};

/// A validated UTC calendar date, independent of installation soak time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlagDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl FlagDate {
    pub const fn new(year: u16, month: u8, day: u8) -> Self {
        let date = Self { year, month, day };
        date.validate();
        date
    }

    const fn validate(self) {
        let leap = self.year.is_multiple_of(4) && (!self.year.is_multiple_of(100) || self.year.is_multiple_of(400));
        let days = match self.month {
            2 if leap => 29,
            2 => 28,
            4 | 6 | 9 | 11 => 30,
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            _ => 0,
        };
        assert!(
            self.year > 0 && self.day > 0 && self.day <= days,
            "invalid flag declaration date"
        );
    }
}

/// A permanent option; its reason explains why operators need it indefinitely.
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct LastingOption {
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    pub capability_id: Option<&'static str>,
    pub keep_reason: &'static str,
}

/// A temporary emergency off switch, retired after seven continuous days on.
#[derive(Debug, Clone, Copy, bon::Builder)]
pub struct KillSwitch {
    pub name: &'static str,
    pub category: &'static str,
    pub description: &'static str,
    pub default_enabled: bool,
    pub capability_id: Option<&'static str>,
    pub added_on: FlagDate,
}

#[derive(Debug, Clone, Copy)]
pub struct ExperimentFlag {
    pub spec: ExperimentSpec,
    pub description: &'static str,
    pub split_description: Option<&'static str>,
}

#[derive(Debug, Clone, Copy)]
pub struct RouteTrialFlag {
    pub spec: RouteTrialSpec,
    pub description: &'static str,
}

/// Lifecycle metadata stays separate from the unchanged persisted flag schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagKind {
    LastingOption { keep_reason: &'static str },
    KillSwitch { added_on: FlagDate },
    ExperimentFlag(ExperimentSpec),
    RouteTrialFlag(RouteTrialSpec),
}

#[derive(Debug, Clone)]
pub struct FlagEntry {
    pub spec: FeatureFlagSpec,
    pub kind: FlagKind,
    pub companion: Option<FeatureFlagSpec>,
}

/// Provenance emitted by the same macro as the entries, used by wiring checks.
#[derive(Debug, Clone, Copy)]
pub struct FlagDeclaration {
    pub source: &'static str,
    pub module: &'static str,
    pub entries: &'static [FlagEntry],
}

mod sealed {
    pub trait Typed {}
    pub trait Query {}
}

pub trait TypedFlag: sealed::Typed {
    fn name(&self) -> &'static str;
}

/// Typed lookups plus temporary compatibility for legacy string callers.
pub trait FlagQuery: sealed::Query {
    fn name(&self) -> &str;
}

impl<T: TypedFlag> sealed::Query for &'static T {}
impl<T: TypedFlag> FlagQuery for &'static T {
    fn name(&self) -> &str {
        TypedFlag::name(*self)
    }
}
impl sealed::Query for &str {}
impl FlagQuery for &str {
    fn name(&self) -> &str {
        self
    }
}
// Preserve the coercion accepted by the former `is_enabled(&str)` signature.
impl sealed::Query for &String {}
impl FlagQuery for &String {
    fn name(&self) -> &str {
        self.as_str()
    }
}

macro_rules! typed {
    ($ty:ty, $($field:ident).+) => {
        impl sealed::Typed for $ty {}
        impl TypedFlag for $ty {
            fn name(&self) -> &'static str { self.name() }
        }
        impl $ty {
            pub const fn name(&self) -> &'static str { self.$($field).+ }
        }
    };
}
typed!(LastingOption, name);
typed!(KillSwitch, name);
typed!(ExperimentFlag, spec.key);
typed!(RouteTrialFlag, spec.key);

impl LastingOption {
    #[doc(hidden)]
    pub const fn entry(self, _companion: &'static str) -> FlagEntry {
        validate_keep_reason(self.keep_reason);
        FlagEntry {
            spec: FeatureFlagSpec {
                name: self.name,
                category: self.category,
                description: self.description,
                default_enabled: self.default_enabled,
                capability_id: self.capability_id,
            },
            kind: FlagKind::LastingOption {
                keep_reason: self.keep_reason,
            },
            companion: None,
        }
    }
}
impl KillSwitch {
    #[doc(hidden)]
    pub const fn entry(self, _companion: &'static str) -> FlagEntry {
        self.added_on.validate();
        FlagEntry {
            spec: FeatureFlagSpec {
                name: self.name,
                category: self.category,
                description: self.description,
                default_enabled: self.default_enabled,
                capability_id: self.capability_id,
            },
            kind: FlagKind::KillSwitch {
                added_on: self.added_on,
            },
            companion: None,
        }
    }
}
impl ExperimentFlag {
    #[doc(hidden)]
    pub const fn entry(self, companion: &'static str) -> FlagEntry {
        assert!(
            !self.spec.description.is_empty(),
            "experiment needs a treatment description"
        );
        assert!(
            self.spec.splits == self.split_description.is_some(),
            "splitting experiments need a companion description"
        );
        FlagEntry {
            spec: experiment_spec(self.spec.key, self.description, false),
            kind: FlagKind::ExperimentFlag(self.spec),
            companion: match self.split_description {
                Some(description) => Some(experiment_spec(companion, description, true)),
                None => None,
            },
        }
    }
}
impl RouteTrialFlag {
    #[doc(hidden)]
    pub const fn entry(self, _companion: &'static str) -> FlagEntry {
        assert!(
            self.spec.treatment_buckets > 0 && self.spec.treatment_buckets < 100,
            "invalid trial share"
        );
        FlagEntry {
            spec: experiment_spec(self.spec.key, self.description, false),
            kind: FlagKind::RouteTrialFlag(self.spec),
            companion: None,
        }
    }
}

const fn experiment_spec(name: &'static str, description: &'static str, default_enabled: bool) -> FeatureFlagSpec {
    FeatureFlagSpec {
        name,
        description,
        category: crate::EXPERIMENT_FLAG_CATEGORY,
        default_enabled,
        capability_id: None,
    }
}

const fn validate_keep_reason(reason: &str) {
    let bytes = reason.as_bytes();
    let mut chars = 0;
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_whitespace() && bytes[i] & 0xc0 != 0x80 {
            chars += 1;
        }
        i += 1;
    }
    assert!(chars >= 15, "keep_reason needs at least 15 non-whitespace characters");
    for_placeholder(reason);
}

const fn for_placeholder(reason: &str) {
    let bytes = reason.as_bytes();
    let placeholders: &[&[u8]] = &[b"todo", b"tbd", b"placeholder", b"fill me", b"replace me"];
    let mut p = 0;
    while p < placeholders.len() {
        let word = placeholders[p];
        let mut start = 0;
        while start + word.len() <= bytes.len() {
            let mut offset = 0;
            while offset < word.len() && bytes[start + offset].to_ascii_lowercase() == word[offset] {
                offset += 1;
            }
            assert!(
                offset != word.len(),
                "keep_reason must explain the permanent option, not a placeholder"
            );
            start += 1;
        }
        p += 1;
    }
}

/// Const storage for the generated experiment companion name (no allocation).
#[doc(hidden)]
pub const fn split_name<const N: usize>(name: &str) -> [u8; N] {
    let mut bytes = [0; N];
    let suffix = b"_ab_split";
    let mut i = 0;
    while i < N {
        bytes[i] = if i < name.len() {
            name.as_bytes()[i]
        } else {
            suffix[i - name.len()]
        };
        i += 1;
    }
    bytes
}

/// Collect the typed `KillSwitch` values from one or more joined declarations.
/// The final program injects these names into [`crate::FeatureFlagsStore`] so
/// the expiry evaluator can distinguish typed kill switches from other typed
/// kinds.
pub fn kill_switches_in(declarations: &[FlagDeclaration]) -> Vec<KillSwitch> {
    declarations
        .iter()
        .flat_map(|declaration| declaration.entries)
        .filter_map(|entry| match entry.kind {
            FlagKind::KillSwitch { added_on } => Some(KillSwitch {
                name: entry.spec.name,
                category: entry.spec.category,
                description: entry.spec.description,
                default_enabled: entry.spec.default_enabled,
                capability_id: entry.spec.capability_id,
                added_on,
            }),
            _ => None,
        })
        .collect()
}

/// Declare one crate/module's typed constants, `FLAGS`, and `FLAG_DECLARATION`.
/// The final program joins `FLAG_DECLARATION`; metadata and companion flags
/// are derived from the declarations rather than maintained as separate lists.
#[macro_export]
macro_rules! declare_flags {
    ($( $(#[$attr:meta])* $vis:vis const $name:ident: $ty:ty = $value:expr; )*) => {
        $( $(#[$attr])* $vis const $name: $ty = $value; )*
        pub const FLAGS: &[$crate::FlagEntry] = &[$({
            const BYTES: [u8; $name.name().len() + 9] = $crate::split_name($name.name());
            const COMPANION: &str = match ::std::str::from_utf8(&BYTES) {
                Ok(name) => name, Err(_) => panic!("invalid flag name"),
            };
            $name.entry(COMPANION)
        }),*];
        pub const FLAG_DECLARATION: $crate::FlagDeclaration = $crate::FlagDeclaration {
            source: file!(), module: module_path!(), entries: FLAGS,
        };
    };
}
