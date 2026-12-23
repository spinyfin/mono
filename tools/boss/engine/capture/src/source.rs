use crate::{internal, invalid, validation::RequestIdentity};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use boss_protocol::{CaptureRefusal, CaptureSourceChunkAck, MAX_CAPTURE_CHUNK_BYTES};
use capture_protocol::{
    source::{decode_manifest, validate_entries},
    v1::{SourceManifest, source_entry::Change},
};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
    time::{Duration, Instant},
};

#[cfg(test)]
pub(crate) mod tests;

pub(crate) const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_PENDING_UPLOADS: usize = 8;
const MAX_UPLOAD_CHUNKS: usize = 4096;
pub(crate) const UPLOAD_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(crate) struct Uploads(HashMap<(String, String), PendingUpload>);

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct PendingUpload {
    request_id: String,
    chunks: BTreeMap<u64, Vec<u8>>,
    manifest_json: Option<String>,
    eof_offset: Option<u64>,
    bytes: u64,
    touched: Instant,
}

#[derive(Debug)]
pub struct AssembledOverlay {
    pub manifest: SourceManifest,
    pub bytes: Vec<u8>,
}

impl Uploads {
    fn evict(&mut self) {
        self.0.retain(|_, p| p.touched.elapsed() < UPLOAD_TTL);
    }

    pub fn chunk(
        &mut self,
        execution: &str,
        req: &boss_protocol::FrontendRequest,
    ) -> Result<CaptureSourceChunkAck, CaptureRefusal> {
        let boss_protocol::FrontendRequest::CaptureUploadSourceChunk {
            request_id,
            upload_id,
            offset,
            data_base64,
            manifest_json,
            eof,
            ..
        } = req
        else {
            unreachable!()
        };
        let request_id = crate::validation::uuid(request_id)?;
        if upload_id.is_empty() || upload_id.len() > 128 {
            return Err(invalid("upload_id is invalid"));
        }
        // Check before allocating the decoded buffer.
        if data_base64.len() > MAX_CAPTURE_CHUNK_BYTES.div_ceil(3) * 4 {
            return Err(invalid("capture source chunk exceeds byte limit"));
        }
        if manifest_json.as_ref().is_some_and(|s| s.len() > MAX_MANIFEST_BYTES) {
            return Err(invalid("capture source manifest exceeds byte limit"));
        }
        let data = STANDARD
            .decode(data_base64)
            .map_err(|_| invalid("chunk is not standard base64"))?;
        if data.len() > MAX_CAPTURE_CHUNK_BYTES {
            return Err(invalid("capture source chunk exceeds byte limit"));
        }
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|end| *end <= MAX_UPLOAD_BYTES)
            .ok_or_else(|| invalid("capture source upload exceeds byte limit"))?;
        self.evict();
        let key = (execution.to_owned(), upload_id.clone());
        if !self.0.contains_key(&key) && self.0.len() >= MAX_PENDING_UPLOADS {
            return Err(invalid("too many pending capture uploads"));
        }
        let pending = self.0.entry(key).or_insert_with(|| PendingUpload {
            request_id: request_id.clone(),
            chunks: BTreeMap::new(),
            manifest_json: None,
            eof_offset: None,
            bytes: 0,
            touched: Instant::now(),
        });
        if pending.request_id != request_id {
            return Err(invalid("upload_id is bound to a different request"));
        }
        if manifest_json
            .as_ref()
            .zip(pending.manifest_json.as_ref())
            .is_some_and(|(new, old)| new != old)
        {
            return Err(invalid("manifest replay changed content"));
        }
        if pending
            .eof_offset
            .is_some_and(|limit| end > limit || (*eof && end != limit))
        {
            return Err(invalid("chunk conflicts with the upload end offset"));
        }
        if *eof
            && pending
                .chunks
                .iter()
                .any(|(start, bytes)| *start + bytes.len() as u64 > end)
        {
            return Err(invalid("upload end precedes existing data"));
        }
        let replay = pending.chunks.get(offset);
        if replay.is_some_and(|bytes| bytes != &data) {
            return Err(invalid("chunk replay changed bytes at this offset"));
        }
        if replay.is_none() {
            if pending.chunks.len() >= MAX_UPLOAD_CHUNKS {
                return Err(invalid("too many capture source chunks"));
            }
            if pending
                .chunks
                .iter()
                .any(|(start, bytes)| *start < end && *offset < *start + bytes.len() as u64)
            {
                return Err(invalid("capture source chunks overlap"));
            }
            if pending.bytes + data.len() as u64 > MAX_UPLOAD_BYTES {
                return Err(invalid("capture source upload exceeds byte limit"));
            }
            pending.bytes += data.len() as u64;
            pending.chunks.insert(*offset, data);
        }
        if let Some(json) = manifest_json {
            pending.manifest_json = Some(json.clone());
        }
        if *eof {
            pending.eof_offset = Some(end);
        }
        pending.touched = Instant::now();
        Ok(CaptureSourceChunkAck::builder()
            .eof(pending.eof_offset.is_some())
            .offset(*offset)
            .request_id(request_id)
            .upload_id(upload_id.clone())
            .build())
    }

    #[cfg(test)]
    pub fn take(
        &mut self,
        execution: &str,
        request_id: &str,
        upload_id: &str,
    ) -> Result<AssembledOverlay, CaptureRefusal> {
        self.evict();
        let assembled = self.assemble(execution, request_id, upload_id)?;
        self.0.remove(&(execution.to_owned(), upload_id.to_owned()));
        Ok(assembled)
    }

    /// Assemble the pending overlay without consuming it. Submission removes
    /// the upload only after the router has accepted the request, so a retry
    /// after a pre-acceptance failure can still use the same upload.
    pub fn peek(
        &mut self,
        execution: &str,
        request_id: &str,
        upload_id: &str,
    ) -> Result<AssembledOverlay, CaptureRefusal> {
        self.evict();
        self.assemble(execution, request_id, upload_id)
    }

    pub fn consume(&mut self, execution: &str, request_id: &str, upload_id: &str) {
        let key = (execution.to_owned(), upload_id.to_owned());
        if self.0.get(&key).is_some_and(|pending| pending.request_id == request_id) {
            self.0.remove(&key);
        }
    }

    fn assemble(&self, execution: &str, request_id: &str, upload_id: &str) -> Result<AssembledOverlay, CaptureRefusal> {
        let key = (execution.to_owned(), upload_id.to_owned());
        let pending = self
            .0
            .get(&key)
            .ok_or_else(|| invalid("workspace overlay upload is missing"))?;
        if pending.request_id != request_id {
            return Err(invalid("upload belongs to another request"));
        }
        let eof = pending
            .eof_offset
            .ok_or_else(|| invalid("workspace overlay upload is incomplete"))?;
        let mut bytes = Vec::with_capacity(pending.bytes as usize);
        for (offset, chunk) in &pending.chunks {
            if *offset != bytes.len() as u64 {
                return Err(invalid("workspace overlay upload has a gap"));
            }
            bytes.extend_from_slice(chunk);
        }
        if bytes.len() as u64 != eof {
            return Err(invalid("workspace overlay upload has a gap"));
        }
        let manifest = decode_manifest(
            pending
                .manifest_json
                .as_deref()
                .ok_or_else(|| invalid("workspace overlay manifest is required"))?,
        )
        .map_err(|e| {
            tracing::debug!(error = %e, "invalid capture overlay");
            invalid("invalid workspace overlay manifest")
        })?;
        Ok(AssembledOverlay { manifest, bytes })
    }
}

/// Owns the spool directory for the lifetime of the router's upload, including
/// cancellation and every error path. Bytes never use worker-supplied paths.
pub struct FrozenUpload {
    pub upload: capture_client::Upload,
    _directory: tempfile::TempDir,
}

pub(crate) fn build_upload(
    identity: &RequestIdentity,
    overlay: AssembledOverlay,
) -> Result<FrozenUpload, CaptureRefusal> {
    validate_entries(&overlay.manifest.entries).map_err(|_| invalid("invalid overlay paths"))?;
    let base = overlay
        .manifest
        .base
        .as_ref()
        .ok_or_else(|| invalid("overlay base is required"))?;
    if base.repository != identity.repository
        || base.commit_sha != identity.commit_sha
        || !base.upload_handle.is_empty()
        || identity.tree_digest.as_deref() != Some(&overlay.manifest.content_digest)
        || capture_protocol::source::content_digest(base, &overlay.manifest.entries) != overlay.manifest.content_digest
    {
        return Err(invalid("workspace overlay differs from the pinned source"));
    }
    let dir = tempfile::Builder::new()
        .prefix("boss-capture-upload-")
        .tempdir()
        .map_err(internal)?;
    let mut files = BTreeMap::new();
    let mut offset = 0usize;
    for (index, entry) in overlay.manifest.entries.iter().enumerate() {
        if let Some(Change::File(expected)) = &entry.change {
            let end = offset
                .checked_add(usize::try_from(expected.size).map_err(|_| invalid("overlay file too large"))?)
                .ok_or_else(|| invalid("overlay size overflow"))?;
            let bytes = overlay
                .bytes
                .get(offset..end)
                .ok_or_else(|| invalid("overlay file bytes are missing"))?;
            if capture_protocol::sha256_hex(bytes) != expected.sha256 {
                return Err(invalid("overlay file digest differs"));
            }
            let path = dir.path().join(index.to_string());
            std::fs::write(&path, bytes).map_err(internal)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(
                    &path,
                    std::fs::Permissions::from_mode(if expected.executable { 0o700 } else { 0o600 }),
                )
                .map_err(internal)?;
            }
            files.insert(entry.path.clone(), path);
            offset = end;
        }
    }
    if offset != overlay.bytes.len() {
        return Err(invalid("overlay has trailing bytes"));
    }
    Ok(FrozenUpload {
        upload: capture_client::Upload {
            manifest: overlay.manifest,
            files,
        },
        _directory: dir,
    })
}

fn git_tree_type(mode: &str) -> u8 {
    match mode {
        "000000" => b'-',
        "100644" | "100755" => b'F',
        "120000" => b'L',
        "160000" => b'G',
        _ => b'?',
    }
}

/// Freeze once, compare the complete changed-path set and read bytes/modes from
/// that immutable revision rather than racing the working directory.
pub(crate) fn verify_workspace(workspace: &Path, upload: &capture_client::Upload) -> anyhow::Result<()> {
    use anyhow::ensure;
    let run = |args: &[&str]| -> anyhow::Result<Vec<u8>> {
        let program = std::env::var_os("BOSS_JJ_BIN")
            .map(|p| {
                let path = Path::new(&p);
                if path.is_relative() {
                    std::env::current_dir().unwrap_or_default().join(path).into_os_string()
                } else {
                    p
                }
            })
            .unwrap_or_else(|| "jj".into());
        let mut command = std::process::Command::new(program);
        command
            .current_dir(workspace)
            .args(["--no-pager", "--color=never"])
            .args(args);
        let result = boss_command_runner::output_blocking_timeout(&mut command, Duration::from_secs(60))?;
        ensure!(
            result.status.success(),
            "workspace snapshot command failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        Ok(result.stdout)
    };
    let frozen = String::from_utf8(run(&["log", "-r", "@", "--no-graph", "-T", "commit_id"])?)?;
    ensure!(
        frozen.len() == 40 && frozen.bytes().all(|c| c.is_ascii_hexdigit()),
        "workspace snapshot must name one commit"
    );
    let base = upload.manifest.base.as_ref().expect("validated base");
    let git_dir = boss_conflict_diagnosis::resolve_git_dir(workspace)?;
    let mut command = std::process::Command::new("git");
    command
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["diff-tree", "-r", "-z", "--no-renames", &base.commit_sha, &frozen]);
    let diff = boss_command_runner::output_blocking_timeout(&mut command, Duration::from_secs(60))?;
    ensure!(
        diff.status.success(),
        "workspace snapshot diff failed: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    let diff = String::from_utf8(diff.stdout)?;
    let mut fields = diff.split('\0');
    let mut changed: BTreeMap<String, [u8; 2]> = BTreeMap::new();
    while let Some(header) = fields.next() {
        if header.is_empty() {
            continue;
        }
        let path = fields
            .next()
            .ok_or_else(|| anyhow::anyhow!("malformed workspace diff"))?;
        let mut columns = header.split(' ');
        let old_mode = columns
            .next()
            .and_then(|mode| mode.strip_prefix(':'))
            .ok_or_else(|| anyhow::anyhow!("malformed workspace diff header"))?;
        let new_mode = columns
            .next()
            .ok_or_else(|| anyhow::anyhow!("malformed workspace diff header"))?;
        ensure!(
            columns.next().is_some() && columns.next().is_some() && columns.next().is_some(),
            "malformed workspace diff header"
        );
        changed.insert(path.to_owned(), [git_tree_type(old_mode), git_tree_type(new_mode)]);
    }
    ensure!(
        changed.len() == upload.manifest.entries.len(),
        "manifest does not include every workspace change"
    );
    let listed = run(&[
        "--ignore-working-copy",
        "file",
        "list",
        "-r",
        &frozen,
        "-T",
        "path ++ \"\\0\" ++ file_type ++ \"\\0\" ++ executable ++ \"\\0\"",
    ])?;
    let fields = String::from_utf8(listed)?;
    let fields: Vec<_> = fields.split_terminator('\0').collect();
    let (entries, remainder) = fields.as_chunks::<3>();
    ensure!(remainder.is_empty(), "malformed workspace tree metadata");
    let metadata: BTreeMap<_, _> = entries.iter().map(|p| (p[0], (p[1], p[2]))).collect();
    ensure!(
        metadata.values().all(|(kind, _)| matches!(*kind, "file" | "symlink")),
        "workspace contains conflicts or unsupported entries"
    );
    for entry in &upload.manifest.entries {
        let types = changed
            .get(&entry.path)
            .ok_or_else(|| anyhow::anyhow!("manifest path is not a workspace change"))?;
        ensure!(
            !types.contains(&b'C') && !types.contains(&b'G'),
            "conflicts and submodules cannot be captured"
        );
        match entry.change.as_ref().expect("validated entry") {
            Change::Deleted(true) => ensure!(
                types[1] == b'-' && !metadata.contains_key(entry.path.as_str()),
                "deletion differs from workspace"
            ),
            Change::File(expected) => {
                ensure!(
                    metadata.get(entry.path.as_str())
                        == Some(&("file", if expected.executable { "true" } else { "false" })),
                    "file mode or type differs from workspace"
                );
                let fileset = format!("root:{}", serde_json::to_string(&entry.path)?);
                let bytes = run(&["--ignore-working-copy", "file", "show", "-r", &frozen, "--", &fileset])?;
                ensure!(
                    bytes.len() as u64 == expected.size && capture_protocol::sha256_hex(&bytes) == expected.sha256,
                    "file content differs from workspace"
                );
            }
            Change::SymlinkTarget(target) => {
                ensure!(
                    metadata.get(entry.path.as_str()).is_some_and(|m| m.0 == "symlink"),
                    "symlink type differs from workspace"
                );
                // `jj file show` deliberately skips symlinks. A patch from the
                // empty tree contains the immutable target, including whether
                // its last line ends in a newline; it never dereferences it.
                let fileset = format!("root:{}", serde_json::to_string(&entry.path)?);
                let patch = String::from_utf8(run(&[
                    "--ignore-working-copy",
                    "diff",
                    "--from",
                    "root()",
                    "--to",
                    &frozen,
                    "--git",
                    "--",
                    &fileset,
                ])?)?;
                let mut in_hunk = false;
                let mut actual = String::new();
                for line in patch.split_inclusive('\n') {
                    if line.starts_with("@@ ") {
                        in_hunk = true;
                        continue;
                    }
                    if !in_hunk {
                        continue;
                    }
                    if let Some(added) = line.strip_prefix('+') {
                        actual.push_str(added);
                    } else if line.starts_with("\\ No newline at end of file") {
                        actual.pop();
                    } else {
                        anyhow::bail!("unsupported symlink patch");
                    }
                }
                ensure!(actual == *target, "symlink target differs from workspace");
            }
            _ => anyhow::bail!("unsupported workspace entry"),
        }
    }
    Ok(())
}
