//! Generation-local image validation, storage, and ACP encoding.
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

use base64::Engine;
use boss_acp_client::schema::{ContentBlock, ImageContent};
use boss_engine_attachments::{HEADER_SCAN_BYTES, sniff};
use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use boss_protocol::{
    CoordinatorChatAttachmentRejection, CoordinatorChatAttachmentRejectionReason as Rejection,
    CoordinatorChatMessageImage, CoordinatorChatSendAttachment,
};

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

pub(crate) fn store(
    generation: &Generation,
    intent_id: u64,
    attachments: &[CoordinatorChatSendAttachment],
    text: &str,
) -> Result<Vec<PromptImageRef>, Vec<CoordinatorChatAttachmentRejection>> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(vec![CoordinatorChatAttachmentRejection {
            attachment_index: MAX_ATTACHMENTS,
            reason: Rejection::TooManyAttachments {
                max_attachments: MAX_ATTACHMENTS,
            },
        }]);
    }
    // Metadata-only preflight; validate() also bounds reads if a source grows.
    let mut total = 0u64;
    let mut encoded = 0u64;
    for (attachment_index, attachment) in attachments.iter().enumerate() {
        let len = std::fs::metadata(&attachment.path).map(|m| m.len()).unwrap_or(0);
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
    for (attachment_index, attachment) in attachments.iter().enumerate() {
        match validate(Path::new(&attachment.path)) {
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
    let total: u64 = validated.iter().map(|(bytes, _)| bytes.len() as u64).sum();
    let encoded: u64 = validated
        .iter()
        .map(|(bytes, _)| (bytes.len() as u64).div_ceil(3) * 4)
        .sum();
    if total > MAX_TOTAL_BYTES || encoded + (text.len() as u64).saturating_mul(6) + 1024 * 1024 > MAX_WIRE_BYTES {
        return Err(vec![CoordinatorChatAttachmentRejection {
            attachment_index: attachments.len().saturating_sub(1),
            reason: Rejection::TotalTooLarge {
                max_bytes: MAX_TOTAL_BYTES,
            },
        }]);
    }
    let mut stored = Vec::new();
    for (index, (bytes, mut image)) in validated.into_iter().enumerate() {
        let filename = format!("{intent_id}-{index}.image");
        image.path = format!("images/{filename}");
        if write_blob_atomic_with_mode(&generation.images_dir().join(filename), &bytes, 0o600).is_err() {
            remove(generation, &stored);
            return Err(vec![CoordinatorChatAttachmentRejection {
                attachment_index: index,
                reason: Rejection::FileAccess,
            }]);
        }
        stored.push(image);
    }
    Ok(stored)
}

pub(crate) fn remove(generation: &Generation, images: &[PromptImageRef]) {
    for image in images {
        let _ = std::fs::remove_file(generation.dir().join(&image.path));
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
        .maybe_filename(path.file_name().map(|name| name.to_string_lossy().into_owned()))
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
