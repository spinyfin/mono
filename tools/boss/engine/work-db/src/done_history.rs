//! Page completed families before loading their full card projections.
use super::*;
use boss_engine_utils::iso8601::parse_stored_timestamp;
use boss_protocol::{DONE_HISTORY_PAGE_SIZE, DoneHistoryCursor, DoneHistoryPage, DoneHistoryQuery};
use std::collections::BTreeSet;

impl WorkDb {
    pub fn done_history_page(&self, query: &DoneHistoryQuery) -> Result<DoneHistoryPage> {
        let mut connection = self.connect()?;
        let conn = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut roots = if let Some(id) = &query.reveal_id {
            vec![DoneHistoryCursor {
                completed_epoch_s: 0,
                id: chain_root(&conn, id)?,
            }]
        } else {
            history_roots(&conn, query)?
        };
        let has_more = roots.len() > DONE_HISTORY_PAGE_SIZE;
        roots.truncate(DONE_HISTORY_PAGE_SIZE);
        let next_cursor = has_more.then(|| roots.last().unwrap().clone());
        let root_ids: Vec<_> = roots.into_iter().map(|row| row.id).collect();
        let mut closure: BTreeSet<String> = root_ids.iter().cloned().collect();
        for root in &root_ids {
            closure.extend(collect_chain_revision_ids(&conn, root)?);
        }
        let requested = root_ids.iter().map(String::as_str).collect::<Vec<_>>();
        let patch = super::board_patch::read_cards(
            &conn,
            &query.product_id,
            &closure,
            &requested,
            boss_engine_utils::epoch_time::now_epoch_secs(),
        )?;
        // A reveal for a different product must not leak a root id either.
        let root_ids = root_ids.into_iter().filter(|id| !patch.absent.contains(id)).collect();
        Ok(DoneHistoryPage {
            product_id: query.product_id.clone(),
            root_ids,
            items: patch.items,
            next_cursor,
        })
    }

    /// Select only distinct URL strings, never descriptions, runtimes or reviews.
    pub fn work_repository_urls(&self, product_id: &str) -> Result<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT url FROM (
                SELECT trim(repo_remote_url) AS url, 0 AS rank, updated_at AS recency
                FROM products WHERE id = ?1
                UNION ALL
                SELECT trim(repo_remote_url), 1, updated_at FROM tasks
                WHERE product_id = ?1 AND deleted_at IS NULL AND status != 'archived'
             ) WHERE url IS NOT NULL AND url != ''
             GROUP BY url ORDER BY MIN(rank), MAX(recency) DESC, url",
        )?;
        collect_rows(stmt.query_map([product_id], |row| row.get(0))?)
    }
}

fn history_roots(conn: &Connection, query: &DoneHistoryQuery) -> Result<Vec<DoneHistoryCursor>> {
    let search = query.search.trim().to_lowercase();
    let matching_roots = if search.is_empty() {
        None
    } else {
        let mut matches = Vec::new();
        // An ASCII term is filtered in SQL, so only matching ids are read.
        // SQLite's `lower` folds ASCII only, so other terms compare in Rust.
        let prefilter = if search.is_ascii() {
            "AND (instr(lower(name), ?2) > 0 OR instr(lower(description), ?2) > 0
                  OR ?2 IN ('#' || short_id, CAST(short_id AS TEXT)))"
        } else {
            "AND ?2 IS NOT NULL"
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT id, name, description, short_id FROM tasks
             WHERE product_id = ?1 AND deleted_at IS NULL {prefilter}"
        ))?;
        let mut rows = stmt.query([&query.product_id, &search])?;
        while let Some(row) = rows.next()? {
            if search.is_ascii() {
                matches.push(row.get::<_, String>(0)?);
                continue;
            }
            let name: String = row.get(1)?;
            let description: String = row.get(2)?;
            let short: Option<i64> = row.get(3)?;
            if name.to_lowercase().contains(&search)
                || description.to_lowercase().contains(&search)
                || short.is_some_and(|id| search == format!("#{id}") || search == id.to_string())
            {
                matches.push(row.get::<_, String>(0)?);
            }
        }
        Some(
            chain_helpers::chain_roots(conn, &matches)?
                .into_values()
                .collect::<BTreeSet<_>>(),
        )
    };
    // Scan compact ordering keys only. Historical briefs and derivations are
    // materialized for at most one page, even in the all-time recency bucket.
    let mut stmt = conn.prepare(
        "SELECT id, COALESCE(completed_at, updated_at), project_id FROM tasks t
         WHERE product_id = ?1 AND deleted_at IS NULL AND status = 'done'
           AND source_automation_id IS NULL
           AND (kind != 'revision' OR parent_task_id IS NULL OR NOT EXISTS (
               SELECT 1 FROM tasks p WHERE p.id = t.parent_task_id
                 AND p.product_id = t.product_id AND p.deleted_at IS NULL))",
    )?;
    let mut rows = stmt.query([&query.product_id])?;
    let mut roots = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let stamp: String = row.get(1)?;
        let project: Option<String> = row.get(2)?;
        if query.unprojected && project.is_some()
            || !query.project_ids.is_empty() && !project.as_ref().is_some_and(|id| query.project_ids.contains(id))
            || matching_roots.as_ref().is_some_and(|matches| !matches.contains(&id))
        {
            continue;
        }
        let completed_epoch_s = parse_stored_timestamp(&stamp).unwrap_or(0);
        let cursor = DoneHistoryCursor { completed_epoch_s, id };
        if query
            .before
            .as_ref()
            .is_some_and(|before| (cursor.completed_epoch_s, &cursor.id) >= (before.completed_epoch_s, &before.id))
        {
            continue;
        }
        roots.push(cursor);
    }
    roots.sort_unstable_by(|a, b| (b.completed_epoch_s, &b.id).cmp(&(a.completed_epoch_s, &a.id)));
    roots.truncate(DONE_HISTORY_PAGE_SIZE + 1);
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, WorkDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::test_support::open_with_cached_schema(dir.path().join("history.db")).unwrap();
        let conn = db.connect().unwrap();
        conn.execute_batch(
            "INSERT INTO products(id,name,slug,status,created_at,updated_at,repo_remote_url)
            VALUES ('history','History','history','active','1','1','https://example.com/default');",
        )
        .unwrap();
        for i in 0..55 {
            conn.execute("INSERT INTO tasks(id,product_id,kind,name,description,status,created_at,updated_at,completed_at,repo_remote_url)
                VALUES (?1,'history','chore',?1,'Completed work','done','1','2','2','https://example.com/old')",
                [format!("root-{i:03}")]).unwrap();
            conn.execute("INSERT INTO tasks(id,product_id,kind,name,description,status,parent_task_id,created_at,updated_at,completed_at)
                VALUES (?1,'history','revision','Revision',?2,'done',?3,'1','2','2')",
                params![format!("revision-{i:03}"), format!("Unique needle {i:03}"), format!("root-{i:03}")]).unwrap();
        }
        drop(conn);
        (dir, db)
    }

    #[test]
    fn pages_reach_every_family_without_duplicates_and_keep_revisions() {
        let (_dir, db) = fixture();
        let mut query = DoneHistoryQuery::builder().product_id("history").build();
        let first = db.done_history_page(&query).unwrap();
        assert_eq!(first.root_ids.len(), DONE_HISTORY_PAGE_SIZE);
        assert!(first.items.iter().any(|entry| matches!(&entry.item,
            WorkItem::Task(task) if task.kind == TaskKind::Revision && task.navigator.is_some())));
        query.before = first.next_cursor;
        let second = db.done_history_page(&query).unwrap();
        assert!(second.next_cursor.is_none());
        assert!(!second.root_ids.is_empty());
        assert!(first.root_ids.iter().all(|id| !second.root_ids.contains(id)));
        let ids: BTreeSet<_> = first.root_ids.into_iter().chain(second.root_ids).collect();
        let conn = db.connect().unwrap();
        let expected = conn
            .prepare("SELECT id FROM tasks WHERE kind = 'chore'")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<BTreeSet<_>>>()
            .unwrap();
        assert_eq!(ids, expected);
    }

    #[test]
    fn search_finds_old_revision_and_reveal_is_product_scoped() {
        let (_dir, db) = fixture();
        let query = DoneHistoryQuery::builder()
            .product_id("history")
            .search("needle 000")
            .build();
        let page = db.done_history_page(&query).unwrap();
        assert_eq!(page.root_ids, ["root-000"]);
        assert!(page.next_cursor.is_none());
        let query = DoneHistoryQuery::builder()
            .product_id("history")
            .reveal_id("revision-000")
            .build();
        assert_eq!(db.done_history_page(&query).unwrap().root_ids, ["root-000"]);
        let query = DoneHistoryQuery::builder()
            .product_id("another-product")
            .reveal_id("revision-000")
            .build();
        let page = db.done_history_page(&query).unwrap();
        assert!(page.root_ids.is_empty() && page.items.is_empty());
        let query = DoneHistoryQuery::builder()
            .product_id("history")
            .project_ids(vec!["other".into()])
            .build();
        assert!(db.done_history_page(&query).unwrap().items.is_empty());
    }

    #[test]
    fn search_folds_case_for_ascii_and_other_terms_and_matches_short_ids() {
        let (_dir, db) = fixture();
        db.connect()
            .unwrap()
            .execute_batch(
                "UPDATE tasks SET name = 'Ünïcode Title' WHERE id = 'root-001';
                 UPDATE tasks SET short_id = 4242 WHERE id = 'root-002';",
            )
            .unwrap();
        let roots = |term: &str| {
            let query = DoneHistoryQuery::builder().product_id("history").search(term).build();
            db.done_history_page(&query).unwrap().root_ids
        };
        assert_eq!(roots("NEEDLE 000"), ["root-000"]);
        assert_eq!(roots("ünÏcode"), ["root-001"]);
        assert_eq!(roots("#4242"), ["root-002"]);
        assert_eq!(roots("4242"), ["root-002"]);
        assert!(roots("424").is_empty());
    }

    #[test]
    fn repository_choices_return_only_distinct_urls_including_old_history() {
        let (_dir, db) = fixture();
        assert_eq!(
            db.work_repository_urls("history").unwrap(),
            ["https://example.com/default", "https://example.com/old"]
        );
        assert!(db.work_repository_urls("another-product").unwrap().is_empty());
    }
}
