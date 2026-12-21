//! Transactional projection of the runtime skipped-review kill switch.
use crate::*;

pub(crate) const ENABLED_SQL: &str =
    "COALESCE((SELECT value != 'false' FROM metadata WHERE key = 'review_skip_settlement'), 1)";

pub(crate) fn enabled(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(&format!("SELECT {ENABLED_SQL}"), [], |row| row.get(0))?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime flag at boot and whenever its override changes.
    pub fn set_review_skip_settlement(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES ('review_skip_settlement', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            [if enabled { "true" } else { "false" }],
        )?;
        Ok(())
    }
}

/// Evidence explaining why automatic review did not run.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReviewSkipReason {
    ShaUnchanged,
    EmptyDiff,
    TrivialDiff,
    PureRebase,
    CycleCap,
}

impl ReviewSkipReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ShaUnchanged => "sha_unchanged",
            Self::EmptyDiff => "empty_diff",
            Self::TrivialDiff => "trivial_diff",
            Self::PureRebase => "pure_rebase",
            Self::CycleCap => "cycle_cap",
        }
    }

    pub fn gate_outcome(self) -> &'static str {
        match self {
            Self::ShaUnchanged | Self::EmptyDiff | Self::TrivialDiff | Self::PureRebase => {
                REVIEW_GATE_OUTCOME_SKIPPED_NOOP
            }
            Self::CycleCap => REVIEW_GATE_OUTCOME_SKIPPED_CYCLE_CAP,
        }
    }
}

impl std::str::FromStr for ReviewSkipReason {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        match value {
            "sha_unchanged" => Ok(Self::ShaUnchanged),
            "empty_diff" => Ok(Self::EmptyDiff),
            "trivial_diff" => Ok(Self::TrivialDiff),
            "pure_rebase" => Ok(Self::PureRebase),
            "cycle_cap" => Ok(Self::CycleCap),
            _ => anyhow::bail!("unknown review skip reason: {value}"),
        }
    }
}

pub(crate) fn migrate_verdict_skip_reason(conn: &Connection) -> Result<()> {
    if !crate::schema_init::table_has_column(conn, "pr_review_verdicts", "skip_reason")? {
        conn.execute_batch("ALTER TABLE pr_review_verdicts ADD COLUMN skip_reason TEXT")?;
    }
    conn.execute_batch(
        "UPDATE pr_review_verdicts SET skip_reason = (
            SELECT value FROM metadata WHERE key = 'review_fix_skip:' || work_item_id || ':' || head_sha
         ) WHERE skip_reason IS NULL AND gate_outcome IN ('skipped_noop', 'skipped_noop_clean', 'skipped_cycle_cap');
         DELETE FROM metadata WHERE key GLOB 'review_fix_skip:*';",
    )?;
    Ok(())
}

pub(crate) fn reason_at_head(conn: &Connection, root: &str, head: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT skip_reason FROM pr_review_verdicts
         WHERE work_item_id = ?1 AND head_sha = ?2 AND skip_reason IS NOT NULL
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
            params![root, head],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}
