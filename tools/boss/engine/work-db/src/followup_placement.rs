//! Shared placement rule for accepted follow-ups and candidates.
//!
//! A worker's `proposed_work_kind = "chore"` describes size, not placement:
//! when the origin belongs to a project and the product does not change, the
//! accepted item stays a project task in that project unless whoever accepts
//! deliberately leaves the project (`no_project`), picks another project, or
//! shapes the item as a new project.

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
    /// Whether the caller explicitly named a target product override.
    #[builder(default)]
    pub product_overridden: bool,
}

/// Resolve the originating task's project through its revision chain.
///
/// New revisions copy `project_id` from their chain root at insert time, but
/// legacy rows or post-creation moves can leave a revision row with `NULL` or a
/// stale `project_id`. Walking `chain_root` ensures a follow-up proposed from a
/// revision, review, or fix run inherits the project of the task it revises.
pub(crate) fn resolve_origin_project_in_tx(conn: &Connection, origin: &Task) -> Result<Option<String>> {
    if origin.kind == TaskKind::Revision {
        let root_id = chain_root(conn, &origin.id)?;
        if root_id != origin.id
            && let Some(root) = query_task(conn, &root_id)?
        {
            return Ok(root.project_id);
        }
    }
    Ok(origin.project_id.clone())
}

/// Return `Some(project_id)` only when `project_id` names an existing,
/// non-archived project in `product_id`. Used by shape normalization so its
/// summary matches [`resolve_followup_placement_in_tx`].
pub(crate) fn inheritable_origin_project_in_tx(
    conn: &Connection,
    origin_project_id: Option<&str>,
    product_id: &str,
) -> Result<Option<String>> {
    let Some(project_id) = origin_project_id.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Some(project) = query_project(conn, project_id)? else {
        return Ok(None);
    };
    if project.product_id != product_id || project.status == ProjectStatus::Archived {
        return Ok(None);
    }
    Ok(Some(project_id.to_owned()))
}

/// Resolve where an accepted follow-up or candidate is created.
pub(crate) fn resolve_followup_placement_in_tx(
    conn: &Connection,
    req: FollowupPlacementRequest<'_>,
) -> Result<ResolvedFollowupPlacement> {
    let explicit_project_id = match req.explicit_project_id.map(str::trim) {
        Some("") => bail!("project_id override cannot be empty; pass no_project: true to place outside any project"),
        other => other,
    };
    let override_kind = req.override_work_kind.map(str::trim).filter(|s| !s.is_empty());
    let proposed_kind = req.proposed_work_kind.map(str::trim).filter(|s| !s.is_empty());
    let effective_kind = override_kind.or(proposed_kind);

    if req.no_project && explicit_project_id.is_some() {
        bail!("cannot combine no_project with an explicit project_id");
    }
    if req.no_project && matches!(override_kind, Some("task" | "project")) {
        bail!(
            "cannot combine no_project with work_kind = {:?}",
            override_kind.unwrap_or_default()
        );
    }
    if explicit_project_id.is_some() && override_kind == Some("project") {
        bail!("cannot combine work_kind = \"project\" with an explicit project_id");
    }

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
    if let Some(project_id) = explicit_project_id {
        let project = query_project(conn, project_id)?
            .with_context(|| format!("re-parent target project {project_id} does not exist"))?;
        if project.product_id != req.target_product_id {
            bail!(
                "re-parent target project {project_id} belongs to product {}, not {}",
                project.product_id,
                req.target_product_id
            );
        }
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::ProjectTask {
                project_id: project_id.to_owned(),
            },
            reason_note: None,
        });
    }

    // 3. New-project shape creates a project with a design seed.
    if effective_kind == Some("project") {
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::NewProject,
            reason_note: None,
        });
    }

    // 4. Changing products without an explicit project creates a chore in the
    //    target product, unless the caller explicitly asked for a `task`
    //    (which requires an explicit project in the destination product).
    let product_changed = req.product_overridden && req.target_product_id != req.origin_product_id;
    if product_changed {
        if effective_kind == Some("task") && override_kind == Some("task") {
            bail!(
                "re-parenting to product {} as a task requires an explicit project_id",
                req.target_product_id
            );
        }
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: None,
        });
    }
    if req.product_overridden && req.target_product_id == req.origin_product_id {
        // Explicit same-product override without project_id: legacy callers
        // echo the origin product back, so fall through to normal origin
        // project inheritance below.
    } else if req.target_product_id != req.origin_product_id {
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: None,
        });
    }

    // 5. Same product: preserve the origin's project regardless of whether the
    //    proposal/override said `chore`, `task`, or nothing. Fall back to a
    //    chore with an explicit reason if that project is archived or missing.
    let Some(project_id) = req.origin_project_id.filter(|s| !s.is_empty()) else {
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: None,
        });
    };
    let Some(project) = query_project(conn, project_id)? else {
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: Some(format!(
                "origin project {project_id} no longer exists; created as chore"
            )),
        });
    };
    if project.product_id != req.target_product_id {
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: None,
        });
    }
    if project.status == ProjectStatus::Archived {
        return Ok(ResolvedFollowupPlacement {
            placement: FollowupPlacement::Chore,
            reason_note: Some(format!(
                "origin project {} ({}) is archived; created as chore",
                project.name, project.id
            )),
        });
    }

    Ok(ResolvedFollowupPlacement {
        placement: FollowupPlacement::ProjectTask { project_id: project.id },
        reason_note: None,
    })
}
