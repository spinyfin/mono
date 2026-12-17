//! Dependency edges whose two ends belong to different products: the runtime
//! switch for creating them, the peer descriptions a board needs because it
//! does not hold the other product's rows, and which other boards a change to
//! an item must refresh.

use super::*;
use boss_protocol::ExternalDependencyRef;
use std::collections::{BTreeSet, HashSet};

/// `metadata` key mirroring the engine's `cross_product_dependencies` flag.
const ENABLED_METADATA_KEY: &str = "cross_product_dependencies";

/// Whether new edges may join two products. A database that was never told
/// otherwise allows them.
pub(crate) fn edges_allowed(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT COALESCE((SELECT value != 'false' FROM metadata WHERE key = ?1), 1)",
        [ENABLED_METADATA_KEY],
        |row| row.get(0),
    )?)
}

/// Describe every endpoint of `dependencies` that belongs to a product other
/// than `product_id`, sorted by id. Soft-deleted rows are included because
/// they still gate by their stored status.
///
/// `local_ids` names items already known to be this product's; skipping them
/// keeps a board whose edges stay at home from paying a lookup per edge.
pub(crate) fn collect_external_dependency_refs<'a>(
    conn: &Connection,
    product_id: &str,
    dependencies: &'a [WorkItemDependency],
    local_ids: impl IntoIterator<Item = &'a str>,
) -> Result<Vec<ExternalDependencyRef>> {
    let local: HashSet<&str> = local_ids.into_iter().collect();
    let ids: BTreeSet<&str> = dependencies
        .iter()
        .flat_map(|edge| [edge.dependent_id.as_str(), edge.prerequisite_id.as_str()])
        .filter(|id| !local.contains(id))
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(
        "SELECT i.id, i.short_id, i.kind, i.name, i.product_id, p.slug, i.status
         FROM json_each(?1) wanted
         JOIN (
             SELECT id, short_id, name, product_id, status,
                    CASE WHEN kind IN ('chore', 'followup') THEN 'chore' ELSE 'task' END AS kind
             FROM tasks
             UNION ALL
             SELECT id, short_id, name, product_id, status, 'project' AS kind
             FROM projects
         ) i ON i.id = wanted.value
         JOIN products p ON p.id = i.product_id
         WHERE i.product_id != ?2
         ORDER BY i.id",
    )?;
    let rows = stmt.query_map(params![serde_json::to_string(&ids)?, product_id], |row| {
        Ok(ExternalDependencyRef {
            id: row.get(0)?,
            short_id: row.get(1)?,
            kind: row.get(2)?,
            name: row.get(3)?,
            product_id: row.get(4)?,
            product_slug: row.get(5)?,
            status: row.get(6)?,
        })
    })?;
    collect_rows(rows)
}

impl WorkDb {
    pub fn set_cross_product_dependencies_enabled(&self, enabled: bool) -> Result<()> {
        self.set_metadata(ENABLED_METADATA_KEY, &enabled.to_string())
    }

    /// Items at the far end of `item_id`'s dependency edges, in either
    /// direction. Read this before an operation that removes those edges.
    pub fn dependency_peer_item_ids(&self, item_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT dependent_id FROM work_item_dependencies WHERE prerequisite_id = ?1
             UNION
             SELECT prerequisite_id FROM work_item_dependencies WHERE dependent_id = ?1
             ORDER BY 1",
        )?;
        let rows = stmt.query_map([item_id], |row| row.get(0))?;
        collect_rows(rows)
    }

    /// Products other than `origin_product_id` whose boards show one of
    /// `item_ids`: the items' own products plus the products at the far end of
    /// their dependency edges. Callers pass both ends when they remove an edge,
    /// so the answer does not depend on the edge still existing.
    pub fn products_sharing_dependencies(&self, origin_product_id: &str, item_ids: &[String]) -> Result<Vec<String>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "WITH changed(id) AS (SELECT value FROM json_each(?1)),
             edge_items(id) AS (
                 SELECT id FROM changed
                 UNION SELECT d.dependent_id FROM work_item_dependencies d JOIN changed c ON d.prerequisite_id = c.id
                 UNION SELECT d.prerequisite_id FROM work_item_dependencies d JOIN changed c ON d.dependent_id = c.id
             )
             SELECT product_id FROM tasks WHERE id IN (SELECT id FROM edge_items) AND product_id != ?2
             UNION
             SELECT product_id FROM projects WHERE id IN (SELECT id FROM edge_items) AND product_id != ?2
             ORDER BY product_id",
        )?;
        let rows = stmt.query_map(params![serde_json::to_string(item_ids)?, origin_product_id], |row| {
            row.get(0)
        })?;
        collect_rows(rows)
    }
}
