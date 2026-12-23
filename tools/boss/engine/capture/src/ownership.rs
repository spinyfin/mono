use crate::{
    CaptureCaller,
    validation::{RequestIdentity, unix_ms},
};
use boss_protocol::CaptureJobState;
use rusqlite::{Connection, OptionalExtension, params};
use std::{path::Path, sync::Mutex};

#[derive(Clone, Debug, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct OwnedJob {
    pub request_id: String,
    pub execution_id: String,
    pub work_item_id: String,
    pub workspace: String,
    pub identity: Option<RequestIdentity>,
    pub absolute_unix_ms: u64,
    pub outcome: CaptureJobState,
    pub fallback_eligible: bool,
    pub recorded_at_ms: u64,
}

pub(crate) struct OwnershipStore(Mutex<Connection>);

impl OwnershipStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS capture_jobs (
                request_id TEXT PRIMARY KEY, execution_id TEXT NOT NULL, work_item_id TEXT NOT NULL,
                workspace TEXT NOT NULL, identity_json TEXT NOT NULL DEFAULT '',
                absolute_unix_ms INTEGER NOT NULL DEFAULT 0, outcome TEXT NOT NULL,
                fallback_eligible INTEGER NOT NULL DEFAULT 0,
                recorded_at_ms INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        Ok(Self(Mutex::new(conn)))
    }

    pub fn get(&self, id: &str) -> anyhow::Result<Option<OwnedJob>> {
        let conn = self.0.lock().expect("capture ownership lock");
        let row = conn.query_row("SELECT request_id, execution_id, work_item_id, workspace, identity_json, absolute_unix_ms, outcome, fallback_eligible, recorded_at_ms FROM capture_jobs WHERE request_id = ?1", [id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, u64>(5)?, r.get::<_, String>(6)?, r.get::<_, bool>(7)?, r.get::<_, u64>(8)?))
        }).optional()?;
        row.map(
            |(
                request_id,
                execution_id,
                work_item_id,
                workspace,
                json,
                absolute_unix_ms,
                outcome,
                fallback_eligible,
                recorded_at_ms,
            )| {
                Ok(OwnedJob {
                    request_id,
                    execution_id,
                    work_item_id,
                    workspace,
                    identity: if json.is_empty() {
                        None
                    } else {
                        Some(serde_json::from_str(&json)?)
                    },
                    absolute_unix_ms,
                    outcome: serde_json::from_value(serde_json::Value::String(outcome))
                        .unwrap_or(CaptureJobState::OutcomeUnknown),
                    fallback_eligible,
                    recorded_at_ms,
                })
            },
        )
        .transpose()
    }

    /// Atomic reservation wins before any remote side effect. A duplicate
    /// caller reads and compares the winning identity instead of submitting.
    pub fn reserve(
        &self,
        id: &str,
        caller: &CaptureCaller,
        identity: &RequestIdentity,
        absolute: u64,
    ) -> anyhow::Result<bool> {
        let conn = self.0.lock().expect("capture ownership lock");
        let json = serde_json::to_string(identity)?;
        Ok(conn.execute("INSERT OR IGNORE INTO capture_jobs (request_id, execution_id, work_item_id, workspace, identity_json, absolute_unix_ms, outcome, fallback_eligible, recorded_at_ms)
            VALUES (?1,?2,?3,?4,?5,?6,'outcome_unknown',0,?7)",
            params![id, caller.execution_id, caller.work_item_id, caller.workspace.to_string_lossy(), json, absolute, unix_ms()])? == 1)
    }

    pub fn update(&self, id: &str, state: CaptureJobState, eligible: bool) -> anyhow::Result<()> {
        let state = serde_json::to_value(state)?
            .as_str()
            .expect("state is a string")
            .to_owned();
        self.0.lock().expect("capture ownership lock").execute(
            "UPDATE capture_jobs SET outcome=?2, fallback_eligible=?3, recorded_at_ms=?4 WHERE request_id=?1",
            params![id, state, eligible, unix_ms()],
        )?;
        Ok(())
    }

    pub fn remove(&self, id: &str) -> anyhow::Result<()> {
        self.0
            .lock()
            .expect("capture ownership lock")
            .execute("DELETE FROM capture_jobs WHERE request_id=?1", [id])?;
        Ok(())
    }
}
