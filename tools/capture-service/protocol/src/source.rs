//! Rules for workspace overlays, shared by the service that accepts an upload
//! and the runner that applies it. Validation is lexical; the runner must also
//! resolve the applied tree beneath the workspace it owns.
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::v1::{PinnedSource, SourceEntry, source_entry::Change};

pub const MAX_SOURCE_ENTRIES: usize = 10_000;
const MAX_LINK_BYTES: usize = 1024;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("invalid source overlay: {0}")]
pub struct SourceError(pub String);

/// JSON spelling used by worker-to-engine uploads. File bytes follow regular
/// entries in this manifest's order; links and deletions consume no bytes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestJson {
    base: BaseJson,
    entries: Vec<EntryJson>,
    content_digest: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BaseJson {
    repository: String,
    commit_sha: String,
}

#[derive(Serialize, Deserialize)]
struct EntryJson {
    path: String,
    #[serde(flatten)]
    change: ChangeJson,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChangeJson {
    File(FileJson),
    SymlinkTarget(String),
    Deleted(bool),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileJson {
    size: u64,
    sha256: String,
    executable: bool,
}

pub fn decode_manifest(json: &str) -> Result<crate::v1::SourceManifest, SourceError> {
    let json: ManifestJson = serde_json::from_str(json).map_err(|e| SourceError(e.to_string()))?;
    let manifest = crate::v1::SourceManifest {
        base: Some(PinnedSource {
            repository: json.base.repository,
            commit_sha: json.base.commit_sha,
            ..Default::default()
        }),
        entries: json
            .entries
            .into_iter()
            .map(|e| crate::v1::SourceEntry {
                path: e.path,
                change: Some(match e.change {
                    ChangeJson::File(f) => Change::File(crate::v1::RegularFile {
                        size: f.size,
                        sha256: f.sha256,
                        executable: f.executable,
                    }),
                    ChangeJson::SymlinkTarget(t) => Change::SymlinkTarget(t),
                    ChangeJson::Deleted(d) => Change::Deleted(d),
                }),
            })
            .collect(),
        content_digest: json.content_digest,
    };
    validate_entries(&manifest.entries)?;
    if content_digest(manifest.base.as_ref().expect("decoded base"), &manifest.entries) != manifest.content_digest {
        return Err(SourceError("manifest digest differs from its content".into()));
    }
    Ok(manifest)
}

pub fn encode_manifest(manifest: &crate::v1::SourceManifest) -> Result<String, SourceError> {
    validate_entries(&manifest.entries)?;
    let base = manifest
        .base
        .as_ref()
        .ok_or_else(|| SourceError("manifest base is missing".into()))?;
    let json = ManifestJson {
        base: BaseJson {
            repository: base.repository.clone(),
            commit_sha: base.commit_sha.clone(),
        },
        entries: manifest
            .entries
            .iter()
            .map(|e| EntryJson {
                path: e.path.clone(),
                change: match e.change.as_ref().expect("validated change") {
                    Change::File(f) => ChangeJson::File(FileJson {
                        size: f.size,
                        sha256: f.sha256.clone(),
                        executable: f.executable,
                    }),
                    Change::SymlinkTarget(t) => ChangeJson::SymlinkTarget(t.clone()),
                    Change::Deleted(d) => ChangeJson::Deleted(*d),
                },
            })
            .collect(),
        content_digest: manifest.content_digest.clone(),
    };
    serde_json::to_string(&json).map_err(|e| SourceError(e.to_string()))
}

fn require(ok: bool, message: impl FnOnce() -> String) -> Result<(), SourceError> {
    if ok { Ok(()) } else { Err(SourceError(message())) }
}

/// Version-control metadata, compared case-insensitively because capture hosts
/// use case-insensitive filesystems.
fn reserved(component: &str) -> bool {
    [".git", ".jj", ".gitmodules"]
        .iter()
        .any(|name| component.eq_ignore_ascii_case(name))
}

/// Where a relative symlink at `path` points, relative to the workspace root.
/// `None` when the target is absolute, malformed, or leaves the workspace.
/// `..` may only lead the target: after a name it would be resolved through
/// whatever that name links to, which lexical rules cannot predict.
pub fn link_destination(path: &str, target: &str) -> Option<String> {
    if target.is_empty() || target.len() > MAX_LINK_BYTES || target.starts_with('/') || target.contains(['\0', '\\']) {
        return None;
    }
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    let mut named = false;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if named {
                    return None;
                }
                parts.pop()?;
            }
            part if reserved(part) => return None,
            part => {
                named = true;
                parts.push(part);
            }
        }
    }
    Some(parts.join("/"))
}

/// The longest file name the capture hosts' filesystems accept.
const MAX_NAME_BYTES: usize = 255;

pub fn validate_entries(entries: &[SourceEntry]) -> Result<(), SourceError> {
    require(!entries.is_empty() && entries.len() <= MAX_SOURCE_ENTRIES, || {
        format!("expected 1..{MAX_SOURCE_ENTRIES} entries")
    })?;
    let mut folded = BTreeSet::new();
    let mut present = BTreeMap::new();
    for entry in entries {
        let path = &entry.path;
        require(crate::plan::relative_path(path), || format!("unsafe path {path:?}"))?;
        require(path.split('/').all(|part| part.len() <= MAX_NAME_BYTES), || {
            format!("path component exceeds {MAX_NAME_BYTES} bytes: {path}")
        })?;
        require(!path.split('/').any(reserved), || {
            format!("version-control or submodule metadata is unsupported: {path}")
        })?;
        require(folded.insert(path.to_lowercase()), || format!("duplicate path: {path}"))?;
        match &entry.change {
            Some(Change::File(file)) => {
                require(
                    file.sha256.len() == 64 && file.sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                    || format!("malformed digest: {path}"),
                )?;
                present.insert(path.to_lowercase(), path);
            }
            Some(Change::SymlinkTarget(target)) => {
                require(link_destination(path, target).is_some(), || {
                    format!("symlink escapes the workspace: {path}")
                })?;
                present.insert(path.to_lowercase(), path);
            }
            Some(Change::Deleted(true)) => {}
            _ => return Err(SourceError(format!("unsupported entry: {path}"))),
        }
    }
    // A deletion may share a prefix with new content (a file replaced by a
    // directory, or the reverse); two present entries may not.
    for (key, path) in &present {
        for (index, _) in key.match_indices('/') {
            require(!present.contains_key(&key[..index]), || {
                format!("path is nested below another entry: {path}")
            })?;
        }
    }
    Ok(())
}

/// Order-independent digest of the base pin and every change.
pub fn content_digest(base: &PinnedSource, entries: &[SourceEntry]) -> String {
    fn field(hash: &mut Sha256, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let mut hash = Sha256::new();
    field(&mut hash, b"capture-source/1");
    field(&mut hash, base.repository.as_bytes());
    field(&mut hash, base.commit_sha.as_bytes());
    let mut ordered: Vec<_> = entries.iter().collect();
    ordered.sort_by(|a, b| a.path.cmp(&b.path));
    for entry in ordered {
        field(&mut hash, entry.path.as_bytes());
        match &entry.change {
            Some(Change::File(file)) => {
                field(&mut hash, b"file");
                field(&mut hash, &file.size.to_le_bytes());
                field(&mut hash, file.sha256.as_bytes());
                field(&mut hash, &[u8::from(file.executable)]);
            }
            Some(Change::SymlinkTarget(target)) => {
                field(&mut hash, b"symlink");
                field(&mut hash, target.as_bytes());
            }
            Some(Change::Deleted(_)) => field(&mut hash, b"deleted"),
            None => field(&mut hash, b"unsupported"),
        }
    }
    crate::hex(&hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::RegularFile;

    fn entry(path: &str, change: Change) -> SourceEntry {
        SourceEntry {
            path: path.into(),
            change: Some(change),
        }
    }

    fn file(path: &str) -> SourceEntry {
        entry(
            path,
            Change::File(RegularFile {
                size: 0,
                sha256: "a".repeat(64),
                executable: false,
            }),
        )
    }

    fn link(path: &str, target: &str) -> SourceEntry {
        entry(path, Change::SymlinkTarget(target.into()))
    }

    #[test]
    fn rejects_traversal_metadata_escapes_and_unsupported_entries() {
        for bad in [
            file("../x"),
            file("/x"),
            file("a//b"),
            file(&format!("d/{}", "n".repeat(256))),
            file(".git/config"),
            file("vendor/.GIT/HEAD"),
            file(".gitmodules"),
            link("a", "../x"),
            link("a", "d/../x"),
            link("d/a", "../../x"),
            link("a", "/etc/passwd"),
            link("a", ".jj/repo"),
            entry("a", Change::Deleted(false)),
            SourceEntry {
                path: "a".into(),
                change: None,
            },
        ] {
            assert!(validate_entries(std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        assert!(validate_entries(&[file("a"), file("a/b")]).is_err());
        assert!(validate_entries(&[file("a"), file("A")]).is_err());
    }

    #[test]
    fn accepts_relative_links_and_file_directory_replacement() {
        validate_entries(&[link("d/a", "../x"), file("x")]).unwrap();
        validate_entries(&[entry("a", Change::Deleted(true)), file("a/b")]).unwrap();
        validate_entries(&[file("a"), entry("a/b", Change::Deleted(true))]).unwrap();
    }

    #[test]
    fn digest_ignores_order_and_tracks_content() {
        let base = PinnedSource::default();
        let (a, b) = (file("a"), file("b"));
        let first = content_digest(&base, &[a.clone(), b.clone()]);
        assert_eq!(first, content_digest(&base, &[b, a.clone()]));
        assert_ne!(first, content_digest(&base, &[a]));
    }
}
