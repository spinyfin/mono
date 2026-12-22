//! SQLite commits the mapping before any submission. A process lock prevents
//! two writers from racing the same journal. Read-only opens skip the lock so
//! diagnostics can inspect a live consumer's journal. Unknown outcomes are
//! never evicted.
use crate::Host;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Ceiling on stored mappings. Completed rows older than
/// [`COMPLETED_RETENTION_MS`] are dropped on insert and by `archive`.
pub const MAX_MAPPINGS: u64 = 10_000;
/// Longer than the service idempotency window (7 days) so a replay still
/// finds its host until that record is gone on both sides.
pub const COMPLETED_RETENTION_MS: u64 = 8 * 24 * 60 * 60 * 1000;

pub(crate) struct Journal {
    db: Mutex<Connection>,
    _lock: Option<File>,
    writable: bool,
}

pub(crate) struct Mapping {
    pub host: Host,
    pub hash: String,
    pub refusal: Option<i32>,
}

pub(crate) fn unix_ms() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64)
}

impl Journal {
    pub fn open(directory: &Path) -> Result<Self> {
        Self::open_with_inspection(directory, false)
    }

    pub fn open_diagnostic(directory: &Path) -> Result<Self> {
        Self::open_with_inspection(directory, true)
    }

    fn open_with_inspection(directory: &Path, inspect_if_locked: bool) -> Result<Self> {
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
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) if inspect_if_locked => {
                return Self::open_read_only(&directory);
            }
            Err(error) => return Err(error).context("another capture router owns this journal"),
        }
        let db = Connection::open(directory.join("requests.sqlite"))?;
        db.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS requests (
                id TEXT PRIMARY KEY,
                hash TEXT NOT NULL,
                host TEXT NOT NULL,
                refusal INTEGER,
                completed_unix_ms INTEGER
            );",
        )?;
        Ok(Self {
            db: Mutex::new(db),
            _lock: Some(lock),
            writable: true,
        })
    }

    /// Inspect an existing journal without taking `router.lock`. Writes fail.
    pub fn open_read_only(directory: &Path) -> Result<Self> {
        let directory = std::fs::canonicalize(directory).context("capture journal directory")?;
        let db = Connection::open_with_flags(directory.join("requests.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .context("cannot open capture journal read-only")?;
        db.busy_timeout(Duration::from_millis(500))?;
        db.pragma_update(None, "query_only", true)?;
        Ok(Self {
            db: Mutex::new(db),
            _lock: None,
            writable: false,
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

    pub(crate) fn writable(&self) -> Result<()> {
        ensure!(self.writable, "capture journal is read-only");
        Ok(())
    }

    pub fn insert(&self, id: &str, hash: &str, host: &Host) -> Result<()> {
        self.writable()?;
        let db = self.db.lock().unwrap_or_else(|e| e.into_inner());
        let cutoff = unix_ms()?.saturating_sub(COMPLETED_RETENTION_MS) as i64;
        db.execute(
            "DELETE FROM requests WHERE completed_unix_ms IS NOT NULL AND completed_unix_ms <= ?",
            [cutoff],
        )?;
        let count: u64 = db.query_row("SELECT count(*) FROM requests", [], |r| r.get(0))?;
        ensure!(
            count < MAX_MAPPINGS,
            "capture journal is full of unresolved or recently completed requests; \
             run capture-client archive after jobs finish"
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
        self.writable()?;
        self.db
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .execute("DELETE FROM requests WHERE id=?", [id])?;
        Ok(())
    }

    pub fn refuse(&self, id: &str, code: tonic::Code) -> Result<()> {
        self.writable()?;
        self.db.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "UPDATE requests SET refusal=?, completed_unix_ms=? WHERE id=?",
            params![code as i32, unix_ms()? as i64, id],
        )?;
        Ok(())
    }

    pub fn completed(&self, id: &str, at_unix_ms: u64) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        self.db.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "UPDATE requests SET completed_unix_ms=? WHERE id=? AND completed_unix_ms IS NULL",
            params![at_unix_ms as i64, id],
        )?;
        Ok(())
    }

    pub fn archive(&self, older_than_unix_ms: u64) -> Result<u64> {
        self.writable()?;
        let cutoff = i64::try_from(older_than_unix_ms).unwrap_or(i64::MAX);
        let n = self.db.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "DELETE FROM requests WHERE completed_unix_ms IS NOT NULL AND completed_unix_ms <= ?",
            [cutoff],
        )?;
        Ok(n as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Host {
        Host {
            name: "h".into(),
            endpoint: "https://h.example:7443".into(),
            server_name: "h.example".into(),
            repositories: vec!["mono".into()],
        }
    }

    fn journal() -> (tempfile::TempDir, Journal) {
        let directory = tempfile::tempdir().unwrap();
        let journal = Journal::open(directory.path()).unwrap();
        (directory, journal)
    }

    #[test]
    fn archive_drops_completed_rows_and_keeps_unresolved() {
        let (_dir, journal) = journal();
        let host = host();
        journal.insert("a", "ha", &host).unwrap();
        journal.insert("b", "hb", &host).unwrap();
        journal.insert("c", "hc", &host).unwrap();
        journal.completed("a", 1).unwrap();
        journal.completed("b", 100).unwrap();
        assert_eq!(journal.archive(50).unwrap(), 1);
        assert!(journal.get("a").unwrap().is_none());
        assert!(journal.get("b").unwrap().is_some());
        assert!(journal.get("c").unwrap().is_some());
        assert_eq!(journal.archive(u64::MAX).unwrap(), 1);
        assert!(journal.get("b").unwrap().is_none());
        assert!(journal.get("c").unwrap().is_some());
    }

    #[test]
    fn insert_prunes_aged_completed_rows_so_admissions_continue() {
        let (_dir, journal) = journal();
        let host = host();
        for i in 0..MAX_MAPPINGS {
            journal.insert(&format!("{i:05}"), "h", &host).unwrap();
        }
        assert!(
            journal
                .insert("full", "h", &host)
                .unwrap_err()
                .to_string()
                .contains("archive")
        );
        journal.completed("00000", 0).unwrap();
        journal.insert("new", "h", &host).unwrap();
        assert!(journal.get("00000").unwrap().is_none());
        assert!(journal.get("new").unwrap().is_some());
    }

    #[test]
    fn refused_rows_are_completed_and_can_be_archived() {
        let (_dir, journal) = journal();
        journal.insert("r", "h", &host()).unwrap();
        journal.refuse("r", tonic::Code::InvalidArgument).unwrap();
        assert_eq!(
            journal.get("r").unwrap().unwrap().refusal,
            Some(tonic::Code::InvalidArgument as i32)
        );
        assert_eq!(journal.archive(u64::MAX).unwrap(), 1);
        assert!(journal.get("r").unwrap().is_none());
    }

    #[test]
    fn read_only_open_inspects_a_live_journal_without_taking_the_lock() {
        let (directory, journal) = journal();
        journal.insert("a", "ha", &host()).unwrap();
        let reader = Journal::open_read_only(directory.path()).unwrap();
        assert!(reader.get("a").unwrap().is_some());
        assert!(
            reader
                .insert("b", "hb", &host())
                .unwrap_err()
                .to_string()
                .contains("read-only")
        );
        reader.completed("a", 1).unwrap();
        assert_eq!(journal.archive(u64::MAX).unwrap(), 0);
        assert!(journal.get("a").unwrap().is_some());
    }
}
