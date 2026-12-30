//! Transcript fixtures.

/// `write_assistant_transcript`.
///
/// Requires in scope: `Path`, `WorkDb`; the expanding crate depends on
/// `serde_json`.
#[macro_export]
macro_rules! assistant_transcript_fixture {
    () => {
        /// Write a single-turn assistant transcript JSONL for `execution_id`
        /// and register its path, so the no-op gate's transcript read finds
        /// `text`. Mirrors the pr_review fixtures' transcript seeding.
        pub fn write_assistant_transcript(db: &WorkDb, workspace_path: &Path, execution_id: &str, text: &str) {
            let obj = serde_json::json!({
                "type": "assistant",
                "message": { "content": [{"type": "text", "text": text}] }
            });
            let jsonl = format!("{obj}\n");
            let transcript_path = workspace_path.join(format!("transcript-{execution_id}.jsonl"));
            std::fs::write(&transcript_path, jsonl.as_bytes()).unwrap();
            db.set_run_transcript_path_if_unset(execution_id, transcript_path.to_str().unwrap())
                .unwrap();
        }
    };
}
