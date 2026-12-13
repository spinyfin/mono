//! Render scratchpad claims alongside dispositions read from the engine's event ledger.
use crate::gatekeeper_resolution::BG_COORDINATOR_NOTES_KEY;
use crate::*;

pub(crate) const NOTES_EVENTS_KEY: &str = "bg_coordinator.notes_event_ids";

pub(crate) const ANNOTATIONS_HEADER: &str = "## Engine annotations on model-authored notes";

pub(crate) const OUTCOMES_HEADER: &str = "## Engine-recorded event outcomes";

const OUTCOMES_INTRO: &str = "These records override conflicting claims in the model-authored notes above. This section is rendered by the engine and removed on notes writes.";

const OMISSION_NOTICE: &str = "- Additional engine records omitted; inspect event details.";

const OUTCOME_CLAIMS: [&str; 5] = ["answered", "forwarded", "pushed_back", "re_briefed", "raised_card"];

/// Bound the unreferenced remainder of the outcomes list. Referenced events are
/// included in addition to this window.
const RECENT_RESOLVED_OUTCOMES: i64 = 20;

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
/// Strip only those generated spans so text before, between, or after them is kept.
pub(crate) fn scratchpad(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut kept = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if is_engine_header(lines[index]) {
            while kept.last().is_some_and(|line: &&str| line.is_empty()) {
                kept.pop();
            }
            index += 1;
            while index < lines.len() && is_engine_section_line(lines[index]) {
                index += 1;
            }
            continue;
        }
        kept.push(lines[index]);
        index += 1;
    }
    kept.join("\n")
}

fn is_engine_header(line: &str) -> bool {
    line == ANNOTATIONS_HEADER || line == OUTCOMES_HEADER
}

fn is_engine_section_line(line: &str) -> bool {
    line.is_empty()
        || line == OUTCOMES_INTRO
        || line == OMISSION_NOTICE
        || (line.starts_with("- Line ") && line.contains("outcome claim"))
        || is_rendered_outcome_line(line)
}

fn is_rendered_outcome_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("- ") else {
        return false;
    };
    let Some((id, rest)) = rest.split_once(" (") else {
        return false;
    };
    id.starts_with("gk_") && rest.contains("): ")
}

fn strip_list_bullet(line: &str) -> &str {
    let trimmed = line.trim_start();
    trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .unwrap_or(trimmed)
        .trim_start()
}

fn starts_with_outcome_word(content: &str) -> bool {
    let lower = content.to_ascii_lowercase();
    OUTCOME_CLAIMS.iter().any(|word| {
        lower.starts_with(word)
            && lower
                .as_bytes()
                .get(word.len())
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_')
    })
}

fn has_uppercase_outcome_token(content: &str) -> bool {
    content
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|token| !token.is_empty())
        .any(|token| {
            let lower = token.to_ascii_lowercase();
            token.chars().any(|c| c.is_ascii_uppercase()) && OUTCOME_CLAIMS.contains(&lower.as_str())
        })
}

/// Attributed lines are ledger claims when they use `->`, start with an outcome
/// word, or contain an uppercase outcome token. Ordinary prose stays unflagged.
fn attributed_claim_line(line: &str) -> bool {
    let content = strip_list_bullet(line);
    content.contains("->") || starts_with_outcome_word(content) || has_uppercase_outcome_token(content)
}

pub(crate) fn render(conn: &Connection, product_id: Option<&str>, work_item_id: Option<&str>) -> Result<String> {
    let body: String = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1 AND ?2 IS NULL AND ?3 IS NULL",
            params![BG_COORDINATOR_NOTES_KEY, product_id, work_item_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let sources = if product_id.is_none() && work_item_id.is_none() {
        claim_sources(conn)?
    } else {
        std::collections::BTreeMap::new()
    };
    let ids: std::collections::BTreeSet<_> = body
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .filter(|word| word.starts_with("gk_"))
        .chain(sources.values().map(String::as_str))
        .collect();
    // Claim checks use every referenced record. Product and work-item filters
    // apply only to the rendered outcomes list (plus the recent-events window).
    let mut referenced_statement = conn.prepare(
        "SELECT e.id, e.work_item_id, e.disposition, CAST(e.resolved_at AS INTEGER),
                ((?2 IS NULL OR e.product_id = ?2)
                 AND (?3 IS NULL OR e.work_item_id = ?3 OR EXISTS (
                     SELECT 1 FROM gatekeeper_actions a
                     WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?3)))
         FROM gatekeeper_events e
         WHERE e.id IN (SELECT value FROM json_each(?1))
           AND e.disposition IS NOT NULL AND e.state IN ('resolved', 'passthrough')",
    )?;
    let referenced = referenced_statement
        .query_map(params![serde_json::to_string(&ids)?, product_id, work_item_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
                row.get::<_, i64>(4)? != 0,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut recent_statement = conn.prepare(
        "SELECT e.id, e.work_item_id, e.disposition, CAST(e.resolved_at AS INTEGER)
         FROM gatekeeper_events e
         WHERE e.disposition IS NOT NULL AND e.state IN ('resolved', 'passthrough')
           AND (?1 IS NULL OR e.product_id = ?1)
           AND (?2 IS NULL OR e.work_item_id = ?2 OR EXISTS (
               SELECT 1 FROM gatekeeper_actions a
               WHERE a.gatekeeper_event_id = e.id AND a.target_id = ?2))
         ORDER BY CAST(e.resolved_at AS INTEGER) DESC, e.id
         LIMIT ?3",
    )?;
    let recent = recent_statement
        .query_map(params![product_id, work_item_id, RECENT_RESOLVED_OUTCOMES], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut listed = std::collections::BTreeMap::new();
    for (id, item, disposition, resolved_at, in_scope) in &referenced {
        if *in_scope {
            listed.insert(id.clone(), (item.clone(), disposition.clone(), *resolved_at));
        }
    }
    for (id, item, disposition, resolved_at) in recent {
        listed.entry(id).or_insert((item, disposition, resolved_at));
    }
    let mut outcomes: Vec<_> = listed
        .into_iter()
        .map(|(id, (item, disposition, resolved_at))| (id, item, disposition, resolved_at))
        .collect();
    outcomes.sort_by(|left, right| right.3.cmp(&left.3).then(left.0.cmp(&right.0)));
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
        let claims: Vec<_> = OUTCOME_CLAIMS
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
        // Ordinary prose is not a ledger assertion. Implicit attribution is
        // only useful for structured outcome claims, not descriptions of old work.
        if !(explicit || attributed_claim_line(line) && sources.contains_key(line)) {
            continue;
        }
        let mut matched: Vec<_> = referenced
            .iter()
            .filter(|(id, _, _, _, _)| words.contains(id.as_str()))
            .collect();
        if matched.is_empty() && !explicit {
            matched.extend(
                referenced
                    .iter()
                    .filter(|(id, _, _, _, _)| sources.get(line) == Some(id)),
            );
        }
        if matched.is_empty() {
            warnings.push(format!(
                "- Line {}: unverified outcome claim; no resolved event id on this line matches an engine record.",
                index + 1
            ));
        } else {
            for (id, _, disposition, _, in_scope) in matched {
                // Scoped reads still verify against the full ledger so matching
                // out-of-scope claims are not marked unverified; annotations stay
                // on in-scope events.
                if !*in_scope {
                    continue;
                }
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
        engine.push_str(&format!("\n\n{OUTCOMES_HEADER}\n{OUTCOMES_INTRO}\n"));
        for (id, item, disposition, _) in outcomes {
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
        engine.push_str(&format!("\n{OMISSION_NOTICE}\n"));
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
        let old_mentions = notes.matches("gk_old_").count();
        assert!(
            (1..=RECENT_RESOLVED_OUTCOMES as usize).contains(&old_mentions),
            "{old_mentions} {}",
            notes
        );
        assert!(notes.len() < crate::MAX_GATEKEEPER_NOTES_BYTES);
        for (product, item) in [(Some("other_product"), None), (None, Some("other"))] {
            let scoped = render(&conn, product, item).unwrap();
            assert!(!scoped.contains("engine recorded forwarded"));
            assert!(!scoped.contains("- gk_relevant ("));
            assert!(scoped.contains(OUTCOMES_HEADER), "{scoped}");
            assert!(
                (1..=RECENT_RESOLVED_OUTCOMES as usize).contains(&scoped.matches("gk_old_").count()),
                "{scoped}"
            );
        }
        conn.execute("INSERT INTO gatekeeper_actions VALUES ('gk_relevant', 'target')", [])
            .unwrap();
        assert!(
            render(&conn, Some("product"), Some("target"))
                .unwrap()
                .contains("- gk_relevant (item): forwarded")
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

    #[test]
    fn writeback_keeps_text_appended_after_engine_sections() {
        let body = "keep this observation";
        let conn = fixture(body);
        conn.execute(
            "INSERT INTO gatekeeper_events VALUES ('gk_1', 'item', 'product', 'answered', 'resolved', '1')",
            [],
        )
        .unwrap();
        let rendered = render(&conn, None, None).unwrap();
        assert!(rendered.contains(OUTCOMES_HEADER));
        assert_eq!(
            scratchpad(&format!("{rendered}\n- new observation")),
            format!("{body}\n- new observation")
        );
        let model_header = format!("{body}\n{OUTCOMES_HEADER}\nthis is still model text");
        assert_eq!(scratchpad(&model_header), format!("{body}\nthis is still model text"));
    }

    #[test]
    fn matching_out_of_scope_claim_is_not_marked_unverified() {
        let conn = fixture("gk_relevant -> FORWARDED");
        conn.execute(
            "INSERT INTO gatekeeper_events VALUES ('gk_relevant', 'item', 'product', 'forwarded', 'resolved', '1')",
            [],
        )
        .unwrap();
        let scoped = render(&conn, Some("other_product"), None).unwrap();
        assert!(scoped.is_empty());
        assert!(!scoped.contains("unverified"));
        assert!(!scoped.contains(OUTCOMES_HEADER));
        let item_notes = render(&conn, None, Some("item")).unwrap();
        assert!(!item_notes.contains("gk_relevant -> FORWARDED"));
        assert!(item_notes.contains("- gk_relevant (item): forwarded"));
    }

    #[test]
    fn recent_resolved_events_remain_after_rewording() {
        let original = "gk_old -> ANSWERED";
        let conn = fixture(original);
        record_sources(&conn, "gk_old", original).unwrap();
        conn.execute_batch(
            "INSERT INTO gatekeeper_events VALUES ('gk_old', 'item', 'product', 'forwarded', 'resolved', '1');
             INSERT INTO gatekeeper_events VALUES ('gk_new', 'item', 'product', 'answered', 'resolved', '2');
             INSERT INTO gatekeeper_events VALUES ('gk_silent', 'item', 'product', 'raised_card', 'resolved', '3');",
        )
        .unwrap();
        let reworded = "earlier question resolved as answered";
        record_sources(&conn, "gk_new", reworded).unwrap();
        conn.execute(
            "UPDATE metadata SET value = ?1 WHERE key = ?2",
            params![reworded, BG_COORDINATOR_NOTES_KEY],
        )
        .unwrap();
        let notes = render(&conn, None, None).unwrap();
        assert!(notes.contains("- gk_old (item): forwarded"), "{notes}");
        assert!(notes.contains("- gk_new (item): answered"), "{notes}");
        assert!(notes.contains("- gk_silent (item): raised_card"), "{notes}");
    }

    #[test]
    fn bulleted_attributed_outcome_claim_is_checked() {
        for body in ["- ANSWERED; Rebase+fix", "- Answered the rebase question: Rebase+fix"] {
            let conn = fixture("");
            record_sources(&conn, "gk_old", body).unwrap();
            conn.execute(
                "UPDATE metadata SET value = ?1 WHERE key = ?2",
                params![body, BG_COORDINATOR_NOTES_KEY],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO gatekeeper_events VALUES ('gk_old', 'item', 'product', 'forwarded', 'resolved', '1')",
                [],
            )
            .unwrap();
            let notes = render(&conn, None, None).unwrap();
            assert!(
                notes.contains("contradicted outcome claim for gk_old; engine recorded forwarded"),
                "{body}: {notes}"
            );
        }
    }
}
