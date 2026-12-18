//! SQLite commits the mapping before any submission. A process lock prevents
//! two routers from racing the same journal. Unknown outcomes are never evicted.
use crate::Host;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Mutex;

pub(crate) struct Journal {
    db: Mutex<Connection>,
    _lock: File,
}

pub(crate) struct Mapping {
    pub host: Host,
    pub hash: String,
    pub refusal: Option<i32>,
}

impl Journal {
    pub fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        let directory = std::fs::canonicalize(directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))?;
            if let Some(parent) = directory.parent() {
                File::open(parent)?.sync_all()?;
            }
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(directory.join("router.lock"))?;
        lock.try_lock().context("another capture router owns this journal")?;
        let db = Connection::open(directory.join("requests.sqlite"))?;
        db.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS requests (id TEXT PRIMARY KEY, hash TEXT NOT NULL, host TEXT NOT NULL, refusal INTEGER);",
        )?;
        Ok(Self {
            db: Mutex::new(db),
            _lock: lock,
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<Mapping>> {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let row: Option<(String, String, Option<i32>)> = db
            .query_row("SELECT hash,host,refusal FROM requests WHERE id=?", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        row.map(|(hash, host, refusal)| {
            Ok(Mapping {
                hash,
                host: serde_json::from_str(&host)?,
                refusal,
            })
        })
        .transpose()
    }

    pub fn insert(&self, id: &str, hash: &str, host: &Host) -> Result<()> {
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let count: u64 = db.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?;
        ensure!(
            count < 10_000,
            "capture journal is full; archive completed requests before admitting more"
        );
        let mut destination = host.clone();
        destination.repositories.clear();
        db.execute(
            "INSERT INTO requests (id,hash,host) VALUES (?,?,?)",
            params![id, hash, serde_json::to_string(&destination)?],
        )?;
        Ok(())
    }

    /// Only a definitive rejection of this submission permits routing elsewhere.
    pub fn rejected(&self, id: &str) -> Result<()> {
        self.db
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execute("DELETE FROM requests WHERE id=?", [id])?;
        Ok(())
    }

    pub fn refuse(&self, id: &str, code: tonic::Code) -> Result<()> {
        self.db
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execute("UPDATE requests SET refusal=? WHERE id=?", params![code as i32, id])?;
        Ok(())
    }
}
