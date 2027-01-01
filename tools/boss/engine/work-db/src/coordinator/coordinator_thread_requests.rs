//! When a request's thread is finished: its work is filed and nothing in the
//! conversation is still outstanding.
//!
//! A filing is read from the turns tagged to a thread, so it counts no matter
//! when the turn joined. A resolved thread never resolves again for the same
//! filing: reopening it to discuss the item leaves it open until something
//! newer is filed from it.

use super::*;
use boss_protocol::{CoordinatorChatItem, CoordinatorChatItemKind, CoordinatorChatMessageRole};

pub(crate) const MIGRATION_ID: &str = "20261223_2040_coordinator_thread_requests";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordinator_turn_exchanges (
            turn_uid TEXT PRIMARY KEY, operator INTEGER NOT NULL, asks INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_requests (
            thread_id TEXT PRIMARY KEY REFERENCES coordinator_threads(id) ON DELETE CASCADE,
            settled_filed_at INTEGER NOT NULL DEFAULT -1,
            agent_at INTEGER,
            agent_reported_at INTEGER
         );
         CREATE TABLE IF NOT EXISTS coordinator_thread_conversion (
            id INTEGER PRIMARY KEY CHECK (id=1), converted_at INTEGER NOT NULL
         );",
    )?;
    Ok(())
}

/// When the newest turn of thread `t.id` that filed work started.
const FILED_AT: &str = "SELECT MAX(h.started_at) FROM coordinator_thread_items i
    JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
    WHERE i.thread_id=t.id AND i.tag_source!='engine_notice' AND h.latent_work_items_json NOT IN ('','[]')";

/// The coordinator asked in a thread after the owner's last message in it.
/// `owner_when` is the SQL condition that counts an owner turn: the settle rule
/// uses the recorded exchange, while the pane's waiting flag also counts an
/// owner turn that has been tagged but has not finished yet.
pub(crate) fn unanswered_question_sql(thread_id: &str, item_alias: &str, turn_alias: &str, owner_when: &str) -> String {
    format!(
        "COALESCE((SELECT MAX(CASE WHEN e.asks THEN {turn_alias}.started_at END)
                     >= COALESCE(MAX(CASE WHEN {owner_when} THEN {turn_alias}.started_at END),0)
                 FROM coordinator_thread_items {item_alias}
                 JOIN coordinator_history_turns {turn_alias} ON {turn_alias}.turn_uid={item_alias}.turn_uid
                 LEFT JOIN coordinator_turn_exchanges e ON e.turn_uid={item_alias}.turn_uid
                 WHERE {item_alias}.thread_id={thread_id} AND {item_alias}.tag_source!='engine_notice'),0)"
    )
}

/// A background agent has not reported, or the coordinator asked a question in
/// this thread after the owner's last message in it.
fn unfinished_sql() -> String {
    format!(
        "SELECT
    EXISTS(SELECT 1 FROM coordinator_thread_agent_activity WHERE thread_id=?1 AND status_line!='')
    OR EXISTS(SELECT 1 FROM coordinator_thread_requests
              WHERE thread_id=?1 AND agent_at>COALESCE(agent_reported_at,-1))
    OR {}",
        unanswered_question_sql("?1", "i", "t", "e.operator")
    )
}

/// Settle the filings already in `id`, so they do not resolve it again.
pub(super) fn acknowledge(conn: &Connection, id: &str) -> Result<()> {
    conn.execute(
        &format!(
            "INSERT INTO coordinator_thread_requests (thread_id,settled_filed_at)
             SELECT t.id,COALESCE(({FILED_AT}),-1) FROM coordinator_threads t WHERE t.id=?1
             ON CONFLICT(thread_id) DO UPDATE SET
                 settled_filed_at=MAX(settled_filed_at,excluded.settled_filed_at)"
        ),
        [id],
    )?;
    Ok(())
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// Record what one finished turn did to the conversation: whether the owner
    /// spoke in it, and whether the reply asked the owner something.
    pub fn record_coordinator_turn_exchange(&self, turn: &str, operator: bool, asks: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO coordinator_turn_exchanges VALUES (?1,?2,?3)
             ON CONFLICT(turn_uid) DO UPDATE SET operator=excluded.operator,asks=excluded.asks",
            params![turn, operator, asks],
        )?;
        Ok(())
    }

    /// A turn started at `at` launched a background agent from these threads.
    pub fn record_coordinator_thread_agent_launch(&self, ids: &[String], at: i64) -> Result<()> {
        let conn = self.connect()?;
        for id in ids {
            conn.execute(
                "INSERT INTO coordinator_thread_requests (thread_id,agent_at) VALUES (?1,?2)
                 ON CONFLICT(thread_id) DO UPDATE SET agent_at=MAX(COALESCE(agent_at,0),excluded.agent_at)",
                params![canonical_id(&conn, id)?, at],
            )?;
        }
        Ok(())
    }

    /// True when a background agent launched from a filed thread has not yet
    /// been reported by a coordinator turn. A subagent-only thread has no
    /// filing, so native completion is still that report.
    pub fn coordinator_thread_agent_awaiting_report(&self, id: &str) -> Result<bool> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coordinator_thread_requests r
             WHERE r.thread_id=?1 AND r.agent_at>COALESCE(r.agent_reported_at,-1)
               AND EXISTS(
                   SELECT 1 FROM coordinator_thread_items i
                   JOIN coordinator_history_turns h ON h.turn_uid=i.turn_uid
                   WHERE i.thread_id=r.thread_id AND i.tag_source!='engine_notice'
                     AND h.latent_work_items_json NOT IN ('','[]')))",
            [canonical_id(&conn, id)?],
            |r| r.get(0),
        )
        .map_err(Into::into)
    }

    /// Threads that work never holds open: their filings decide when they are
    /// finished.
    pub fn track_coordinator_threads(&self, ids: &[String]) -> Result<()> {
        let conn = self.connect()?;
        for id in ids {
            conn.execute(
                "INSERT OR IGNORE INTO coordinator_thread_requests (thread_id) VALUES (?1)",
                [canonical_id(&conn, id)?],
            )?;
        }
        Ok(())
    }

    /// The filings already in this thread are dealt with: it was opened to
    /// discuss them, so it stays open.
    pub fn acknowledge_coordinator_thread_filings(&self, id: &str) -> Result<()> {
        let conn = self.connect()?;
        let id = canonical_id(&conn, id)?;
        acknowledge(&conn, &id)
    }

    /// Resolve every open thread that has a filing waiting and nothing
    /// unfinished, and return the ones that changed. The first pass also takes
    /// in the open threads that only a work item holds. A filing is settled
    /// once, so reopening a thread to discuss it sticks.
    pub fn settle_coordinator_threads(&self, now: i64) -> Result<Vec<CoordinatorThreadSummary>> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let converting = tx.execute(
            "INSERT OR IGNORE INTO coordinator_thread_conversion (id,converted_at) VALUES (1,?1)",
            [now],
        )? > 0;
        if converting {
            backfill_turn_exchanges(&tx)?;
            // -2 is below "no filing", so these settle once nothing is unfinished.
            tx.execute(
                "INSERT OR IGNORE INTO coordinator_thread_requests (thread_id,settled_filed_at)
                 SELECT t.id,-2 FROM coordinator_threads t
                 WHERE t.status IN ('active','reported') AND t.creation_trigger!='manual'
                   AND EXISTS(SELECT 1 FROM coordinator_thread_links l WHERE l.thread_id=t.id
                       AND l.target_kind IN ('work_item','project')
                       AND (t.creation_trigger IN ('work_item','subagent') OR t.id='thr_followup_' || l.target_id))",
                [],
            )?;
            // Existing discussion threads already have their filings; keep them open.
            tx.execute(
                &format!(
                    "INSERT OR IGNORE INTO coordinator_thread_requests (thread_id,settled_filed_at)
                     SELECT t.id, COALESCE(({FILED_AT}),-1) FROM coordinator_threads t
                     WHERE t.creation_trigger!='manual' AND COALESCE(({FILED_AT}),-1)>-1"
                ),
                [],
            )?;
        }
        let indexed =
            reconciliation::default_on_flag_enabled(&tx, boss_feature_flags::COORDINATOR_INDEXED_SETTLE_FLAG)?;
        let changed = if indexed {
            "WITH changed(thread_id) AS MATERIALIZED (
                SELECT thread_id FROM coordinator_thread_filing_changes
                UNION
                SELECT id FROM coordinator_threads INDEXED BY coordinator_threads_open_requests_idx
                WHERE status IN ('active','reported') AND creation_trigger!='manual'
             )"
        } else {
            ""
        };
        let scope = if indexed {
            "AND t.id IN (SELECT thread_id FROM changed)"
        } else {
            ""
        };
        let candidates = tx
            .prepare(&format!(
                "{changed} SELECT c.id, COALESCE(c.filed,-1), c.status IN ('active','reported') FROM (
                    SELECT t.id, t.status, ({FILED_AT}) AS filed, r.settled_filed_at AS settled
                    FROM coordinator_threads t
                    LEFT JOIN coordinator_thread_requests r ON r.thread_id=t.id
                    WHERE t.creation_trigger!='manual' {scope}) c
                 WHERE COALESCE(c.filed,-1)>COALESCE(c.settled,-1) ORDER BY c.id"
            ))?
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut resolved = Vec::new();
        let unfinished = unfinished_sql();
        for (id, filed, open) in candidates {
            if open && tx.query_row(&unfinished, [&id], |r| r.get::<_, bool>(0))? {
                continue;
            }
            // A thread that is not open just takes note of the newer filing.
            resolve(&tx, &id, filed, now)?;
            if open {
                resolved.push(read_thread(&tx, &id)?.context("settled thread missing")?);
            }
        }
        if indexed {
            tx.execute("DELETE FROM coordinator_thread_filing_changes", [])?;
        }
        tx.commit()?;
        Ok(resolved)
    }
}

/// Whether this thread follows its filings rather than the board.
pub(super) fn is_tracked(conn: &Connection, id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM coordinator_thread_requests WHERE thread_id=?1)",
        [id],
        |r| r.get(0),
    )
    .map_err(Into::into)
}

/// `reported_at` is the last activity, not `now`: only a later turn reopens.
fn resolve(conn: &Connection, id: &str, filed: i64, now: i64) -> Result<()> {
    conn.execute(
        "UPDATE coordinator_threads SET status='resolved',reported_at=last_activity_at,
             updated_at=MAX(updated_at,?2),unrelated_turns_since_report=0
         WHERE id=?1 AND status IN ('active','reported')",
        params![id, now],
    )?;
    conn.execute(
        "INSERT INTO coordinator_thread_requests (thread_id,settled_filed_at) VALUES (?1,?2)
         ON CONFLICT(thread_id) DO UPDATE SET settled_filed_at=MAX(settled_filed_at,excluded.settled_filed_at)",
        params![id, filed],
    )?;
    Ok(())
}

/// The merged thread keeps whatever either side was still waiting for. A
/// resolved side's filing is not carried as dealt with, so it resolves the
/// conversation it turns out to belong to.
pub(super) fn merge_requests(conn: &Connection, survivor: &str, retired: &str, retired_open: bool) -> Result<()> {
    conn.execute(
        "INSERT INTO coordinator_thread_requests (thread_id,settled_filed_at,agent_at,agent_reported_at)
         SELECT ?1,CASE WHEN ?3 THEN settled_filed_at ELSE -1 END,agent_at,agent_reported_at
         FROM coordinator_thread_requests WHERE thread_id=?2
         ON CONFLICT(thread_id) DO UPDATE SET
             settled_filed_at=MAX(settled_filed_at,excluded.settled_filed_at),
             agent_at=CASE WHEN agent_at IS NULL THEN excluded.agent_at
                 ELSE MAX(agent_at,COALESCE(excluded.agent_at,0)) END,
             agent_reported_at=CASE WHEN agent_at>COALESCE(agent_reported_at,-1) THEN agent_reported_at
                 WHEN excluded.agent_at>COALESCE(excluded.agent_reported_at,-1) THEN excluded.agent_reported_at
                 ELSE MAX(COALESCE(agent_reported_at,-1),COALESCE(excluded.agent_reported_at,-1)) END",
        params![survivor, retired, retired_open],
    )?;
    Ok(())
}

/// Closing phrases that are a sign-off when they are the whole question.
const SIGN_OFFS: [&str; 11] = [
    "anything else",
    "is there anything else",
    "anything else i can help with",
    "is there anything else i can help with",
    "does that help",
    "does this help",
    "does that make sense",
    "does this make sense",
    "make sense",
    "any questions",
    "any other questions",
];

/// Words that open a question or a request when they lead a clause.
const REQUEST_LEADS: [&str; 30] = [
    "why", "what", "how", "when", "where", "which", "who", "can", "could", "should", "explain", "show", "tell",
    "change", "add", "remove", "drop", "revert", "update", "fix", "rename", "move", "stop", "make", "use", "handle",
    "include", "split", "let", "check",
];

/// Words that may come before a clause's lead without changing what it is.
const LEAD_FILLERS: [&str; 11] = [
    "and", "but", "so", "also", "ok", "okay", "yes", "no", "hey", "now", "then",
];

/// Words that mark a correction or complaint anywhere in an owner turn.
const OBJECTIONS: [&str; 16] = [
    "please", "pls", "but", "instead", "wrong", "broken", "not", "still", "needs", "fails", "failing", "failed",
    "doesn", "isn", "shouldn", "don",
];

/// A coordinator reply asks the owner something, anywhere in the message other
/// than fenced code, quotes, or a courtesy sign-off.
pub fn coordinator_reply_asks(reply: &str) -> bool {
    let fences = boss_pr_template::fenced_code_block_ranges(reply);
    let mut offset = 0usize;
    for segment in reply.split_inclusive('\n') {
        let start = offset;
        offset += segment.len();
        if fences.iter().any(|range| start < range.end && offset > range.start) {
            continue;
        }
        let line = segment.trim();
        if line.is_empty() || line.starts_with('>') {
            continue;
        }
        if asks(line) {
            return true;
        }
    }
    false
}

/// The owner is asking about or discussing an item, not only acknowledging or
/// mentioning it. Takes a positive signal: a question, a request or a
/// correction.
pub fn coordinator_owner_discussing(text: &str) -> bool {
    if coordinator_reply_asks(text) {
        return true;
    }
    text.to_ascii_lowercase()
        .split(['.', '!', '?', ',', ';', ':', '\n'])
        .any(asks_for_something)
}

fn asks_for_something(clause: &str) -> bool {
    let words: Vec<&str> = clause
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|word| !word.is_empty())
        .collect();
    let lead = words
        .iter()
        .find(|word| !LEAD_FILLERS.contains(word) && !id_token(word));
    lead.is_some_and(|word| REQUEST_LEADS.contains(word))
        || words.iter().any(|word| OBJECTIONS.contains(word))
        // "too aggressive", not "that one too".
        || words.windows(2).any(|pair| pair[0] == "too")
}

fn id_token(token: &str) -> bool {
    if token.starts_with("task_") || token.starts_with("proj_") || token.starts_with("chore_") {
        return true;
    }
    let rest = token.trim_start_matches(['t', 'p']);
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
}

fn asks(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    let mut offset = 0;
    for sentence in lower.split_inclusive(['.', '!', '?']) {
        let end = offset + sentence.len();
        let rest = &lower[end..];
        let ends_line_or_word = rest.is_empty() || rest.starts_with([' ', ')', '*', '_', '"']);
        if sentence.ends_with('?') && ends_line_or_word && !is_sign_off(sentence) {
            return true;
        }
        offset = end;
    }
    false
}

fn is_sign_off(sentence: &str) -> bool {
    SIGN_OFFS.contains(&sentence.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
}

fn backfill_turn_exchanges(conn: &rusqlite::Connection) -> Result<()> {
    let turns = conn
        .prepare(
            "SELECT DISTINCT i.turn_uid FROM coordinator_thread_items i
             JOIN coordinator_threads t ON t.id=i.thread_id
             WHERE t.creation_trigger!='manual' AND i.tag_source!='engine_notice'
               AND NOT EXISTS(SELECT 1 FROM coordinator_turn_exchanges e WHERE e.turn_uid=i.turn_uid)
             ORDER BY i.turn_uid",
        )?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for turn in turns {
        let items = conn
            .prepare("SELECT item_json FROM coordinator_history_items WHERE turn_uid=?1 ORDER BY item_seq, item_uid")?
            .query_map([&turn], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut operator = false;
        let mut asks_owner = false;
        for json in items {
            let item: CoordinatorChatItem = serde_json::from_str(&json)?;
            match item.kind {
                CoordinatorChatItemKind::Message(message) if message.role == CoordinatorChatMessageRole::Operator => {
                    operator = true;
                }
                CoordinatorChatItemKind::Message(message)
                    if message.role == CoordinatorChatMessageRole::Coordinator =>
                {
                    asks_owner |= coordinator_reply_asks(&message.text);
                }
                _ => {}
            }
        }
        conn.execute(
            "INSERT OR IGNORE INTO coordinator_turn_exchanges VALUES (?1,?2,?3)",
            params![turn, operator, asks_owner],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod question_text {
    use super::*;

    #[test]
    fn trailing_prose_does_not_hide_an_earlier_question() {
        assert!(coordinator_reply_asks(
            "Filed it. Should downloads retry too?\n\nI will watch CI."
        ));
    }

    #[test]
    fn a_question_in_an_earlier_sentence_is_kept() {
        assert!(coordinator_reply_asks("Should downloads retry too? I will watch CI."));
    }

    #[test]
    fn a_courtesy_sign_off_is_ignored() {
        assert!(!coordinator_reply_asks("Done. Does that help?"));
        assert!(!coordinator_reply_asks("Filed it. **Any questions?**"));
    }

    #[test]
    fn a_question_containing_a_sign_off_phrase_is_kept() {
        assert!(coordinator_reply_asks(
            "Filed it. Does it make sense to also delete the old blobs?"
        ));
        assert!(coordinator_reply_asks(
            "Should this cover uploads only, or anything else that writes blobs?"
        ));
    }

    #[test]
    fn sentence_end_uses_the_current_occurrence() {
        assert!(coordinator_reply_asks("Open https://example.com/why?q=1 later. why?"));
    }

    #[test]
    fn four_backtick_and_list_fences_hide_questions() {
        assert!(!coordinator_reply_asks("````md\n```\nwhy?\n```\n````\nDone."));
        assert!(!coordinator_reply_asks("- example\n  ```\n  why?\n  ```\nDone."));
        assert!(coordinator_reply_asks("````md\n```\nwhy?\n```\n````\nwhy?"));
    }

    #[test]
    fn acknowledgements_and_passing_mentions_are_not_discussion() {
        for text in [
            "Thanks, saw task_abc merged",
            "Sounds good, task_abc",
            "task_abc landed",
            "yes, saw task_abc",
            "awesome, thanks for doing task_abc",
            "Thanks, saw task_abc is in review",
            "Will do, task_abc",
            "Nice, that one too",
        ] {
            assert!(!coordinator_owner_discussing(text), "{text}");
        }
    }

    #[test]
    fn questions_requests_and_corrections_are_discussion() {
        for text in [
            "How many attempts will task_abc make?",
            "The retry on task_abc is too aggressive.",
            "Explain task_abc",
            "ok, and change the delay on task_abc",
            "task_abc should back off",
            "Looks good but cap it at three",
            "Please revisit task_abc",
        ] {
            assert!(coordinator_owner_discussing(text), "{text}");
        }
    }
}

#[cfg(test)]
#[path = "coordinator_settle_baseline.rs"]
mod read_volume_baseline;
