use boss_protocol_client::v1::{Attachment, AttachmentMediaType};

/// Map a domain [`boss_protocol::WorkAttachment`] onto the v1 gRPC message.
pub fn attachment_to_proto(attachment: &boss_protocol::WorkAttachment) -> Attachment {
    let media_type = match attachment.media_type {
        boss_protocol::AttachmentMediaType::Png => AttachmentMediaType::Png,
        boss_protocol::AttachmentMediaType::Jpeg => AttachmentMediaType::Jpeg,
    };
    Attachment {
        id: attachment.id.clone(),
        execution_id: attachment.execution_id.clone(),
        work_item_id: attachment.work_item_id.clone(),
        caption: attachment.caption.clone(),
        content_digest: attachment.content_digest.clone(),
        created_at: attachment.created_at.clone(),
        media_type: media_type as i32,
        pixel_height: attachment.pixel_height,
        pixel_width: attachment.pixel_width,
        size_bytes: attachment.size_bytes,
        source_name: attachment.source_name.clone(),
        reclaimed_at: attachment.reclaimed_at.clone(),
    }
}

pub fn attachment_from_proto(
    attachment: boss_protocol_client::v1::Attachment,
) -> Result<boss_protocol::WorkAttachment, crate::ConvertError> {
    use boss_protocol_client::v1::AttachmentMediaType as ProtoMedia;
    let media_type = match ProtoMedia::try_from(attachment.media_type) {
        Ok(ProtoMedia::Png) => boss_protocol::AttachmentMediaType::Png,
        Ok(ProtoMedia::Jpeg) => boss_protocol::AttachmentMediaType::Jpeg,
        Ok(ProtoMedia::Unspecified) | Err(_) => {
            return Err(crate::ConvertError::UnknownEnum {
                name: "AttachmentMediaType",
                value: attachment.media_type,
            });
        }
    };
    Ok(boss_protocol::WorkAttachment {
        id: attachment.id,
        execution_id: attachment.execution_id,
        work_item_id: attachment.work_item_id,
        caption: attachment.caption,
        content_digest: attachment.content_digest,
        created_at: attachment.created_at,
        media_type,
        pixel_height: attachment.pixel_height,
        pixel_width: attachment.pixel_width,
        size_bytes: attachment.size_bytes,
        source_name: attachment.source_name,
        reclaimed_at: attachment.reclaimed_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachments_round_trip_media_and_reclamation() {
        for &media_type in boss_protocol::AttachmentMediaType::ALL {
            for reclaimed_at in [None, Some("1700000020".to_owned())] {
                let original = boss_protocol::WorkAttachment {
                    id: "atc_example".into(),
                    execution_id: "exec_example".into(),
                    work_item_id: "task_example".into(),
                    caption: "Example capture".into(),
                    content_digest: "digest".into(),
                    created_at: "1700000010".into(),
                    media_type,
                    pixel_height: 600,
                    pixel_width: 800,
                    size_bytes: 2048,
                    source_name: "capture".into(),
                    reclaimed_at,
                };
                assert_eq!(attachment_from_proto(attachment_to_proto(&original)).unwrap(), original);
            }
        }
    }
}
