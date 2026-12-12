//! Render scratchpad claims alongside dispositions read from the engine's event ledger.
use crate::gatekeeper_resolution::BG_COORDINATOR_NOTES_KEY;
use crate::*;

pub(crate) const NOTES_EVENTS_KEY: &str = "bg_coordinator.notes_event_ids";

pub(crate) const ANNOTATIONS_HEADER: &str = "## Engine annotations on model-authored notes";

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

/// Engine sections are always regenerated, never stored as scratchpad text.
pub(crate) fn scratchpad(body: &str) -> &str {
    let end = body
        .match_indices("## ")
        .find(|(index, _)| {
            (*index == 0 || body.as_bytes()[index - 1] == b'\n')
                && [OUTCOMES_HEADER, ANNOTATIONS_HEADER]
                    .iter()
                    .any(|header| body[*index..].lines().next() == Some(*header))
        })
        .map_or(body.len(), |(index, _)| {
            // render inserts precisely two newlines before its first section.
            if body[..index].ends_with("\n\n") {
                index - 2
            } else {
                index.saturating_sub(1)
            }
        });
    &body[..end]
}

pub(crate) fn render(conn: &Connection, product_id: Option<&str>, work_item_id: Option<&str>) -> Result<String> {
    let body: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [BG_COORDINATOR_NOTES_KEY],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let sources = claim_sources(conn)?;
    let ids: std::collections::BTreeSet<_> = body
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|word| word.starts_with("gk_"))
        .chain(sources.values().map(String::as_str))
        .collect();
    let mut statement = conn.prepare(
        "SELECT e.id, e.work_item_id, e.disposition FROM gatekeeper_events e
         WHERE e.id IN (SELECT value FROM json_each(?1))
           AND e.disposition IS NOT NULL AND e.state IN ('resolved', 'passthrough')
           AND (?2 IS NULL OR e.product_id = ?2)
           AND (?3 IS NULL OR e.work_item_id = ?3 OR EXISTS (
               SELECT 1 FROM gatekeeper_actions a
               WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?3))
         ORDER BY CAST(e.resolved_at AS INTEGER) DESC, e.id",
    )?;
    let outcomes = statement
        .query_map(params![serde_json::to_string(&ids)?, product_id, work_item_id], |row| {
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
        let explicit = words.iter().any(|word| word.starts_with("gk_"));
        // Ordinary prose is not a ledger assertion. Implicit attribution is only
        // useful for structured outcome markers, not descriptions of old work.
        let marker = line.contains("->") || line.trim_start().starts_with("ANSWERED;");
        if !(explicit || marker && sources.contains_key(line)) {
            continue;
        }
        let mut referenced: Vec<_> = outcomes
            .iter()
            .filter(|(id, _, _)| words.contains(id.as_str()))
            .collect();
        if referenced.is_empty() && !explicit {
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
    let mut engine = String::new();
    if !warnings.is_empty() {
        engine.push_str(&format!("\n\n{ANNOTATIONS_HEADER}\n"));
        engine.push_str(&warnings.join("\n"));
    }
    if !outcomes.is_empty() {
        engine.push_str(&format!("\n\n{OUTCOMES_HEADER}\nThese records override conflicting claims in the model-authored notes above. This section is rendered by the engine and removed on notes writes.\n"));
        for (id, item, disposition) in outcomes {
            engine.push_str(&format!("- {id} ({item}): {disposition}\n"));
        }
    }
    // The model scratchpad has its own 8 KiB cap. Bound the additional read
    // projection too, retaining complete lines and leaving stored notes intact.
    let limit = crate::gatekeeper_resolution::MAX_GATEKEEPER_NOTES_BYTES;
    if engine.len() > limit {
        let end = engine
            .char_indices()
            .take_while(|(i, _)| *i < limit - 80)
            .filter(|(_, c)| *c == '\n')
            .map(|(i, _)| i)
            .last()
            .unwrap_or(0);
        engine.truncate(end);
        engine.push_str("\n- Additional engine records omitted; inspect event details.\n");
    }
    notes.push_str(&engine);
    Ok(notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(body: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE gatekeeper_events (id TEXT, work_item_id TEXT, product_id TEXT,
                 disposition TEXT, state TEXT, resolved_at TEXT);
             CREATE TABLE gatekeeper_actions (gatekeeper_event_id TEXT, target_id TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO metadata VALUES (?1, ?2)",
            params![BG_COORDINATOR_NOTES_KEY, body],
        )
        .unwrap();
        conn
    }

    #[test]
    fn unrelated_history_does_not_expand_notes_and_digest_scope_applies() {
        let conn = fixture("gk_relevant -> ANSWERED");
        conn.execute_batch(
            "INSERT INTO gatekeeper_events VALUES ('gk_relevant', 'item', 'product', 'forwarded', 'resolved', '1');
             WITH RECURSIVE history(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM history WHERE n < 2000)
             INSERT INTO gatekeeper_events SELECT 'gk_old_' || n, 'other', 'other_product', 'answered', 'resolved', '2' FROM history;",
        ).unwrap();
        let notes = render(&conn, None, None).unwrap();
        assert!(notes.contains("engine recorded forwarded"));
        assert!(!notes.contains("gk_old_"));
        assert!(notes.len() < 1024);
        for (product, item) in [(Some("other_product"), None), (None, Some("other"))] {
            let scoped = render(&conn, product, item).unwrap();
            assert!(!scoped.contains("engine recorded forwarded"));
            assert!(!scoped.contains(OUTCOMES_HEADER));
        }
        conn.execute("INSERT INTO gatekeeper_actions VALUES ('gk_relevant', 'target')", [])
            .unwrap();
        assert!(
            render(&conn, Some("product"), Some("target"))
                .unwrap()
                .contains("engine recorded forwarded")
        );
    }

    #[test]
    fn ordinary_prose_and_unattributed_legacy_markers_do_not_warn() {
        let body = "- Worker forwarded logs to the owner\nlegacy -> ANSWERED\nAn earlier question was answered";
        let conn = fixture(body);
        record_sources(&conn, "gk_current", body).unwrap();
        assert_eq!(render(&conn, None, None).unwrap(), body);
        let updated = format!("{body}\nWorker forwarded another log");
        record_sources(&conn, "gk_current", &updated).unwrap();
        conn.execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2",
            params![updated, BG_COORDINATOR_NOTES_KEY],
        )
        .unwrap();
        assert_eq!(render(&conn, None, None).unwrap(), updated);
    }

    #[test]
    fn rendered_projection_is_bounded_and_round_trips_the_scratchpad() {
        let body = (0..200)
            .map(|n| format!("gk_event_{n} -> ANSWERED"))
            .collect::<Vec<_>>()
            .join("\n");
        let conn = fixture(&body);
        for n in 0..200 {
            conn.execute(
                "INSERT INTO gatekeeper_events VALUES (?1, 'item', 'product', 'forwarded', 'resolved', '1')",
                [format!("gk_event_{n}")],
            )
            .unwrap();
        }
        let rendered = render(&conn, None, None).unwrap();
        assert!(rendered.contains("Additional engine records omitted"));
        assert!(rendered.len() <= body.len() + crate::MAX_GATEKEEPER_NOTES_BYTES);
        assert_eq!(scratchpad(&rendered), body);
    }
}
