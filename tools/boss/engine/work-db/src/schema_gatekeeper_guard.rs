//! The schema's override triggers keep operator overrides and gatekeeper
//! transactions distinct, including edits occurring within the same clock
//! second as event creation.

#[cfg(test)]
mod tests {
    #[test]
    fn bootstrap_installs_gatekeeper_mutation_context_exempted_override_triggers() {
        let db = crate::WorkDb::open_in_memory().unwrap();
        let conn = db.connect().unwrap();
        for trigger in ["gatekeeper_events_task_override", "operator_questions_task_override"] {
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1",
                    [trigger],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(
                sql.contains("gatekeeper_mutation_context"),
                "{trigger} missing gatekeeper_mutation_context exemption: {sql}"
            );
        }
    }
}
