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

// Measured with the isolated Boss capture on 2026-12-02: the Retina window
// PNG is 2120 x 1360 pixels and 116,151 bytes. 8 MiB leaves room for much
// denser screenshots; 8192 per axis allows larger Retina displays while
// rejecting pathological headers. These are rejection limits, never resizing.
pub(crate) const MAX_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const MAX_DIMENSION: u32 = 8192;

pub(crate) fn store(
    generation: &Generation,
    intent_id: u64,
    attachments: &[CoordinatorChatSendAttachment],
) -> Result<Vec<PromptImageRef>, Vec<CoordinatorChatAttachmentRejection>> {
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
    let mut stored = Vec::new();
    for (index, (bytes, mut image)) in validated.into_iter().enumerate() {
        let filename = format!("{intent_id}-{index}.image");
        image.path = format!("images/{filename}");
        if write_blob_atomic_with_mode(&generation.images_dir().join(filename), &bytes, 0o600).is_err() {
            for prior in &stored {
                let prior: &PromptImageRef = prior;
                let _ = std::fs::remove_file(generation.dir().join(&prior.path));
            }
            return Err(vec![CoordinatorChatAttachmentRejection {
                attachment_index: index,
                reason: Rejection::FileAccess,
            }]);
        }
        stored.push(image);
    }
    Ok(stored)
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
            let bytes = std::fs::read(generation.dir().join(path))?;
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
