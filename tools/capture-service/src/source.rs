//! Uploaded workspace overlays. Content is stored by manifest position under a
//! client-owned handle and verified before that handle is acknowledged.
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use capture_protocol::sha256_hex;
use capture_protocol::source::{content_digest, validate_entries};
use capture_protocol::v1::source_entry::Change;
use capture_protocol::v1::{SourceFileChunk, SourceHandle, SourceManifest};
use capture_runner::overlay::{MANIFEST_FILE, blob_name, file_sha256, read_manifest};
use capture_runner::ownership::{durable_write, now_ms};
use prost::Message;
use serde::{Deserialize, Serialize};
use tonic::Status;

use crate::refusal::Refusal;

use crate::spool::disk_usage;

const OWNER_FILE: &str = "owner.json";

#[derive(Serialize, Deserialize)]
struct Owner {
    client: String,
    expires_unix_ms: u64,
}

pub fn internal(error: impl std::fmt::Display) -> Refusal {
    tracing::error!(%error, "capture service storage failure");
    Status::internal("capture service storage failure").into()
}

fn invalid(message: impl Into<String>) -> Refusal {
    Status::invalid_argument(message.into()).into()
}

/// Lowercase hexadecimal of exactly `length` characters.
pub fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Shared, atomically updated reservation count for in-flight uploads and
/// admitted jobs so concurrent admissions cannot overshoot `spool_bytes`.
#[derive(Clone, Default)]
pub struct SpoolBudget {
    reserved: Arc<Mutex<u64>>,
}

impl SpoolBudget {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserved_bytes(&self) -> u64 {
        *self.reserved.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Atomically check `used() + reserved + bytes <= ceiling` and reserve
    /// `bytes` if it fits.
    pub fn try_reserve(&self, bytes: u64, used: impl FnOnce() -> u64, ceiling: u64) -> Option<SpoolReservation> {
        let mut reserved = self.reserved.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if used().saturating_add(*reserved).saturating_add(bytes) > ceiling {
            return None;
        }
        *reserved = reserved.saturating_add(bytes);
        Some(SpoolReservation {
            budget: self.clone(),
            bytes,
        })
    }

    /// Record a reservation for an already-admitted job recovered on startup.
    pub fn record(&self, bytes: u64) -> SpoolReservation {
        let mut reserved = self.reserved.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *reserved = reserved.saturating_add(bytes);
        SpoolReservation {
            budget: self.clone(),
            bytes,
        }
    }
}

/// Outstanding spool reservation released automatically when dropped.
pub struct SpoolReservation {
    budget: SpoolBudget,
    bytes: u64,
}

impl SpoolReservation {
    /// Convert `written` reserved bytes into on-disk usage now counted by
    /// `used_bytes()`.
    pub fn consume(&mut self, written: u64) {
        let delta = written.min(self.bytes);
        if delta == 0 {
            return;
        }
        let mut reserved = self
            .budget
            .reserved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *reserved = reserved.saturating_sub(delta);
        self.bytes -= delta;
    }
}

impl Drop for SpoolReservation {
    fn drop(&mut self) {
        if self.bytes == 0 {
            return;
        }
        let mut reserved = self
            .budget
            .reserved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *reserved = reserved.saturating_sub(self.bytes);
        self.bytes = 0;
    }
}

#[derive(Clone)]
pub struct UploadStore {
    pub directory: PathBuf,
    pub upload_bytes: u64,
    pub retention_ms: u64,
    /// Ceiling on everything the service holds on disk.
    pub spool_bytes: u64,
    pub service_root: PathBuf,
    pub budget: SpoolBudget,
    /// Serializes handle publication, renewal and expiry across store clones.
    pub publication: Arc<Mutex<()>>,
}

impl UploadStore {
    pub fn used_bytes(&self) -> u64 {
        disk_usage(&self.directory)
            .saturating_add(disk_usage(&self.service_root.join("jobs")))
            .saturating_add(disk_usage(&self.service_root.join("requests")))
            .saturating_add(disk_usage(&self.service_root.join("staging")))
    }

    pub fn reserve(&self, bytes: u64) -> Option<SpoolReservation> {
        self.budget.try_reserve(bytes, || self.used_bytes(), self.spool_bytes)
    }

    pub fn record_reservation(&self, bytes: u64) -> SpoolReservation {
        self.budget.record(bytes)
    }

    pub fn begin(&self, client: &str, upload_id: &str, manifest: SourceManifest) -> Result<Upload, Refusal> {
        if upload_id.is_empty() || upload_id.len() > 128 {
            return Err(invalid("upload_id must be 1..128 bytes"));
        }
        validate_entries(&manifest.entries).map_err(|e| invalid(e.to_string()))?;
        let base = manifest.base.as_ref().ok_or_else(|| invalid("manifest needs a base"))?;
        if base.repository.is_empty() || !is_hex(&base.commit_sha, 40) {
            return Err(invalid("base needs a repository and a full commit SHA"));
        }
        if content_digest(base, &manifest.entries) != manifest.content_digest {
            return Err(invalid("content digest does not match the manifest"));
        }
        let mut declared = 0u64;
        let mut files = Vec::new();
        let mut empty = Vec::new();
        for (index, entry) in manifest.entries.iter().enumerate() {
            if let Some(Change::File(file)) = &entry.change {
                declared = declared.saturating_add(file.size);
                if file.size == 0 {
                    empty.push(index);
                } else {
                    files.push(index);
                }
            }
        }
        if declared > self.upload_bytes {
            return Err(Status::resource_exhausted("upload exceeds the byte limit").into());
        }
        let reservation = self
            .reserve(declared)
            .ok_or_else(|| Status::resource_exhausted("capture spool is full"))?;
        let partial = self
            .directory
            .join(format!(".partial-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&partial).map_err(internal)?;
        let upload = Upload {
            store: self.clone(),
            partial,
            upload_id: upload_id.into(),
            client: client.into(),
            manifest,
            files,
            next: 0,
            written: 0,
            reservation,
        };
        for index in empty {
            File::create(upload.partial.join(blob_name(index))).map_err(internal)?;
        }
        Ok(upload)
    }

    /// The directory and manifest behind a handle this client uploaded.
    pub fn lookup(&self, client: &str, handle: &str) -> Result<(PathBuf, SourceManifest), Refusal> {
        let unknown = || Refusal::from(Status::not_found("unknown upload handle"));
        if !is_hex(handle, 64) {
            return Err(unknown());
        }
        let directory = self.directory.join(handle);
        let owner = owner(&directory).ok_or_else(unknown)?;
        if owner.client != client {
            return Err(unknown());
        }
        if owner.expires_unix_ms <= now_ms() {
            return Err(Status::failed_precondition("upload expired").into());
        }
        let manifest = read_manifest(&directory).map_err(internal)?;
        Ok((directory, manifest))
    }

    /// Drop expired handles.
    pub fn expire(&self) -> anyhow::Result<()> {
        let _guard = self.publication.lock().unwrap_or_else(|p| p.into_inner());
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if owner(&path).is_some_and(|o| o.expires_unix_ms <= now_ms()) {
                fs::remove_dir_all(path)?;
            }
        }
        Ok(())
    }
}

fn owner(directory: &Path) -> Option<Owner> {
    serde_json::from_slice(&fs::read(directory.join(OWNER_FILE)).ok()?).ok()
}

/// Link an upload's manifest and content into a job's source directory, so the
/// job keeps them however long the handle lasts.
pub fn materialize(upload: &Path, destination: &Path) -> anyhow::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(upload)? {
        let entry = entry?;
        if entry.file_name() != OWNER_FILE {
            fs::hard_link(entry.path(), destination.join(entry.file_name()))?;
        }
    }
    File::open(destination)?.sync_all()?;
    Ok(())
}

/// An upload in progress. Dropping it discards what was received.
pub struct Upload {
    store: UploadStore,
    partial: PathBuf,
    upload_id: String,
    client: String,
    manifest: SourceManifest,
    /// Entries with content, in the order their chunks must arrive.
    files: Vec<usize>,
    next: usize,
    written: u64,
    reservation: SpoolReservation,
}

impl Upload {
    pub fn chunk(&mut self, upload_id: &str, chunk: SourceFileChunk) -> Result<(), Refusal> {
        if upload_id != self.upload_id {
            return Err(invalid("upload_id changed mid-stream"));
        }
        let Some(&index) = self.files.get(self.next) else {
            return Err(invalid("more content than the manifest declares"));
        };
        let entry = &self.manifest.entries[index];
        let Some(Change::File(file)) = &entry.change else {
            return Err(internal("upload order names a non-file"));
        };
        if chunk.path != entry.path || chunk.offset != self.written || chunk.data.is_empty() {
            return Err(invalid(format!(
                "expected {} at offset {}, got {} at {}",
                entry.path, self.written, chunk.path, chunk.offset
            )));
        }
        let written = self.written + chunk.data.len() as u64;
        if written > file.size {
            return Err(invalid(format!("{}: more content than declared", entry.path)));
        }
        let size = file.size;
        File::options()
            .create(true)
            .append(true)
            .open(self.partial.join(blob_name(index)))
            .and_then(|mut blob| blob.write_all(&chunk.data))
            .map_err(internal)?;
        self.reservation.consume(chunk.data.len() as u64);
        self.written = written;
        if written == size {
            self.next += 1;
            self.written = 0;
        }
        Ok(())
    }

    /// Verify every file, then publish the handle. Uploading the same content
    /// again yields the same handle, so a lost reply is safe to retry.
    pub fn finish(self) -> Result<SourceHandle, Refusal> {
        if self.next != self.files.len() {
            return Err(invalid("upload ended before all declared content arrived"));
        }
        for (index, entry) in self.manifest.entries.iter().enumerate() {
            let Some(Change::File(file)) = &entry.change else {
                continue;
            };
            let found = file_sha256(&self.partial.join(blob_name(index))).map_err(internal)?;
            if found != (file.size, file.sha256.clone()) {
                return Err(invalid(format!("{}: content does not match its digest", entry.path)));
            }
        }
        let digest = self.manifest.content_digest.clone();
        let handle = sha256_hex(format!("{}\0{digest}", self.client).as_bytes());
        let _guard = self.store.publication.lock().unwrap_or_else(|p| p.into_inner());
        let expires_unix_ms = now_ms().saturating_add(self.store.retention_ms);
        let owner = serde_json::to_vec(&Owner {
            client: self.client.clone(),
            expires_unix_ms,
        })
        .map_err(internal)?;
        let target = self.store.directory.join(&handle);
        if target.exists() {
            durable_write(&target.join(OWNER_FILE), &owner).map_err(internal)?;
        } else {
            durable_write(&self.partial.join(MANIFEST_FILE), &self.manifest.encode_to_vec()).map_err(internal)?;
            durable_write(&self.partial.join(OWNER_FILE), &owner).map_err(internal)?;
            fs::rename(&self.partial, &target).map_err(internal)?;
            File::open(&self.store.directory)
                .and_then(|d| d.sync_all())
                .map_err(internal)?;
        }
        Ok(SourceHandle {
            handle,
            verified_digest: digest,
            expires_unix_ms,
        })
    }
}

impl Drop for Upload {
    fn drop(&mut self) {
        // Already renamed away on success.
        let _ = fs::remove_dir_all(&self.partial);
    }
}
