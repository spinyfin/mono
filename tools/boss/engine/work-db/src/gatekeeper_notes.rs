//! Render scratchpad claims alongside dispositions read from the engine's event ledger.
use crate::gatekeeper_resolution::BG_COORDINATOR_NOTES_KEY;
use crate::*;

pub(crate) const NOTES_EVENTS_KEY: &str = "bg_coordinator.notes_event_ids";

pub(crate) const OUTCOMES_HEADER: &str = "## Engine-recorded event outcomes";

fn claim_sources(conn: &Connection) -> Result<std::collections::BTreeMap<String, String>> {
    let json: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [NOTES_EVENTS_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    json.map(|json| serde_json::from_str(&json).map_err(Into::into))
        .transpose()
        .map(Option::unwrap_or_default)
}

/// Preserve the event attribution of lines carried forward by later turns.
/// Legacy lines without attribution remain unverified rather than acquiring a
/// different event merely because the scratchpad was rewritten.
pub(crate) fn record_sources(conn: &Connection, event_id: &str, body: &str) -> Result<()> {
    let previous = claim_sources(conn)?;
    let old_body: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [BG_COORDINATOR_NOTES_KEY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let old_lines: std::collections::BTreeSet<_> = old_body.lines().collect();
    let sources: std::collections::BTreeMap<_, _> = body
        .lines()
        .filter_map(|line| {
            previous
                .get(line)
                .map(|id| (line, id.as_str()))
                .or_else(|| (!old_lines.contains(line)).then_some((line, event_id)))
        })
        .collect();
    conn.execute(
        "INSERT INTO metadata (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![NOTES_EVENTS_KEY, serde_json::to_string(&sources)?],
    )?;
    Ok(())
}

pub(crate) fn render(conn: &Connection) -> Result<String> {
    let body: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [BG_COORDINATOR_NOTES_KEY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let sources = claim_sources(conn)?;
    let mut statement = conn.prepare(
        "SELECT id, work_item_id, disposition FROM gatekeeper_events
         WHERE disposition IS NOT NULL AND state IN ('resolved', 'passthrough')
         ORDER BY CAST(resolved_at AS INTEGER), id",
    )?;
    let outcomes = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut notes = body.clone();
    let mut warnings = Vec::new();
    for (index, line) in body.lines().enumerate() {
        let normalized = format!(
            "_{}_",
            line.to_lowercase()
                .split(|c: char| !c.is_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("_")
        );
        let claims: Vec<_> = ["answered", "forwarded", "pushed_back", "re_briefed", "raised_card"]
            .into_iter()
            .filter(|claim| normalized.contains(&format!("_{claim}_")))
            .collect();
        if claims.is_empty() {
            continue;
        }
        let words: std::collections::BTreeSet<_> = line
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
            .collect();
        let mut referenced: Vec<_> = outcomes
            .iter()
            .filter(|(id, _, _)| words.contains(id.as_str()))
            .collect();
        if referenced.is_empty() && !words.iter().any(|word| word.starts_with("gk_")) {
            referenced.extend(outcomes.iter().filter(|(id, _, _)| sources.get(line) == Some(id)));
        }
        if referenced.is_empty() {
            warnings.push(format!(
                "- Line {}: unverified outcome claim; no resolved event id on this line matches an engine record.",
                index + 1
            ));
        } else {
            for (id, _, disposition) in referenced {
                if claims.iter().any(|claim| *claim != disposition) {
                    warnings.push(format!(
                        "- Line {}: contradicted outcome claim for {id}; engine recorded {disposition}.",
                        index + 1
                    ));
                }
            }
        }
    }
    if !warnings.is_empty() {
        notes.push_str("\n\n## Engine annotations on model-authored notes\n");
        notes.push_str(&warnings.join("\n"));
    }
    if !outcomes.is_empty() {
        notes.push_str(&format!("\n\n{OUTCOMES_HEADER}\nThese records override conflicting claims in the model-authored notes above. This section is rendered by the engine; do not copy it into notes writes.\n"));
        for (id, item, disposition) in outcomes {
            notes.push_str(&format!("- {id} ({item}): {disposition}\n"));
        }
    }
    Ok(notes)
}
