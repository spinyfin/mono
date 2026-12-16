//! Project dependency inspection, composed from the existing diagnostic reads.
use std::collections::BTreeMap;

use crate::*;

#[derive(serde::Serialize)]
struct ProjectDependencyGraph {
    project_id: String,
    edges: Vec<ProjectDependencyEdge>,
    frontier: Vec<DependencyEdge>,
}

#[derive(serde::Serialize)]
struct ProjectDependencyEdge {
    dependent: DependencyEdge,
    prerequisite: DependencyEdge,
    relation: String,
}

fn endpoint(id: &str, short_id: Option<i64>, name: &str, status: &str, kind: &str, slug: &str) -> DependencyEdge {
    DependencyEdge::builder()
        .id(id)
        .maybe_short_id(short_id)
        .product_slug(slug)
        .name(name)
        .status(status)
        .kind(kind)
        .relation("blocks")
        .build()
}

fn label(item: &DependencyEdge, product_slug: &str) -> String {
    format_dependency_peer_id(item, Some(product_slug))
}

pub(crate) fn format_dependency_peer_id(edge: &DependencyEdge, subject_product_slug: Option<&str>) -> String {
    let id = match edge.short_id {
        Some(n) if edge.id.starts_with("proj_") || edge.kind == "project" => format!("P{n}"),
        other => boss_protocol::short_id_label(other).unwrap_or_else(|| edge.id.clone()),
    };
    match (subject_product_slug, edge.product_slug.as_deref()) {
        (Some(subject), Some(peer)) if !peer.is_empty() && peer != subject => format!("{peer}/{id}"),
        (None, Some(peer)) if !peer.is_empty() => format!("{peer}/{id}"),
        _ => id,
    }
}

pub(crate) fn print_dependency_detail_view(detail: &WorkItemDependencyDetail, subject_product_slug: Option<&str>) {
    println!("Dependencies for {}:", detail.work_item_id);
    if detail.prerequisites.is_empty() && detail.dependents.is_empty() {
        println!("  (none)");
        return;
    }
    if !detail.prerequisites.is_empty() {
        println!("  Incoming dependencies ({}):", detail.prerequisites.len());
        for edge in &detail.prerequisites {
            println!(
                "{}",
                format_dependency_edge_line_for_product(edge, true, subject_product_slug)
            );
        }
    }
    if !detail.dependents.is_empty() {
        println!("  Dependents ({}):", detail.dependents.len());
        for edge in &detail.dependents {
            println!(
                "{}",
                format_dependency_edge_line_for_product(edge, false, subject_product_slug)
            );
        }
    }
}

/// Print the Dependencies section appended by `boss <kind> show`
/// (Q6). Empty input prints nothing — the surrounding `show` already
/// rendered the rest of the row, and a noisy "Dependencies: (none)"
/// every time would drown out the common case. The body is composed
/// via [`format_dependency_section_for_product`] so unit tests can assert on
/// the text without capturing stdout.
pub(crate) fn print_dependency_section_for_product(
    detail: &WorkItemDependencyDetail,
    subject_product_slug: Option<&str>,
) {
    for line in format_dependency_section_for_product(detail, subject_product_slug) {
        println!("{line}");
    }
}

/// Pure-function renderer for the Dependencies section. Returns the
/// human-mode lines that [`print_dependency_section_for_product`] would emit.
/// Empty result when both sides are empty so the caller can detect
/// "nothing to show" without parsing strings.
#[cfg(test)]
pub(crate) fn format_dependency_section(detail: &WorkItemDependencyDetail) -> Vec<String> {
    format_dependency_section_for_product(detail, None)
}

pub(crate) fn format_dependency_section_for_product(
    detail: &WorkItemDependencyDetail,
    subject_product_slug: Option<&str>,
) -> Vec<String> {
    if detail.prerequisites.is_empty() && detail.dependents.is_empty() {
        return Vec::new();
    }
    let mut lines = Vec::new();
    lines.push("Dependencies:".to_owned());
    if !detail.prerequisites.is_empty() {
        lines.push(format!("  Incoming dependencies ({}):", detail.prerequisites.len()));
        for edge in &detail.prerequisites {
            lines.push(format_dependency_edge_line_for_product(
                edge,
                true,
                subject_product_slug,
            ));
        }
    }
    if !detail.dependents.is_empty() {
        lines.push(format!("  Dependents ({}):", detail.dependents.len()));
        for edge in &detail.dependents {
            lines.push(format_dependency_edge_line_for_product(
                edge,
                false,
                subject_product_slug,
            ));
        }
    }
    lines
}

pub(crate) fn dependency_relation_label(relation: &str) -> &str {
    match relation {
        "merge_order" => "merge_order: merge-order hint (non-blocking)",
        other => other,
    }
}

#[cfg(test)]
pub(crate) fn format_dependency_edge_line(edge: &DependencyEdge, mark_incomplete: bool) -> String {
    format_dependency_edge_line_for_product(edge, mark_incomplete, None)
}

pub(crate) fn format_dependency_edge_line_for_product(
    edge: &DependencyEdge,
    mark_incomplete: bool,
    subject_product_slug: Option<&str>,
) -> String {
    let name = if edge.name.is_empty() {
        String::new()
    } else {
        format!(" \"{}\"", edge.name)
    };
    let suffix = if mark_incomplete && edge.relation == "blocks" && !dependency_status_is_satisfied(&edge.status) {
        "  ← INCOMPLETE"
    } else {
        ""
    };
    // Projects carry their own status taxonomy (planned/active/…); only
    // task/chore edges share the board vocabulary, so remap just those.
    let status = if edge.id.starts_with("proj_") {
        edge.status.as_str()
    } else {
        status_vocab::to_ui(&edge.status)
    };
    let id = format_dependency_peer_id(edge, subject_product_slug);
    let relation = dependency_relation_label(&edge.relation);
    let mut line = format!("    {id:<32}  {status:<10}{name} [{relation}]{suffix}");
    if edge.status == "archived" {
        let mechanism = edge.archived_by.as_deref().unwrap_or("unknown");
        let timestamp = edge
            .archived_at
            .as_deref()
            .map(format_stored_epoch)
            .unwrap_or_else(|| "unknown time".to_owned());
        let reason = edge.archived_reason.as_deref().unwrap_or("no reason recorded");
        line.push_str(&format!("\n      archived: {mechanism} at {timestamp} — {reason}"));
    }
    line
}

/// Whether `status` counts as "this prereq is no longer gating its
/// dependent." Mirrors the engine-side rule (Q4 / Q10): `done` and
/// `archived` satisfy for every work item.
/// The dependent annotator uses the inverse to print
/// `← INCOMPLETE`.
pub(crate) fn dependency_status_is_satisfied(status: &str) -> bool {
    matches!(status, "done" | "archived")
}

pub(crate) async fn run(args: ProjectSelectorArgs, client: &mut BossClient, ctx: &RunContext) -> Result<(), CliError> {
    let product = resolve_product_inferable(client, args.product, Some(&args.selector), ctx).await?;
    let project = resolve_project(client, &product.id, Some(args.selector), ctx).await?;
    let tasks = list_tasks(client, &product.id, Some(&project.id), None, false).await?;
    let mut items = vec![endpoint(
        &project.id,
        project.short_id,
        &project.name,
        &project.status.to_string(),
        "project",
        &product.slug,
    )];
    items.extend(tasks.iter().map(|task| {
        endpoint(
            &task.id,
            task.short_id,
            &task.name,
            &task.status.to_string(),
            "task",
            &product.slug,
        )
    }));
    let mut edges = BTreeMap::new();
    let mut frontier = Vec::new();
    for item in items {
        let detail = list_dependencies_detailed(
            client,
            ListDependenciesInput {
                work_item: item.id.clone(),
                direction: Some(DependencyDirection::Both),
            },
        )
        .await?;
        if item.id != project.id
            && !dependency_status_is_satisfied(&item.status)
            && detail
                .prerequisites
                .iter()
                .filter(|peer| peer.relation == "blocks")
                .all(|peer| dependency_status_is_satisfied(&peer.status))
        {
            frontier.push(item.clone());
        }
        for peer in detail.prerequisites {
            let relation = peer.relation.clone();
            edges.insert(
                (item.id.clone(), peer.id.clone(), relation.clone()),
                ProjectDependencyEdge {
                    dependent: DependencyEdge {
                        relation: relation.clone(),
                        ..item.clone()
                    },
                    prerequisite: peer,
                    relation,
                },
            );
        }
        for peer in detail.dependents {
            let relation = peer.relation.clone();
            edges.insert(
                (peer.id.clone(), item.id.clone(), relation.clone()),
                ProjectDependencyEdge {
                    dependent: peer,
                    prerequisite: DependencyEdge {
                        relation: relation.clone(),
                        ..item.clone()
                    },
                    relation,
                },
            );
        }
    }
    frontier.sort_by_key(|item| (item.short_id, item.id.clone()));
    let graph = ProjectDependencyGraph {
        project_id: project.id,
        edges: edges.into_values().collect(),
        frontier,
    };
    print_entity(ctx, &graph, || {
        for edge in &graph.edges {
            let dep_is_cross = edge.dependent.product_slug.as_deref() != Some(product.slug.as_str());
            let pre_is_cross = edge.prerequisite.product_slug.as_deref() != Some(product.slug.as_str());
            let mut peer_names = Vec::new();
            if dep_is_cross && !edge.dependent.name.is_empty() {
                peer_names.push(format!("\"{}\"", edge.dependent.name));
            }
            if pre_is_cross && !edge.prerequisite.name.is_empty() {
                peer_names.push(format!("\"{}\"", edge.prerequisite.name));
            }
            let name_suffix = if peer_names.is_empty() {
                String::new()
            } else {
                format!(" {}", peer_names.join(" <- "))
            };
            println!(
                "{} <- {} ({}) [{}]{name_suffix}",
                label(&edge.dependent, &product.slug),
                label(&edge.prerequisite, &product.slug),
                edge.prerequisite.status,
                dependency_relation_label(&edge.relation)
            );
        }
        if graph.edges.is_empty() {
            println!("No dependency edges.");
        }
        println!("Unblocked frontier:");
        if graph.frontier.is_empty() {
            println!("  (none)");
        }
        for item in &graph.frontier {
            println!("  {} ({}) {}", label(item, &product.slug), item.status, item.name);
        }
    })
}
