use super::*;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;

fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes
}

#[test]
fn validates_magic_and_dimensions_not_extension() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("screenshot.dat");
    std::fs::write(&path, png(2880, 1800)).unwrap();
    let (bytes, image) = validate(&path).unwrap();
    assert_eq!(image.mime_type, "image/png");
    assert_eq!(image.pixel_width, Some(2880));
    assert_eq!(image.byte_len, Some(bytes.len() as u64));
    for (width, height) in [(0, 1), (1, 0), (MAX_DIMENSION + 1, 1), (1, MAX_DIMENSION + 1)] {
        std::fs::write(&path, png(width, height)).unwrap();
        assert_eq!(
            validate(&path).unwrap_err(),
            Rejection::InvalidDimensions {
                max_dimension: MAX_DIMENSION
            }
        );
    }
    std::fs::write(&path, b"SQLite format 3\0").unwrap();
    assert_eq!(validate(&path).unwrap_err(), Rejection::UnsupportedFormat);
}

#[test]
fn rejects_missing_directories_and_oversized_files() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(validate(dir.path()).unwrap_err(), Rejection::NotRegularFile);
    let path = dir.path().join("missing.png");
    assert_eq!(validate(&path).unwrap_err(), Rejection::FileAccess);
    let file = std::fs::File::create(&path).unwrap();
    file.set_len(MAX_BYTES + 1).unwrap();
    assert_eq!(
        validate(&path).unwrap_err(),
        Rejection::TooLarge { max_bytes: MAX_BYTES }
    );
}

#[test]
fn batch_rejection_stores_nothing_and_success_is_private_and_encodable() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let source = dir.path().join("picture.png");
    let bytes = png(2880, 1800);
    std::fs::write(&source, &bytes).unwrap();
    let attachment = CoordinatorChatSendAttachment {
        path: source.to_string_lossy().into_owned(),
    };
    let invalid = CoordinatorChatSendAttachment {
        path: dir.path().join("missing").to_string_lossy().into_owned(),
    };
    assert_eq!(
        store(&generation, 1, &[attachment.clone(), invalid], "").unwrap_err()[0].attachment_index,
        1
    );
    assert!(
        !generation.images_dir().exists(),
        "rejected batches create no storage directory"
    );
    let stored = store(&generation, 1, &[attachment], "").unwrap();
    let path = generation.dir().join(&stored[0].path);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let block = serde_json::to_value(&content_blocks(&generation, &stored).unwrap()[0]).unwrap();
    assert_eq!(block["type"], "image");
    assert_eq!(block["mimeType"], "image/png");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(block["data"].as_str().unwrap())
            .unwrap(),
        bytes
    );
}

#[test]
fn measured_retina_capture_fits_with_headroom() {
    // Actual isolated Boss window capture, 2026-12-02: 116,151 bytes at 2120 x 1360.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retina.png");
    let mut bytes = png(2120, 1360);
    bytes.resize(116_151, 0);
    std::fs::write(&path, bytes).unwrap();
    assert!(validate(&path).is_ok());
}

#[test]
fn jpeg_and_exact_limits_are_accepted() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("actually-a-jpeg.png");
    let jpeg = [0xff, 0xd8, 0xff, 0xc0, 0, 11, 8, 0, 10, 0, 20, 3, 1, 0x11, 0];
    std::fs::write(&path, jpeg).unwrap();
    let (_, image) = validate(&path).unwrap();
    assert_eq!(image.mime_type, "image/jpeg");
    assert_eq!((image.pixel_width, image.pixel_height), (Some(20), Some(10)));
    std::fs::write(&path, png(MAX_DIMENSION, MAX_DIMENSION)).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(MAX_BYTES)
        .unwrap();
    assert_eq!(validate(&path).unwrap().1.byte_len, Some(MAX_BYTES));
}

#[test]
fn stored_references_cannot_escape_the_generation() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    for path in ["/tmp/private.png", "images/../../private.png", "other/picture.png"] {
        let image = PromptImageRef::builder().path(path).mime_type("image/png").build();
        assert!(content_blocks(&generation, &[image]).is_err());
    }
}

#[test]
fn batch_limits_reject_before_reading_or_writing() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let missing = CoordinatorChatSendAttachment {
        path: dir.path().join("missing").to_string_lossy().into_owned(),
    };
    assert_eq!(
        store(&generation, 1, &vec![missing; MAX_ATTACHMENTS + 1], "").unwrap_err()[0].reason,
        Rejection::TooManyAttachments {
            max_attachments: MAX_ATTACHMENTS
        }
    );
    let path = dir.path().join("large.png");
    std::fs::write(&path, png(2880, 1800)).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(MAX_BYTES)
        .unwrap();
    let attachment = CoordinatorChatSendAttachment {
        path: path.to_string_lossy().into_owned(),
    };
    let batch = vec![attachment.clone(); 5];
    assert_eq!(
        store(&generation, 1, &batch, "").unwrap_err()[0].reason,
        Rejection::TotalTooLarge {
            max_bytes: MAX_TOTAL_BYTES
        }
    );
    assert!(!generation.images_dir().exists());
    // JSON control-character escaping also counts against the wire budget.
    assert!(
        store(
            &generation,
            1,
            std::slice::from_ref(&attachment),
            &"\0".repeat(4_000_000)
        )
        .is_err()
    );
    assert!(!generation.images_dir().exists());
    let stored = store(&generation, 1, &vec![attachment; 4], "").unwrap();
    assert_eq!(stored.len(), 4);
    let blocks = content_blocks(&generation, &stored).unwrap();
    let line = serde_json::to_string(&blocks).unwrap();
    assert!(line.len() < MAX_WIRE_BYTES as usize);
}

#[test]
fn second_write_failure_removes_first_file() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let path = dir.path().join("image.png");
    std::fs::write(&path, png(1, 1)).unwrap();
    let attachment = CoordinatorChatSendAttachment {
        path: path.to_string_lossy().into_owned(),
    };
    std::fs::create_dir_all(generation.images_dir().join("1-1.image")).unwrap();
    let rejected = store(&generation, 1, &[attachment.clone(), attachment], "").unwrap_err();
    assert_eq!(rejected[0].attachment_index, 1);
    assert_eq!(rejected[0].reason, Rejection::FileAccess);
    assert!(!generation.images_dir().join("1-0.image").exists());
}

#[test]
fn truncated_stored_image_is_rejected_at_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let path = dir.path().join("source.png");
    std::fs::write(&path, png(1, 1)).unwrap();
    let attachment = CoordinatorChatSendAttachment {
        path: path.to_string_lossy().into_owned(),
    };
    let stored = store(&generation, 1, &[attachment], "").unwrap();
    std::fs::write(generation.dir().join(&stored[0].path), b"broken").unwrap();
    assert!(content_blocks(&generation, &stored).is_err());
}

#[test]
fn byte_sources_store_and_round_trip_without_a_caller_path() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let bytes = png(2880, 1800);
    let stored = store_sources(
        &generation,
        7,
        &[ImageSource::Bytes {
            data: bytes.clone(),
            mime_type: "image/png".into(),
            filename: Some("shot.png".into()),
        }],
        "",
    )
    .unwrap();
    assert_eq!(stored[0].mime_type, "image/png");
    assert_eq!(stored[0].filename.as_deref(), Some("shot.png"));
    assert_eq!(opaque_image_id(&stored[0].path), "7-0.image");
    let (read, image) = read_stored(&generation, "7-0.image").unwrap();
    assert_eq!(read, bytes);
    assert_eq!(image.mime_type, "image/png");
    assert!(std::fs::read(dir.path().join("shot.png")).is_err());
}

#[test]
fn upload_is_idempotent_for_identical_bytes_and_rejects_reuse_with_different_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let first = png(10, 10);
    let stored = store_upload_for_device(&generation, "", "chip-1", first.clone(), Some("a.png".into())).unwrap();
    assert_eq!(opaque_image_id(&stored.path), "upload-chip-1.image");
    assert_eq!(stored.filename.as_deref(), Some("a.png"));
    let again = store_upload_for_device(&generation, "", "chip-1", first.clone(), None).unwrap();
    assert_eq!(again.path, stored.path);
    assert_eq!(again.filename.as_deref(), Some("a.png"));
    let (bytes, read) = read_stored(&generation, "upload-chip-1.image").unwrap();
    assert_eq!(bytes, first);
    assert_eq!(read.filename.as_deref(), Some("a.png"));
    assert_eq!(
        store_upload_for_device(&generation, "", "chip-1", png(11, 11), None).unwrap_err(),
        StoreUploadError::ContentConflict
    );
    assert!(matches!(
        store_upload_for_device(&generation, "", "../escape", png(1, 1), None),
        Err(StoreUploadError::Rejected(_))
    ));
}

#[test]
fn stored_source_reuses_the_uploaded_file_without_copying() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let bytes = png(8, 8);
    store_upload_for_device(&generation, "", "pre", bytes.clone(), None).unwrap();
    let stored = store_sources(
        &generation,
        3,
        &[ImageSource::Stored {
            image_id: "upload-pre.image".into(),
        }],
        "",
    )
    .unwrap();
    assert_eq!(stored[0].path, "images/upload-pre.image");
    assert!(!generation.images_dir().join("3-0.image").exists());
    assert_eq!(read_stored(&generation, "upload-pre.image").unwrap().0, bytes);
}

#[test]
fn upload_is_device_scoped_and_failure_does_not_delete_reused_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let bytes = png(4, 4);
    let phone = store_upload_for_device(&generation, "phone", "chip-1", bytes.clone(), Some("a.png".into())).unwrap();
    let tablet = store_upload_for_device(&generation, "tablet", "chip-1", png(5, 5), None).unwrap();
    assert_eq!(opaque_image_id(&phone.path), "upload-phone-chip-1.image");
    assert_eq!(opaque_image_id(&tablet.path), "upload-tablet-chip-1.image");
    assert_ne!(phone.path, tablet.path);

    let source = dir.path().join("picture.png");
    std::fs::write(&source, png(6, 6)).unwrap();
    std::fs::create_dir_all(generation.images_dir().join("9-1.image")).unwrap();
    let rejected = store(
        &generation,
        9,
        &[
            CoordinatorChatSendAttachment {
                path: source.to_string_lossy().into_owned(),
            },
            CoordinatorChatSendAttachment {
                path: source.to_string_lossy().into_owned(),
            },
        ],
        "",
    )
    .unwrap_err();
    assert_eq!(rejected[0].attachment_index, 1);
    assert!(generation.images_dir().join("upload-phone-chip-1.image").exists());
    assert!(!generation.images_dir().join("9-0.image").exists());
}

#[test]
fn store_sources_rejects_fifo_and_oversized_paths() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let fifo = dir.path().join("pipe");
    let fifo_c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
    let fifo_err = store_sources(
        &generation,
        1,
        &[ImageSource::Path(fifo.to_string_lossy().into_owned())],
        "fifo",
    )
    .unwrap_err();
    assert_eq!(fifo_err[0].reason, Rejection::NotRegularFile);

    let huge = dir.path().join("huge.png");
    let file = std::fs::File::create(&huge).unwrap();
    file.set_len(MAX_BYTES + 1).unwrap();
    let huge_err = store_sources(
        &generation,
        2,
        &[ImageSource::Path(huge.to_string_lossy().into_owned())],
        "huge",
    )
    .unwrap_err();
    assert_eq!(huge_err[0].reason, Rejection::TooLarge { max_bytes: MAX_BYTES });
}

#[test]
fn uploaded_image_ids_are_scoped_to_the_calling_device() {
    assert!(uploaded_image_belongs_to_device("1-0.image", "phone"));
    assert!(uploaded_image_belongs_to_device("upload-phone-chip.image", "phone"));
    assert!(!uploaded_image_belongs_to_device("upload-tablet-chip.image", "phone"));
    assert!(uploaded_image_belongs_to_device("upload-tablet-chip.image", ""));
    let digest_id = upload_image_id(&"d".repeat(128), "chip");
    assert!(uploaded_image_belongs_to_device(&digest_id, &"d".repeat(128)));
    assert!(!uploaded_image_belongs_to_device(&digest_id, "phone"));
}

#[test]
fn longest_upload_identity_produces_a_readable_image_id() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let bytes = png(3, 3);
    let image = store_upload_for_device(&generation, &"d".repeat(128), &"u".repeat(128), bytes.clone(), None).unwrap();
    let id = opaque_image_id(&image.path);
    assert!(is_safe_image_id(&id));
    assert_eq!(read_stored(&generation, &id).unwrap().0, bytes);
}

/// Persisted receipts hold this digest, so an identical retry has to reproduce
/// it byte for byte after an engine update.
#[test]
fn uploaded_image_digest_covers_the_id_and_then_the_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
        .create()
        .unwrap();
    let bytes = png(1, 1);
    let source = ImageSource::Bytes {
        data: bytes.clone(),
        mime_type: "image/png".into(),
        filename: None,
    };
    let (stored, inline) = store_sources_with_digest(&generation, 1, std::slice::from_ref(&source), "hello").unwrap();
    let image_id = stored[0].path.strip_prefix("images/").unwrap().to_owned();
    let uploaded = ImageSource::Stored {
        image_id: image_id.clone(),
    };
    let (_, digest) = store_sources_with_digest(&generation, 2, &[uploaded], "hello").unwrap();

    let mut expected = Sha256::new();
    expected.update(5u64.to_le_bytes());
    expected.update(b"hello");
    expected.update(1u64.to_le_bytes());
    for field in [image_id.as_bytes(), bytes.as_slice()] {
        expected.update((field.len() as u64).to_le_bytes());
        expected.update(field);
    }
    assert_eq!(digest, format!("{:x}", expected.finalize()));
    assert_ne!(digest, inline);

    let (_, other_text) = store_sources_with_digest(&generation, 3, std::slice::from_ref(&source), "hello!").unwrap();
    assert_ne!(inline, other_text);
}
