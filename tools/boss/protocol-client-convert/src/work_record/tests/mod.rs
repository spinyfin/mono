mod fixtures;

use boss_protocol::WorkItem;
use boss_protocol_client_operator::v1 as proto;

use self::fixtures::{
    bare_product, bare_project, bare_task, every_branch_naming, every_creation_trigger, every_navigator_action,
    every_navigator_reason, every_navigator_wait, every_operator_answer_type, every_project_design_doc_state,
    every_resolved_design_doc_kind, every_work_provenance_part, every_work_provenance_source, full_product,
    full_project, full_task,
};
use super::board::{
    design_plan_merge_signoff_state_from_proto, design_plan_merge_signoff_state_to_proto,
    non_blocking_finding_route_action_from_proto, non_blocking_finding_route_action_to_proto,
    reasoning_mode_from_proto, reasoning_mode_to_proto, review_section_from_proto, review_section_to_proto,
    task_ci_overall_state_from_proto, task_ci_overall_state_to_proto, task_status_from_proto, task_status_to_proto,
};
use super::catalog::{
    branch_naming_from_proto, branch_naming_to_proto, project_design_doc_state_from_proto,
    project_design_doc_state_to_proto, project_status_from_proto, project_status_to_proto, redaction_kind_from_proto,
    redaction_kind_to_proto, resolved_design_doc_kind_from_proto, resolved_design_doc_kind_to_proto,
    template_policy_from_proto, template_policy_to_proto, trailer_policy_from_proto, trailer_policy_to_proto,
};
use super::merge::{
    merge_head_bounce_reason_from_proto, merge_head_bounce_reason_to_proto, merge_popover_stage_from_proto,
    merge_popover_stage_to_proto, merge_request_end_reason_from_proto, merge_request_end_reason_to_proto,
};
use super::navigator::{
    navigator_action_from_proto, navigator_action_to_proto, navigator_activity_kind_from_proto,
    navigator_activity_kind_to_proto, navigator_command_kind_from_proto, navigator_command_kind_to_proto,
    navigator_detail_from_proto, navigator_detail_to_proto, navigator_human_action_from_proto,
    navigator_human_action_to_proto, navigator_reason_from_proto, navigator_reason_to_proto,
    navigator_section_from_proto, navigator_section_to_proto, navigator_wait_from_proto, navigator_wait_to_proto,
};
use super::provenance::{
    creation_trigger_from_proto, creation_trigger_to_proto, trigger_split_step_from_proto, trigger_split_step_to_proto,
    work_provenance_availability_from_proto, work_provenance_availability_to_proto,
    work_provenance_creator_kind_from_proto, work_provenance_creator_kind_to_proto, work_provenance_part_from_proto,
    work_provenance_part_to_proto, work_provenance_source_from_proto, work_provenance_source_to_proto,
};
use super::question::{
    choice_disposition_from_proto, choice_disposition_to_proto, operator_answer_type_from_proto,
    operator_answer_type_to_proto, operator_question_provenance_origin_from_proto,
    operator_question_provenance_origin_to_proto,
};
use super::{work_item_from_proto, work_item_to_proto};
use crate::{ConvertError, assert_enum_round_trips};

#[test]
fn every_work_item_variant_round_trips_with_and_without_optional_fields() {
    let items = [
        WorkItem::Product(bare_product()),
        WorkItem::Product(full_product()),
        WorkItem::Project(bare_project()),
        WorkItem::Project(full_project()),
        WorkItem::Task(bare_task()),
        WorkItem::Task(full_task()),
        WorkItem::Chore(bare_task()),
        WorkItem::Chore(full_task()),
    ];
    for item in items {
        let decoded = work_item_from_proto(work_item_to_proto(&item)).unwrap();
        // `WorkItem` has no `PartialEq`; its `Debug` form names every field.
        assert_eq!(format!("{decoded:?}"), format!("{item:?}"));
    }
}

#[test]
fn every_data_carrying_variant_round_trips() {
    for value in every_branch_naming() {
        let decoded = branch_naming_from_proto(branch_naming_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_operator_answer_type() {
        let decoded = operator_answer_type_from_proto(operator_answer_type_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_navigator_action() {
        let decoded = navigator_action_from_proto(navigator_action_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_navigator_reason() {
        let decoded = navigator_reason_from_proto(navigator_reason_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_navigator_wait() {
        let decoded = navigator_wait_from_proto(navigator_wait_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_project_design_doc_state() {
        let decoded = project_design_doc_state_from_proto(project_design_doc_state_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_resolved_design_doc_kind() {
        let decoded = resolved_design_doc_kind_from_proto(resolved_design_doc_kind_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_work_provenance_part() {
        let decoded = work_provenance_part_from_proto(work_provenance_part_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_work_provenance_source() {
        let decoded = work_provenance_source_from_proto(work_provenance_source_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
    for value in every_creation_trigger() {
        let decoded = creation_trigger_from_proto(creation_trigger_to_proto(value.clone())).unwrap();
        assert_eq!(decoded, value);
    }
}

#[test]
fn every_declared_enum_value_round_trips_and_unspecified_is_refused() {
    assert_enum_round_trips(trailer_policy_from_proto, trailer_policy_to_proto);
    assert_enum_round_trips(redaction_kind_from_proto, redaction_kind_to_proto);
    assert_enum_round_trips(template_policy_from_proto, template_policy_to_proto);
    assert_enum_round_trips(project_status_from_proto, project_status_to_proto);
    assert_enum_round_trips(choice_disposition_from_proto, choice_disposition_to_proto);
    assert_enum_round_trips(
        operator_question_provenance_origin_from_proto,
        operator_question_provenance_origin_to_proto,
    );
    assert_enum_round_trips(task_status_from_proto, task_status_to_proto);
    assert_enum_round_trips(merge_head_bounce_reason_from_proto, merge_head_bounce_reason_to_proto);
    assert_enum_round_trips(navigator_human_action_from_proto, navigator_human_action_to_proto);
    assert_enum_round_trips(navigator_command_kind_from_proto, navigator_command_kind_to_proto);
    assert_enum_round_trips(navigator_detail_from_proto, navigator_detail_to_proto);
    assert_enum_round_trips(navigator_activity_kind_from_proto, navigator_activity_kind_to_proto);
    assert_enum_round_trips(navigator_section_from_proto, navigator_section_to_proto);
    assert_enum_round_trips(reasoning_mode_from_proto, reasoning_mode_to_proto);
    assert_enum_round_trips(
        non_blocking_finding_route_action_from_proto,
        non_blocking_finding_route_action_to_proto,
    );
    assert_enum_round_trips(review_section_from_proto, review_section_to_proto);
    assert_enum_round_trips(task_ci_overall_state_from_proto, task_ci_overall_state_to_proto);
    assert_enum_round_trips(merge_popover_stage_from_proto, merge_popover_stage_to_proto);
    assert_enum_round_trips(merge_request_end_reason_from_proto, merge_request_end_reason_to_proto);
    assert_enum_round_trips(
        design_plan_merge_signoff_state_from_proto,
        design_plan_merge_signoff_state_to_proto,
    );
    assert_enum_round_trips(
        work_provenance_creator_kind_from_proto,
        work_provenance_creator_kind_to_proto,
    );
    assert_enum_round_trips(
        work_provenance_availability_from_proto,
        work_provenance_availability_to_proto,
    );
    assert_enum_round_trips(trigger_split_step_from_proto, trigger_split_step_to_proto);
}

#[test]
fn a_work_record_without_a_variant_is_refused() {
    assert_eq!(
        work_item_from_proto(proto::WorkRecord { variant: None }).unwrap_err(),
        ConvertError::MissingField("work_record.variant")
    );
}
