//! Writes capture results into a confined directory inside the workspace.
//!
//! Each file arrives under a unique `.<random>.partial` name and takes its real
//! name only once its size, digest and (for images) dimensions match what was
//! reported, so a file under its real name is never cut short in transfer.
//! Publishing never replaces a file with different content.

use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use boss_protocol::{CaptureArtifact, FrontendEvent, FrontendRequest, MAX_CAPTURE_CHUNK_BYTES};
use serde_json::Value;
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{CaptureError, EXIT_CAPTURE, EXIT_INCOMPLETE, EXIT_INVALID, fail};

pub const DEFAULT_DIR: &str = ".boss-captures";
pub const MANIFEST: &str = "manifest.json";
const IGNORE_FILE: &str = ".gitignore";
const IGNORE_CONTENT: &str = "# Written by `boss capture`: everything in this directory is ignored.\n*\n";
const PARTIAL_SUFFIX: &str = ".partial";

/// Transport seam for downloading result chunks from the engine.
pub trait ResultChunkClient {
    fn send_request(
        &mut self,
        request: &FrontendRequest,
    ) -> impl std::future::Future<Output = anyhow::Result<FrontendEvent>> + Send;
}

/// A file that has been verified and given its real name.
pub struct Published {
    pub path: PathBuf,
    pub sha256: String,
    pub size: u64,
    pub dimensions: Option<(u32, u32)>,
}

/// Resolve and check an output directory. Creates nothing. `request_ids` names
/// the requests whose earlier results may already be there.
pub fn output_dir(
    workspace: &Path,
    cwd: &Path,
    requested: Option<&Path>,
    default_name: &str,
    request_ids: &[&str],
) -> Result<PathBuf, CaptureError> {
    let requested = match requested {
        Some(path) => cwd.join(path),
        None => workspace.join(DEFAULT_DIR).join(default_name),
    };
    let dir = confine(workspace, &requested)?;
    check_reusable(&dir, request_ids)?;
    Ok(dir)
}

/// The canonical form of `path`, which must be strictly inside `workspace` and
/// outside version-control metadata, however symlinks spell it.
fn confine(workspace: &Path, path: &Path) -> Result<PathBuf, CaptureError> {
    let refuse = |why: &str| fail(EXIT_INVALID, format!("output directory {} {why}", path.display()));
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(refuse("must not contain `..`"));
    }
    let mut existing = path;
    while fs::symlink_metadata(existing).is_err() {
        existing = existing.parent().ok_or_else(|| refuse("has no existing parent"))?;
    }
    let remainder = path.strip_prefix(existing).map_err(CaptureError::internal)?;
    let mut resolved = fs::canonicalize(existing).map_err(|_| refuse("goes through a dangling symlink"))?;
    if !remainder.as_os_str().is_empty() {
        resolved.push(remainder);
    }
    let inside = resolved
        .strip_prefix(workspace)
        .map_err(|_| refuse("is outside the workspace"))?;
    if inside.as_os_str().is_empty() {
        return Err(refuse("must not be the workspace root"));
    }
    if inside.components().any(|part| {
        let part = part.as_os_str();
        part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".jj")
    }) {
        return Err(refuse("is inside version-control metadata"));
    }
    Ok(resolved)
}

/// An existing directory is usable when it is empty, or when `boss capture`
/// wrote it for one of `request_ids`. Anything else might not be ours to touch.
fn check_reusable(dir: &Path, request_ids: &[&str]) -> Result<(), CaptureError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(fail(
                EXIT_INVALID,
                format!("cannot use output directory {}: {error}", dir.display()),
            ));
        }
    };
    let names: Vec<_> = entries
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<_>>()
        .map_err(CaptureError::internal)?;
    if names.is_empty() {
        return Ok(());
    }
    let marked = fs::read_to_string(dir.join(IGNORE_FILE)).is_ok_and(|content| content == IGNORE_CONTENT);
    let ours = marked
        && match read_manifest(dir) {
            // A local retry reuses the directory of an earlier local attempt
            // for the same unavailable request.
            Some(manifest) => [&manifest["request_id"], &manifest["requested"]["after_unavailable"]]
                .into_iter()
                .any(|id| id.as_str().is_some_and(|id| request_ids.contains(&id))),
            None => names.iter().all(|name| name == IGNORE_FILE),
        };
    if ours {
        return Ok(());
    }
    Err(fail(
        EXIT_INVALID,
        format!(
            "output directory {} already holds other files; choose an empty or new directory",
            dir.display()
        ),
    ))
}

/// Create (or adopt) the directory: owner-only and ignored by version control.
pub fn prepare(workspace: &Path, dir: &Path, request_ids: &[&str]) -> Result<(), CaptureError> {
    let io_error = |error: io::Error| {
        fail(
            EXIT_INCOMPLETE,
            format!("cannot create output directory {}: {error}", dir.display()),
        )
    };
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(io_error)?;
    // Re-check what now exists: a component may have become a symlink.
    if confine(workspace, dir)? != dir {
        return Err(fail(EXIT_INVALID, "output directory moved while it was being created"));
    }
    check_reusable(dir, request_ids)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(io_error)?;
    }
    replace(dir, IGNORE_FILE, IGNORE_CONTENT.as_bytes()).map_err(io_error)
}

/// A new owner-only file in `dir` that no other transfer can share. Dropping it
/// removes it, and nothing else.
fn temporary(dir: &Path) -> io::Result<NamedTempFile> {
    tempfile::Builder::new()
        .prefix(".")
        .suffix(PARTIAL_SUFFIX)
        .tempfile_in(dir)
}

/// Atomically write one of the files this command owns outright.
fn replace(dir: &Path, name: &str, content: &[u8]) -> io::Result<()> {
    let mut file = temporary(dir)?;
    file.write_all(content)?;
    file.persist(dir.join(name)).map_err(|error| error.error)?;
    Ok(())
}

/// The id of an earlier local attempt at `after_unavailable` recorded in `dir`.
pub fn previous_attempt(dir: &Path, after_unavailable: &str) -> Option<String> {
    let manifest = read_manifest(dir)?;
    if manifest["requested"]["after_unavailable"].as_str() != Some(after_unavailable) {
        return None;
    }
    // The id becomes part of a path, so it must be one this command wrote.
    let id = Uuid::parse_str(manifest["request_id"].as_str()?).ok()?;
    Some(id.to_string())
}

/// Move an earlier attempt's files among `names` into `previous-<id>/`, so the
/// retry can publish its own without overwriting or losing them.
pub fn set_aside(dir: &Path, id: &str, names: &[String]) -> Result<(), CaptureError> {
    let aside = dir.join(format!("previous-{id}"));
    for name in names {
        let from = dir.join(name);
        if !fs::symlink_metadata(&from).is_ok_and(|meta| meta.is_file()) {
            continue;
        }
        fs::create_dir_all(&aside)
            .and_then(|()| fs::rename(&from, aside.join(name)))
            .map_err(|error| {
                fail(
                    EXIT_INCOMPLETE,
                    format!("cannot move {} from an earlier attempt: {error}", from.display()),
                )
            })?;
    }
    Ok(())
}

pub fn read_manifest(dir: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(dir.join(MANIFEST)).ok()?).ok()
}

pub fn write_manifest(dir: &Path, manifest: &Value) -> Result<(), CaptureError> {
    let content = serde_json::to_vec_pretty(manifest).map_err(CaptureError::internal)?;
    replace(dir, MANIFEST, &content).map_err(|error| fail(EXIT_INCOMPLETE, format!("cannot write {MANIFEST}: {error}")))
}

/// Format the `boss capture wait` recovery command, including `--out-dir` when
/// a custom output directory was used.
pub fn wait_command(request_id: &str, custom_out_dir: Option<&Path>) -> String {
    match custom_out_dir {
        Some(path) => format!("boss capture wait {request_id} --out-dir {}", path.display()),
        None => format!("boss capture wait {request_id}"),
    }
}

/// One file being received.
pub struct Partial {
    file: NamedTempFile,
    target: PathBuf,
}

impl Partial {
    /// `name` must be a plain file name that is not one of this command's own.
    pub fn begin(dir: &Path, name: &str) -> Result<Self, CaptureError> {
        let plain = !name.is_empty()
            && !name.starts_with('.')
            && !name.contains(['/', '\\', ':', '\0'])
            && !name.eq_ignore_ascii_case(MANIFEST)
            && !name.ends_with(PARTIAL_SUFFIX);
        if !plain {
            return Err(fail(EXIT_INCOMPLETE, format!("unsafe artifact name `{name}`")));
        }
        let target = dir.join(name);
        let file = temporary(dir)
            .map_err(|error| fail(EXIT_INCOMPLETE, format!("cannot create {}: {error}", target.display())))?;
        Ok(Self { file, target })
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<(), CaptureError> {
        self.file.write_all(bytes).map_err(|error| {
            fail(
                EXIT_INCOMPLETE,
                format!("cannot write {}: {error}", self.file.path().display()),
            )
        })
    }

    /// Verify what reached disk against `expected`, then give it its name.
    pub fn publish(self, expected: &CaptureArtifact) -> Result<Published, CaptureError> {
        let (partial, target) = (self.file.path(), &self.target);
        let io_error = |error: io::Error| fail(EXIT_INCOMPLETE, format!("cannot save {}: {error}", target.display()));
        self.file.as_file().sync_all().map_err(io_error)?;
        let bytes = fs::read(partial).map_err(io_error)?;
        let reject = |code: u8, why: &str| fail(code, format!("{}: {why}", expected.name));
        if bytes.len() as u64 != expected.size || capture_protocol::sha256_hex(&bytes) != expected.sha256 {
            return Err(reject(
                EXIT_INCOMPLETE,
                "downloaded content does not match its size and digest",
            ));
        }
        let dimensions = if expected.name.ends_with(".png") || expected.media_type.as_deref() == Some("image/png") {
            let Some((width, height)) = capture_protocol::png_dimensions(&bytes) else {
                return Err(reject(EXIT_CAPTURE, "not a PNG image"));
            };
            if expected.width.is_some_and(|w| w != width) || expected.height.is_some_and(|h| h != height) {
                return Err(reject(EXIT_CAPTURE, "image dimensions differ from the reported ones"));
            }
            Some((width, height))
        } else {
            None
        };
        // A hard link fails rather than replacing whatever already has the name.
        match fs::hard_link(partial, target) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let same = fs::symlink_metadata(target).is_ok_and(|meta| meta.is_file())
                    && fs::read(target).is_ok_and(|existing| existing == bytes);
                if !same {
                    return Err(reject(
                        EXIT_INCOMPLETE,
                        "a different file already has this name; it was not overwritten",
                    ));
                }
            }
            Err(error) => return Err(io_error(error)),
        }
        Ok(Published {
            path: target.clone(),
            sha256: expected.sha256.clone(),
            size: expected.size,
            dimensions,
        })
    }
}

/// Download one listed artifact through the engine, saving it as `save_as`.
pub async fn fetch<C: ResultChunkClient>(
    client: &mut C,
    run_id: &str,
    request_id: &str,
    artifact: &CaptureArtifact,
    dir: &Path,
    save_as: &str,
    custom_out_dir: Option<&Path>,
) -> Result<Published, CaptureError> {
    let broken = |why: String| {
        fail(
            EXIT_INCOMPLETE,
            format!(
                "transfer of {} failed: {why}. Retry with `{}`",
                artifact.name,
                wait_command(request_id, custom_out_dir)
            ),
        )
    };
    let mut partial = Partial::begin(dir, save_as)?;
    let mut offset = 0u64;
    loop {
        let response = client
            .send_request(&FrontendRequest::DownloadCaptureResultChunk {
                run_id: run_id.to_owned(),
                request_id: request_id.to_owned(),
                artifact: artifact.name.clone(),
                offset,
                max_bytes: MAX_CAPTURE_CHUNK_BYTES as u64,
            })
            .await
            .map_err(|error| broken(format!("{error:#}")))?;
        let chunk = match response {
            FrontendEvent::CaptureResultChunk { chunk } => chunk,
            FrontendEvent::CaptureRefused { refusal } => return Err(broken(refusal.message)),
            other => return Err(broken(format!("unexpected engine response: {other:?}"))),
        };
        if chunk.offset != offset || chunk.size != artifact.size || chunk.sha256 != artifact.sha256 {
            return Err(broken("the artifact changed during the transfer".to_owned()));
        }
        let data = STANDARD
            .decode(&chunk.data_base64)
            .map_err(|_| broken("chunk is not base64".to_owned()))?;
        offset += data.len() as u64;
        if offset > artifact.size || (data.is_empty() && !chunk.eof) {
            return Err(broken("the engine sent a malformed chunk".to_owned()));
        }
        partial.write(&data)?;
        if chunk.eof {
            break;
        }
    }
    partial.publish(artifact)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG signature and IHDR, which is all the dimension check reads.
    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes
    }

    fn artifact(name: &str, content: &[u8]) -> CaptureArtifact {
        CaptureArtifact::builder()
            .complete(true)
            .name(name)
            .sha256(capture_protocol::sha256_hex(content))
            .size(content.len() as u64)
            .build()
    }

    fn receive(dir: &Path, expected: &CaptureArtifact, content: &[u8]) -> Result<Published, CaptureError> {
        let mut partial = Partial::begin(dir, &expected.name)?;
        partial.write(content)?;
        partial.publish(expected)
    }

    #[test]
    fn wait_command_includes_custom_out_dir() {
        assert_eq!(wait_command("abc", None), "boss capture wait abc");
        assert_eq!(
            wait_command("abc", Some(Path::new("custom/shots"))),
            "boss capture wait abc --out-dir custom/shots"
        );
    }

    #[test]
    fn an_interrupted_download_never_takes_the_final_name_and_is_replaced_on_retry() {
        let temp = tempfile::tempdir().unwrap();
        let content = png(4, 3);
        let expected = artifact("a.png", &content);
        let mut partial = Partial::begin(temp.path(), "a.png").unwrap();
        partial.write(&content[..10]).unwrap();
        drop(partial);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
        // A killed process leaves its partial file behind.
        let stale = temp.path().join("a.png.partial");
        fs::write(&stale, "half").unwrap();

        let published = receive(temp.path(), &expected, &content).unwrap();
        assert_eq!(published.dimensions, Some((4, 3)));
        assert_eq!(fs::read(published.path).unwrap(), content);
        // It may not be ours, so it is left alone.
        assert_eq!(fs::read_to_string(stale).unwrap(), "half");
    }

    #[test]
    fn truncated_corrupt_and_mis_sized_content_is_discarded() {
        let temp = tempfile::tempdir().unwrap();
        let content = png(4, 3);
        let expected = artifact("a.png", &content);
        assert!(receive(temp.path(), &expected, &content[..content.len() - 1]).is_err());
        assert!(receive(temp.path(), &expected, &png(5, 3)).is_err());
        let wider = CaptureArtifact {
            width: Some(9),
            ..expected.clone()
        };
        assert!(receive(temp.path(), &wider, &content).is_err());
        assert!(receive(temp.path(), &artifact("b.png", b"text"), b"text").is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }

    #[test]
    fn overlapping_transfers_of_one_name_do_not_clobber_each_other() {
        let temp = tempfile::tempdir().unwrap();
        let content = png(4, 3);
        let expected = artifact("a.png", &content);
        let mut first = Partial::begin(temp.path(), "a.png").unwrap();
        let mut second = Partial::begin(temp.path(), "a.png").unwrap();
        first.write(&content[..10]).unwrap();
        second.write(&content[..5]).unwrap();
        first.write(&content[10..]).unwrap();
        first.publish(&expected).unwrap();
        second.write(&content[5..]).unwrap();
        second.publish(&expected).unwrap();
        assert_eq!(fs::read(temp.path().join("a.png")).unwrap(), content);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_local_retry_reuses_the_directory_and_keeps_the_earlier_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let workspace = fs::canonicalize(temp.path()).unwrap();
        let dir = workspace.join("out");
        let (unavailable, earlier) = (Uuid::new_v4().to_string(), Uuid::new_v4().to_string());
        prepare(&workspace, &dir, &[&earlier, &unavailable]).unwrap();
        let manifest = serde_json::json!({
            "request_id": earlier,
            "requested": {"after_unavailable": unavailable},
        });
        write_manifest(&dir, &manifest).unwrap();
        fs::write(dir.join("runner.log"), "first").unwrap();

        let retry = Uuid::new_v4().to_string();
        check_reusable(&dir, &[&retry, &unavailable]).unwrap();
        assert!(check_reusable(&dir, &[&retry]).is_err());
        let previous = previous_attempt(&dir, &unavailable).unwrap();
        set_aside(&dir, &previous, &["runner.log".to_owned(), "default.png".to_owned()]).unwrap();
        assert!(!dir.join("runner.log").exists());
        let kept = dir.join(format!("previous-{earlier}")).join("runner.log");
        assert_eq!(fs::read_to_string(kept).unwrap(), "first");
    }

    #[test]
    fn publishing_never_overwrites_a_different_file() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("a.png"), "mine").unwrap();
        let content = png(1, 1);
        assert!(receive(temp.path(), &artifact("a.png", &content), &content).is_err());
        assert_eq!(fs::read_to_string(temp.path().join("a.png")).unwrap(), "mine");
    }

    #[test]
    fn artifact_names_cannot_leave_the_directory_or_replace_our_files() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["", "../x", "a/b", ".gitignore", "Manifest.json", "x.partial"] {
            assert!(Partial::begin(temp.path(), name).is_err(), "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn output_directory_is_confined_owner_only_and_not_shared() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let workspace = root.join("ws");
        fs::create_dir_all(workspace.join("used")).unwrap();
        fs::create_dir_all(workspace.join(".jj")).unwrap();
        fs::write(workspace.join("used/notes"), "mine").unwrap();
        symlink(&root, workspace.join("escape")).unwrap();
        symlink(workspace.join("nowhere/else"), workspace.join("dangling")).unwrap();
        let resolve = |path: &str| output_dir(&workspace, &workspace, Some(Path::new(path)), "id", &["id"]);
        for bad in ["../out", "/tmp", ".", "escape/out", "dangling/out", ".jj/out", "used"] {
            assert!(resolve(bad).is_err(), "{bad}");
        }

        let dir = resolve("shots/one").unwrap();
        assert!(!dir.exists(), "resolving creates nothing");
        prepare(&workspace, &dir, &["id"]).unwrap();
        assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        write_manifest(&dir, &serde_json::json!({"request_id": "id"})).unwrap();
        resolve("shots/one").unwrap();
        assert!(output_dir(&workspace, &workspace, Some(&dir), "other", &["other"]).is_err());
    }
}
