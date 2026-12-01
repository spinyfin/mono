//! Bazelrc lexical rules (line continuation and shell-style token splitting).
//!
//! Vendored here rather than depending on the workspace-internal `publish = false`
//! `bazel-support` crate so `repobin` remains self-contained for `cargo install repobin`
//! and crates.io publishing. Exact behavioral parity with `//lib/rust/bazel_support`
//! is enforced by `//tools/repobin:bazelrc_lex_contract_test`.

/// Join `\`-continued lines in a `.bazelrc` file, returning `(start_line_1based, logical_line)`.
pub fn logical_bazelrc_lines(contents: &str) -> Result<Vec<(u32, String)>, &'static str> {
    let mut result = Vec::new();
    let mut current = String::new();
    let mut current_start_line = 1u32;

    for (index, line) in contents.lines().enumerate() {
        let line_number = (index + 1) as u32;
        if current.is_empty() {
            current_start_line = line_number;
        }

        let continued = line.ends_with('\\');
        if continued {
            current.push_str(&line[..line.len() - 1]);
            continue;
        }

        current.push_str(line);
        result.push((current_start_line, current.clone()));
        current.clear();
    }

    if !current.is_empty() {
        return Err("unterminated bazelrc line continuation");
    }

    Ok(result)
}

/// Split a logical `.bazelrc` line into tokens, respecting single/double quotes,
/// backslash escapes (outside single quotes), and unquoted `#` comments.
pub fn shell_split(line: &str) -> Result<Vec<String>, &'static str> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            ch if ch.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            '#' if !in_single && !in_double => break,
            other => current.push(other),
        }
    }

    if in_single || in_double {
        return Err("unterminated quoted string");
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    Ok(tokens)
}
