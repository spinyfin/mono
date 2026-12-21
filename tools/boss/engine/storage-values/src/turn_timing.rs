//! Per-run turn-boundary timing value types shared by transcript capture and
//! work-database persistence.

use anyhow::{Result, bail};

/// Provider whose transcript produced a turn-timing record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnTimingProvider {
    Claude,
    Codex,
}

impl TurnTimingProvider {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            other => bail!("unknown turn timing provider {other:?}"),
        }
    }
}

/// How a turn's `duration_ms` was obtained from the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnDurationSource {
    /// Provider-emitted native duration (`system/turn_duration.durationMs` or
    /// Codex `task_complete`/`turn_aborted` `duration_ms`).
    Native,
    /// Derived from genuine provider-emitted start and end timestamps when no
    /// native duration record was emitted (e.g. Claude print mode or interrupt).
    BoundaryFallback,
    /// No valid duration observed (open or untimed turn).
    None,
}

impl TurnDurationSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::BoundaryFallback => "boundary_fallback",
            Self::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "native" => Ok(Self::Native),
            "boundary_fallback" => Ok(Self::BoundaryFallback),
            "none" => Ok(Self::None),
            other => bail!("unknown turn duration source {other:?}"),
        }
    }
}

/// Completeness state of one captured turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TurnTimingStatus {
    /// Turn started without a closing boundary (truncated / crashed / in flight).
    Open,
    /// Turn closed with a valid non-negative duration.
    ClosedMeasured,
    /// Turn closed without a native duration and without valid start/end timestamps.
    ClosedUntimed,
}

impl TurnTimingStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::ClosedMeasured => "closed_measured",
            Self::ClosedUntimed => "closed_untimed",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "open" => Ok(Self::Open),
            "closed_measured" => Ok(Self::ClosedMeasured),
            "closed_untimed" => Ok(Self::ClosedUntimed),
            other => bail!("unknown turn timing status {other:?}"),
        }
    }
}

/// One turn captured from a driver transcript for persistence in `run_turn_timings`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunTurnTimingRecord {
    /// Empty string for the parent transcript; stable relative scope for a
    /// subagent transcript so distinct transcripts never collide on turn id.
    #[builder(default)]
    pub transcript_scope: String,
    pub turn_id: String,
    pub provider: TurnTimingProvider,
    pub parent_turn_id: Option<String>,
    #[builder(default)]
    pub is_nested: bool,
    pub status: TurnTimingStatus,
    pub duration_ms: Option<i64>,
    pub duration_source: TurnDurationSource,
    /// Genuine provider-emitted start timestamp (Unix epoch ms); never invented.
    pub start_wall_unix_ms: Option<i64>,
    /// Genuine provider-emitted end timestamp (Unix epoch ms); never invented.
    pub end_wall_unix_ms: Option<i64>,
}

impl RunTurnTimingRecord {
    pub fn validate(&self) -> Result<()> {
        if self.turn_id.trim().is_empty() {
            bail!("turn timing record requires a non-empty turn_id");
        }
        if let Some(duration) = self.duration_ms
            && duration < 0
        {
            bail!("turn timing duration_ms must be non-negative, got {duration}");
        }
        match self.status {
            TurnTimingStatus::ClosedMeasured => {
                if self.duration_ms.is_none() {
                    bail!("closed_measured turn {} must carry duration_ms", self.turn_id);
                }
                if self.duration_source == TurnDurationSource::None {
                    bail!(
                        "closed_measured turn {} must name native or boundary_fallback duration_source",
                        self.turn_id
                    );
                }
            }
            TurnTimingStatus::Open | TurnTimingStatus::ClosedUntimed => {
                if self.duration_ms.is_some() {
                    bail!(
                        "{} turn {} must not carry duration_ms",
                        self.status.as_str(),
                        self.turn_id
                    );
                }
            }
        }
        Ok(())
    }
}
