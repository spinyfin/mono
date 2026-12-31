//! Operator-facing driver traffic levels: Off / A little / Normal / A lot.
//!
//! Settings picks one level per driver. The engine turns those levels into the
//! persisted [`DriverTrafficSplit`] percentages used by allocation. Weights are
//! Off = 0, A little = 1, Normal = 3, A lot = 12. Changing one driver's level
//! never changes another driver's level; only the resulting percentages move.
//!
//! Percentages are whole numbers that always sum to 100 (largest remainder,
//! leftover points by remainder then [`DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER`]).
//! A driver that is not Off never rounds to 0%. Distinct level tuples can
//! produce the same percentages (both A little, both Normal, and both A lot of
//! two drivers all yield 50/50), so stored levels are required to keep a
//! one-driver edit from jumping to a different tuple.

use super::driver_split::{
    DRIVER_SLUG_AGY, DRIVER_SLUG_AGY_3P, DRIVER_SLUG_BEDROCK, DRIVER_SLUG_CLAUDE, DRIVER_SLUG_CODEX, DRIVER_SLUG_GROK,
    DRIVER_SLUG_OPENROUTER, DRIVER_SLUG_OPENROUTER_ERGO, DriverTrafficSplit,
};
use crate::DRIVER_SLUG_KIRO;
use serde::{Deserialize, Serialize};
use std::str::FromStr;

/// One driver's traffic level. Wire names are snake_case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DriverTrafficLevel {
    #[default]
    Off,
    ALittle,
    Normal,
    ALot,
}

impl DriverTrafficLevel {
    pub const ALL: [Self; 4] = [Self::Off, Self::ALittle, Self::Normal, Self::ALot];

    /// Off 0, A little 1, Normal 3, A lot 12.
    pub const fn weight(self) -> u32 {
        match self {
            Self::Off => 0,
            Self::ALittle => 1,
            Self::Normal => 3,
            Self::ALot => 12,
        }
    }

    /// Off < A little < Normal < A lot. Used as the lexicographic tie-break
    /// when several level tuples produce the same L1 distance to a split.
    pub const fn rank(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::ALittle => 1,
            Self::Normal => 2,
            Self::ALot => 3,
        }
    }

    pub const fn from_rank(rank: u8) -> Option<Self> {
        match rank {
            0 => Some(Self::Off),
            1 => Some(Self::ALittle),
            2 => Some(Self::Normal),
            3 => Some(Self::ALot),
            _ => None,
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::ALittle => "A little",
            Self::Normal => "Normal",
            Self::ALot => "A lot",
        }
    }
}

impl FromStr for DriverTrafficLevel {
    type Err = DriverTrafficLevelError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let normalized = raw.trim().to_ascii_lowercase().replace('-', "_");
        match normalized.as_str() {
            "off" => Ok(Self::Off),
            "a_little" | "a little" | "little" => Ok(Self::ALittle),
            "normal" => Ok(Self::Normal),
            "a_lot" | "a lot" | "lot" => Ok(Self::ALot),
            _ => Err(DriverTrafficLevelError::UnknownLevel { level: raw.to_owned() }),
        }
    }
}

impl std::fmt::Display for DriverTrafficLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display_label())
    }
}

/// Per-driver levels in the same field layout as [`DriverTrafficSplit`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct DriverTrafficLevels {
    pub claude: DriverTrafficLevel,
    pub codex: DriverTrafficLevel,
    pub grok: DriverTrafficLevel,
    pub agy: DriverTrafficLevel,
    #[serde(rename = "agy-3p")]
    pub agy_3p: DriverTrafficLevel,
    pub kiro: DriverTrafficLevel,
    pub bedrock: DriverTrafficLevel,
    /// Missing on levels stored before this driver joined the split, which
    /// must still decode: they read as Off.
    #[serde(default)]
    #[builder(default)]
    pub openrouter: DriverTrafficLevel,
    /// Amazon Ergo 1.0 on OpenRouter; missing on older stored levels decodes as Off.
    #[serde(rename = "openrouter-ergo", default)]
    #[builder(default)]
    pub openrouter_ergo: DriverTrafficLevel,
}

/// Additive levels snapshot on [`crate::FrontendEvent::DriverTrafficSplitResult`].
/// Missing on older payloads; defaults keep those decoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DriverTrafficLevelsStatus {
    /// True when the saved percentages do not come from stored levels.
    #[serde(default, skip_serializing_if = "crate::types::common::is_false")]
    pub custom: bool,
    /// The only driver that is not Off, when exactly one is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_on: Option<String>,
    /// Closest or stored levels. Absent on engines that predate levels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub levels: Option<DriverTrafficLevels>,
    /// This payload is a hover/focus preview and must not persist as confirmed.
    #[serde(default, skip_serializing_if = "crate::types::common::is_false")]
    pub preview: bool,
}

/// Why a level edit or conversion was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DriverTrafficLevelError {
    #[error(
        "unknown driver '{driver}'; expected one of grok, claude, codex, agy, agy-3p, kiro, bedrock, openrouter, openrouter-ergo"
    )]
    UnknownDriver { driver: String },
    #[error("unknown level '{level}'; expected off, a_little, normal, or a_lot")]
    UnknownLevel { level: String },
    #[error("{driver} is the last driver that is on and cannot be set to Off")]
    LastDriverOn { driver: String },
    #[error("at least one driver must be on")]
    AllOff,
}

impl DriverTrafficLevels {
    pub fn get(self, driver: &str) -> Option<DriverTrafficLevel> {
        match driver {
            DRIVER_SLUG_CODEX => Some(self.codex),
            DRIVER_SLUG_CLAUDE => Some(self.claude),
            DRIVER_SLUG_GROK => Some(self.grok),
            DRIVER_SLUG_AGY => Some(self.agy),
            DRIVER_SLUG_AGY_3P => Some(self.agy_3p),
            DRIVER_SLUG_KIRO => Some(self.kiro),
            DRIVER_SLUG_BEDROCK => Some(self.bedrock),
            DRIVER_SLUG_OPENROUTER => Some(self.openrouter),
            DRIVER_SLUG_OPENROUTER_ERGO => Some(self.openrouter_ergo),
            _ => None,
        }
    }

    pub fn set(self, driver: &str, level: DriverTrafficLevel) -> Result<Self, DriverTrafficLevelError> {
        let mut next = self;
        match driver {
            DRIVER_SLUG_CODEX => next.codex = level,
            DRIVER_SLUG_CLAUDE => next.claude = level,
            DRIVER_SLUG_GROK => next.grok = level,
            DRIVER_SLUG_AGY => next.agy = level,
            DRIVER_SLUG_AGY_3P => next.agy_3p = level,
            DRIVER_SLUG_KIRO => next.kiro = level,
            DRIVER_SLUG_BEDROCK => next.bedrock = level,
            DRIVER_SLUG_OPENROUTER => next.openrouter = level,
            DRIVER_SLUG_OPENROUTER_ERGO => next.openrouter_ergo = level,
            _ => {
                return Err(DriverTrafficLevelError::UnknownDriver {
                    driver: driver.to_owned(),
                });
            }
        }
        Ok(next)
    }

    /// The only driver that is not Off, when exactly one is on.
    pub fn last_on(self) -> Option<&'static str> {
        let mut found = None;
        for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
            if self.get(driver) != Some(DriverTrafficLevel::Off) {
                if found.is_some() {
                    return None;
                }
                found = Some(driver);
            }
        }
        found
    }

    pub fn apply(self, driver: &str, level: DriverTrafficLevel) -> Result<Self, DriverTrafficLevelError> {
        if level == DriverTrafficLevel::Off && self.last_on() == Some(driver) {
            return Err(DriverTrafficLevelError::LastDriverOn {
                driver: driver.to_owned(),
            });
        }
        self.set(driver, level)
    }

    /// Convert levels to a valid split. All-Off is refused.
    pub fn to_split(self) -> Result<DriverTrafficSplit, DriverTrafficLevelError> {
        levels_to_split(self)
    }

    /// Closest level tuple to `split` by L1, then lexicographic rank in
    /// bucket order (Off < A little < Normal < A lot). A driver is Off iff
    /// its share is 0%; positive-share drivers search A little / Normal /
    /// A lot only. All-Off is skipped.
    pub fn closest(split: DriverTrafficSplit) -> Self {
        closest_levels(split)
    }
}

impl DriverTrafficLevelsStatus {
    /// Status for a persisted split and optional stored levels. Stored levels
    /// that convert back to `split` are authoritative; otherwise the closest
    /// tuple is shown and the split is marked custom.
    pub fn from_stored(split: DriverTrafficSplit, stored: Option<DriverTrafficLevels>) -> Self {
        match stored {
            Some(levels) if levels.to_split().ok() == Some(split) => Self {
                custom: false,
                last_on: levels.last_on().map(str::to_owned),
                levels: Some(levels),
                preview: false,
            },
            _ => {
                let levels = DriverTrafficLevels::closest(split);
                Self {
                    custom: true,
                    last_on: levels.last_on().map(str::to_owned),
                    levels: Some(levels),
                    preview: false,
                }
            }
        }
    }

    pub fn with_preview(mut self) -> Self {
        self.preview = true;
        self.custom = false;
        self
    }
}

const DRIVER_COUNT: usize = DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.len();

fn weight_in_bucket_order(levels: DriverTrafficLevels) -> [u32; DRIVER_COUNT] {
    DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.map(|driver| {
        levels
            .get(driver)
            .expect("DRIVERS_IN_BUCKET_ORDER names exactly the drivers get covers")
            .weight()
    })
}

fn split_from_bucket_shares(shares: [u8; DRIVER_COUNT]) -> DriverTrafficSplit {
    DriverTrafficSplit {
        codex: shares[0],
        claude: shares[1],
        grok: shares[2],
        agy: shares[3],
        agy_3p: shares[4],
        kiro: shares[5],
        bedrock: shares[6],
        openrouter: shares[7],
        openrouter_ergo: shares[8],
    }
}

fn shares_in_bucket_order(split: DriverTrafficSplit) -> [u8; DRIVER_COUNT] {
    DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER.map(|driver| {
        split
            .share_for(driver)
            .expect("DRIVERS_IN_BUCKET_ORDER names exactly the drivers share_for covers")
    })
}

fn levels_from_ranks(ranks: [u8; DRIVER_COUNT]) -> DriverTrafficLevels {
    DriverTrafficLevels {
        codex: DriverTrafficLevel::from_rank(ranks[0]).expect("rank in 0..=3"),
        claude: DriverTrafficLevel::from_rank(ranks[1]).expect("rank in 0..=3"),
        grok: DriverTrafficLevel::from_rank(ranks[2]).expect("rank in 0..=3"),
        agy: DriverTrafficLevel::from_rank(ranks[3]).expect("rank in 0..=3"),
        agy_3p: DriverTrafficLevel::from_rank(ranks[4]).expect("rank in 0..=3"),
        kiro: DriverTrafficLevel::from_rank(ranks[5]).expect("rank in 0..=3"),
        bedrock: DriverTrafficLevel::from_rank(ranks[6]).expect("rank in 0..=3"),
        openrouter: DriverTrafficLevel::from_rank(ranks[7]).expect("rank in 0..=3"),
        openrouter_ergo: DriverTrafficLevel::from_rank(ranks[8]).expect("rank in 0..=3"),
    }
}

fn levels_to_split(levels: DriverTrafficLevels) -> Result<DriverTrafficSplit, DriverTrafficLevelError> {
    let weights = weight_in_bucket_order(levels);
    let total: u32 = weights.iter().sum();
    if total == 0 {
        return Err(DriverTrafficLevelError::AllOff);
    }
    let mut shares = [0u8; DRIVER_COUNT];
    let mut remainders = [0u32; DRIVER_COUNT];
    let mut assigned = 0u16;
    for i in 0..DRIVER_COUNT {
        if weights[i] == 0 {
            continue;
        }
        let prod = weights[i] * 100;
        shares[i] = (prod / total) as u8;
        remainders[i] = prod % total;
        assigned += u16::from(shares[i]);
    }
    let leftover = (100u16 - assigned) as usize;
    let mut order: Vec<usize> = (0..DRIVER_COUNT).filter(|&i| weights[i] > 0).collect();
    order.sort_by(|&a, &b| remainders[b].cmp(&remainders[a]).then(a.cmp(&b)));
    for &i in order.iter().take(leftover) {
        shares[i] = shares[i].saturating_add(1);
    }
    for i in 0..DRIVER_COUNT {
        if weights[i] > 0 && shares[i] == 0 {
            let donor = (0..DRIVER_COUNT).filter(|&j| shares[j] > 1).max_by_key(|&j| shares[j]);
            if let Some(j) = donor {
                shares[j] -= 1;
                shares[i] = 1;
            }
        }
    }
    let split = split_from_bucket_shares(shares);
    debug_assert_eq!(split.total(), 100);
    Ok(split)
}

fn closest_levels(split: DriverTrafficSplit) -> DriverTrafficLevels {
    let target = shares_in_bucket_order(split);
    let positive: Vec<usize> = (0..DRIVER_COUNT).filter(|&i| target[i] > 0).collect();
    debug_assert!(
        !positive.is_empty(),
        "a valid split always has at least one positive share"
    );
    let combinations = 3u32.pow(positive.len() as u32);
    let mut best_l1 = u16::MAX;
    let mut best_ranks = [u8::MAX; DRIVER_COUNT];
    let mut best = DriverTrafficLevels::default();
    for n in 0..combinations {
        let mut ranks = [0u8; DRIVER_COUNT];
        let mut x = n;
        for &i in &positive {
            ranks[i] = ((x % 3) + 1) as u8;
            x /= 3;
        }
        let levels = levels_from_ranks(ranks);
        let produced = levels.to_split().expect("a positive-share driver is never all-Off");
        let produced_shares = shares_in_bucket_order(produced);
        let l1: u16 = (0..DRIVER_COUNT)
            .map(|i| u16::from(target[i].abs_diff(produced_shares[i])))
            .sum();
        if (l1, ranks) < (best_l1, best_ranks) {
            best_l1 = l1;
            best_ranks = ranks;
            best = levels;
        }
    }
    debug_assert_ne!(best_l1, u16::MAX, "at least one non-all-Off tuple exists");
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn example_levels() -> DriverTrafficLevels {
        DriverTrafficLevels {
            grok: DriverTrafficLevel::ALot,
            agy: DriverTrafficLevel::Normal,
            agy_3p: DriverTrafficLevel::Normal,
            codex: DriverTrafficLevel::ALittle,
            bedrock: DriverTrafficLevel::ALittle,
            claude: DriverTrafficLevel::Off,
            kiro: DriverTrafficLevel::Off,
            openrouter: DriverTrafficLevel::Off,
            openrouter_ergo: DriverTrafficLevel::Off,
        }
    }

    #[test]
    fn approved_example_is_exactly_sixty_fifteen_fifteen_five_five() {
        let split = example_levels().to_split().unwrap();
        split.validate().unwrap();
        assert_eq!(
            split,
            DriverTrafficSplit {
                grok: 60,
                agy: 15,
                agy_3p: 15,
                codex: 5,
                bedrock: 5,
                claude: 0,
                kiro: 0,
                openrouter: 0,
                openrouter_ergo: 0,
            }
        );
    }

    #[test]
    fn every_non_all_off_combination_sums_to_one_hundred_and_never_zeroes_an_active_driver() {
        for n in 0..4u32.pow(DRIVER_COUNT as u32) {
            let mut ranks = [0u8; DRIVER_COUNT];
            let mut x = n;
            for rank in &mut ranks {
                *rank = (x % 4) as u8;
                x /= 4;
            }
            if ranks.iter().all(|&rank| rank == 0) {
                continue;
            }
            let levels = levels_from_ranks(ranks);
            let split = levels.to_split().expect("non-all-Off must convert");
            split.validate().unwrap();
            for driver in DriverTrafficSplit::DRIVERS_IN_BUCKET_ORDER {
                let level = levels.get(driver).unwrap();
                let share = split.share_for(driver).unwrap();
                if level == DriverTrafficLevel::Off {
                    assert_eq!(share, 0, "{levels:?} {driver}");
                } else {
                    assert!(share >= 1, "{levels:?} {driver} rounded to 0");
                }
            }
        }
    }

    #[test]
    fn all_off_is_refused() {
        assert_eq!(
            DriverTrafficLevels::default().to_split(),
            Err(DriverTrafficLevelError::AllOff)
        );
    }

    #[test]
    fn last_on_cannot_be_set_off() {
        let levels = DriverTrafficLevels {
            grok: DriverTrafficLevel::ALot,
            ..DriverTrafficLevels::default()
        };
        assert_eq!(levels.last_on(), Some(DRIVER_SLUG_GROK));
        assert_eq!(
            levels.apply(DRIVER_SLUG_GROK, DriverTrafficLevel::Off),
            Err(DriverTrafficLevelError::LastDriverOn {
                driver: DRIVER_SLUG_GROK.to_owned(),
            })
        );
        let two_on = levels.apply(DRIVER_SLUG_CLAUDE, DriverTrafficLevel::ALittle).unwrap();
        assert!(two_on.last_on().is_none());
        two_on.apply(DRIVER_SLUG_GROK, DriverTrafficLevel::Off).unwrap();
    }

    #[test]
    fn one_driver_change_does_not_change_other_levels() {
        let before = example_levels();
        let after = before.apply(DRIVER_SLUG_CODEX, DriverTrafficLevel::Normal).unwrap();
        assert_eq!(after.codex, DriverTrafficLevel::Normal);
        assert_eq!(after.grok, before.grok);
        assert_eq!(after.agy, before.agy);
        assert_eq!(after.agy_3p, before.agy_3p);
        assert_eq!(after.bedrock, before.bedrock);
        assert_eq!(after.claude, before.claude);
        assert_eq!(after.kiro, before.kiro);
    }

    #[test]
    fn closest_does_not_show_a_positive_share_as_off() {
        let split = DriverTrafficSplit {
            grok: 97,
            claude: 3,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        };
        let closest = DriverTrafficLevels::closest(split);
        assert_ne!(closest.grok, DriverTrafficLevel::Off);
        assert_ne!(closest.claude, DriverTrafficLevel::Off);
        assert_eq!(closest.codex, DriverTrafficLevel::Off);
        assert_eq!(closest.agy, DriverTrafficLevel::Off);
        assert_eq!(closest.agy_3p, DriverTrafficLevel::Off);
        assert_eq!(closest.kiro, DriverTrafficLevel::Off);
        assert_eq!(closest.bedrock, DriverTrafficLevel::Off);
        assert_eq!(closest.grok, DriverTrafficLevel::ALot);
        assert_eq!(closest.claude, DriverTrafficLevel::ALittle);
        assert!(closest.last_on().is_none());
        let status = DriverTrafficLevelsStatus::from_stored(split, None);
        assert!(status.custom);
        assert!(status.last_on.is_none());
        assert_eq!(status.levels, Some(closest));
    }

    #[test]
    fn closest_to_todays_custom_split_is_a_lot_normal_normal_a_little() {
        let split = DriverTrafficSplit {
            grok: 65,
            agy: 15,
            agy_3p: 15,
            codex: 5,
            claude: 0,
            kiro: 0,
            bedrock: 0,
            openrouter: 0,
            openrouter_ergo: 0,
        };
        let closest = DriverTrafficLevels::closest(split);
        assert_eq!(
            closest,
            DriverTrafficLevels {
                grok: DriverTrafficLevel::ALot,
                agy: DriverTrafficLevel::Normal,
                agy_3p: DriverTrafficLevel::Normal,
                codex: DriverTrafficLevel::ALittle,
                claude: DriverTrafficLevel::Off,
                kiro: DriverTrafficLevel::Off,
                bedrock: DriverTrafficLevel::Off,
                openrouter: DriverTrafficLevel::Off,
                openrouter_ergo: DriverTrafficLevel::Off,
            }
        );
        assert_ne!(closest.to_split().unwrap(), split);
        let status = DriverTrafficLevelsStatus::from_stored(split, None);
        assert!(status.custom);
        assert_eq!(status.levels, Some(closest));
    }

    #[test]
    fn fifty_fifty_closest_is_a_little_not_normal_or_a_lot() {
        let split = DriverTrafficSplit {
            codex: 50,
            claude: 50,
            ..DriverTrafficSplit::new(0, 0, 0, 0)
        };
        assert_eq!(
            DriverTrafficLevels::closest(split),
            DriverTrafficLevels {
                codex: DriverTrafficLevel::ALittle,
                claude: DriverTrafficLevel::ALittle,
                ..DriverTrafficLevels::default()
            }
        );
    }

    #[test]
    fn stored_levels_that_match_the_split_are_not_custom() {
        let levels = example_levels();
        let split = levels.to_split().unwrap();
        let status = DriverTrafficLevelsStatus::from_stored(split, Some(levels));
        assert!(!status.custom);
        assert_eq!(status.levels, Some(levels));
        assert!(status.last_on.is_none());
    }

    #[test]
    fn mismatched_stored_levels_are_custom() {
        let split = example_levels().to_split().unwrap();
        let stored = DriverTrafficLevels {
            grok: DriverTrafficLevel::ALittle,
            ..DriverTrafficLevels::default()
        };
        let status = DriverTrafficLevelsStatus::from_stored(split, Some(stored));
        assert!(status.custom);
        assert_eq!(status.levels, Some(DriverTrafficLevels::closest(split)));
    }

    #[test]
    fn level_serde_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&DriverTrafficLevel::ALittle).unwrap(),
            "\"a_little\""
        );
        assert_eq!(serde_json::to_string(&DriverTrafficLevel::ALot).unwrap(), "\"a_lot\"");
        let levels: DriverTrafficLevels =
            serde_json::from_str(r#"{"claude":"off","codex":"a_little","grok":"a_lot","agy":"normal","agy-3p":"normal","kiro":"off","bedrock":"a_little"}"#)
                .unwrap();
        assert_eq!(levels, example_levels());
        assert_eq!(levels.openrouter, DriverTrafficLevel::Off);
    }

    #[test]
    fn parse_level_accepts_cli_spellings() {
        assert_eq!("off".parse::<DriverTrafficLevel>().unwrap(), DriverTrafficLevel::Off);
        assert_eq!(
            "a-little".parse::<DriverTrafficLevel>().unwrap(),
            DriverTrafficLevel::ALittle
        );
        assert_eq!("a_lot".parse::<DriverTrafficLevel>().unwrap(), DriverTrafficLevel::ALot);
        assert!("medium".parse::<DriverTrafficLevel>().is_err());
    }

    #[test]
    fn unknown_driver_is_refused() {
        assert_eq!(
            example_levels().apply("gemini", DriverTrafficLevel::Normal),
            Err(DriverTrafficLevelError::UnknownDriver {
                driver: "gemini".into(),
            })
        );
    }

    #[test]
    fn default_status_omits_additive_fields() {
        let v = serde_json::to_value(DriverTrafficLevelsStatus::default()).unwrap();
        assert_eq!(v, serde_json::json!({}));
    }
}
