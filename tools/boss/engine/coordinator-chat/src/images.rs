//! Generation-local image validation, storage, and ACP encoding.
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use base64::Engine;
use boss_acp_client::schema::{ContentBlock, ImageContent};
use boss_engine_attachments::{HEADER_SCAN_BYTES, sniff};
use boss_engine_utils::atomic_blob::{write_blob_atomic_no_clobber, write_blob_atomic_with_mode};
use boss_protocol::{
    CoordinatorChatAttachmentRejection, CoordinatorChatAttachmentRejectionReason as Rejection,
    CoordinatorChatMessageImage, CoordinatorChatSendAttachment,
};
use sha2::{Digest, Sha256};

use crate::{queue::PromptImageRef, redact::CredentialRedactor, retention::Generation};

// Claude vision limits (https://platform.claude.com/docs/en/build-with-claude/vision,
// checked 2026-12-02): 8000 pixels/axis and 5 MB base64 on partner platforms.
// 3,750,000 raw bytes encode to exactly 5,000,000 bytes. These reject, never resize.
// The measured Boss Retina window is 2120 x 1360 and 116,151 bytes; it is not
// a representative full-screen capture. Dense screenshots may need compression.
pub(crate) const MAX_BYTES: u64 = 3_750_000;
pub(crate) const MAX_DIMENSION: u32 = 8000;
// Bound memory before reading any source. 15 MB raw / 20 MB base64 leaves
// ample room below the 64 MiB host frame cap. The 24 MB prompt budget
// remains below that cap even if the journal JSON doubles every byte.
pub(crate) const MAX_ATTACHMENTS: usize = 8;
pub(crate) const MAX_TOTAL_BYTES: u64 = 15_000_000;
const MAX_WIRE_BYTES: u64 = 24_000_000;

/// An image the operator attached to a send: a local path (app) or raw bytes (gRPC).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    /// Local filesystem path. The engine copies and validates; the path never
    /// leaves this process.
    Path(String),
    /// In-memory image bytes. `mime_type` is a hint; sniffing is authoritative.
    Bytes {
        data: Vec<u8>,
        mime_type: String,
        filename: Option<String>,
    },
    /// Already stored under this generation (`images/<opaque-id>`).
    Stored { image_id: String },
}

impl From<CoordinatorChatSendAttachment> for ImageSource {
    fn from(attachment: CoordinatorChatSendAttachment) -> Self {
        Self::Path(attachment.path)
    }
}

impl ImageSource {
    fn preflight_len(&self, generation: &Generation) -> u64 {
        match self {
            Self::Path(path) => std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            Self::Bytes { data, .. } => data.len() as u64,
            Self::Stored { image_id } => read_stored(generation, image_id)
                .map(|(bytes, _)| bytes.len() as u64)
                .unwrap_or(0),
        }
    }
}

/// Opaque id projected to remote clients: the stored filename, never a path.
pub fn opaque_image_id(stored_path: &str) -> String {
    Path::new(stored_path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| stored_path.to_owned())
}

/// Relative generation path for a previously stored opaque id.
pub fn stored_relpath(image_id: &str) -> Result<PathBuf, Rejection> {
    if !is_safe_image_id(image_id) {
        return Err(Rejection::FileAccess);
    }
    Ok(PathBuf::from("images").join(image_id))
}

pub fn is_safe_image_id(image_id: &str) -> bool {
    !image_id.is_empty()
        && image_id.len() <= 128
        && image_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        && !image_id.starts_with('.')
        && Path::new(image_id)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

#[cfg(test)]
pub(crate) fn store(
    generation: &Generation,
    intent_id: u64,
    attachments: &[CoordinatorChatSendAttachment],
    text: &str,
) -> Result<Vec<PromptImageRef>, Vec<CoordinatorChatAttachmentRejection>> {
    let sources: Vec<ImageSource> = attachments.iter().cloned().map(ImageSource::from).collect();
    store_sources(generation, intent_id, &sources, text)
}

pub fn store_sources(
    generation: &Generation,
    intent_id: u64,
    sources: &[ImageSource],
    text: &str,
) -> Result<Vec<PromptImageRef>, Vec<CoordinatorChatAttachmentRejection>> {
    store_sources_with_digest(generation, intent_id, sources, text).map(|(images, _)| images)
}

/// Store validated copies and return a SHA-256 digest of the accepted text and
/// image bytes. The digest is computed from the same bounded bytes
/// [`validate`] already read, never by unbounded `fs::read` of caller paths.
pub fn store_sources_with_digest(
    generation: &Generation,
    intent_id: u64,
    sources: &[ImageSource],
    text: &str,
) -> Result<(Vec<PromptImageRef>, String), Vec<CoordinatorChatAttachmentRejection>> {
    if sources.len() > MAX_ATTACHMENTS {
        return Err(vec![CoordinatorChatAttachmentRejection {
            attachment_index: MAX_ATTACHMENTS,
            reason: Rejection::TooManyAttachments {
                max_attachments: MAX_ATTACHMENTS,
            },
        }]);
    }
    let mut total = 0u64;
    let mut encoded = 0u64;
    for (attachment_index, source) in sources.iter().enumerate() {
        let len = source.preflight_len(generation);
        total = total.saturating_add(len);
        encoded = encoded.saturating_add(len.div_ceil(3).saturating_mul(4));
        // JSON can escape each UTF-8 byte as six bytes; reserve 1 MiB for
        // content-block fields, ids, session and the host journal envelope.
        if total > MAX_TOTAL_BYTES
            || encoded
                .saturating_add((text.len() as u64).saturating_mul(6))
                .saturating_add(1024 * 1024)
                > MAX_WIRE_BYTES
        {
            return Err(vec![CoordinatorChatAttachmentRejection {
                attachment_index,
                reason: Rejection::TotalTooLarge {
                    max_bytes: MAX_TOTAL_BYTES,
                },
            }]);
        }
    }
    let mut validated = Vec::new();
    let mut rejected = Vec::new();
    for (attachment_index, source) in sources.iter().enumerate() {
        match load_source(generation, source) {
            Ok(image) => validated.push(image),
            Err(reason) => rejected.push(CoordinatorChatAttachmentRejection {
                attachment_index,
                reason,
            }),
        }
    }
    if !rejected.is_empty() {
        return Err(rejected);
    }
    // Sources can change between preflight and reading. Recheck actual bytes
    // before writing any private copies.
    let total: u64 = validated.iter().map(|(bytes, _, _)| bytes.len() as u64).sum();
    let encoded: u64 = validated
        .iter()
        .map(|(bytes, _, _)| (bytes.len() as u64).div_ceil(3) * 4)
        .sum();
    if total > MAX_TOTAL_BYTES || encoded + (text.len() as u64).saturating_mul(6) + 1024 * 1024 > MAX_WIRE_BYTES {
        return Err(vec![CoordinatorChatAttachmentRejection {
            attachment_index: sources.len().saturating_sub(1),
            reason: Rejection::TotalTooLarge {
                max_bytes: MAX_TOTAL_BYTES,
            },
        }]);
    }
    let digest = payload_digest_from_validated(text, sources, &validated);
    let mut stored = Vec::new();
    let mut written = Vec::new();
    for (index, (bytes, mut image, already_stored)) in validated.into_iter().enumerate() {
        if already_stored {
            stored.push(image);
            continue;
        }
        let filename = format!("{intent_id}-{index}.image");
        image.path = format!("images/{filename}");
        if write_blob_atomic_with_mode(&generation.images_dir().join(filename), &bytes, 0o600).is_err() {
            remove(generation, &written);
            return Err(vec![CoordinatorChatAttachmentRejection {
                attachment_index: index,
                reason: Rejection::FileAccess,
            }]);
        }
        written.push(image.clone());
        stored.push(image);
    }
    Ok((stored, digest))
}

/// Digest of one send, compared against persisted receipts on retry, so the
/// encoding is stable: an uploaded image contributes its id, then its bytes.
/// `validated` holds one entry per source, in order.
fn payload_digest_from_validated(
    text: &str,
    sources: &[ImageSource],
    validated: &[(Vec<u8>, PromptImageRef, bool)],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update((text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    hasher.update((validated.len() as u64).to_le_bytes());
    for (source, (bytes, _, _)) in sources.iter().zip(validated) {
        if let ImageSource::Stored { image_id } = source {
            hasher.update((image_id.len() as u64).to_le_bytes());
            hasher.update(image_id.as_bytes());
        }
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    format!("{:x}", hasher.finalize())
}

/// Why [`store_upload_for_device`] refused an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreUploadError {
    Rejected(Rejection),
    /// Same `client_upload_id` was already stored with different bytes.
    ContentConflict,
}

/// Persist an uploaded image scoped to the authenticated device (or local).
pub fn store_upload_for_device(
    generation: &Generation,
    device_id: &str,
    client_upload_id: &str,
    data: Vec<u8>,
    filename: Option<String>,
) -> Result<PromptImageRef, StoreUploadError> {
    if !is_safe_image_id(client_upload_id) {
        return Err(StoreUploadError::Rejected(Rejection::FileAccess));
    }
    if !device_id.is_empty() && !is_safe_image_id(device_id) {
        return Err(StoreUploadError::Rejected(Rejection::FileAccess));
    }
    let image_id = upload_image_id(device_id, client_upload_id);
    let dest = generation.images_dir().join(&image_id);
    let (bytes, mut image) = validate_bytes(&data, filename.as_deref()).map_err(StoreUploadError::Rejected)?;
    image.path = format!("images/{image_id}");
    match write_blob_atomic_no_clobber(&dest, &bytes, 0o600) {
        Ok(()) => {
            write_upload_meta(
                &generation.images_dir().join(format!("{image_id}.meta")),
                filename.as_deref(),
            )
            .map_err(|_| StoreUploadError::Rejected(Rejection::FileAccess))?;
            Ok(image)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let (existing_bytes, mut existing) =
                read_stored(generation, &image_id).map_err(StoreUploadError::Rejected)?;
            if existing_bytes != data {
                return Err(StoreUploadError::ContentConflict);
            }
            if existing.filename.is_none() {
                existing.filename = filename;
            }
            Ok(existing)
        }
        Err(_) => Err(StoreUploadError::Rejected(Rejection::FileAccess)),
    }
}

pub fn upload_image_id(device_id: &str, client_upload_id: &str) -> String {
    let composed = if device_id.is_empty() {
        format!("upload-{client_upload_id}.image")
    } else {
        format!("upload-{device_id}-{client_upload_id}.image")
    };
    if is_safe_image_id(&composed) {
        return composed;
    }
    let mut digest = Sha256::new();
    digest.update((device_id.len() as u64).to_le_bytes());
    digest.update(device_id.as_bytes());
    digest.update(client_upload_id.as_bytes());
    let content = format!("{:x}", digest.finalize());
    if device_id.is_empty() {
        format!("upload-{content}.image")
    } else {
        format!("upload-{}-{content}.image", device_upload_fingerprint(device_id))
    }
}

fn device_upload_fingerprint(device_id: &str) -> String {
    Sha256::digest(device_id.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Uploads are scoped to the authenticated device. Intent-stored image ids
/// (`{intent}-{index}.image`, including returned drafts) are not device-prefixed
/// and remain usable. Local operators (`device_id` empty) may use any stored id.
pub fn uploaded_image_belongs_to_device(image_id: &str, device_id: &str) -> bool {
    if !image_id.starts_with("upload-") || device_id.is_empty() {
        return true;
    }
    image_id.starts_with(&format!("upload-{device_id}-"))
        || image_id.starts_with(&format!("upload-{}-", device_upload_fingerprint(device_id)))
}

pub fn read_stored(generation: &Generation, image_id: &str) -> Result<(Vec<u8>, PromptImageRef), Rejection> {
    let rel = stored_relpath(image_id)?;
    let (bytes, mut image) = validate(&generation.dir().join(&rel))?;
    image.path = rel.to_string_lossy().into_owned();
    if let Some(filename) = read_upload_meta(&generation.images_dir().join(format!("{image_id}.meta"))) {
        image.filename = Some(filename);
    }
    Ok((bytes, image))
}

pub(crate) fn remove(generation: &Generation, images: &[PromptImageRef]) {
    for image in images {
        let _ = std::fs::remove_file(generation.dir().join(&image.path));
    }
}

/// Remove only files this send wrote (`{intent_id}-*.image`), never reused uploads.
pub(crate) fn remove_intent_images(generation: &Generation, intent_id: u64) {
    let prefix = format!("{intent_id}-");
    let Ok(entries) = std::fs::read_dir(generation.images_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(&prefix) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn write_upload_meta(path: &Path, filename: Option<&str>) -> io::Result<()> {
    let Some(filename) = filename.filter(|name| !name.is_empty()) else {
        return Ok(());
    };
    let payload = serde_json::json!({ "filename": filename });
    write_blob_atomic_with_mode(path, payload.to_string().as_bytes(), 0o600)
}

fn read_upload_meta(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    value
        .get("filename")
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

fn load_source(generation: &Generation, source: &ImageSource) -> Result<(Vec<u8>, PromptImageRef, bool), Rejection> {
    match source {
        ImageSource::Path(path) => validate(Path::new(path)).map(|(bytes, image)| (bytes, image, false)),
        ImageSource::Bytes { data, filename, .. } => {
            validate_bytes(data, filename.as_deref()).map(|(bytes, image)| (bytes, image, false))
        }
        ImageSource::Stored { image_id } => {
            let (bytes, image) = read_stored(generation, image_id)?;
            Ok((bytes, image, true))
        }
    }
}

fn validate(path: &Path) -> Result<(Vec<u8>, PromptImageRef), Rejection> {
    // O_NONBLOCK prevents a named pipe from hanging before fstat can reject it.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| Rejection::FileAccess)?;
    let metadata = file.metadata().map_err(|_| Rejection::FileAccess)?;
    if !metadata.is_file() {
        return Err(Rejection::NotRegularFile);
    }
    if metadata.len() > MAX_BYTES {
        return Err(Rejection::TooLarge { max_bytes: MAX_BYTES });
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Rejection::FileAccess)?;
    if bytes.len() as u64 != metadata.len() {
        return Err(Rejection::FileAccess);
    }
    finish_validate(bytes, path.file_name().map(|name| name.to_string_lossy().into_owned()))
}

fn validate_bytes(bytes: &[u8], filename: Option<&str>) -> Result<(Vec<u8>, PromptImageRef), Rejection> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Rejection::TooLarge { max_bytes: MAX_BYTES });
    }
    finish_validate(bytes.to_vec(), filename.map(str::to_owned))
}

fn finish_validate(bytes: Vec<u8>, filename: Option<String>) -> Result<(Vec<u8>, PromptImageRef), Rejection> {
    if bytes.len() as u64 > MAX_BYTES {
        return Err(Rejection::TooLarge { max_bytes: MAX_BYTES });
    }
    let header = sniff(&bytes[..bytes.len().min(HEADER_SCAN_BYTES)]).ok_or(Rejection::UnsupportedFormat)?;
    if header.pixel_width == 0
        || header.pixel_height == 0
        || header.pixel_width > MAX_DIMENSION
        || header.pixel_height > MAX_DIMENSION
    {
        return Err(Rejection::InvalidDimensions {
            max_dimension: MAX_DIMENSION,
        });
    }
    let mime = header.media_type.mime();
    let image = PromptImageRef::builder()
        .path("")
        .mime_type(mime)
        .maybe_filename(filename)
        .byte_len(bytes.len() as u64)
        .pixel_width(header.pixel_width)
        .pixel_height(header.pixel_height)
        .build();
    Ok((bytes, image))
}

pub(crate) fn project(images: &[PromptImageRef], redactor: &CredentialRedactor) -> Vec<CoordinatorChatMessageImage> {
    images
        .iter()
        .map(|image| {
            CoordinatorChatMessageImage::builder()
                .path(image.path.clone())
                .mime_type(image.mime_type.clone())
                .maybe_filename(image.filename.as_ref().map(|name| redactor.redact_str(name)))
                .byte_len(image.byte_len.unwrap_or_default())
                .maybe_pixel_width(image.pixel_width)
                .maybe_pixel_height(image.pixel_height)
                .build()
        })
        .collect()
}

pub(crate) fn content_blocks(generation: &Generation, images: &[PromptImageRef]) -> io::Result<Vec<ContentBlock>> {
    images
        .iter()
        .map(|image| {
            let path = Path::new(&image.path);
            if !path.starts_with("images") || path.components().any(|part| !matches!(part, Component::Normal(_))) {
                return Err(io::Error::other("invalid stored image reference"));
            }
            let (bytes, validated) = validate(&generation.dir().join(path))
                .map_err(|_| io::Error::other("stored image is unavailable or invalid"))?;
            if image.byte_len != Some(bytes.len() as u64) || image.mime_type != validated.mime_type {
                return Err(io::Error::other("stored image has changed"));
            }
            Ok(ContentBlock::Image(ImageContent::new(
                base64::engine::general_purpose::STANDARD.encode(bytes),
                image.mime_type.clone(),
            )))
        })
        .collect()
}

#[cfg(test)]
#[path = "images_tests.rs"]
mod tests;
