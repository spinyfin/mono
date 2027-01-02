//! Structural request validation, separate from authentication and authorization.
//! Servers still enforce ownership, idempotency, image decoding and measured
//! transport limits. Response enums/oneofs must tolerate future unknown values.

use crate::v1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    Missing(&'static str),
    Invalid(&'static str),
    Unsupported(&'static str),
}

impl std::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing(field) => write!(f, "missing {field}"),
            Self::Invalid(field) => write!(f, "invalid {field}"),
            Self::Unsupported(field) => write!(f, "unsupported {field}"),
        }
    }
}
impl std::error::Error for ValidationError {}

pub trait Validate {
    fn validate(&self) -> Result<(), ValidationError>;
}

fn required(value: &str, field: &'static str) -> Result<(), ValidationError> {
    if value.trim().is_empty() {
        Err(ValidationError::Missing(field))
    } else if value.chars().any(char::is_control) {
        Err(ValidationError::Invalid(field))
    } else {
        Ok(())
    }
}

macro_rules! required_fields {
    ($($ty:ident { $($field:ident),* $(,)? }),* $(,)?) => {$(
        impl Validate for v1::$ty {
            fn validate(&self) -> Result<(), ValidationError> {
                $(required(&self.$field, stringify!($field))?;)*
                Ok(())
            }
        }
    )*};
}

required_fields! {
    RedeemPairingTokenRequest { pairing_token, device_name, client_platform, client_version },
    RevokePairedDeviceRequest { device_id },
    CreatePairingInviteRequest { name },
    EnsureInstanceRequest { instance_id },
    GetChatImageRequest { instance_id, generation_id, image_id },
    AnswerPermissionRequest { instance_id, generation_id, request_id, option_id },
    CancelTurnRequest { instance_id, generation_id },
    RecreateInstanceRequest { instance_id, expected_generation_id },
    StopTurnRequest { instance_id, generation_id },
    SetConversationClearedRequest { instance_id },
    GetWorkItemRequest { work_item_id },
    GetReviewGuideRequest { work_item_id },
    ListWorkItemScreenshotsRequest { work_item_id },
    GetWorkItemScreenshotRequest { work_item_id, screenshot_id },
    GetWorkItemDocumentRequest { work_item_id },
    MergeWhenReadyRequest { work_item_id, client_request_id, expected_head_sha },
    MarkUnverifiableStepDoneRequest { work_item_id, step_id },
    StartStepAgentRequest { work_item_id, step_id },
    ApproveStepActionRequest { work_item_id, step_id, proposal_sha256 },
    CancelStepActionRequest { work_item_id, step_id },
    Cursor { epoch_id },
    ListInstancesRequest {},
    ListPairedDevicesRequest {},
    WatchEngineStatusRequest {},
}

impl Validate for v1::AnswerOwnerQuestionRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.question_id, "question_id")?;
        let Some(answer) = &self.answer else {
            return Err(ValidationError::Missing("answer"));
        };
        match &answer.kind {
            None => Err(ValidationError::Missing("answer")),
            Some(v1::owner_question_answer::Kind::YesNo(_)) => Ok(()),
            Some(v1::owner_question_answer::Kind::Choice(choice)) => required(choice, "answer.choice"),
            Some(v1::owner_question_answer::Kind::PerItem(per_item)) => {
                if per_item.choices.is_empty() {
                    return Err(ValidationError::Missing("answer.per_item.choices"));
                }
                for (id, value) in &per_item.choices {
                    required(id, "answer.per_item.choices")?;
                    required(value, "answer.per_item.choices")?;
                }
                Ok(())
            }
        }
    }
}

impl Validate for v1::ListAttachmentsRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        if let Some(work_item_id) = &self.work_item_id {
            required(work_item_id, "work_item_id")?;
        }
        Ok(())
    }
}

impl Validate for v1::SetDescriptionChecklistItemRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.work_item_id, "work_item_id")?;
        if self.line == 0 {
            return Err(ValidationError::Invalid("line"));
        }
        Ok(())
    }
}

impl Validate for v1::HandshakeRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        crate::negotiate::validate_range(self)?;
        required(&self.client_platform, "client_platform")?;
        required(&self.client_version, "client_version")?;
        for capability in &self.client_capabilities {
            required(capability, "client_capabilities")?;
        }
        Ok(())
    }
}

impl Validate for v1::WatchConversationRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.instance_id, "instance_id")?;
        if let Some(cursor) = &self.resume_cursor {
            cursor.validate()?;
        }
        Ok(())
    }
}

impl Validate for v1::ListHistoryRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        // Empty instance_id asks for history across every instance.
        if !self.instance_id.is_empty() {
            required(&self.instance_id, "instance_id")?;
        }
        if let Some(product_id) = &self.product_id {
            required(product_id, "product_id")?;
        }
        Ok(())
    }
}

impl Validate for v1::WatchNavigatorRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.product_id, "product_id")?;
        for section in &self.sections {
            match v1::NavigatorSection::try_from(*section) {
                Ok(
                    v1::NavigatorSection::Ready | v1::NavigatorSection::Working | v1::NavigatorSection::NeedsAttention,
                ) => {}
                Ok(v1::NavigatorSection::Unspecified) => return Err(ValidationError::Missing("sections")),
                Err(_) => return Err(ValidationError::Unsupported("sections")),
            }
        }
        if let Some(cursor) = &self.resume_cursor {
            cursor.validate()?;
        }
        Ok(())
    }
}

impl Validate for v1::InlineChatImage {
    fn validate(&self) -> Result<(), ValidationError> {
        if self.data.is_empty() {
            return Err(ValidationError::Missing("image.data"));
        }
        // Actual type sniffing/decoding belongs to image ingestion. This only
        // rejects structurally invalid media types, without inventing size limits.
        let subtype = self
            .mime_type
            .strip_prefix("image/")
            .ok_or(ValidationError::Invalid("image.mime_type"))?;
        if subtype.is_empty()
            || !subtype
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c))
        {
            return Err(ValidationError::Invalid("image.mime_type"));
        }
        if let Some(filename) = &self.filename {
            required(filename, "image.filename")?;
        }
        Ok(())
    }
}

impl Validate for v1::ChatImageInput {
    fn validate(&self) -> Result<(), ValidationError> {
        match &self.source {
            Some(v1::chat_image_input::Source::InlineImage(image)) => image.validate(),
            Some(v1::chat_image_input::Source::UploadedImageId(id)) => required(id, "uploaded_image_id"),
            None => Err(ValidationError::Missing("image.source")),
        }
    }
}

impl Validate for v1::SendMessageRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.instance_id, "instance_id")?;
        required(&self.client_message_id, "client_message_id")?;
        if self.text.trim().is_empty() && self.images.is_empty() {
            return Err(ValidationError::Missing("message content"));
        }
        for image in &self.images {
            image.validate()?;
        }
        Ok(())
    }
}

impl Validate for v1::UploadChatImageRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.instance_id, "instance_id")?;
        required(&self.client_upload_id, "client_upload_id")?;
        self.image.as_ref().ok_or(ValidationError::Missing("image"))?.validate()
    }
}

impl Validate for v1::WatchRunbookRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.work_item_id, "work_item_id")?;
        if let Some(cursor) = &self.resume_cursor {
            cursor.validate()?;
        }
        Ok(())
    }
}

impl Validate for v1::RunCheckRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.work_item_id, "work_item_id")?;
        if !self.step_id.is_empty() {
            required(&self.step_id, "step_id")?;
        }
        match v1::RunbookCheckReason::try_from(self.reason) {
            Ok(
                v1::RunbookCheckReason::Explicit
                | v1::RunbookCheckReason::Refocus
                | v1::RunbookCheckReason::TerminalCommandFinished,
            ) => Ok(()),
            Ok(v1::RunbookCheckReason::Unspecified) => Err(ValidationError::Missing("reason")),
            Err(_) => Err(ValidationError::Unsupported("reason")),
        }
    }
}

impl Validate for v1::LocalSigningFacts {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.cert_subject_cn, "facts.cert_subject_cn")?;
        required(&self.cert_team_id, "facts.cert_team_id")?;
        required(&self.cert_sha1_hex, "facts.cert_sha1_hex")?;
        required(&self.profile_name, "facts.profile_name")?;
        required(&self.profile_uuid, "facts.profile_uuid")?;
        required(&self.profile_team_id, "facts.profile_team_id")?;
        required(&self.profile_app_id, "facts.profile_app_id")?;
        for sha in &self.profile_cert_sha1s {
            required(sha, "facts.profile_cert_sha1s")?;
        }
        Ok(())
    }
}

impl Validate for v1::RecordLocalSigningCheckRequest {
    fn validate(&self) -> Result<(), ValidationError> {
        required(&self.work_item_id, "work_item_id")?;
        required(&self.step_id, "step_id")?;
        self.facts.as_ref().ok_or(ValidationError::Missing("facts"))?.validate()
    }
}
