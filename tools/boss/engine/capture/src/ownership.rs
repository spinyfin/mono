use crate::{
    CaptureCaller,
    validation::{RequestIdentity, unix_ms},
};
use boss_protocol::CaptureJobState;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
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

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS capture_jobs (
    request_id TEXT PRIMARY KEY, execution_id TEXT NOT NULL, work_item_id TEXT NOT NULL,
    workspace TEXT NOT NULL, identity_json TEXT NOT NULL DEFAULT '',
    absolute_unix_ms INTEGER NOT NULL DEFAULT 0, outcome TEXT NOT NULL,
    fallback_eligible INTEGER NOT NULL DEFAULT 0,
    recorded_at_ms INTEGER NOT NULL DEFAULT 0
);";

const COLUMNS: &str = "request_id, execution_id, work_item_id, workspace, identity_json, absolute_unix_ms, outcome, fallback_eligible, recorded_at_ms";

/// Databases created by earlier engines carry extra `NOT NULL` columns that
/// `reserve` no longer writes, so rebuild them with only the live columns.
fn drop_retired_columns(conn: &Connection) -> rusqlite::Result<()> {
    let retired: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('capture_jobs') WHERE name = 'repository')",
        [],
        |r| r.get(0),
    )?;
    if retired {
        conn.execute_batch("ALTER TABLE capture_jobs RENAME TO capture_jobs_retired;")?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(&format!(
            "INSERT INTO capture_jobs ({COLUMNS}) SELECT {COLUMNS} FROM capture_jobs_retired;
            DROP TABLE capture_jobs_retired;"
        ))?;
    }
    Ok(())
}

impl OwnershipStore {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let mut conn = Connection::open(path)?;
        conn.execute_batch("PRAGMA synchronous=FULL;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SCHEMA)?;
        drop_retired_columns(&tx)?;
        tx.commit()?;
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
        Ok(conn.execute("INSERT INTO capture_jobs (request_id, execution_id, work_item_id, workspace, identity_json, absolute_unix_ms, outcome, fallback_eligible, recorded_at_ms)
            VALUES (?1,?2,?3,?4,?5,?6,'outcome_unknown',0,?7)
            ON CONFLICT(request_id) DO NOTHING",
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_migrates_a_database_with_retired_columns() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("ownership.sqlite");
        // The table as engines that shipped the retired columns created it.
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE capture_jobs (
                request_id TEXT PRIMARY KEY, execution_id TEXT NOT NULL, work_item_id TEXT NOT NULL,
                workspace TEXT NOT NULL, repository TEXT NOT NULL, commit_sha TEXT NOT NULL,
                source_kind TEXT NOT NULL, tree_digest TEXT, plan_sha256 TEXT NOT NULL,
                output_dir TEXT NOT NULL, outcome TEXT NOT NULL, fallback_eligible INTEGER NOT NULL DEFAULT 0,
                content_hash TEXT NOT NULL
            );
            ALTER TABLE capture_jobs ADD COLUMN identity_json TEXT NOT NULL DEFAULT '';
            ALTER TABLE capture_jobs ADD COLUMN absolute_unix_ms INTEGER NOT NULL DEFAULT 0;
            ALTER TABLE capture_jobs ADD COLUMN recorded_at_ms INTEGER NOT NULL DEFAULT 0;
            INSERT INTO capture_jobs VALUES ('old', 'exec', 'work', '/ws', 'mono', 'abc', 'remote', NULL,
                'plan', '/out', 'succeeded', 1, 'hash', '', 42, 7);",
        )
        .unwrap();
        drop(conn);

        let store = OwnershipStore::open(&path).unwrap();
        let old = store.get("old").unwrap().unwrap();
        assert_eq!(
            (
                old.execution_id.as_str(),
                old.work_item_id.as_str(),
                old.workspace.as_str()
            ),
            ("exec", "work", "/ws")
        );
        assert!(old.identity.is_none());
        assert_eq!(old.outcome, CaptureJobState::Succeeded);
        assert!(old.fallback_eligible);
        assert_eq!((old.absolute_unix_ms, old.recorded_at_ms), (42, 7));

        let caller = CaptureCaller {
            execution_id: "exec".into(),
            work_item_id: "work".into(),
            workspace: "/ws".into(),
            product_slug: "mono".into(),
        };
        let identity = RequestIdentity {
            repository: "mono".into(),
            commit_sha: "abc".into(),
            source: boss_protocol::CaptureSourceKind::Remote,
            tree_digest: None,
            plan_json: Vec::new(),
            required_render_profile: String::new(),
            timeouts: crate::validation::ResolvedTimeouts::resolve(1_000, None, None).unwrap(),
            output_dir: "/out".into(),
        };
        assert!(store.reserve("new", &caller, &identity, 1).unwrap());
        assert!(!store.reserve("new", &caller, &identity, 1).unwrap());
        assert!(store.get("new").unwrap().is_some());
        drop(store);
        assert!(OwnershipStore::open(&path).unwrap().get("old").unwrap().is_some());
    }
}
