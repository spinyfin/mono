//! Shared placement rule for accepted follow-ups and candidates.
//!
//! A worker's `proposed_work_kind = "chore"` describes size, not placement:
//! when the origin belongs to a project and the product does not change, the
//! accepted item stays a project task in that project unless whoever accepts
//! deliberately leaves the project (`no_project`), picks another project, or
//! shapes the item as a new project.
//!
//! The `followup_keep_origin_project` flag (default on) is the kill switch for
//! this rule. Off restores the previous placement, where a `chore` leaves the
//! project. Explicit accept-time choices (`no_project`, a candidate's chosen
//! project) are honoured either way.

use super::*;
use boss_protocol::ProjectStatus;

/// Where an accepted follow-up or candidate should be materialized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FollowupPlacement {
    /// Create a new project with a design seed task.
    NewProject,
    /// Create a `project_task` inside an existing project.
    ProjectTask { project_id: String },
    /// Create a standalone product-level chore outside any project.
    Chore,
}

/// Output of [`resolve_followup_placement_in_tx`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedFollowupPlacement {
    pub placement: FollowupPlacement,
    /// Explanation to record in `decision_reason` when placement explicitly
    /// departed from the origin's project or fell back because that project is
    /// unavailable/archived.
    pub reason_note: Option<String>,
}

/// Inputs to the single shared placement rule across every accept path:
/// human follow-up accept, background coordinator accept, forwarded decision
/// card, and candidate acceptance (human or owner RAISE).
#[derive(Debug, Clone, Copy, bon::Builder)]
pub(crate) struct FollowupPlacementRequest<'a> {
    pub origin_product_id: &'a str,
    /// Origin's project already resolved through its revision chain via
    /// [`resolve_origin_project_in_tx`].
    pub origin_project_id: Option<&'a str>,
    pub target_product_id: &'a str,
    /// The proposal/candidate's own stored work kind (`task` | `chore` | `project`).
    /// Never causes an item to leave its origin's project.
    pub proposed_work_kind: Option<&'a str>,
    /// An explicit accept-time work-kind override (from the human, coordinator,
    /// or `followup_shape::normalize`). `Some("chore")` alone never leaves an
    /// inherited project — `no_project` is required for that.
    pub override_work_kind: Option<&'a str>,
    /// Explicit target project override.
    pub explicit_project_id: Option<&'a str>,
    /// Explicit opt-out to leave any project and create a standalone chore.
    #[builder(default)]
    pub no_project: bool,
    /// The accepter named a product, even if it is the origin's own. Only the
    /// kill-switch-off placement distinguishes this from a product change.
    #[builder(default)]
    pub product_overridden: bool,
}

/// The project an accepted item inherits when the accepter names none.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct InheritedProject {
    pub project_id: Option<String>,
    /// Why the origin's project could not be inherited.
    pub reason_note: Option<String>,
}

/// Whether the `followup_keep_origin_project` flag is on.
pub(crate) fn keep_origin_project_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [boss_feature_flags::FOLLOWUP_KEEP_ORIGIN_PROJECT_FLAG],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Resolve the originating task's project through its revision chain.
///
/// New revisions copy `project_id` from their chain root at insert time, but
/// legacy rows or post-creation moves can leave a revision row with `NULL` or a
/// stale `project_id`. Walking `chain_root` ensures a follow-up proposed from a
/// revision, review, or fix run inherits the project of the task it revises.
/// With the kill switch off, the origin row's own `project_id` is used.
pub(crate) fn resolve_origin_project_in_tx(conn: &Connection, origin: &Task) -> Result<Option<String>> {
    if origin.kind == TaskKind::Revision && keep_origin_project_enabled(conn)? {
        let root_id = chain_root(conn, &origin.id)?;
        if root_id != origin.id
            && let Some(root) = query_task(conn, &root_id)?
        {
            return Ok(root.project_id);
        }
    }
    Ok(origin.project_id.clone())
}

/// Refuse contradictory placement overrides. Shared by the placement resolver
/// and by shape normalization, which must check them before it rewrites the
/// requested work kind.
pub(crate) fn validate_placement_overrides(conn: &Connection, req: &FollowupPlacementRequest<'_>) -> Result<()> {
    let keep_origin_project = keep_origin_project_enabled(conn)?;
    let explicit_project_id = match req.explicit_project_id.map(str::trim) {
        Some("") => bail!("project_id override cannot be empty; pass no_project: true to place outside any project"),
        other => other,
    };
    let override_kind = req.override_work_kind.map(str::trim).filter(|s| !s.is_empty());

    if req.no_project && explicit_project_id.is_some() {
        bail!("cannot combine no_project with an explicit project_id");
    }
    if req.no_project && matches!(override_kind, Some("task" | "project")) {
        bail!(
            "cannot combine no_project with work_kind = {:?}",
            override_kind.unwrap_or_default()
        );
    }
    if keep_origin_project && explicit_project_id.is_some() && override_kind == Some("project") {
        bail!("cannot combine work_kind = \"project\" with an explicit project_id");
    }
    // A `task` moved to another product needs a project there. With the kill
    // switch off, a proposed `task` and a same-product override count too.
    let (requested_kind, moved) = if keep_origin_project {
        (override_kind, req.target_product_id != req.origin_product_id)
    } else {
        let proposed_kind = req.proposed_work_kind.map(str::trim).filter(|s| !s.is_empty());
        (override_kind.or(proposed_kind), req.product_overridden)
    };
    if moved && explicit_project_id.is_none() && !req.no_project && requested_kind == Some("task") {
        bail!(
            "re-parenting to product {} as a task requires an explicit project_id",
            req.target_product_id
        );
    }
    Ok(())
}

/// Decide which project, if any, an item inherits from its origin. Changing
/// products never inherits; a missing or archived project is reported in the
/// returned note.
pub(crate) fn inherited_project_in_tx(
    conn: &Connection,
    req: &FollowupPlacementRequest<'_>,
) -> Result<InheritedProject> {
    let origin_project_id = req.origin_project_id.filter(|s| !s.is_empty());
    if !keep_origin_project_enabled(conn)? {
        return Ok(InheritedProject {
            project_id: origin_project_id.filter(|_| !req.product_overridden).map(str::to_owned),
            reason_note: None,
        });
    }
    let Some(project_id) = origin_project_id.filter(|_| req.target_product_id == req.origin_product_id) else {
        return Ok(InheritedProject::default());
    };
    let Some(project) = query_project(conn, project_id)? else {
        return Ok(InheritedProject {
            project_id: None,
            reason_note: Some(format!(
                "origin project {project_id} no longer exists; created as chore"
            )),
        });
    };
    if project.product_id != req.target_product_id {
        return Ok(InheritedProject::default());
    }
    if project.status == ProjectStatus::Archived {
        return Ok(InheritedProject {
            project_id: None,
            reason_note: Some(format!(
                "origin project {} ({}) is archived; created as chore",
                project.name, project.id
            )),
        });
    }
    Ok(InheritedProject {
        project_id: Some(project.id),
        reason_note: None,
    })
}

/// Resolve where an accepted follow-up or candidate is created.
pub(crate) fn resolve_followup_placement_in_tx(
    conn: &Connection,
    req: FollowupPlacementRequest<'_>,
) -> Result<ResolvedFollowupPlacement> {
    validate_placement_overrides(conn, &req)?;
    let keep_origin_project = keep_origin_project_enabled(conn)?;
    let override_kind = req.override_work_kind.map(str::trim).filter(|s| !s.is_empty());
    let proposed_kind = req.proposed_work_kind.map(str::trim).filter(|s| !s.is_empty());
    let effective_kind = override_kind.or(proposed_kind);
    // Before the kill switch's rule, a `chore` always left the project.
    let chore_leaves_project = !keep_origin_project && effective_kind == Some("chore");
    let placed = |placement| ResolvedFollowupPlacement {
        placement,
        reason_note: None,
    };

    // 1. Explicit opt-out of any project wins (when compatible with override_kind).
    if req.no_project {
        let note = match req.origin_project_id.filter(|s| !s.is_empty()) {
            Some(_) => "re-parented to no project (no_project)".to_owned(),
            None => "explicitly placed with no project (no_project)".to_owned(),
        };
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: Some(note),
        });
    }

    // 2. Explicit target project wins over proposed `project` shape and origin.
    if let Some(project_id) = req.explicit_project_id.map(str::trim) {
        let project = query_project(conn, project_id)?
            .with_context(|| format!("re-parent target project {project_id} does not exist"))?;
        if project.product_id != req.target_product_id {
            bail!(
                "re-parent target project {project_id} belongs to product {}, not {}",
                project.product_id,
                req.target_product_id
            );
        }
        if !keep_origin_project && effective_kind == Some("project") {
            return Ok(placed(FollowupPlacement::NewProject));
        }
        if chore_leaves_project {
            return Ok(placed(FollowupPlacement::Chore));
        }
        return Ok(placed(FollowupPlacement::ProjectTask {
            project_id: project_id.to_owned(),
        }));
    }

    // 3. New-project shape creates a project with a design seed.
    if effective_kind == Some("project") {
        return Ok(placed(FollowupPlacement::NewProject));
    }
    if chore_leaves_project {
        return Ok(placed(FollowupPlacement::Chore));
    }

    // 4. Otherwise inherit the origin's project, or create a chore.
    let inherited = inherited_project_in_tx(conn, &req)?;
    Ok(ResolvedFollowupPlacement {
        placement: match inherited.project_id {
            Some(project_id) => FollowupPlacement::ProjectTask { project_id },
            None => FollowupPlacement::Chore,
        },
        reason_note: inherited.reason_note,
    })
}

/// Placement for an accepted candidate. With the kill switch off and no
/// explicit choice by the accepter, this applies the previous candidate rule:
/// a `project` hint does not create a project, and a design postmortem's
/// project (`postmortem_project_id`) keeps even a `chore`.
pub(crate) fn resolve_candidate_placement_in_tx(
    conn: &Connection,
    mut req: FollowupPlacementRequest<'_>,
    postmortem_project_id: Option<&str>,
) -> Result<ResolvedFollowupPlacement> {
    if keep_origin_project_enabled(conn)? {
        return resolve_followup_placement_in_tx(conn, req);
    }
    if req.no_project || req.explicit_project_id.is_some() {
        req.proposed_work_kind = None;
        return resolve_followup_placement_in_tx(conn, req);
    }
    let chore = postmortem_project_id.is_none() && req.proposed_work_kind == Some("chore");
    Ok(ResolvedFollowupPlacement {
        placement: match req.origin_project_id.filter(|_| !chore) {
            Some(project_id) => FollowupPlacement::ProjectTask {
                project_id: project_id.to_owned(),
            },
            None => FollowupPlacement::Chore,
        },
        reason_note: None,
    })
}
