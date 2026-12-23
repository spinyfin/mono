use super::*;
use crate::tests::{ID, identity};
use boss_protocol::FrontendRequest;
use capture_protocol::{
    source::{content_digest, encode_manifest},
    v1::{PinnedSource, RegularFile, SourceEntry},
};
use std::path::PathBuf;

pub(crate) fn jj(workspace: &Path, args: &[&str]) -> Vec<u8> {
    let binary = PathBuf::from(std::env::var_os("BOSS_JJ_BIN").unwrap());
    let binary = std::env::current_dir().unwrap().join(binary);
    let result = std::process::Command::new(binary)
        .current_dir(workspace)
        .args([
            "--no-pager",
            "--color=never",
            "--config",
            "user.name='Capture Test'",
            "--config",
            "user.email='capture@example.test'",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    result.stdout
}

pub(crate) fn workspace(root: &Path) -> (PathBuf, RequestIdentity, AssembledOverlay) {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    jj(&workspace, &["git", "init"]);
    std::fs::write(workspace.join("deleted.txt"), b"base").unwrap();
    jj(&workspace, &["commit", "-m", "Base source"]);
    let base = String::from_utf8(jj(&workspace, &["log", "-r", "@-", "--no-graph", "-T", "commit_id"])).unwrap();
    std::fs::remove_file(workspace.join("deleted.txt")).unwrap();
    let bytes = b"#!/bin/sh\necho capture\n".to_vec();
    std::fs::write(workspace.join("run.sh"), &bytes).unwrap();
    std::fs::set_permissions(workspace.join("run.sh"), std::fs::Permissions::from_mode(0o700)).unwrap();
    symlink("run.sh", workspace.join("link")).unwrap();
    let entries = vec![
        SourceEntry {
            path: "run.sh".into(),
            change: Some(Change::File(RegularFile {
                size: bytes.len() as u64,
                sha256: capture_protocol::sha256_hex(&bytes),
                executable: true,
            })),
        },
        SourceEntry {
            path: "link".into(),
            change: Some(Change::SymlinkTarget("run.sh".into())),
        },
        SourceEntry {
            path: "deleted.txt".into(),
            change: Some(Change::Deleted(true)),
        },
    ];
    let base = PinnedSource {
        repository: "spinyfin/mono".into(),
        commit_sha: base,
        ..Default::default()
    };
    let digest = content_digest(&base, &entries);
    let mut identity = identity(&workspace);
    identity.commit_sha = base.commit_sha.clone();
    identity.source = boss_protocol::CaptureSourceKind::Workspace;
    identity.tree_digest = Some(digest.clone());
    (
        workspace,
        identity,
        AssembledOverlay {
            manifest: SourceManifest {
                base: Some(base),
                entries,
                content_digest: digest,
            },
            bytes,
        },
    )
}

fn chunk(upload_id: &str, offset: u64, bytes: &[u8], eof: bool, manifest_json: Option<String>) -> FrontendRequest {
    FrontendRequest::CaptureUploadSourceChunk {
        run_id: "owner".into(),
        request_id: ID.into(),
        upload_id: upload_id.into(),
        offset,
        data_base64: STANDARD.encode(bytes),
        eof,
        manifest_json,
    }
}

#[test]
fn eof_can_arrive_first_and_every_replay_is_still_checked() {
    let root = tempfile::tempdir().unwrap();
    let (_, _, overlay) = workspace(root.path());
    let manifest = encode_manifest(&overlay.manifest).unwrap();
    let mut uploads = Uploads::default();
    let split = 8;
    let last = chunk("one", split as u64, &overlay.bytes[split..], true, Some(manifest));
    uploads.chunk("owner", &last).unwrap();
    assert!(
        uploads.take("owner", ID, "one").is_err(),
        "incomplete upload must remain repairable"
    );
    uploads
        .chunk("owner", &chunk("one", 0, &overlay.bytes[..split], false, None))
        .unwrap();
    uploads.chunk("owner", &last).unwrap();
    assert!(
        uploads
            .chunk("owner", &chunk("one", split as u64, b"changed", true, None))
            .is_err()
    );
    let assembled = uploads.take("owner", ID, "one").unwrap();
    assert_eq!(assembled.bytes, overlay.bytes);
    assert_eq!(assembled.manifest, overlay.manifest);
}

#[test]
fn upload_limits_reject_encoded_size_manifest_count_bytes_and_stale_entries() {
    let mut uploads = Uploads::default();
    let mut encoded = chunk("large", 0, b"", false, None);
    if let FrontendRequest::CaptureUploadSourceChunk { data_base64, .. } = &mut encoded {
        *data_base64 = "A".repeat(MAX_CAPTURE_CHUNK_BYTES.div_ceil(3) * 4 + 1);
    }
    assert!(uploads.chunk("owner", &encoded).is_err());
    assert!(
        uploads
            .chunk("owner", &chunk("large", MAX_UPLOAD_BYTES, b"x", false, None))
            .is_err()
    );
    assert!(
        uploads
            .chunk(
                "owner",
                &chunk("large", 0, b"", false, Some("x".repeat(MAX_MANIFEST_BYTES + 1)))
            )
            .is_err()
    );
    for index in 0..MAX_PENDING_UPLOADS {
        uploads
            .chunk("owner", &chunk(&index.to_string(), 0, b"a", false, None))
            .unwrap();
    }
    assert!(uploads.chunk("owner", &chunk("excess", 0, b"a", false, None)).is_err());
    for pending in uploads.0.values_mut() {
        pending.touched = Instant::now() - UPLOAD_TTL;
    }
    uploads.chunk("owner", &chunk("fresh", 0, b"a", false, None)).unwrap();
    assert_eq!(uploads.0.len(), 1);
}

#[test]
fn overlapping_chunks_and_changed_manifest_replays_are_rejected_after_eof() {
    let mut uploads = Uploads::default();
    uploads
        .chunk("owner", &chunk("one", 4, b"last", true, Some("original".into())))
        .unwrap();
    assert!(
        uploads
            .chunk("owner", &chunk("one", 3, b"overlap", false, None))
            .is_err()
    );
    assert!(
        uploads
            .chunk("owner", &chunk("one", 4, b"last", true, Some("changed".into())))
            .is_err()
    );
    assert!(uploads.chunk("owner", &chunk("one", 8, b"tail", false, None)).is_err());
}

#[test]
fn real_manifest_preserves_modes_links_deletions_and_spool_is_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let (workspace, identity, overlay) = workspace(root.path());
    let expected = overlay.manifest.clone();
    let frozen = build_upload(&identity, overlay).unwrap();
    assert_eq!(frozen.upload.manifest, expected);
    let path = frozen.upload.files["run.sh"].clone();
    assert_ne!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o111, 0);
    verify_workspace(&workspace, &frozen.upload).unwrap();
    drop(frozen);
    assert!(!path.exists());
}

#[test]
fn authenticated_snapshot_rejects_forged_bytes_mode_links_deletions_and_omissions() {
    for mutation in 0..5 {
        let root = tempfile::tempdir().unwrap();
        let (workspace, mut identity, mut overlay) = workspace(root.path());
        match mutation {
            0 => {
                overlay.bytes[0] = b'?';
                if let Some(Change::File(file)) = &mut overlay.manifest.entries[0].change {
                    file.sha256 = capture_protocol::sha256_hex(&overlay.bytes);
                }
            }
            1 => {
                if let Some(Change::File(file)) = &mut overlay.manifest.entries[0].change {
                    file.executable = false;
                }
            }
            2 => overlay.manifest.entries[1].change = Some(Change::SymlinkTarget("missing".into())),
            3 => {
                overlay.manifest.entries.pop();
            }
            4 => std::fs::write(workspace.join("extra.txt"), b"omitted").unwrap(),
            _ => unreachable!(),
        }
        overlay.manifest.content_digest =
            content_digest(overlay.manifest.base.as_ref().unwrap(), &overlay.manifest.entries);
        identity.tree_digest = Some(overlay.manifest.content_digest.clone());
        let frozen = build_upload(&identity, overlay).unwrap();
        assert!(
            verify_workspace(&workspace, &frozen.upload).is_err(),
            "forged source mutation {mutation}"
        );
    }
}

fn moved_workspace(root: &Path, copy: bool) -> (PathBuf, RequestIdentity, AssembledOverlay) {
    let workspace = root.join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    jj(&workspace, &["git", "init"]);
    let bytes = b"moved contents\n".to_vec();
    std::fs::write(workspace.join("old.txt"), &bytes).unwrap();
    jj(&workspace, &["commit", "-m", "Base source"]);
    let base = String::from_utf8(jj(&workspace, &["log", "-r", "@-", "--no-graph", "-T", "commit_id"])).unwrap();
    if copy {
        std::fs::copy(workspace.join("old.txt"), workspace.join("new.txt")).unwrap();
    } else {
        std::fs::rename(workspace.join("old.txt"), workspace.join("new.txt")).unwrap();
    }
    let file = SourceEntry {
        path: "new.txt".into(),
        change: Some(Change::File(RegularFile {
            size: bytes.len() as u64,
            sha256: capture_protocol::sha256_hex(&bytes),
            executable: false,
        })),
    };
    let entries = if copy {
        vec![file]
    } else {
        vec![
            file,
            SourceEntry {
                path: "old.txt".into(),
                change: Some(Change::Deleted(true)),
            },
        ]
    };
    let base = PinnedSource {
        repository: "spinyfin/mono".into(),
        commit_sha: base,
        ..Default::default()
    };
    let digest = content_digest(&base, &entries);
    let mut identity = identity(&workspace);
    identity.commit_sha = base.commit_sha.clone();
    identity.source = boss_protocol::CaptureSourceKind::Workspace;
    identity.tree_digest = Some(digest.clone());
    (
        workspace,
        identity,
        AssembledOverlay {
            manifest: SourceManifest {
                base: Some(base),
                entries,
                content_digest: digest,
            },
            bytes,
        },
    )
}

#[test]
fn renamed_and_copied_workspace_entries_are_verified_as_delete_add() {
    for copy in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (workspace, identity, overlay) = moved_workspace(root.path(), copy);
        let frozen = build_upload(&identity, overlay).unwrap();
        verify_workspace(&workspace, &frozen.upload).unwrap();
    }
}
