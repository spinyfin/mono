use super::*;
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
        store(&generation, 1, &[attachment.clone(), invalid]).unwrap_err()[0].attachment_index,
        1
    );
    assert!(
        !generation.images_dir().exists(),
        "rejected batches create no storage directory"
    );
    let stored = store(&generation, 1, &[attachment]).unwrap();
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
