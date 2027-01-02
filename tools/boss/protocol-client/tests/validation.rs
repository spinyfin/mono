use boss_protocol_client::{Validate, ValidationError, v1};

fn send() -> v1::SendMessageRequest {
    v1::SendMessageRequest {
        instance_id: "device:phone".into(),
        client_message_id: "durable-retry-key".into(),
        text: "hello\nworld".into(),
        images: vec![],
    }
}

#[test]
fn text_and_image_only_messages_work_but_empty_or_unkeyed_sends_do_not() {
    let mut request = send();
    request.validate().unwrap();
    request.client_message_id.clear();
    assert_eq!(request.validate(), Err(ValidationError::Missing("client_message_id")));
    request = send();
    request.text = "  ".into();
    assert!(request.validate().is_err());
    request.images.push(v1::ChatImageInput {
        source: Some(v1::chat_image_input::Source::UploadedImageId("opaque-id".into())),
    });
    request.validate().unwrap();
    request.images[0].source = None;
    assert!(request.validate().is_err());
    request.images[0].source = Some(v1::chat_image_input::Source::UploadedImageId("".into()));
    assert!(request.validate().is_err());
}

#[test]
fn image_upload_requires_bytes_media_type_and_retry_key() {
    let mut upload = v1::UploadChatImageRequest {
        instance_id: "main".into(),
        client_upload_id: "upload-key".into(),
        image: Some(v1::InlineChatImage {
            data: vec![1],
            mime_type: "image/png".into(),
            filename: None,
        }),
    };
    upload.validate().unwrap(); // Structural only; ingestion must decode the image.
    upload.image.as_mut().unwrap().data.clear();
    assert!(upload.validate().is_err());
    upload.image.as_mut().unwrap().data.push(1);
    for mime in ["text/plain", "image/", "image/png\n", "image/png;path=/tmp/a"] {
        upload.image.as_mut().unwrap().mime_type = mime.into();
        assert!(upload.validate().is_err());
    }
    upload.image = None;
    assert!(upload.validate().is_err());
}

#[test]
fn cold_start_and_zero_sequence_are_valid_but_missing_epoch_is_not() {
    let mut watch = v1::WatchConversationRequest {
        instance_id: "main".into(),
        resume_cursor: None,
        view_revision: 0,
    };
    watch.validate().unwrap();
    watch.resume_cursor = Some(v1::Cursor {
        epoch_id: "generation".into(),
        seq: 0,
    });
    watch.validate().unwrap();
    watch.resume_cursor.as_mut().unwrap().epoch_id.clear();
    assert!(watch.validate().is_err());
}

#[test]
fn board_filters_reject_unknown_mutation_intent_without_rejecting_future_response_values() {
    let mut watch = v1::WatchNavigatorRequest {
        product_id: "product".into(),
        ..Default::default()
    };
    watch.validate().unwrap();
    watch.sections = vec![
        v1::NavigatorSection::Ready as i32,
        v1::NavigatorSection::Working as i32,
        v1::NavigatorSection::NeedsAttention as i32,
    ];
    watch.validate().unwrap();
    watch.sections.push(99);
    assert_eq!(watch.validate(), Err(ValidationError::Unsupported("sections")));
    watch.sections = vec![0];
    assert!(watch.validate().is_err());
}

#[test]
fn permission_answers_and_recreation_require_generation_guards() {
    let mut answer = v1::AnswerPermissionRequest {
        instance_id: "main".into(),
        generation_id: "generation".into(),
        request_id: "permission".into(),
        option_id: "allow".into(),
    };
    answer.validate().unwrap();
    answer.generation_id.clear();
    assert!(answer.validate().is_err());
    let recreate = v1::RecreateInstanceRequest {
        instance_id: "main".into(),
        expected_generation_id: "".into(),
    };
    assert!(recreate.validate().is_err());
}

#[test]
fn history_may_span_instances_and_products_but_rejects_blank_filters() {
    let mut history = v1::ListHistoryRequest::default();
    history.validate().unwrap();
    history.product_id = Some("product".into());
    history.validate().unwrap();
    history.instance_id = "main".into();
    history.validate().unwrap();
    history.instance_id = "  ".into();
    assert_eq!(history.validate(), Err(ValidationError::Missing("instance_id")));
    history.instance_id.clear();
    history.product_id = Some(String::new());
    assert_eq!(history.validate(), Err(ValidationError::Missing("product_id")));
}

#[test]
fn review_guide_fetch_requires_a_work_item_id() {
    let mut request = v1::GetReviewGuideRequest {
        work_item_id: "task_1".into(),
        on_open: true,
    };
    request.validate().unwrap();
    request.work_item_id.clear();
    assert_eq!(request.validate(), Err(ValidationError::Missing("work_item_id")));
}

#[test]
fn merge_when_ready_requires_work_item_retry_key_and_expected_head() {
    let valid = v1::MergeWhenReadyRequest {
        work_item_id: "task_1".into(),
        client_request_id: "merge-req-1".into(),
        expected_head_sha: "abc123def456".into(),
    };
    valid.validate().unwrap();

    let mut missing_item = valid.clone();
    missing_item.work_item_id = "  ".into();
    assert_eq!(missing_item.validate(), Err(ValidationError::Missing("work_item_id")));

    let mut missing_key = valid.clone();
    missing_key.client_request_id.clear();
    assert_eq!(
        missing_key.validate(),
        Err(ValidationError::Missing("client_request_id"))
    );

    let mut missing_head = valid.clone();
    missing_head.expected_head_sha.clear();
    assert_eq!(
        missing_head.validate(),
        Err(ValidationError::Missing("expected_head_sha"))
    );

    let mut control_char = valid;
    control_char.expected_head_sha = "abc\n123".into();
    assert_eq!(
        control_char.validate(),
        Err(ValidationError::Invalid("expected_head_sha"))
    );
}

#[test]
fn answer_owner_question_requires_question_id_and_answer() {
    let valid = v1::AnswerOwnerQuestionRequest {
        question_id: "oq_1".into(),
        answer: Some(v1::OwnerQuestionAnswer {
            kind: Some(v1::owner_question_answer::Kind::YesNo(true)),
        }),
    };
    valid.validate().unwrap();

    let mut missing_id = valid.clone();
    missing_id.question_id.clear();
    assert_eq!(missing_id.validate(), Err(ValidationError::Missing("question_id")));

    let mut missing_answer = valid.clone();
    missing_answer.answer = None;
    assert_eq!(missing_answer.validate(), Err(ValidationError::Missing("answer")));

    let mut empty_choice = valid.clone();
    empty_choice.answer = Some(v1::OwnerQuestionAnswer {
        kind: Some(v1::owner_question_answer::Kind::Choice(String::new())),
    });
    assert_eq!(empty_choice.validate(), Err(ValidationError::Missing("answer.choice")));

    let mut empty_per_item = valid;
    empty_per_item.answer = Some(v1::OwnerQuestionAnswer {
        kind: Some(v1::owner_question_answer::Kind::PerItem(
            v1::OwnerQuestionPerItemAnswer {
                choices: Default::default(),
            },
        )),
    });
    assert_eq!(
        empty_per_item.validate(),
        Err(ValidationError::Missing("answer.per_item.choices"))
    );
}

#[test]
fn stop_requires_a_generation_guard() {
    let mut stop = v1::StopTurnRequest {
        instance_id: "main".into(),
        generation_id: "generation".into(),
    };
    stop.validate().unwrap();
    stop.generation_id.clear();
    assert_eq!(stop.validate(), Err(ValidationError::Missing("generation_id")));
}

#[test]
fn set_description_checklist_item_requires_work_item_id_and_positive_line() {
    let valid = v1::SetDescriptionChecklistItemRequest {
        work_item_id: "task-1".into(),
        line: 2,
        checked: true,
        seen_description: "# Heading\n- [ ] first\n- [ ] second\n".into(),
    };
    valid.validate().unwrap();

    let mut missing_id = valid.clone();
    missing_id.work_item_id.clear();
    assert_eq!(missing_id.validate(), Err(ValidationError::Missing("work_item_id")));

    let mut control_id = valid.clone();
    control_id.work_item_id = "task\n1".into();
    assert_eq!(control_id.validate(), Err(ValidationError::Invalid("work_item_id")));

    let mut zero_line = valid;
    zero_line.line = 0;
    assert_eq!(zero_line.validate(), Err(ValidationError::Invalid("line")));
}

#[test]
fn runbook_requests_validate_ids_reasons_and_signing_facts() {
    let mut watch = v1::WatchRunbookRequest {
        work_item_id: "task_1".into(),
        resume_cursor: Some(v1::Cursor {
            epoch_id: "ep-1".into(),
            seq: 2,
        }),
    };
    watch.validate().unwrap();
    watch.resume_cursor.as_mut().unwrap().epoch_id.clear();
    assert_eq!(watch.validate(), Err(ValidationError::Missing("epoch_id")));

    let mut check = v1::RunCheckRequest {
        work_item_id: "task_1".into(),
        step_id: String::new(),
        reason: v1::RunbookCheckReason::TerminalCommandFinished as i32,
    };
    check.validate().unwrap();
    check.step_id = "s5".into();
    check.validate().unwrap();
    check.reason = v1::RunbookCheckReason::Unspecified as i32;
    assert_eq!(check.validate(), Err(ValidationError::Missing("reason")));
    check.reason = 99;
    assert_eq!(check.validate(), Err(ValidationError::Unsupported("reason")));

    let mut signing = v1::RecordLocalSigningCheckRequest {
        work_item_id: "task_1".into(),
        step_id: "signing-files".into(),
        facts: Some(v1::LocalSigningFacts {
            cert_subject_cn: "Apple Distribution: Spinyfin".into(),
            cert_team_id: "6ZYE3S7J62".into(),
            cert_sha1_hex: "deadbeef".into(),
            cert_not_after_ms: 1_900_000_000_000,
            profile_name: "Boss iOS App Store".into(),
            profile_uuid: "uuid-1".into(),
            profile_team_id: "6ZYE3S7J62".into(),
            profile_app_id: "6ZYE3S7J62.dev.spinyfin.bossios".into(),
            profile_get_task_allow: false,
            profile_device_count: 0,
            profile_cert_sha1s: vec!["deadbeef".into()],
            profile_expires_at_ms: 1_900_000_000_000,
        }),
    };
    signing.validate().unwrap();
    signing.facts.as_mut().unwrap().cert_sha1_hex.clear();
    assert_eq!(signing.validate(), Err(ValidationError::Missing("facts.cert_sha1_hex")));
    signing.facts = None;
    assert_eq!(signing.validate(), Err(ValidationError::Missing("facts")));

    let approve = v1::ApproveStepActionRequest {
        work_item_id: "task_1".into(),
        step_id: "enable-and-build".into(),
        proposal_sha256: String::new(),
    };
    assert_eq!(approve.validate(), Err(ValidationError::Missing("proposal_sha256")));
}
