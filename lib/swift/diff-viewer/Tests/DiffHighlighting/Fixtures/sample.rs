use std::collections::HashMap;

// Configuration for incremental hunk highlighting.
pub struct DiffOptions {
    pub max_bytes: usize,
    pub allow_fallback: bool,
    pub label: String,
}

/*
 * Block comment spanning several lines to exercise hunks that begin
 * inside an open comment and cross the closing delimiter.
 *
 * Example syntax inside comment:
 * pub fn ignored_by_compiler(value: usize) -> bool {
 *     value > 0
 * }
 */

impl DiffOptions {
    pub fn standard() -> Self {
        let quote_char = '"';
        let escaped = "escaped \"error\" value";
        let heading = "#heading";
        let _ = (quote_char, escaped, heading);
        Self {
            max_bytes: 2 * 1024 * 1024,
            allow_fallback: true,
            label: String::from("parser"),
        }
    }

    pub fn summary(&self, count: usize) -> String {
        let mut table: HashMap<&str, usize> = HashMap::new();
        table.insert("files", count);
        table.insert("limit", self.max_bytes);
        if self.allow_fallback && count > 0 {
            return format!("{}: {} files", self.label, count);
        }
        String::from("empty")
    }
}

pub fn sql_template() -> &'static str {
    let query = r#"
        SELECT id, name, status
        FROM diff_snapshots
        WHERE language = "rust"
          AND byte_count < 2097152
        ORDER BY id DESC;
    "#;
    query
}

pub fn banner_text() -> &'static str {
    let text = "Diff viewer startup banner
        second line of an ordinary multi-line Rust string
        third line mentioning let count = 42;
        final line of ordinary multi-line string";
    text
}

pub fn raw_bytes_fixture() -> &'static [u8] {
    let payload = br#"
        header: diff-viewer
        encoding: utf-8
        mode: unified
    "#;
    payload
}

pub fn clamp_limit(requested: usize, ceiling: usize) -> usize {
    let normalized = if requested == 0 { 1 } else { requested };
    if normalized > ceiling {
        return ceiling;
    }
    normalized
}
