//! Batch the ordinary dependency rule; revision sequencing and stored cycles
//! retain the shared specialized evaluator.
use super::*;
use std::collections::{HashMap, HashSet};

pub(crate) fn gating_prereqs_many(conn: &Connection, ids: &[&str]) -> Result<HashMap<String, Vec<String>>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out: HashMap<String, Vec<String>> = ids.iter().map(|id| ((*id).to_owned(), Vec::new())).collect();
    let mut specialized = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT requested.value, dependent.kind,
                EXISTS(SELECT 1 FROM dependency_cycle_members WHERE work_item_id = requested.value),
                d.prerequisite_id, COALESCE(t.status, p.status)
         FROM json_each(?1) requested
         LEFT JOIN tasks dependent ON dependent.id = requested.value
              AND dependent.deleted_at IS NULL AND substr(requested.value, 1, 5) = 'task_'
         LEFT JOIN work_item_dependencies d ON d.dependent_id = requested.value AND d.relation = 'blocks'
         LEFT JOIN tasks t ON t.id = d.prerequisite_id AND substr(d.prerequisite_id, 1, 5) = 'task_'
         LEFT JOIN projects p ON p.id = d.prerequisite_id AND substr(d.prerequisite_id, 1, 5) = 'proj_'
         ORDER BY requested.value, d.created_at, d.prerequisite_id",
    )?;
    let mut rows = stmt.query([serde_json::to_string(ids)?])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let kind: Option<String> = row.get(1)?;
        let cyclic: bool = row.get(2)?;
        if kind.as_deref() == Some("revision") || cyclic {
            specialized.insert(id);
            continue;
        }
        let prerequisite: Option<String> = row.get(3)?;
        let status: Option<String> = row.get(4)?;
        if let Some(prerequisite) = prerequisite
            && !status.as_deref().is_some_and(status_satisfies)
        {
            out.get_mut(&id).expect("requested dependent exists").push(prerequisite);
        }
    }
    for id in specialized {
        out.insert(id.clone(), gating_prereqs_for(conn, &id)?);
    }
    Ok(out)
}
