//! Durable reasons for conflict remediation that has no working fix vehicle.
use super::*;

pub const CONFLICT_WORKSPACE_FAILURE: &str = "workspace_preparation_failed: ";
pub const REPEATED_DECLARED_BLOCKER_REASON: &str = "repeated_declared_blocker";

pub(super) const MIGRATION_ID: &str = "20261109_1500_conflict_workspace_recovery";
pub(super) const DECLARED_BLOCKER_MIGRATION_ID: &str = "20261203_1945_conflict_declared_blocker";

/// Outcome of evaluating a dead conflict-resolution revision before superseding
/// its attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadConflictRevisionVerdict {
    /// No declared blocker, or first occurrence on the current base (now
    /// recorded on the attempt so a repeat on the same base stops).
    AllowRetry,
    /// A prior attempt on the same PR head and unchanged base already failed
    /// with the same declared blocker; this attempt was marked `failed` and
    /// surfaced on the parent card and attention item.
    StoppedRepeatedBlocker(Box<ConflictResolution>),
}

/// Durable columns for tracking declared conflict-worker blockers, the base
/// branch tip observed when an attempt ran, and the last failing shell command
/// observed on an execution.
pub(super) fn migrate_declared_blocker(conn: &Connection) -> Result<()> {
    for (table, column, ddl) in [
        (
            "conflict_resolutions",
            "observed_base_sha",
            "ALTER TABLE conflict_resolutions ADD COLUMN observed_base_sha TEXT",
        ),
        (
            "conflict_resolutions",
            "declared_blocker",
            "ALTER TABLE conflict_resolutions ADD COLUMN declared_blocker TEXT",
        ),
        (
            "work_executions",
            "last_failed_command",
            "ALTER TABLE work_executions ADD COLUMN last_failed_command TEXT",
        ),
    ] {
        if !super::schema_init::table_has_column(conn, table, column)? {
            conn.execute_batch(ddl)?;
        }
    }
    Ok(())
}

/// Per-attempt recovery bookkeeping for a failed conflict workspace: how many
/// times a recovery probe resumed it, the host whose refusal failed it
/// (`NULL` for a local or mechanical-rung failure), the failure context
/// (host plus PR head and base) the last resume saw, whether its revision's
/// failure was already consumed by a resume, and how many consecutive
/// mechanical-rung lease failures it has had.
pub(super) fn migrate(conn: &Connection) -> Result<()> {
    for (column, ddl) in [
        (
            "workspace_resumes",
            "ALTER TABLE conflict_resolutions ADD COLUMN workspace_resumes INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "workspace_failure_host",
            "ALTER TABLE conflict_resolutions ADD COLUMN workspace_failure_host TEXT",
        ),
        (
            "workspace_resume_context",
            "ALTER TABLE conflict_resolutions ADD COLUMN workspace_resume_context TEXT",
        ),
        (
            "workspace_failure_consumed",
            "ALTER TABLE conflict_resolutions ADD COLUMN workspace_failure_consumed INTEGER NOT NULL DEFAULT 0",
        ),
        (
            "rung1_lease_failures",
            "ALTER TABLE conflict_resolutions ADD COLUMN rung1_lease_failures INTEGER NOT NULL DEFAULT 0",
        ),
    ] {
        if !super::schema_init::table_has_column(conn, "conflict_resolutions", column)? {
            conn.execute_batch(ddl)?;
        }
    }
    Ok(())
}

pub fn conflict_workspace_failed(attempt: &ConflictResolution) -> bool {
    attempt.status == "failed"
        && attempt
            .failure_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with(CONFLICT_WORKSPACE_FAILURE))
}

#[derive(Debug, Clone, Default)]
struct DeclaredConflictBlocker {
    explanation: String,
    recorded_failed_command: Option<String>,
    failing_command: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct ConflictStopWorkerContext {
    declared_explanation: Option<String>,
    fallback_error: Option<String>,
    failing_command: Option<String>,
    preserved: Option<(String, String)>,
}

fn strip_worker_failure_header(detail: &str) -> &str {
    const MARKER: &str = "This attempt will not be retried automatically.";
    let trimmed = detail.trim();
    if trimmed.starts_with("Execution `")
        && let Some((_, rest)) = trimmed.split_once(MARKER)
    {
        let rest = rest.trim();
        if !rest.is_empty() {
            return rest;
        }
    }
    trimmed
}

fn compact_single_line(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        collapsed
    } else {
        let mut out: String = collapsed.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn format_failed_command(command: &str, exit_code: i64) -> String {
    let cmd = compact_single_line(command, 320).replace('`', "'");
    format!("`{cmd}` (exit {exit_code})")
}

/// Commands that should never be recorded as a terminal failing command:
/// Boss's own `propose done`/`propose blocked` invocations and read-only
/// search/probe commands (`grep`, `rg`, `find`, `jj log`, etc.) whose non-zero
/// exit codes (e.g. exit 1 = "no matches") are incidental.
fn is_ignored_failed_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.contains("propose done") || trimmed.contains("propose blocked") {
        return true;
    }
    let mut words = trimmed.split_whitespace().peekable();
    // Skip leading `ENV=val` assignments (e.g. `RUST_LOG=debug rg ...`).
    while let Some(w) = words.peek() {
        if w.contains('=') && !w.starts_with('-') && !w.starts_with('"') && !w.starts_with('\'') {
            words.next();
        } else {
            break;
        }
    }
    let Some(raw_bin) = words.next() else {
        return true;
    };
    let bin = raw_bin
        .trim_matches(|c| matches!(c, '"' | '\''))
        .rsplit('/')
        .next()
        .unwrap_or(raw_bin);
    if matches!(
        bin,
        "grep"
            | "egrep"
            | "fgrep"
            | "rg"
            | "ag"
            | "ack"
            | "find"
            | "fd"
            | "locate"
            | "which"
            | "test"
            | "["
            | "diff"
            | "cmp"
    ) {
        return true;
    }
    if matches!(bin, "jj" | "git") {
        // Skip global flags like `-R <repo>` or `-C <dir>` to inspect the subcommand.
        while let Some(arg) = words.next() {
            if matches!(arg, "-R" | "-C" | "--repository" | "--git-dir" | "--work-tree") {
                let _ = words.next();
                continue;
            }
            if arg.starts_with('-') {
                continue;
            }
            return matches!(
                (bin, arg),
                ("jj", "log" | "status" | "st" | "diff" | "show" | "evolog" | "op")
                    | (
                        "git",
                        "log" | "status" | "diff" | "show" | "grep" | "rev-parse" | "ls-files"
                    )
            );
        }
    }
    false
}

const KNOWN_COMMAND_PREFIXES: &[&str] = &[
    "bazel ",
    "bin/checkleft",
    "checkleft ",
    "\"$CUBE_BIN\"",
    "cube ",
    "cargo ",
    "npm ",
    "pnpm ",
    "yarn ",
    "pytest",
    "go ",
    "jj ",
    "git ",
    "gh ",
    "make ",
    "python",
    "uv ",
    "sh ",
    "bash ",
    "rustc ",
    "swift ",
];

fn extract_exit_code_near(text: &str) -> Option<i64> {
    let lower = text.to_ascii_lowercase();
    for marker in ["exited with code ", "exited ", "exit code ", "(exit "] {
        if let Some(idx) = lower.find(marker) {
            let rest = &lower[idx + marker.len()..];
            let digits: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            if let Ok(code) = digits.parse::<i64>()
                && code != 0
            {
                return Some(code);
            }
        }
    }
    None
}

fn extract_command_from_explanation(explanation: &str) -> Option<String> {
    let mut rest = explanation;
    while let Some(start) = rest.find('`') {
        let after_start = &rest[start + 1..];
        let Some(end) = after_start.find('`') else {
            break;
        };
        let span = after_start[..end].trim();
        let tail = &after_start[end + 1..];
        if KNOWN_COMMAND_PREFIXES.iter().any(|p| span.starts_with(p)) {
            return Some(match extract_exit_code_near(tail.lines().next().unwrap_or(tail)) {
                Some(code) => format!("`{span}` (exit {code})"),
                None => format!("`{span}`"),
            });
        }
        rest = tail;
    }
    for line in explanation.lines() {
        let lower = line.to_ascii_lowercase();
        let Some(code) = extract_exit_code_near(&lower) else {
            continue;
        };
        for tool in [
            "bazel",
            "bin/checkleft",
            "checkleft",
            "cargo",
            "npm",
            "pnpm",
            "yarn",
            "pytest",
            "cube",
            "jj",
            "git",
            "gh",
        ] {
            for (idx, _) in lower.match_indices(tool) {
                if idx > 0 && lower.as_bytes()[idx - 1].is_ascii_alphanumeric() {
                    continue;
                }
                let after = line[idx..].trim();
                let mut words = after.split_whitespace();
                let Some(first) = words.next() else {
                    continue;
                };
                let cmd = match words.next() {
                    Some(sub)
                        if sub
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/' | ':'))
                            && !matches!(sub.to_ascii_lowercase().as_str(), "exited" | "failed" | "returned") =>
                    {
                        format!("{first} {sub}")
                    }
                    _ => first.to_owned(),
                };
                return Some(format!("`{cmd}` (exit {code})"));
            }
        }
    }
    None
}

fn is_volatile_run_token(token: &str) -> bool {
    if token.starts_with("exec_") || token.starts_with("crz_") || token.starts_with("task_") {
        return true;
    }
    if let Some((_, suffix)) = token.rsplit_once("-agent-")
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    false
}

fn normalize_blocker_text(text: &str) -> String {
    text.split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '/' | '.' | ':'))
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_ascii_lowercase())
        .filter(|tok| !is_volatile_run_token(tok))
        .collect::<Vec<_>>()
        .join(" ")
}

fn diagnostic_locations(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | '\'' | '"' | '`'));
        let token = token.trim_end_matches('.');
        let Some((path, line_part)) = token.split_once(':') else {
            continue;
        };
        let line_digits: String = line_part.chars().take_while(|c| c.is_ascii_digit()).collect();
        if line_digits.is_empty() || !path.contains('/') {
            continue;
        }
        let Some((_, file)) = path.rsplit_once('/') else {
            continue;
        };
        let valid_ext = file.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty() && !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric())
        });
        if valid_ext {
            let loc = format!("{}:{line_digits}", path.to_ascii_lowercase());
            if !out.contains(&loc) {
                out.push(loc);
            }
        }
    }
    out
}

fn is_generic_blocker_stopword(tok: &str) -> bool {
    tok.len() < 4
        || matches!(
            tok,
            "this"
                | "that"
                | "with"
                | "from"
                | "have"
                | "were"
                | "been"
                | "into"
                | "also"
                | "only"
                | "still"
                | "same"
                | "after"
                | "before"
                | "because"
                | "when"
                | "while"
                | "cannot"
                | "could"
                | "would"
                | "should"
                | "blocked"
                | "blocker"
                | "failed"
                | "failing"
                | "failure"
                | "error"
                | "errors"
                | "exit"
                | "exited"
                | "code"
                | "main"
                | "push"
                | "gate"
                | "test"
                | "tests"
                | "build"
                | "local"
                | "locally"
                | "conflict"
                | "conflicts"
                | "resolved"
                | "rebased"
                | "unchanged"
                | "pre-push"
                | "pre-existing"
                | "worker"
                | "attempt"
                | "branch"
                | "workspace"
        )
}

fn significant_explanation_tokens<'a>(norm_explanation: &'a str, norm_command: &str) -> Vec<&'a str> {
    let cmd_tokens: std::collections::HashSet<&str> = norm_command.split_whitespace().collect();
    let mut out = Vec::new();
    for tok in norm_explanation.split_whitespace() {
        if is_generic_blocker_stopword(tok) || cmd_tokens.contains(tok) {
            continue;
        }
        if !out.contains(&tok) {
            out.push(tok);
        }
    }
    out
}

fn explanations_overlap_beyond_command(norm_a: &str, norm_b: &str, norm_cmd: &str) -> bool {
    let toks_a = significant_explanation_tokens(norm_a, norm_cmd);
    let toks_b = significant_explanation_tokens(norm_b, norm_cmd);
    if toks_a.is_empty() || toks_b.is_empty() {
        return false;
    }
    let shared = toks_a.iter().filter(|t| toks_b.contains(t)).count();
    let min_len = toks_a.len().min(toks_b.len());
    shared >= 2 && shared * 5 >= min_len * 2
}

fn same_declared_blocker(a: &DeclaredConflictBlocker, b: &DeclaredConflictBlocker) -> bool {
    let norm_a = normalize_blocker_text(&a.explanation);
    let norm_b = normalize_blocker_text(&b.explanation);
    if !norm_a.is_empty() && norm_a == norm_b {
        return true;
    }
    let locs_a = diagnostic_locations(&a.explanation);
    let locs_b = diagnostic_locations(&b.explanation);
    if !locs_a.is_empty() && locs_a.iter().any(|loc| locs_b.contains(loc)) {
        return true;
    }
    // If both explanations cite concrete `path:line` diagnostics and none
    // overlap, they point at different failures even if they ran the same
    // generic command (e.g. `bazel test //...`).
    if !locs_a.is_empty() && !locs_b.is_empty() {
        return false;
    }
    if let (Some(cmd_a), Some(cmd_b)) = (
        a.recorded_failed_command.as_deref(),
        b.recorded_failed_command.as_deref(),
    ) {
        let norm_cmd_a = normalize_blocker_text(cmd_a);
        let norm_cmd_b = normalize_blocker_text(cmd_b);
        if !norm_cmd_a.is_empty()
            && norm_cmd_a == norm_cmd_b
            && explanations_overlap_beyond_command(&norm_a, &norm_b, &norm_cmd_a)
        {
            return true;
        }
    }
    false
}

pub(crate) fn has_declared_blocker_for_revision_on(conn: &Connection, revision_task_id: &str) -> Result<bool> {
    Ok(declared_blocker_for_revision_on(conn, revision_task_id)?.is_some())
}

fn declared_blocker_for_revision_on(
    conn: &Connection,
    revision_task_id: &str,
) -> Result<Option<DeclaredConflictBlocker>> {
    let has_open_question: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM operator_questions WHERE work_item_id = ?1 AND status = 'open')
             OR EXISTS(SELECT 1 FROM operator_question_links WHERE work_item_id = ?1 AND status = 'open')",
        [revision_task_id],
        |row| row.get(0),
    )?;
    if has_open_question {
        return Ok(None);
    }
    struct RevisionExecRow {
        id: String,
        run_done_outcome: Option<String>,
        last_failed_command: Option<String>,
        last_error: Option<String>,
    }
    let Some(exec_row) = conn
        .query_row(
            "SELECT id, run_done_outcome, last_failed_command, last_error
               FROM work_executions
              WHERE work_item_id = ?1 AND kind = 'revision_implementation'
              ORDER BY created_at DESC, rowid DESC
              LIMIT 1",
            [revision_task_id],
            |row| {
                Ok(RevisionExecRow {
                    id: row.get(0)?,
                    run_done_outcome: row.get(1)?,
                    last_failed_command: row.get(2)?,
                    last_error: row.get(3)?,
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let RevisionExecRow {
        id: exec_id,
        run_done_outcome,
        last_failed_command,
        last_error,
    } = exec_row;

    let mut proposal_texts: Vec<String> = Vec::new();
    let mut proposal_blocked = false;
    let mut queue_ci_failed_cmd: Option<String> = None;
    {
        let mut stmt = conn.prepare(
            "SELECT kind, payload_json FROM worker_proposals
              WHERE work_item_id = ?1 AND execution_id = ?2
                AND kind IN ('run_done', 'blocked') AND state = 'applied'
              ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![revision_task_id, exec_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (kind, payload_json) = row?;
            let Ok(payload) = serde_json::from_str::<serde_json::Value>(&payload_json) else {
                continue;
            };
            if kind == "blocked" {
                proposal_blocked = true;
                if let Some(reason) = payload.get("reason").and_then(|v| v.as_str()).map(str::trim)
                    && !reason.is_empty()
                    && !proposal_texts.iter().any(|seen| seen == reason)
                {
                    proposal_texts.push(reason.to_owned());
                }
            } else if kind == "run_done" && payload.get("outcome").and_then(|v| v.as_str()) == Some("blocked") {
                proposal_blocked = true;
                if let Some(summary) = payload.get("summary").and_then(|v| v.as_str()).map(str::trim)
                    && !summary.is_empty()
                    && !proposal_texts.iter().any(|seen| seen == summary)
                {
                    proposal_texts.push(summary.to_owned());
                }
                if queue_ci_failed_cmd.is_none()
                    && let Some(runs) = payload
                        .get("queue_ci_evidence")
                        .and_then(|e| e.get("runs"))
                        .and_then(|r| r.as_array())
                {
                    for run in runs {
                        let code = run.get("exit_code").and_then(|v| v.as_i64()).unwrap_or(0);
                        if code != 0
                            && let Some(cmd) = run.get("command").and_then(|v| v.as_str()).map(str::trim)
                            && !cmd.is_empty()
                        {
                            queue_ci_failed_cmd = Some(format_failed_command(cmd, code));
                            break;
                        }
                    }
                }
            }
        }
    }

    let audit_declared_blocked: bool = if proposal_blocked || run_done_outcome.as_deref() == Some("blocked") {
        true
    } else {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_status_audit WHERE work_item_id = ?1 AND basis = 'declared_blocked')",
            [revision_task_id],
            |row| row.get(0),
        )?
    };
    if !audit_declared_blocked {
        return Ok(None);
    }

    let explanation = if !proposal_texts.is_empty() {
        proposal_texts.join("\n\n")
    } else {
        let task_detail: Option<String> = conn
            .query_row(
                "SELECT blocked_detail FROM tasks WHERE id = ?1",
                [revision_task_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let run_error: Option<String> = conn
            .query_row(
                "SELECT error_text FROM work_runs WHERE execution_id = ?1 ORDER BY created_at DESC, id DESC LIMIT 1",
                [&exec_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        task_detail
            .or(run_error)
            .or(last_error)
            .map(|text| strip_worker_failure_header(&text).to_owned())
            .unwrap_or_default()
    };
    if explanation.trim().is_empty() {
        return Ok(None);
    }

    let recorded_failed_command = last_failed_command
        .filter(|s| !s.trim().is_empty())
        .or(queue_ci_failed_cmd);
    let failing_command = recorded_failed_command
        .clone()
        .or_else(|| extract_command_from_explanation(&explanation));

    Ok(Some(DeclaredConflictBlocker {
        explanation,
        recorded_failed_command,
        failing_command,
    }))
}

fn collect_conflict_stop_worker_context(
    conn: &Connection,
    attempt: &ConflictResolution,
) -> Result<ConflictStopWorkerContext> {
    let mut ctx = ConflictStopWorkerContext::default();
    let mut stmt = conn.prepare(
        "SELECT cr.id, cr.declared_blocker, cr.revision_task_id, cr.head_sha_before
           FROM conflict_resolutions cr
          WHERE cr.work_item_id = ?1 AND cr.pr_url = ?2
          ORDER BY CASE WHEN cr.id = ?3 THEN 0 ELSE 1 END, cr.created_at DESC, cr.id DESC",
    )?;
    let attempts = stmt
        .query_map(params![attempt.work_item_id, attempt.pr_url, attempt.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    for (_cr_id, stored_blocker, revision_task_id, head_sha_before) in &attempts {
        let Some(rev_id) = revision_task_id.as_deref() else {
            if ctx.declared_explanation.is_none()
                && let Some(stored) = stored_blocker.as_deref().map(str::trim).filter(|s| !s.is_empty())
            {
                ctx.declared_explanation = Some(stored.to_owned());
                ctx.failing_command = extract_command_from_explanation(stored);
            }
            continue;
        };

        if ctx.declared_explanation.is_none() {
            if let Some(blocker) = declared_blocker_for_revision_on(conn, rev_id)? {
                ctx.declared_explanation = Some(blocker.explanation);
                ctx.failing_command = blocker.failing_command;
            } else if let Some(stored) = stored_blocker.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                ctx.declared_explanation = Some(stored.to_owned());
                ctx.failing_command = extract_command_from_explanation(stored);
            }
        }

        if ctx.fallback_error.is_none() {
            struct RevisionFallbackErrors {
                dispatch_err: Option<String>,
                blocked_detail: Option<String>,
                exec_err: Option<String>,
                run_err: Option<String>,
            }
            let fallback = conn
                .query_row(
                    "SELECT t.dispatch_failed_error, t.blocked_detail,
                            (SELECT we.last_error FROM work_executions we
                              WHERE we.work_item_id = t.id ORDER BY we.created_at DESC, we.rowid DESC LIMIT 1),
                            (SELECT wr.error_text FROM work_executions we
                              JOIN work_runs wr ON wr.execution_id = we.id
                              WHERE we.work_item_id = t.id ORDER BY wr.created_at DESC, wr.id DESC LIMIT 1)
                       FROM tasks t WHERE t.id = ?1",
                    [rev_id],
                    |row| {
                        Ok(RevisionFallbackErrors {
                            dispatch_err: row.get(0)?,
                            blocked_detail: row.get(1)?,
                            exec_err: row.get(2)?,
                            run_err: row.get(3)?,
                        })
                    },
                )
                .optional()?;
            if let Some(RevisionFallbackErrors {
                dispatch_err,
                blocked_detail,
                exec_err,
                run_err,
            }) = fallback
            {
                let candidate = dispatch_err
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        run_err
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| strip_worker_failure_header(&s).to_owned())
                    })
                    .or_else(|| exec_err.filter(|s| !s.trim().is_empty()))
                    .or_else(|| {
                        blocked_detail
                            .filter(|s| !s.trim().is_empty() && !s.starts_with("Spawning remediation attempt"))
                            .map(|s| strip_worker_failure_header(&s).to_owned())
                    });
                if let Some(err) = candidate {
                    ctx.fallback_error = Some(err);
                }
            }
        }

        if ctx.failing_command.is_none() {
            let exec_cmd: Option<String> = conn
                .query_row(
                    "SELECT last_failed_command FROM work_executions
                      WHERE work_item_id = ?1 AND last_failed_command IS NOT NULL AND last_failed_command != ''
                      ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [rev_id],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(cmd) = exec_cmd {
                ctx.failing_command = Some(cmd);
            }
        }

        if ctx.preserved.is_none() && (attempt.head_sha_before.is_none() || head_sha_before == &attempt.head_sha_before)
        {
            let preserved: Option<(String, String)> = conn
                .query_row(
                    "SELECT id, preserved_commit_id FROM work_executions
                      WHERE work_item_id = ?1 AND preserved_commit_id IS NOT NULL AND preserved_commit_id != ''
                      ORDER BY created_at DESC, rowid DESC LIMIT 1",
                    [rev_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some(p) = preserved {
                ctx.preserved = Some(p);
            }
        }
    }

    if ctx.failing_command.is_none()
        && let Some(exp) = ctx.declared_explanation.as_deref()
    {
        ctx.failing_command = extract_command_from_explanation(exp);
    }

    Ok(ctx)
}

fn format_conflict_stop_detail(conn: &Connection, attempt: &ConflictResolution) -> Result<String> {
    let reason = attempt
        .failure_reason
        .as_deref()
        .unwrap_or("Conflict remediation stopped without a result");
    if conflict_workspace_failed(attempt) || reason.starts_with("lockfile_regeneration_failed:") {
        return Ok(format!("Conflict remediation stopped: {reason}"));
    }
    let ctx = collect_conflict_stop_worker_context(conn, attempt)?;
    let mut detail = if reason == CHURN_GUARD_REASON {
        if ctx.declared_explanation.is_some() {
            "Conflict remediation stopped after repeated unsuccessful attempts.".to_owned()
        } else {
            format!(
                "Conflict remediation stopped after repeated unsuccessful attempts.{}",
                ctx.fallback_error
                    .as_deref()
                    .map(|error| format!(" Last workspace or worker error: {error}"))
                    .unwrap_or_default()
            )
        }
    } else if reason == REPEATED_DECLARED_BLOCKER_REASON {
        "Conflict remediation stopped after repeated attempts hit the same declared blocker on an unchanged base."
            .to_owned()
    } else {
        format!("Conflict remediation stopped: {reason}")
    };

    if let Some(explanation) = ctx.declared_explanation.as_deref()
        && explanation != reason
    {
        detail.push_str(&format!("\n\nLast worker explanation: {explanation}"));
    } else if reason == REPEATED_DECLARED_BLOCKER_REASON
        && let Some(error) = ctx.fallback_error.as_deref()
    {
        detail.push_str(&format!(" Last workspace or worker error: {error}"));
    }

    if let Some(cmd) = ctx.failing_command.as_deref() {
        detail.push_str(&format!("\n\nFailing command: {cmd}"));
    }

    if let Some((exec_id, commit_id)) = ctx.preserved.as_ref() {
        detail.push_str(&format!(
            "\n\nPreserved work: `preserved/{exec_id}` (commit `{commit_id}`)."
        ));
    }

    Ok(detail)
}

/// Record why a failed or abandoned conflict attempt stopped.
///
/// The parent task's `blocked_detail` and `blocked_attempt_id` name the
/// terminal attempt, and one open attention item carries the same text. A
/// parent held by a different blocker keeps its own reason but still gets the
/// attention.
pub(crate) fn surface_conflict_stop(conn: &rusqlite::Transaction<'_>, attempt_id: &str) -> Result<()> {
    let Some(attempt) = query_conflict_resolution(conn, attempt_id)? else {
        return Ok(());
    };
    if !matches!(attempt.status.as_str(), "failed" | "abandoned")
        || (attempt.status == "abandoned" && attempt.failure_reason.as_deref() == Some(CONFLICT_RESTART_ORPHAN_REASON))
        || crate::remediation_state::is_retryable_failed_conflict_attempt(&attempt)
    {
        return Ok(());
    }
    let reason = attempt
        .failure_reason
        .as_deref()
        .unwrap_or("Conflict remediation stopped without a result");
    let detail = format_conflict_stop_detail(conn, &attempt)?;
    // The scalar blocked reason is only overwritten when the parent is waiting
    // on the merge conflict itself. A higher-priority blocker (dependency,
    // review feedback) keeps its reason, but the stop is still raised below.
    crate::task_status_audit::execute(
        conn,
        "surface_conflict_stop",
        "engine",
        "UPDATE tasks SET status = 'blocked', blocked_reason = 'merge_conflict',
             blocked_detail = ?2, blocked_attempt_id = ?3, last_status_actor = 'engine', updated_at = ?4
         WHERE id = ?1 AND pr_url = ?5 AND deleted_at IS NULL
           AND (status = 'in_review' OR (status = 'blocked' AND blocked_reason = 'merge_conflict'))",
        params![attempt.work_item_id, detail, attempt.id, now_string(), attempt.pr_url],
    )?;
    let parent_awaits_pr: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND pr_url = ?2 AND deleted_at IS NULL
                         AND status IN ('in_review', 'blocked'))",
        params![attempt.work_item_id, attempt.pr_url],
        |row| row.get(0),
    )?;
    if !parent_awaits_pr {
        return Ok(());
    }
    workitems::upsert_refreshing_work_item_attention_in_tx(
        conn,
        &attempt.work_item_id,
        if reason.starts_with("lockfile_regeneration_failed:") {
            LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND
        } else {
            CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND
        },
        "Conflict remediation stopped",
        &format!("PR {}\n\n{detail}", attempt.pr_url),
    )?;
    Ok(())
}

fn conflict_stop_missing(conn: &rusqlite::Connection, attempt_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM conflict_resolutions cr JOIN tasks t ON t.id = cr.work_item_id
         WHERE cr.id = ?1 AND cr.status IN ('failed', 'abandoned')
           AND NOT (cr.status = 'abandoned' AND cr.failure_reason IS ?5)
           AND NOT (cr.status = 'failed' AND COALESCE(cr.failure_reason, '') LIKE ?6 || '%')
           AND t.pr_url = cr.pr_url AND t.deleted_at IS NULL
           AND t.status IN ('in_review', 'blocked')
           AND (((t.status = 'in_review' OR t.blocked_reason = 'merge_conflict')
                 AND (t.blocked_detail IS NULL OR t.blocked_attempt_id IS NOT cr.id))
             OR NOT EXISTS(
             SELECT 1 FROM work_attention_items a WHERE a.work_item_id = t.id
               AND a.kind = CASE WHEN cr.failure_reason LIKE 'lockfile_regeneration_failed:%' THEN ?3 ELSE ?2 END
               AND a.status = 'open')
             OR (COALESCE(cr.failure_reason, '') NOT LIKE ?4 || '%'
                 AND COALESCE(cr.failure_reason, '') NOT LIKE 'lockfile_regeneration_failed:%'
                 AND EXISTS(
                     SELECT 1 FROM conflict_resolutions p
                       JOIN work_executions we ON we.work_item_id = p.revision_task_id
                      WHERE p.work_item_id = cr.work_item_id AND p.pr_url = cr.pr_url
                        AND (cr.head_sha_before IS NULL OR p.head_sha_before IS cr.head_sha_before)
                        AND we.preserved_commit_id IS NOT NULL AND we.preserved_commit_id != ''
                 )
                 AND EXISTS(
                     SELECT 1 FROM work_attention_items a WHERE a.work_item_id = t.id
                       AND a.kind = ?2 AND a.status = 'open'
                       AND a.body_markdown NOT LIKE '%preserved/%'
                 ))))",
        params![
            attempt_id,
            CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
            LOCKFILE_REGENERATION_FAILED_ATTENTION_KIND,
            CONFLICT_WORKSPACE_FAILURE,
            CONFLICT_RESTART_ORPHAN_REASON,
            crate::remediation_state::CONFLICT_AGENT_REVISION_FAILED_PREFIX,
        ],
        |row| row.get(0),
    )?)
}

/// Most recent resolution attempt that says what remediation last did.
/// Prediction telemetry and deferral records (`deferred` rows and the
/// `superseded` rows they become) are ledger notes, not attempts, and cannot
/// hide a stopped remediation episode.
pub(crate) fn latest_actionable_conflict_resolution_on(
    conn: &rusqlite::Connection,
    work_item_id: &str,
) -> Result<Option<ConflictResolution>> {
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM conflict_resolutions
              WHERE work_item_id = ?1
                AND event_source NOT IN ('speculative_predicted', ?3)
                AND status != ?2 AND deferral_end_reason IS NULL
              ORDER BY created_at DESC, id DESC LIMIT 1",
            params![
                work_item_id,
                crate::conflict_deferral::CONFLICT_STATUS_DEFERRED,
                crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
            ],
            |row| row.get(0),
        )
        .optional()?;
    id.map(|id| query_conflict_resolution(conn, &id))
        .transpose()
        .map(Option::flatten)
}

/// Maximum recoveries of a failed workspace on an unchanged head and base.
/// Past it the attempt stays in its surfaced `workspace_preparation_failed`
/// state until the head or base moves.
pub const MAX_UNCHANGED_WORKSPACE_RESUMES: i64 = 3;

/// Consecutive mechanical-rung lease failures tolerated before the attempt
/// fails with Cube's last error and is surfaced.
pub const MAX_RUNG1_LEASE_FAILURES: i64 = 5;

pub(crate) const WORKSPACE_RECOVERED_ARCHIVE_REASON: &str = "workspace preparation recovered";

fn workspace_failure_candidate(conn: &rusqlite::Connection, attempt_id: &str) -> Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT t.dispatch_failed_error, t.id FROM conflict_resolutions current
             JOIN conflict_resolutions prior ON prior.id = (
                 SELECT p.id FROM conflict_resolutions p
                  WHERE p.work_item_id = current.work_item_id AND p.revision_task_id IS NOT NULL
                    AND (((current.status IN ('pending', 'running')
                           OR (current.status = 'failed' AND COALESCE(current.failure_reason, '') LIKE ?3 || '%'))
                          AND p.id = current.id)
                      OR (current.status = 'abandoned' AND current.failure_reason = 'churn_threshold_exceeded'
                          AND p.head_sha_before IS current.head_sha_before))
                  ORDER BY p.created_at DESC, p.id DESC LIMIT 1)
             JOIN tasks t ON t.id = prior.revision_task_id
             WHERE current.id = ?1
               AND t.dispatch_failed_reason IN ('cube_workspace_positioning_failed', 'cube_workspace_lease_failed')
               AND t.dispatch_failed_error IS NOT NULL
               AND t.archived_reason IS NOT ?2
               AND prior.workspace_failure_consumed = 0",
            params![
                attempt_id,
                WORKSPACE_RECOVERED_ARCHIVE_REASON,
                crate::remediation_state::CONFLICT_AGENT_REVISION_FAILED_PREFIX,
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

#[work_db_boundary::instrument]
impl WorkDb {
    /// See [`latest_actionable_conflict_resolution_on`].
    pub fn latest_actionable_conflict_resolution(&self, work_item_id: &str) -> Result<Option<ConflictResolution>> {
        latest_actionable_conflict_resolution_on(&*self.connect()?, work_item_id)
    }

    /// Repair older terminal rows that predate durable blocked details. This
    /// also makes a lost notification harmless without re-raising the same
    /// attention on every sweep.
    pub fn ensure_conflict_stop_visible(&self, attempt_id: &str) -> Result<bool> {
        // Read first: the steady state is "already visible", and taking the
        // write lock on every detection pass would serialise needlessly.
        if !conflict_stop_missing(&*self.connect()?, attempt_id)? {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let missing = conflict_stop_missing(&tx, attempt_id)?;
        if missing {
            surface_conflict_stop(&tx, attempt_id)?;
        }
        tx.commit()?;
        Ok(missing)
    }

    /// Classify an attempt as a workspace-preparation failure when its
    /// revision's persisted dispatch failure is a Cube lease or positioning
    /// stage. Reads the persisted stage, never Cube's diagnostic text. For a
    /// churn-abandoned attempt only the most recent attempt on the same head
    /// decides, so an old positioning failure cannot reclassify a churn stop
    /// whose later attempts died for other reasons.
    pub fn retain_conflict_revision_workspace_failure(&self, attempt_id: &str) -> Result<bool> {
        if workspace_failure_candidate(&*self.connect()?, attempt_id)?.is_none() {
            return Ok(false);
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let Some((error, revision)) = workspace_failure_candidate(&tx, attempt_id)? else {
            return Ok(false);
        };
        // The host that produced the refusal is the host of the revision's
        // last execution (every pre-start selection records its host; a NULL
        // host predates remote selection and so ran locally). With no
        // execution at all the host is unknown: keep the churn stop and its
        // diagnostic rather than guess a host to probe.
        let host: Option<Option<String>> = tx
            .query_row(
                "SELECT host_id FROM work_executions WHERE work_item_id = ?1
                 ORDER BY created_at DESC, id DESC LIMIT 1",
                [&revision],
                |row| row.get(0),
            )
            .optional()?;
        let Some(host) = host else {
            return Ok(false);
        };
        let remote = host.filter(|host| host != boss_protocol::LOCAL_HOST_ID);
        tx.execute(
            "UPDATE conflict_resolutions SET status = 'failed', failure_reason = ?2,
            finished_at = COALESCE(finished_at, ?3), resolved_by_rung = NULL, revision_task_id = ?4,
            workspace_failure_host = ?5 WHERE id = ?1",
            params![
                attempt_id,
                format!("{CONFLICT_WORKSPACE_FAILURE}{error}"),
                now_string(),
                revision,
                remote
            ],
        )?;
        surface_conflict_stop(&tx, attempt_id)?;
        tx.commit()?;
        Ok(true)
    }

    /// Preserve Cube's full diagnostic, independent of worker liveness. Repeated
    /// observations of the same failed attempt do not mint another terminal state.
    pub fn fail_conflict_workspace(&self, attempt_id: &str, error: &str) -> Result<Option<ConflictResolution>> {
        self.fail_conflict_workspace_on_host(attempt_id, error, None)
    }

    /// As [`Self::fail_conflict_workspace`], recording the host whose refusal
    /// failed the attempt so a recovery probe asks that host and not this
    /// engine's own Cube. `None` and the local host id mean "local".
    pub fn fail_conflict_workspace_on_host(
        &self,
        attempt_id: &str,
        error: &str,
        host_id: Option<&str>,
    ) -> Result<Option<ConflictResolution>> {
        let failed =
            self.mark_conflict_resolution_failed(attempt_id, &format!("{CONFLICT_WORKSPACE_FAILURE}{error}"))?;
        let remote = host_id.filter(|host| *host != boss_protocol::LOCAL_HOST_ID);
        self.connect()?.execute(
            "UPDATE conflict_resolutions SET workspace_failure_host = ?2
             WHERE id = ?1 AND status = 'failed' AND failure_reason LIKE ?3 || '%'",
            params![attempt_id, remote, CONFLICT_WORKSPACE_FAILURE],
        )?;
        Ok(failed)
    }

    /// The remote host whose refusal failed this attempt, if any.
    pub fn conflict_workspace_failure_host(&self, attempt_id: &str) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT workspace_failure_host FROM conflict_resolutions WHERE id = ?1",
                [attempt_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn conflict_resolution_for_revision(&self, revision_id: &str) -> Result<Option<ConflictResolution>> {
        let conn = self.connect()?;
        let id: Option<String> = conn
            .query_row(
                "SELECT id FROM conflict_resolutions WHERE revision_task_id = ?1
             ORDER BY created_at DESC, id DESC LIMIT 1",
                [revision_id],
                |row| row.get(0),
            )
            .optional()?;
        id.map(|id| query_conflict_resolution(&conn, &id))
            .transpose()
            .map(Option::flatten)
    }

    /// Resumes already spent on the attempt's current failure episode, and the
    /// failure context that was current at the last resume.
    fn workspace_resume_state(&self, attempt_id: &str) -> Result<(i64, Option<String>)> {
        Ok(self.connect()?.query_row(
            "SELECT workspace_resumes, workspace_resume_context FROM conflict_resolutions WHERE id = ?1",
            [attempt_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// The stable identity of a failure episode: the host whose refusal failed
    /// the attempt plus the PR head and base the refusal was about. Diagnostic
    /// text is deliberately not part of it, so wording drift cannot reopen the
    /// budget.
    fn workspace_failure_context(
        &self,
        attempt: &ConflictResolution,
        head: Option<&str>,
        base: Option<&str>,
    ) -> Result<String> {
        let host = self.conflict_workspace_failure_host(&attempt.id)?;
        Ok(format!(
            "{}|{}|{}",
            host.as_deref().unwrap_or(boss_protocol::LOCAL_HOST_ID),
            head.or(attempt.head_sha_before.as_deref()).unwrap_or_default(),
            base.or(attempt.base_sha_at_trigger.as_deref()).unwrap_or_default(),
        ))
    }

    /// Resumes spent in the current failure episode, and its context identity.
    fn workspace_resume_budget(
        &self,
        attempt: &ConflictResolution,
        head: Option<&str>,
        base: Option<&str>,
    ) -> Result<(i64, String)> {
        let context = self.workspace_failure_context(attempt, head, base)?;
        let (spent, last) = self.workspace_resume_state(&attempt.id)?;
        let cooldown_elapsed = attempt
            .finished_at
            .as_deref()
            .and_then(|time| time.parse::<i64>().ok())
            .is_some_and(|time| boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(time) >= 3600);
        let spent = if cooldown_elapsed || last.as_deref().is_some_and(|last| last != context) {
            0
        } else {
            spent
        };
        Ok((spent, context))
    }

    /// Whether a recovery probe that succeeds would be refused because the
    /// failure episode (same host, same PR head and base) has already used its
    /// resume budget. An hourly cooldown also reopens probing so a repaired
    /// bookmark recovers without requiring a new PR head or base.
    pub fn workspace_resume_paused(&self, attempt_id: &str, head: Option<&str>, base: Option<&str>) -> Result<bool> {
        let Some(attempt) = self
            .get_conflict_resolution(attempt_id)?
            .filter(conflict_workspace_failed)
        else {
            return Ok(false);
        };
        Ok(self.workspace_resume_budget(&attempt, head, base)?.0 >= MAX_UNCHANGED_WORKSPACE_RESUMES)
    }

    /// Called only after Cube has successfully prepared the workspace again on
    /// the host that failed. Keep the old revision and its failure records
    /// until that positive evidence exists; then retire it and reuse the
    /// attempt without consuming the churn cap.
    ///
    /// The resume budget lives on the attempt and is spent atomically by every
    /// resume, with or without a revision. A changed failing host, PR head or
    /// base reopens it. Once spent, the attempt pauses for an hour.
    pub fn resume_conflict_workspace(
        &self,
        attempt_id: &str,
        head: Option<&str>,
        base: Option<&str>,
    ) -> Result<Option<ConflictResolution>> {
        let Some(attempt) = self
            .get_conflict_resolution(attempt_id)?
            .filter(conflict_workspace_failed)
        else {
            return Ok(None);
        };
        let (spent, context) = self.workspace_resume_budget(&attempt, head, base)?;
        if spent >= MAX_UNCHANGED_WORKSPACE_RESUMES {
            self.note_workspace_recovery_paused(&attempt)?;
            return Ok(None);
        }
        if let Some(revision) = &attempt.revision_task_id {
            if self.is_conflict_revision_running_or_queued(revision)? {
                return Ok(None);
            }
            // Archiving is a no-op for a revision that is already archived,
            // done, in review or deleted; the consumed marker below is what
            // keeps its failure from being replayed.
            self.close_moot_revision_task(
                revision,
                ArchiveProvenance::new(
                    ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
                    WORKSPACE_RECOVERED_ARCHIVE_REASON,
                ),
            )?;
        }
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(revision) = &attempt.revision_task_id {
            tx.execute(
                "UPDATE conflict_resolutions SET workspace_failure_consumed = 1 WHERE revision_task_id = ?1",
                [revision],
            )?;
        }
        let rows = tx.execute(
            "UPDATE conflict_resolutions SET status = 'pending', failure_reason = NULL,
                 finished_at = NULL, revision_task_id = NULL, workspace_failure_host = NULL,
                 workspace_resumes = ?5 + 1, workspace_resume_context = ?6, rung1_lease_failures = 0,
                 head_sha_before = COALESCE(?3, head_sha_before), base_sha_at_trigger = COALESCE(?4, base_sha_at_trigger)
             WHERE id = ?1 AND status = 'failed' AND failure_reason = ?2",
            params![attempt_id, attempt.failure_reason, head, base, spent, context],
        )?;
        if rows == 0 {
            return Ok(None);
        }
        tx.execute("UPDATE tasks SET blocked_detail = NULL WHERE id = ?1 AND blocked_attempt_id = ?2 AND blocked_reason = 'merge_conflict'",
            params![attempt.work_item_id, attempt_id])?;
        dispatch_helpers::resolve_attention_kind_in_tx(
            &tx,
            &attempt.work_item_id,
            CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
        )?;
        let resumed = query_conflict_resolution(&tx, attempt_id)?;
        tx.commit()?;
        Ok(resumed)
    }

    /// Tell whoever follows the surfaced advice that automatic recovery is
    /// paused and what lifts the pause, on both the attention and the card.
    /// Returns whether a row changed.
    pub fn note_workspace_recovery_paused(&self, attempt: &ConflictResolution) -> Result<bool> {
        self.note_workspace_recovery(
            &attempt.id,
            &format!(
                "Automatic recovery is paused after {MAX_UNCHANGED_WORKSPACE_RESUMES} unsuccessful resumes on the \
                 same host and PR head and base. It resumes after an hour, when the PR head or base moves, or the failure \
                 occurs on a different host."
            ),
        )
    }

    /// Append `note` (why recovery is not happening right now) to the surfaced
    /// stop. Idempotent: repeated identical notes write nothing. Returns
    /// whether the card or the attention text actually changed.
    pub fn note_workspace_recovery(&self, attempt_id: &str, note: &str) -> Result<bool> {
        let Some(attempt) = self
            .get_conflict_resolution(attempt_id)?
            .filter(conflict_workspace_failed)
        else {
            return Ok(false);
        };
        let reason = attempt.failure_reason.as_deref().unwrap_or_default();
        let detail = format!("Conflict remediation stopped: {reason}\n\n{note}");
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let card = tx.execute(
            "UPDATE tasks SET blocked_detail = ?2 WHERE id = ?1 AND blocked_attempt_id = ?3
               AND blocked_reason = 'merge_conflict' AND blocked_detail IS NOT ?2",
            params![attempt.work_item_id, detail, attempt.id],
        )?;
        let attention = tx.execute(
            "UPDATE work_attention_items SET body_markdown = ?3 WHERE work_item_id = ?1 AND status = 'open'
               AND kind = ?2 AND body_markdown IS NOT ?3",
            params![
                attempt.work_item_id,
                CONFLICT_REMEDIATION_STOPPED_ATTENTION_KIND,
                format!("PR {}\n\n{detail}", attempt.pr_url)
            ],
        )?;
        tx.commit()?;
        Ok(card + attention > 0)
    }

    /// Record one more consecutive mechanical-rung lease failure on the
    /// attempt and return the new count.
    pub fn record_rung1_lease_failure(&self, attempt_id: &str) -> Result<i64> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE conflict_resolutions SET rung1_lease_failures = rung1_lease_failures + 1 WHERE id = ?1",
            [attempt_id],
        )?;
        Ok(conn
            .query_row(
                "SELECT rung1_lease_failures FROM conflict_resolutions WHERE id = ?1",
                [attempt_id],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// A lease succeeded: the failures are no longer consecutive.
    pub fn clear_rung1_lease_failures(&self, attempt_id: &str) -> Result<()> {
        self.connect()?.execute(
            "UPDATE conflict_resolutions SET rung1_lease_failures = 0 WHERE id = ?1 AND rung1_lease_failures != 0",
            [attempt_id],
        )?;
        Ok(())
    }

    /// Record or clear the last failing shell command observed on `execution_id`
    /// from a driver's typed [`boss_engine_driver::CommandOutcomeFeed`].
    ///
    /// Ignores `propose done`/`propose blocked` and read-only search/probe
    /// commands (`grep`, `rg`, `find`, `jj log`, etc.). When the exact command
    /// that last failed later exits `0` in the same run, clear it so an
    /// intermediate failure is not reported as the terminal failing command.
    pub fn observe_command_outcome(&self, execution_id: &str, command: &str, exit_code: i64) -> Result<bool> {
        let command = command.trim();
        if is_ignored_failed_command(command) {
            return Ok(false);
        }
        if exit_code != 0 {
            return self.record_execution_failed_command(execution_id, command, exit_code);
        }
        let cmd_prefix = format!("`{}` (exit ", compact_single_line(command, 320).replace('`', "'"));
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE work_executions SET last_failed_command = NULL
              WHERE id = ?1 AND last_failed_command LIKE ?2 || '%'",
            params![execution_id, cmd_prefix],
        )? > 0)
    }

    /// Record a non-zero shell command exit on `execution_id` so stopped
    /// remediation diagnostics can report the concrete failing command.
    pub fn record_execution_failed_command(&self, execution_id: &str, command: &str, exit_code: i64) -> Result<bool> {
        if exit_code == 0 || is_ignored_failed_command(command) {
            return Ok(false);
        }
        let formatted = format_failed_command(command, exit_code);
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE work_executions SET last_failed_command = ?2 WHERE id = ?1",
            params![execution_id, formatted],
        )? > 0)
    }

    /// Persist the live target-branch tip SHA observed when `attempt_id` was
    /// created (`baseRef.target.oid`, distinct from GitHub's PR-open `baseRefOid`
    /// stored in `base_sha_at_trigger`). Unlike `base_sha_at_trigger`, this
    /// column is never nulled when freeing the `(work_item_id, base, head)`
    /// UNIQUE slot, so prior attempts retain the base SHA they actually ran on.
    pub fn record_conflict_observed_base_sha(&self, attempt_id: &str, observed_base_sha: &str) -> Result<bool> {
        if observed_base_sha.trim().is_empty() {
            return Ok(false);
        }
        let conn = self.connect()?;
        Ok(conn.execute(
            "UPDATE conflict_resolutions SET observed_base_sha = ?2 WHERE id = ?1",
            params![attempt_id, observed_base_sha],
        )? > 0)
    }

    /// The target-branch SHA `attempt_id` observed (falling back to
    /// `base_sha_at_trigger` when no separate branch tip was recorded).
    pub fn conflict_observed_base_sha(&self, attempt_id: &str) -> Result<Option<String>> {
        Ok(self
            .connect()?
            .query_row(
                "SELECT COALESCE(observed_base_sha, base_sha_at_trigger)
                   FROM conflict_resolutions WHERE id = ?1",
                [attempt_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Free the `(work_item_id, base_sha_at_trigger, head_sha_before)` UNIQUE
    /// slot held by a `repeated_declared_blocker` attempt once the target
    /// branch's live tip has advanced (GitHub's `baseRefOid` stays pinned to
    /// PR-open time, so without clearing `base_sha_at_trigger` a moved `main`
    /// would still collide on insert). `observed_base_sha` keeps the SHA the
    /// failed attempt actually ran against.
    pub fn release_repeated_blocker_key_for_moved_base(&self, attempt_id: &str) -> Result<bool> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let rows = tx.execute(
            "UPDATE conflict_resolutions
                SET observed_base_sha   = COALESCE(observed_base_sha, base_sha_at_trigger),
                    base_sha_at_trigger = NULL
              WHERE id = ?1
                AND status = 'failed'
                AND failure_reason = ?2
                AND base_sha_at_trigger IS NOT NULL",
            params![attempt_id, REPEATED_DECLARED_BLOCKER_REASON],
        )?;
        tx.commit()?;
        Ok(rows > 0)
    }

    /// Return `true` when a prior conflict-resolution revision for the same PR,
    /// `head_sha`, and unchanged observed base already preserved a local
    /// resolution commit (`preserved_commit_id`). The mechanical ladder then
    /// skips `cube workspace rebase` (which would rewrite the PR bookmark onto
    /// conflicted commits and discard the worker's resolved history) so the
    /// next worker can resume `preserved/<exec>` directly.
    ///
    /// When the target base has moved, returns `false` so a potentially clean
    /// engine rebase can run against the new base.
    pub fn conflict_attempt_has_preserved_predecessor(&self, attempt_id: &str) -> Result<bool> {
        let conn = self.connect()?;
        let found: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                  FROM conflict_resolutions cur
                  JOIN work_executions we
                    ON we.work_item_id IN (
                        SELECT p.revision_task_id
                          FROM conflict_resolutions p
                         WHERE p.work_item_id = cur.work_item_id
                           AND p.pr_url = cur.pr_url
                           AND (cur.head_sha_before IS NULL OR p.head_sha_before = cur.head_sha_before)
                           AND COALESCE(cur.observed_base_sha, cur.base_sha_at_trigger) IS NOT NULL
                           AND COALESCE(p.observed_base_sha, p.base_sha_at_trigger)
                               = COALESCE(cur.observed_base_sha, cur.base_sha_at_trigger)
                           AND p.revision_task_id IS NOT NULL
                        UNION
                        SELECT t.id
                          FROM conflict_resolutions p
                          JOIN tasks t
                            ON t.created_via = ?2 || p.id
                         WHERE p.work_item_id = cur.work_item_id
                           AND p.pr_url = cur.pr_url
                           AND (cur.head_sha_before IS NULL OR p.head_sha_before = cur.head_sha_before)
                           AND COALESCE(cur.observed_base_sha, cur.base_sha_at_trigger) IS NOT NULL
                           AND COALESCE(p.observed_base_sha, p.base_sha_at_trigger)
                               = COALESCE(cur.observed_base_sha, cur.base_sha_at_trigger)
                           AND t.kind = 'revision'
                    )
                 WHERE cur.id = ?1
                   AND (cur.revision_task_id IS NULL OR we.work_item_id != cur.revision_task_id)
                   AND we.kind = 'revision_implementation'
                   AND we.status IN ('completed', 'failed', 'abandoned', 'cancelled', 'orphaned')
                   AND we.preserved_commit_id IS NOT NULL
                   AND we.preserved_commit_id != ''
             )",
            params![attempt_id, CREATED_VIA_MERGE_CONFLICT_PREFIX],
            |row| row.get(0),
        )?;
        Ok(found)
    }

    /// Inspect a conflict attempt whose revision worker stopped without pushing
    /// after declaring itself `blocked` (with no open operator question).
    ///
    /// Records the declared blocker on `attempt_id`. When an earlier attempt
    /// for the same `(work_item_id, pr_url)` on the same PR head and unchanged
    /// base already failed with the same declared blocker, marks `attempt_id`
    /// `failed` (`repeated_declared_blocker`), surfaces the explanation,
    /// failing command, and `preserved/<exec>` pointer on the parent card and
    /// attention item, archives the moot revision, and returns
    /// [`DeadConflictRevisionVerdict::StoppedRepeatedBlocker`].
    pub fn evaluate_dead_conflict_revision(
        &self,
        attempt_id: &str,
        current_base_sha: Option<&str>,
    ) -> Result<DeadConflictRevisionVerdict> {
        {
            let conn = self.connect()?;
            let Some(attempt) = query_conflict_resolution(&conn, attempt_id)? else {
                return Ok(DeadConflictRevisionVerdict::AllowRetry);
            };
            if attempt.status == "failed" && attempt.failure_reason.as_deref() == Some(REPEATED_DECLARED_BLOCKER_REASON)
            {
                return Ok(DeadConflictRevisionVerdict::StoppedRepeatedBlocker(Box::new(attempt)));
            }
            if !matches!(attempt.status.as_str(), "pending" | "running")
                && !crate::remediation_state::is_retryable_failed_conflict_attempt(&attempt)
            {
                return Ok(DeadConflictRevisionVerdict::AllowRetry);
            }
            let Some(ref rev_id) = attempt.revision_task_id else {
                return Ok(DeadConflictRevisionVerdict::AllowRetry);
            };
            if declared_blocker_for_revision_on(&conn, rev_id)?.is_none() {
                return Ok(DeadConflictRevisionVerdict::AllowRetry);
            }
        }

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut pending = crate::PendingEvents::new();

        let Some(attempt) = query_conflict_resolution(&tx, attempt_id)? else {
            return Ok(DeadConflictRevisionVerdict::AllowRetry);
        };
        if attempt.status == "failed" && attempt.failure_reason.as_deref() == Some(REPEATED_DECLARED_BLOCKER_REASON) {
            return Ok(DeadConflictRevisionVerdict::StoppedRepeatedBlocker(Box::new(attempt)));
        }
        if !matches!(attempt.status.as_str(), "pending" | "running")
            && !crate::remediation_state::is_retryable_failed_conflict_attempt(&attempt)
        {
            return Ok(DeadConflictRevisionVerdict::AllowRetry);
        }
        let Some(ref rev_id) = attempt.revision_task_id else {
            return Ok(DeadConflictRevisionVerdict::AllowRetry);
        };
        let Some(blocker) = declared_blocker_for_revision_on(&tx, rev_id)? else {
            return Ok(DeadConflictRevisionVerdict::AllowRetry);
        };

        let base_hint = current_base_sha.filter(|s| !s.trim().is_empty());
        tx.execute(
            "UPDATE conflict_resolutions
                SET declared_blocker  = ?2,
                    observed_base_sha = COALESCE(observed_base_sha, ?3, base_sha_at_trigger)
              WHERE id = ?1",
            params![attempt_id, blocker.explanation, base_hint],
        )?;

        let attempt_base: Option<String> = tx.query_row(
            "SELECT COALESCE(observed_base_sha, base_sha_at_trigger)
               FROM conflict_resolutions WHERE id = ?1",
            [attempt_id],
            |row| row.get(0),
        )?;

        // If the live target branch has already advanced past the base this
        // attempt ran against, the environment has changed and a fresh attempt
        // on the new base should proceed.
        let live_base_advanced = match (base_hint, attempt_base.as_deref()) {
            (Some(live), Some(recorded)) => live != recorded,
            _ => false,
        };

        let mut repeated = false;
        if !live_base_advanced {
            let mut stmt = tx.prepare(
                "SELECT id, revision_task_id, declared_blocker, head_sha_before,
                        COALESCE(observed_base_sha, base_sha_at_trigger)
                   FROM conflict_resolutions
                  WHERE work_item_id = ?1
                    AND pr_url = ?2
                    AND id != ?3
                    AND event_source NOT IN ('speculative_predicted', ?4)
                    AND deferral_end_reason IS NULL
                    AND (declared_blocker IS NOT NULL OR revision_task_id IS NOT NULL)
                  ORDER BY created_at DESC, id DESC",
            )?;
            let priors = stmt
                .query_map(
                    params![
                        attempt.work_item_id,
                        attempt.pr_url,
                        attempt.id,
                        crate::CONFLICT_EVENT_SOURCE_CI_MERGE_REBASE,
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                            row.get::<_, Option<String>>(4)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            drop(stmt);

            for (_prior_id, prior_rev_id, prior_stored_blocker, prior_head, prior_base) in priors {
                if attempt.head_sha_before.is_some() && prior_head != attempt.head_sha_before {
                    continue;
                }
                if prior_base != attempt_base {
                    continue;
                }
                let prior_blocker = if let Some(stored) =
                    prior_stored_blocker.as_deref().map(str::trim).filter(|s| !s.is_empty())
                {
                    let recorded_cmd = match prior_rev_id.as_deref() {
                        Some(r) => declared_blocker_for_revision_on(&tx, r)?.and_then(|b| b.recorded_failed_command),
                        None => None,
                    };
                    Some(DeclaredConflictBlocker {
                        explanation: stored.to_owned(),
                        failing_command: recorded_cmd
                            .clone()
                            .or_else(|| extract_command_from_explanation(stored)),
                        recorded_failed_command: recorded_cmd,
                    })
                } else if let Some(r) = prior_rev_id.as_deref() {
                    declared_blocker_for_revision_on(&tx, r)?
                } else {
                    None
                };
                if let Some(ref prior_blocker) = prior_blocker
                    && same_declared_blocker(&blocker, prior_blocker)
                {
                    repeated = true;
                    break;
                }
            }
        }

        if !repeated {
            tx.commit()?;
            return Ok(DeadConflictRevisionVerdict::AllowRetry);
        }

        let now = now_string();
        tx.execute(
            "UPDATE conflict_resolutions
                SET status           = 'failed',
                    failure_reason   = ?2,
                    finished_at      = COALESCE(finished_at, ?3),
                    resolved_by_rung = NULL
              WHERE id = ?1
                AND (status IN ('pending', 'running')
                     OR (status = 'failed' AND COALESCE(failure_reason, '') LIKE ?4 || '%'))",
            params![
                attempt_id,
                REPEATED_DECLARED_BLOCKER_REASON,
                now,
                crate::remediation_state::CONFLICT_AGENT_REVISION_FAILED_PREFIX,
            ],
        )?;
        crate::conflict_res::retire_superseded_pending_conflict_attempts_in_tx(
            &tx,
            &attempt.work_item_id,
            attempt_id,
            &now,
        )?;
        surface_conflict_stop(&tx, attempt_id)?;
        crate::merge_conflict_merging::stop(&tx, &attempt.work_item_id, REPEATED_DECLARED_BLOCKER_REASON)?;
        let _ = crate::conflict_res::close_moot_revision_task_in_tx(
            &tx,
            &mut pending,
            rev_id,
            ArchiveProvenance::new(
                ARCHIVE_MECHANISM_CONFLICT_WATCH_SUPERSESSION,
                "conflict remediation stopped on repeated declared blocker",
            ),
            "engine",
        )?;
        crate::board_notifications::stage_task_board_change(&mut pending, &tx, &attempt.work_item_id)?;
        let updated = query_conflict_resolution(&tx, attempt_id)?
            .with_context(|| format!("missing conflict_resolution after repeated-blocker stop: {attempt_id}"))?;
        crate::commit_and_publish(tx, pending, self.event_bus())?;
        Ok(DeadConflictRevisionVerdict::StoppedRepeatedBlocker(Box::new(updated)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declared_blocker_matching_ignores_run_tokens_and_catches_shared_source_anchor() {
        let first = DeclaredConflictBlocker {
            explanation: "workspace /tmp/mono-agent-582 (exec_18edaa51387040dc_1d3f): pre-existing failure on main at tools/boss/app-macos/Tests/AttentionTests.swift:1278".into(),
            recorded_failed_command: None,
            failing_command: None,
        };
        let exact_with_new_run_ids = DeclaredConflictBlocker {
            explanation: "workspace /tmp/mono-agent-583 (exec_18edaa51387040dc_2a00): pre-existing failure on main at tools/boss/app-macos/Tests/AttentionTests.swift:1278".into(),
            recorded_failed_command: None,
            failing_command: None,
        };
        assert!(same_declared_blocker(&first, &exact_with_new_run_ids));

        let paraphrased_same_location = DeclaredConflictBlocker {
            explanation: "Cannot push resolved conflict because `bazel test //tools/boss/app-macos/...` fails on unchanged main in tools/boss/app-macos/Tests/AttentionTests.swift:1278.".into(),
            recorded_failed_command: None,
            failing_command: None,
        };
        assert!(same_declared_blocker(&first, &paraphrased_same_location));

        let different_blocker = DeclaredConflictBlocker {
            explanation: "Cannot resolve conflict: missing remote credentials for registry.example.com".into(),
            recorded_failed_command: None,
            failing_command: None,
        };
        assert!(!same_declared_blocker(&first, &different_blocker));
    }

    #[test]
    fn identical_command_alone_with_different_explanations_and_diagnostics_is_not_same_blocker() {
        let cmd = Some("`bazel test //...` (exit 3)".to_owned());
        let first = DeclaredConflictBlocker {
            explanation: "bazel test //... failed in foo_crate: FooError parsing config at src/foo.rs:12".into(),
            recorded_failed_command: cmd.clone(),
            failing_command: cmd.clone(),
        };
        let second = DeclaredConflictBlocker {
            explanation: "bazel test //... failed in bar_crate: BarPanic missing key at src/bar.rs:99".into(),
            recorded_failed_command: cmd.clone(),
            failing_command: cmd.clone(),
        };
        assert!(
            !same_declared_blocker(&first, &second),
            "identical command and exit code with different explanations/diagnostics must not be treated as the same blocker"
        );

        // Even without path:line diagnostics, unrelated explanations under the
        // same generic command must not match.
        let no_loc_a = DeclaredConflictBlocker {
            explanation: "bazel test //... failed because sqlite schema migration checksum diverged".into(),
            recorded_failed_command: cmd.clone(),
            failing_command: cmd.clone(),
        };
        let no_loc_b = DeclaredConflictBlocker {
            explanation: "bazel test //... failed because remote cache credentials expired".into(),
            recorded_failed_command: cmd.clone(),
            failing_command: cmd.clone(),
        };
        assert!(!same_declared_blocker(&no_loc_a, &no_loc_b));

        // Same command plus overlapping failure explanation (without path:line) DOES match.
        let overlap_a = DeclaredConflictBlocker {
            explanation: "bazel test //... failed: AttentionTests timed out waiting for popover".into(),
            recorded_failed_command: cmd.clone(),
            failing_command: cmd.clone(),
        };
        let overlap_b = DeclaredConflictBlocker {
            explanation: "Cannot push: AttentionTests timed out on popover assertion during bazel test //...".into(),
            recorded_failed_command: cmd.clone(),
            failing_command: cmd,
        };
        assert!(same_declared_blocker(&overlap_a, &overlap_b));
    }

    #[test]
    fn ignores_read_only_search_commands_and_extracts_command_from_explanation_prose() {
        for ignored in [
            "\"$BOSS_BIN\" propose done --outcome blocked",
            "rg foo /abs/path",
            "grep -rn pattern src/",
            "find /abs/path -name '*.rs'",
            "jj log -r @",
            "jj status",
            "jj diff -r @",
            "git -C /abs/path grep needle",
            "RUST_LOG=debug rg pattern src/",
        ] {
            assert!(
                is_ignored_failed_command(ignored),
                "expected `{ignored}` to be ignored as a failed command"
            );
        }
        for recorded in [
            "bazel test //tools/boss/app-macos/...",
            "bin/checkleft run",
            "jj rebase -d main@origin",
        ] {
            assert!(
                !is_ignored_failed_command(recorded),
                "expected `{recorded}` to be eligible for failed-command recording"
            );
        }

        assert_eq!(
            extract_command_from_explanation(
                "Blocked by pre-existing failure: `bazel test //tools/boss/app-macos/...` exited with code 3."
            ),
            Some("`bazel test //tools/boss/app-macos/...` (exit 3)".to_owned())
        );
        assert_eq!(
            extract_command_from_explanation("bazel build exited 1 on main (AttentionTests.swift:1278)"),
            Some("`bazel build` (exit 1)".to_owned())
        );
    }
}
