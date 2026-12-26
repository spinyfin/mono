//! Rate-limited record of why the sweep calls a silent worker healthy.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use crate::semantic_progress::{SemanticProgressCheckpoint, SemanticToolCondition};

const REPEAT_SECS: i64 = 30 * 60;

static LAST_LOGGED: LazyLock<Mutex<HashMap<String, i64>>> = LazyLock::new(Default::default);

pub(super) fn note(
    execution_id: &str,
    checkpoint: Option<&SemanticProgressCheckpoint>,
    now_epoch_secs: i64,
    silent_after_secs: i64,
) {
    let Some(checkpoint) = checkpoint else {
        return;
    };
    let Some(progress_at) = boss_engine_utils::iso8601::parse_iso8601_to_epoch(&checkpoint.progress_at) else {
        return;
    };
    let age_secs = now_epoch_secs.saturating_sub(progress_at);
    if age_secs < silent_after_secs {
        return;
    }
    {
        let mut logged = LAST_LOGGED.lock().unwrap_or_else(|error| error.into_inner());
        logged.retain(|_, at| now_epoch_secs.saturating_sub(*at) < REPEAT_SECS);
        if logged.contains_key(execution_id) {
            return;
        }
        logged.insert(execution_id.to_owned(), now_epoch_secs);
    }
    let reason = match checkpoint.tool_condition {
        SemanticToolCondition::InFlight => "a tool call is in flight",
        SemanticToolCondition::Yielded => "a tool call is in the background",
        SemanticToolCondition::Idle | SemanticToolCondition::Unknown => "within the driver's staleness threshold",
    };
    tracing::info!(
        execution_id,
        reason,
        tool_state = checkpoint.tool_condition.as_str(),
        age_secs,
        "stale-worker sweep: silent worker treated as healthy"
    );
}
