//! Provider credits as a usage unit of their own.
//!
//! Some providers meter usage in credits and report no token classes. A credit
//! is stored beside the token classes and dollars on a run, never inside them:
//! nothing here converts credits to tokens or dollars, and a credit-only run
//! leaves its input, output and cache token classes unknown (NULL), not zero.
//!
//! A credit observation is keyed by its session and turn identity, never by
//! comparing amounts: the same charge appears with different floating-point
//! representations in different records, so an amount cannot be an identity.

use std::fmt;

/// The unit an amount is measured in. Amounts in different units are never
/// added together or compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCreditUnit {
    /// Kiro's native `credit` unit.
    KiroCredit,
}

impl ProviderCreditUnit {
    /// Stable on-disk label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::KiroCredit => "kiro_credit",
        }
    }

    /// Parse a stored label. An unrecognised label is `None`, never a default.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "kiro_credit" => Some(Self::KiroCredit),
            _ => None,
        }
    }
}

/// Which share of the provider's metering an amount belongs to. The portions
/// are kept apart because the provider's cumulative total was measured to match
/// the main portion alone, and how auxiliary and delegated charges reconcile
/// with billing is not established.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProviderCreditPortion {
    Main,
    Auxiliary,
    Delegated,
}

impl ProviderCreditPortion {
    pub const ALL: [Self; 3] = [Self::Main, Self::Auxiliary, Self::Delegated];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Auxiliary => "auxiliary",
            Self::Delegated => "delegated",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "main" => Some(Self::Main),
            "auxiliary" => Some(Self::Auxiliary),
            "delegated" => Some(Self::Delegated),
            _ => None,
        }
    }
}

/// The provider record an amount was read from. The representations overlap:
/// they describe the same charge, so they share one row per identity rather
/// than adding up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCreditSource {
    /// The stream's per-turn `turn_completion` record.
    TurnCompletion,
    /// The per-turn `metadata.meteringUsage` record.
    MeteringUsage,
    /// The stream's cumulative `session_usage` record.
    SessionUsage,
    /// The native transcript's `usage_summary` record.
    UsageSummary,
    /// The native transcript's cumulative `creditSplit` session metadata.
    CreditSplit,
}

impl ProviderCreditSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TurnCompletion => "turn_completion",
            Self::MeteringUsage => "metering_usage",
            Self::SessionUsage => "session_usage",
            Self::UsageSummary => "usage_summary",
            Self::CreditSplit => "credit_split",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "turn_completion" => Some(Self::TurnCompletion),
            "metering_usage" => Some(Self::MeteringUsage),
            "session_usage" => Some(Self::SessionUsage),
            "usage_summary" => Some(Self::UsageSummary),
            "credit_split" => Some(Self::CreditSplit),
            _ => None,
        }
    }
}

/// How a run's credit total was assembled, stored as its provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderCreditBasis {
    /// Every session contributed its cumulative figure, which replaces earlier
    /// values for that session.
    SessionCumulative,
    /// No session had a cumulative figure; the per-turn amounts were summed.
    TurnSum,
    /// Sessions differ: some contributed a cumulative figure, some a turn sum.
    Mixed,
}

impl ProviderCreditBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionCumulative => "session_cumulative",
            Self::TurnSum => "turn_sum",
            Self::Mixed => "mixed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "session_cumulative" => Some(Self::SessionCumulative),
            "turn_sum" => Some(Self::TurnSum),
            "mixed" => Some(Self::Mixed),
            _ => None,
        }
    }
}

/// One portion's amount and the record it came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProviderCreditAmount {
    pub portion: ProviderCreditPortion,
    pub amount: f64,
    pub source: ProviderCreditSource,
}

/// Credits observed for one session and turn. `turn_id: None` is the session's
/// cumulative figure; `Some` is one turn's. Recording a record replaces what is
/// stored for the same session, turn and portion.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderCreditRecord {
    pub unit: ProviderCreditUnit,
    pub session_id: String,
    pub turn_id: Option<String>,
    /// The provider CLI version the record was read from.
    pub cli_version: Option<String>,
    pub amounts: Vec<ProviderCreditAmount>,
}

/// Why a record cannot be stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderCreditError {
    EmptySessionId,
    EmptyTurnId,
    NoAmounts,
    DuplicatePortion(ProviderCreditPortion),
    InvalidAmount(ProviderCreditPortion),
}

impl fmt::Display for ProviderCreditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySessionId => write!(f, "provider credit record has no session identity"),
            Self::EmptyTurnId => write!(f, "provider credit record has an empty turn identity"),
            Self::NoAmounts => write!(f, "provider credit record has no amounts"),
            Self::DuplicatePortion(portion) => {
                write!(f, "provider credit record names the {} portion twice", portion.as_str())
            }
            Self::InvalidAmount(portion) => write!(
                f,
                "provider credit {} amount is not a finite non-negative number",
                portion.as_str()
            ),
        }
    }
}

impl std::error::Error for ProviderCreditError {}

impl ProviderCreditRecord {
    /// Reject a record that has no usable identity or amount, so storage never
    /// holds a row it cannot key or an amount it cannot sum.
    pub fn validate(&self) -> Result<(), ProviderCreditError> {
        if self.session_id.trim().is_empty() {
            return Err(ProviderCreditError::EmptySessionId);
        }
        if self.turn_id.as_deref().is_some_and(|turn| turn.trim().is_empty()) {
            return Err(ProviderCreditError::EmptyTurnId);
        }
        if self.amounts.is_empty() {
            return Err(ProviderCreditError::NoAmounts);
        }
        for (index, entry) in self.amounts.iter().enumerate() {
            if !entry.amount.is_finite() || entry.amount < 0.0 {
                return Err(ProviderCreditError::InvalidAmount(entry.portion));
            }
            if self.amounts[..index].iter().any(|seen| seen.portion == entry.portion) {
                return Err(ProviderCreditError::DuplicatePortion(entry.portion));
            }
        }
        Ok(())
    }
}

/// A run's credits as read back: one unit, with each portion's total or `None`
/// where that portion was never recorded (unknown, not zero), and how the
/// totals were assembled. The run's headline amount is the main portion;
/// auxiliary and delegated amounts are reported beside it, never folded in.
/// `basis` describes how the main portion was assembled and is `None` when no
/// main amount was recorded.
#[derive(Debug, Clone, PartialEq)]
pub struct RunProviderCredits {
    pub unit: ProviderCreditUnit,
    pub main: Option<f64>,
    pub auxiliary: Option<f64>,
    pub delegated: Option<f64>,
    pub basis: Option<ProviderCreditBasis>,
}

/// One stored credit amount, as read back with the provenance it was written
/// with.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredProviderCredit {
    pub session_id: String,
    /// `None` is the session's cumulative figure.
    pub turn_id: Option<String>,
    pub unit: ProviderCreditUnit,
    /// The portion, its amount and the provider record it came from.
    pub entry: ProviderCreditAmount,
    pub cli_version: Option<String>,
}
