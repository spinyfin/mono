//! Products, projects, and the values they carry.

use boss_protocol::{
    BranchNaming, EditorialRules, Product, Project, ProjectDesignDocState, ProjectStatus, RedactionKind, RedactionRule,
    ResolvedDesignDoc, ResolvedDesignDocKind, TemplatePolicy, TrailerPolicy,
};
use boss_protocol_client_operator::v1 as proto;

use super::json_from_proto;
use crate::ConvertError;

pub(super) fn product_to_proto(value: Product) -> proto::WorkRecordProduct {
    let Product {
        id,
        created_at,
        description,
        name,
        slug,
        status,
        updated_at,
        last_status_actor,
        status_basis,
        default_model,
        default_driver,
        design_repo,
        dispatch_preamble,
        design_guidance,
        docs_repo,
        editorial_rules,
        external_tracker_config,
        external_tracker_kind,
        repo_remote_url,
        worker_branch_prefix,
        merge_mechanism,
    } = value;
    proto::WorkRecordProduct {
        id,
        created_at,
        description,
        name,
        slug,
        status,
        updated_at,
        last_status_actor,
        status_basis,
        default_model,
        default_driver,
        design_repo,
        dispatch_preamble,
        design_guidance,
        docs_repo,
        editorial_rules: editorial_rules.map(editorial_rules_to_proto),
        external_tracker_config_json: external_tracker_config.map(|value| value.to_string()),
        external_tracker_kind,
        repo_remote_url,
        worker_branch_prefix,
        merge_mechanism,
    }
}

pub(super) fn product_from_proto(value: proto::WorkRecordProduct) -> Result<Product, ConvertError> {
    let proto::WorkRecordProduct {
        id,
        created_at,
        description,
        name,
        slug,
        status,
        updated_at,
        last_status_actor,
        status_basis,
        default_model,
        default_driver,
        design_repo,
        dispatch_preamble,
        design_guidance,
        docs_repo,
        editorial_rules,
        external_tracker_config_json,
        external_tracker_kind,
        repo_remote_url,
        worker_branch_prefix,
        merge_mechanism,
    } = value;
    Ok(Product {
        id,
        created_at,
        description,
        name,
        slug,
        status,
        updated_at,
        last_status_actor,
        status_basis,
        default_model,
        default_driver,
        design_repo,
        dispatch_preamble,
        design_guidance,
        docs_repo,
        editorial_rules: editorial_rules.map(editorial_rules_from_proto).transpose()?,
        external_tracker_config: external_tracker_config_json
            .map(|value| json_from_proto("external_tracker_config_json", &value))
            .transpose()?,
        external_tracker_kind,
        repo_remote_url,
        worker_branch_prefix,
        merge_mechanism,
    })
}

pub(super) fn editorial_rules_to_proto(value: EditorialRules) -> proto::WorkRecordEditorialRules {
    let EditorialRules {
        branch_naming,
        commit_trailer_policy,
        redactions,
        template_policy,
        instructions,
    } = value;
    proto::WorkRecordEditorialRules {
        branch_naming: Some(branch_naming_to_proto(branch_naming)),
        commit_trailer_policy: trailer_policy_to_proto(commit_trailer_policy) as i32,
        redactions: redactions.into_iter().map(redaction_rule_to_proto).collect(),
        template_policy: template_policy_to_proto(template_policy) as i32,
        instructions,
    }
}

pub(super) fn editorial_rules_from_proto(
    value: proto::WorkRecordEditorialRules,
) -> Result<EditorialRules, ConvertError> {
    let proto::WorkRecordEditorialRules {
        branch_naming,
        commit_trailer_policy,
        redactions,
        template_policy,
        instructions,
    } = value;
    Ok(EditorialRules {
        branch_naming: branch_naming_from_proto(branch_naming.ok_or(ConvertError::MissingField("branch_naming"))?)?,
        commit_trailer_policy: trailer_policy_from_proto(commit_trailer_policy)?,
        redactions: redactions
            .into_iter()
            .map(redaction_rule_from_proto)
            .collect::<Result<_, _>>()?,
        template_policy: template_policy_from_proto(template_policy)?,
        instructions,
    })
}

pub(super) fn branch_naming_to_proto(value: BranchNaming) -> proto::WorkRecordBranchNaming {
    use proto::work_record_branch_naming::Variant;
    let variant = match value {
        BranchNaming::BossExecPrefix => Variant::BossExecPrefix(proto::WorkRecordUnit {}),
        BranchNaming::OpaqueHash => Variant::OpaqueHash(proto::WorkRecordUnit {}),
        BranchNaming::CustomPrefix { prefix } => {
            Variant::CustomPrefix(proto::WorkRecordBranchNamingCustomPrefix { prefix })
        }
    };
    proto::WorkRecordBranchNaming { variant: Some(variant) }
}

pub(super) fn branch_naming_from_proto(value: proto::WorkRecordBranchNaming) -> Result<BranchNaming, ConvertError> {
    use proto::work_record_branch_naming::Variant;
    let variant = value
        .variant
        .ok_or(ConvertError::MissingField("work_record_branch_naming.variant"))?;
    Ok(match variant {
        Variant::BossExecPrefix(proto::WorkRecordUnit {}) => BranchNaming::BossExecPrefix,
        Variant::OpaqueHash(proto::WorkRecordUnit {}) => BranchNaming::OpaqueHash,
        Variant::CustomPrefix(proto::WorkRecordBranchNamingCustomPrefix { prefix }) => {
            BranchNaming::CustomPrefix { prefix }
        }
    })
}

proto_enum!(
    trailer_policy_to_proto,
    trailer_policy_from_proto,
    TrailerPolicy,
    WorkRecordTrailerPolicy,
    [Default, NoAiTrailer]
);

pub(super) fn redaction_rule_to_proto(value: RedactionRule) -> proto::WorkRecordRedactionRule {
    let RedactionRule {
        kind,
        pattern,
        replacement,
    } = value;
    proto::WorkRecordRedactionRule {
        kind: redaction_kind_to_proto(kind) as i32,
        pattern,
        replacement,
    }
}

pub(super) fn redaction_rule_from_proto(value: proto::WorkRecordRedactionRule) -> Result<RedactionRule, ConvertError> {
    let proto::WorkRecordRedactionRule {
        kind,
        pattern,
        replacement,
    } = value;
    Ok(RedactionRule {
        kind: redaction_kind_from_proto(kind)?,
        pattern,
        replacement,
    })
}

proto_enum!(
    redaction_kind_to_proto,
    redaction_kind_from_proto,
    RedactionKind,
    WorkRecordRedactionKind,
    [Rewrite, Block]
);

proto_enum!(
    template_policy_to_proto,
    template_policy_from_proto,
    TemplatePolicy,
    WorkRecordTemplatePolicy,
    [Off, Advise, Enforce]
);

pub(super) fn project_to_proto(value: Project) -> proto::WorkRecordProject {
    let Project {
        id,
        short_id,
        product_id,
        created_at,
        description,
        goal,
        last_status_actor,
        status_basis,
        name,
        priority,
        slug,
        status,
        updated_at,
        design_doc_branch,
        design_doc_path,
        design_doc_repo_remote_url,
        parked_at,
        parked_by,
        parked_reason,
        parked_via,
    } = value;
    proto::WorkRecordProject {
        id,
        short_id,
        product_id,
        created_at,
        description,
        goal,
        last_status_actor,
        status_basis,
        name,
        priority,
        slug,
        status: project_status_to_proto(status) as i32,
        updated_at,
        design_doc_branch,
        design_doc_path,
        design_doc_repo_remote_url,
        parked_at,
        parked_by,
        parked_reason,
        parked_via,
    }
}

pub(super) fn project_from_proto(value: proto::WorkRecordProject) -> Result<Project, ConvertError> {
    let proto::WorkRecordProject {
        id,
        short_id,
        product_id,
        created_at,
        description,
        goal,
        last_status_actor,
        status_basis,
        name,
        priority,
        slug,
        status,
        updated_at,
        design_doc_branch,
        design_doc_path,
        design_doc_repo_remote_url,
        parked_at,
        parked_by,
        parked_reason,
        parked_via,
    } = value;
    Ok(Project {
        id,
        short_id,
        product_id,
        created_at,
        description,
        goal,
        last_status_actor,
        status_basis,
        name,
        priority,
        slug,
        status: project_status_from_proto(status)?,
        updated_at,
        design_doc_branch,
        design_doc_path,
        design_doc_repo_remote_url,
        parked_at,
        parked_by,
        parked_reason,
        parked_via,
    })
}

proto_enum!(
    project_status_to_proto,
    project_status_from_proto,
    ProjectStatus,
    WorkRecordProjectStatus,
    [Planned, Active, Blocked, Done, Archived]
);

pub(super) fn project_design_doc_state_to_proto(
    value: ProjectDesignDocState,
) -> proto::WorkRecordProjectDesignDocState {
    use proto::work_record_project_design_doc_state::Variant;
    let variant = match value {
        ProjectDesignDocState::NotSet => Variant::NotSet(proto::WorkRecordUnit {}),
        ProjectDesignDocState::Resolved {
            resolved,
            workspace_path,
            web_url,
            raw_content_url,
        } => Variant::Resolved(proto::WorkRecordProjectDesignDocStateResolved {
            resolved: Some(resolved_design_doc_to_proto(resolved)),
            workspace_path,
            web_url,
            raw_content_url,
        }),
        ProjectDesignDocState::Broken { reason } => {
            Variant::Broken(proto::WorkRecordProjectDesignDocStateBroken { reason })
        }
    };
    proto::WorkRecordProjectDesignDocState { variant: Some(variant) }
}

pub(super) fn project_design_doc_state_from_proto(
    value: proto::WorkRecordProjectDesignDocState,
) -> Result<ProjectDesignDocState, ConvertError> {
    use proto::work_record_project_design_doc_state::Variant;
    let variant = value.variant.ok_or(ConvertError::MissingField(
        "work_record_project_design_doc_state.variant",
    ))?;
    Ok(match variant {
        Variant::NotSet(proto::WorkRecordUnit {}) => ProjectDesignDocState::NotSet,
        Variant::Resolved(proto::WorkRecordProjectDesignDocStateResolved {
            resolved,
            workspace_path,
            web_url,
            raw_content_url,
        }) => ProjectDesignDocState::Resolved {
            resolved: resolved_design_doc_from_proto(resolved.ok_or(ConvertError::MissingField("resolved"))?)?,
            workspace_path,
            web_url,
            raw_content_url,
        },
        Variant::Broken(proto::WorkRecordProjectDesignDocStateBroken { reason }) => {
            ProjectDesignDocState::Broken { reason }
        }
    })
}

pub(super) fn resolved_design_doc_to_proto(value: ResolvedDesignDoc) -> proto::WorkRecordResolvedDesignDoc {
    let ResolvedDesignDoc {
        branch,
        fetch_ref,
        kind,
        path,
        repo_remote_url,
    } = value;
    proto::WorkRecordResolvedDesignDoc {
        branch,
        fetch_ref,
        kind: Some(resolved_design_doc_kind_to_proto(kind)),
        path,
        repo_remote_url,
    }
}

pub(super) fn resolved_design_doc_from_proto(
    value: proto::WorkRecordResolvedDesignDoc,
) -> Result<ResolvedDesignDoc, ConvertError> {
    let proto::WorkRecordResolvedDesignDoc {
        branch,
        fetch_ref,
        kind,
        path,
        repo_remote_url,
    } = value;
    Ok(ResolvedDesignDoc {
        branch,
        fetch_ref,
        kind: resolved_design_doc_kind_from_proto(kind.ok_or(ConvertError::MissingField("kind"))?)?,
        path,
        repo_remote_url,
    })
}

pub(super) fn resolved_design_doc_kind_to_proto(
    value: ResolvedDesignDocKind,
) -> proto::WorkRecordResolvedDesignDocKind {
    use proto::work_record_resolved_design_doc_kind::Variant;
    let variant = match value {
        ResolvedDesignDocKind::SameProduct { product_id } => {
            Variant::SameProduct(proto::WorkRecordResolvedDesignDocKindSameProduct { product_id })
        }
        ResolvedDesignDocKind::OtherProduct { product_id } => {
            Variant::OtherProduct(proto::WorkRecordResolvedDesignDocKindOtherProduct { product_id })
        }
        ResolvedDesignDocKind::External => Variant::External(proto::WorkRecordUnit {}),
    };
    proto::WorkRecordResolvedDesignDocKind { variant: Some(variant) }
}

pub(super) fn resolved_design_doc_kind_from_proto(
    value: proto::WorkRecordResolvedDesignDocKind,
) -> Result<ResolvedDesignDocKind, ConvertError> {
    use proto::work_record_resolved_design_doc_kind::Variant;
    let variant = value.variant.ok_or(ConvertError::MissingField(
        "work_record_resolved_design_doc_kind.variant",
    ))?;
    Ok(match variant {
        Variant::SameProduct(proto::WorkRecordResolvedDesignDocKindSameProduct { product_id }) => {
            ResolvedDesignDocKind::SameProduct { product_id }
        }
        Variant::OtherProduct(proto::WorkRecordResolvedDesignDocKindOtherProduct { product_id }) => {
            ResolvedDesignDocKind::OtherProduct { product_id }
        }
        Variant::External(proto::WorkRecordUnit {}) => ResolvedDesignDocKind::External,
    })
}
