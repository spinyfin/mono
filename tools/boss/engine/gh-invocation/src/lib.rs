//! Utilities for working with the `gh` CLI: command classification and
//! subprocess spawn helpers.
//!
//! ## Command classification
//!
//! Two engine surfaces inspect the worker's Bash commands for `gh`
//! invocations:
//!
//! - `boss_engine::pr_url_capture` — the PostToolUse path that stages the
//!   PR URL a worker's `gh pr create` / `view` / `edit` printed on stdout.
//! - `boss_engine::editorial_hook` — the PreToolUse path that runs editorial
//!   rules over `gh pr|issue {create,edit,comment,review}` bodies.
//!
//! Both need the same first step: decide whether a command string is a
//! deliberate `gh pr` / `gh issue` invocation and, if so, which noun and
//! subcommand it targets. [`classify`] is that single source of truth so
//! the two paths can never drift on what counts as a `gh` call.
//!
//! The matcher tolerates the envelope workers actually emit — leading
//! `GIT_DIR=…`-style env assignments (jj-backed workspaces lack a
//! top-level `.git`, so `gh` is run with `GIT_DIR=.jj/repo/store/git`)
//! and the command appearing after a shell delimiter (`&&`, `;`, `|`).
//!
//! ## `cube pr create` coverage
//!
//! Workers are instructed to create PRs via `cube pr create` rather than
//! calling `gh pr create` directly. `cube pr create` resolves the repo
//! remote and then shells out to `gh pr create` internally — but that
//! subprocess is invisible to the PreToolUse hook, which only sees the
//! outer `cube pr create ...` command. [`is_cube_pr_create`] detects this
//! path (and the deprecated `cube pr ensure` alias, which also creates) so
//! the editorial hook can enforce the same rules it applies to a literal
//! `gh pr create`.
//!
//! ## Subprocess spawn helpers
//!
//! [`gh_output`] and [`run_gh`] are re-exported from `boss_github::gh_runner`.
//! The implementation lives in the shared `boss-github` crate so both the
//! engine's direct `gh` shellouts (completion, merge polling, runner,
//! merge-when-ready, design detection) and the Contents helper share one
//! copy. Every call site spawns `gh` with the identical stdio envelope
//! (stdin null, stdout+stderr piped, `kill_on_drop(true)`); only the
//! post-spawn handling varies.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

/// Whether `idx` falls outside single and double quotes in `line`.
fn is_unquoted_position(line: &str, idx: usize) -> bool {
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        if i >= idx {
            break;
        }
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if !single => escaped = true,
            '\'' if !double => single = !single,
            '"' if !single => double = !double,
            _ => {}
        }
    }
    !single && !double
}

/// Shell words with quote characters removed. Enough shell syntax to find a
/// command word; this is not a complete shell parser.
fn shell_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    for c in segment.chars() {
        if escaped {
            current.push(c);
            started = true;
            escaped = false;
            continue;
        }
        if c == '\\' && !single {
            escaped = true;
            started = true;
            continue;
        }
        if c == '\'' && !double {
            single = !single;
            started = true;
            continue;
        }
        if c == '"' && !single {
            double = !double;
            started = true;
            continue;
        }
        if !single && !double && c.is_whitespace() {
            if started {
                words.push(std::mem::take(&mut current));
                started = false;
            }
            continue;
        }
        current.push(c);
        started = true;
    }
    if started {
        words.push(current);
    }
    words
}

fn is_env_assignment(word: &str) -> bool {
    let Some(eq) = word.find('=') else {
        return false;
    };
    let name = &word[..eq];
    !name.is_empty()
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The command a pipeline segment runs, after shell keywords, wrappers and
/// environment assignments. `None` when the segment only sets variables.
fn segment_command(segment: &str) -> Option<String> {
    let words = shell_words(segment);
    let mut i = 0usize;
    while i < words.len() {
        let word = words[i].as_str();
        if matches!(
            word,
            "if" | "then"
                | "else"
                | "elif"
                | "do"
                | "while"
                | "until"
                | "!"
                | "{"
                | "time"
                | "command"
                | "builtin"
                | "exec"
                | "nohup"
        ) {
            i += 1;
            continue;
        }
        if word == "sudo" {
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                i += 1;
            }
            continue;
        }
        if word == "env" {
            i += 1;
            while i < words.len() && (words[i].starts_with('-') || is_env_assignment(&words[i])) {
                i += 1;
            }
            continue;
        }
        if word == "timeout" {
            i += 1;
            while i < words.len() && (words[i].starts_with('-') || words[i].chars().all(|c| c.is_ascii_digit())) {
                i += 1;
            }
            continue;
        }
        if is_env_assignment(word) || word.starts_with('>') || word.starts_with('<') {
            i += 1;
            continue;
        }
        return Some(
            word.rsplit('/')
                .next()
                .unwrap_or(word)
                .trim_matches(|c| c == '(' || c == ')')
                .to_owned(),
        );
    }
    None
}

/// Split `line` into pipeline groups on unquoted `;`, `&`, `(` and `)`.
/// Pipes stay inside a group so `cat <<EOF | sh` is one group.
fn pipeline_groups(line: &str) -> Vec<(usize, &str)> {
    let mut groups = Vec::new();
    let mut start = 0usize;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !double {
            single = !single;
            i += 1;
            continue;
        }
        if c == b'"' && !single {
            double = !double;
            i += 1;
            continue;
        }
        if !single && !double && matches!(c, b';' | b'&' | b'(' | b')') {
            let is_redirection_amp = c == b'&'
                && (matches!(i.checked_sub(1).and_then(|idx| bytes.get(idx)), Some(b'>' | b'<'))
                    || bytes.get(i + 1) == Some(&b'>'));
            if !is_redirection_amp {
                let segment = &line[start..i];
                if !segment.trim().is_empty() {
                    groups.push((start, segment));
                }
                start = i + 1;
            }
        }
        i += 1;
    }
    let tail = &line[start..];
    if !tail.trim().is_empty() {
        groups.push((start, tail));
    }
    groups
}

fn split_pipeline_segments(group: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let bytes = group.as_bytes();
    let mut i = 0usize;
    let mut single = false;
    let mut double = false;
    let mut escaped = false;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !double {
            single = !single;
            i += 1;
            continue;
        }
        if c == b'"' && !single {
            double = !double;
            i += 1;
            continue;
        }
        if !single && !double && c == b'|' {
            let segment = group[start..i].trim();
            if !segment.is_empty() {
                segments.push(segment);
            }
            start = i + 1;
        }
        i += 1;
    }
    let tail = group[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

/// Whether `line`'s heredoc at `op_start` is fed to a shell: either its own
/// command is `bash`/`sh`/`zsh`, or its pipeline ends in one (`cat <<EOF | sh`).
fn heredoc_feeds_shell(line: &str, op_start: usize) -> bool {
    let Some((_, group)) = pipeline_groups(line)
        .into_iter()
        .find(|(start, text)| op_start >= *start && op_start < start + text.len())
    else {
        return false;
    };
    split_pipeline_segments(group).into_iter().any(|segment| {
        segment_command(segment)
            .is_some_and(|command| matches!(command.as_str(), "sh" | "bash" | "zsh" | "dash" | "ksh"))
    })
}

/// Discard the bodies of POSIX heredocs (`<<TAG ... TAG`, `<<-TAG`, `<<'TAG'`,
/// `<<"TAG"`) when a matching terminator line exists. A body that is data to a
/// command is dropped; a body fed to a shell (`bash <<EOF`, `cat <<EOF | sh`)
/// is kept because the shell executes it. Preserves the command line
/// containing the redirection operator and any trailing shell tokens (such as
/// `)` closing a `$(...)` substitution) on the terminator line.
fn strip_heredoc_bodies(cmd: &str) -> Cow<'_, str> {
    if !cmd.contains("<<") || !cmd.contains('\n') {
        return Cow::Borrowed(cmd);
    }
    static HEREDOC_OP_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"<<(-?)\s*(?:'([^']+)'|"([^"]+)"|([A-Za-z_][A-Za-z0-9_]*))"#)
            .expect("heredoc operator regex compiles")
    });

    let lines: Vec<&str> = cmd.split('\n').collect();
    let mut out = String::with_capacity(cmd.len());
    let mut i = 0usize;
    let mut changed = false;

    while i < lines.len() {
        let line = lines[i];
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
        i += 1;

        let mut pending: Vec<(String, bool, bool)> = Vec::new();
        for caps in HEREDOC_OP_RE.captures_iter(line) {
            let Some(found) = caps.get(0) else {
                continue;
            };
            if !is_unquoted_position(line, found.start()) {
                continue;
            }
            let strip_tabs = !caps[1].is_empty();
            let tag = caps
                .get(2)
                .or_else(|| caps.get(3))
                .or_else(|| caps.get(4))
                .map(|m| m.as_str())
                .unwrap_or("");
            if !tag.is_empty() {
                pending.push((tag.to_owned(), strip_tabs, heredoc_feeds_shell(line, found.start())));
            }
        }

        for (tag, strip_tabs, keep_body) in pending {
            let mut found = None;
            for (j, candidate) in lines.iter().enumerate().skip(i) {
                let normalized = if strip_tabs {
                    candidate.trim_start_matches('\t')
                } else {
                    *candidate
                };
                if normalized == tag {
                    found = Some((j, ""));
                    break;
                }
                if let Some(rest) = normalized.strip_prefix(&tag)
                    && (rest.starts_with(')') || rest.starts_with('"') || rest.starts_with('\''))
                {
                    found = Some((j, rest));
                    break;
                }
            }
            if let Some((term_idx, rest)) = found {
                changed = true;
                if keep_body {
                    for body_line in lines.iter().take(term_idx).skip(i) {
                        out.push('\n');
                        out.push_str(body_line);
                    }
                }
                i = term_idx + 1;
                if !rest.is_empty() {
                    out.push('\n');
                    out.push_str(rest);
                }
            }
        }
    }

    if changed { Cow::Owned(out) } else { Cow::Borrowed(cmd) }
}

/// Strip the CONTENT of single- and double-quoted strings from `cmd`,
/// preserving the quote characters themselves. Command substitutions
/// (`$(...)`) inside double quotes are kept and stripped recursively because
/// POSIX shells execute them. Heredoc bodies are discarded before matching so
/// prose inside commit messages or scripts never reads as commands.
///
/// Examples:
/// - `jj describe -m "cube pr ensure"` → `jj describe -m ""`
/// - `gh pr create --title "Foo"` → `gh pr create --title ""`
/// - `OUT="$(cube pr update --branch b)"` → `OUT="$(cube pr update --branch b)"`
/// - `out="$(rg 'run cube pr update' docs)"` → `out="$(rg '' docs)"`
/// - `cube pr ensure --branch foo` → `cube pr ensure --branch foo` (unchanged)
fn strip_quoted_string_contents(cmd: &str) -> Cow<'_, str> {
    let without_heredocs = strip_heredoc_bodies(cmd);
    let input = without_heredocs.as_ref();
    // Fast path: if the command has no quotes at all, return it as-is.
    if !input.contains('"') && !input.contains('\'') {
        return without_heredocs;
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        out.push(c);
        match c {
            '"' => {
                // Skip content until closing '"', honouring backslash escapes,
                // except keep executable `$(...)` command substitutions with
                // their own quoted contents and heredocs stripped recursively.
                while let Some((_, ch)) = chars.next() {
                    if ch == '\\' {
                        chars.next(); // consume the escaped character
                    } else if ch == '$' && chars.peek().is_some_and(|(_, next)| *next == '(') {
                        out.push(ch);
                        let (open_idx, open_paren) = chars.next().expect("peeked '('");
                        out.push(open_paren);
                        let inner_start = open_idx + open_paren.len_utf8();
                        let mut inner_end = input.len();
                        let mut depth = 1usize;
                        let mut sub_single = false;
                        let mut sub_double = false;
                        while let Some((sc_idx, sc)) = chars.next() {
                            if sub_single {
                                if sc == '\'' {
                                    sub_single = false;
                                }
                            } else if sub_double {
                                if sc == '\\' {
                                    chars.next();
                                } else if sc == '"' {
                                    sub_double = false;
                                }
                            } else {
                                match sc {
                                    '\\' => {
                                        chars.next();
                                    }
                                    '\'' => sub_single = true,
                                    '"' => sub_double = true,
                                    '(' => depth += 1,
                                    ')' => {
                                        depth -= 1;
                                        if depth == 0 {
                                            inner_end = sc_idx;
                                            break;
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        let stripped_inner = strip_quoted_string_contents(&input[inner_start..inner_end]);
                        out.push_str(&stripped_inner);
                        if inner_end < input.len() {
                            out.push(')');
                        }
                    } else if ch == '"' {
                        out.push('"');
                        break;
                    }
                }
            }
            '\'' => {
                // POSIX single-quoted strings have no escape sequences inside.
                for (_, ch) in chars.by_ref() {
                    if ch == '\'' {
                        out.push('\'');
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Cow::Owned(out)
}

/// If `command` is a single shell `-c` / `-lc` wrapper whose remainder is
/// one quoted script argument, return the script payload. Otherwise `None`.
///
/// Codex-shaped normalisers commonly emit `/bin/zsh -lc '…'` (or
/// `bash -c "…"`). The shared [`classify`] matcher strips quoted string
/// contents before matching so a `gh pr create` phrase inside a
/// commit-message argument does not false-positive — but that same strip
/// empties a payload that lives entirely inside the `-lc` argument. Peeling
/// the envelope first lets Layer-1 gates classify the inner command.
///
/// Matched shapes (whole command, optional leading whitespace):
/// - `/bin/zsh -lc 'gh pr create …'`
/// - `/usr/bin/bash -c "cube pr update …"`
/// - `zsh -lc '…'` / `bash -c '…'` / `sh -c '…'`
///
/// Flags must contain `c` (`-c`, `-lc`, `-cl`, …). Anything after the
/// closing quote (other than trailing whitespace) rejects the peel so we
/// do not mis-handle compound commands.
pub fn peel_shell_c_payload(command: &str) -> Option<&str> {
    let s = command.trim();
    // Optional absolute path prefix for the shell binary.
    let after_path = s
        .strip_prefix("/usr/bin/")
        .or_else(|| s.strip_prefix("/bin/"))
        .unwrap_or(s);
    // Shell name as a whole token (try longer names before `sh` so
    // `shadow` / `bashful` do not false-match).
    let mut after_shell = None;
    for name in ["zsh", "bash", "sh"] {
        if let Some(rest) = after_path.strip_prefix(name)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            after_shell = Some(rest);
            break;
        }
    }
    let after_shell = after_shell?.trim_start();
    // Flag group starting with `-` that includes the `-c` option letter.
    if !after_shell.starts_with('-') {
        return None;
    }
    let flags_end = after_shell[1..].find(|c: char| c.is_whitespace()).map(|i| i + 1)?;
    let flags = &after_shell[..flags_end];
    // `flags` is like `-lc` / `-c` / `-cl`; require a `c` option letter.
    if !flags.as_bytes().get(1..).is_some_and(|b| b.contains(&b'c')) {
        return None;
    }
    peel_single_quoted_arg(after_shell[flags_end..].trim_start())
}

/// If `command` is a single `eval '<script>'` or `eval "<script>"`, return
/// the inner script payload.
fn peel_eval_payload(command: &str) -> Option<&str> {
    let s = command.trim();
    let rest = s.strip_prefix("eval")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    peel_single_quoted_arg(rest.trim_start())
}

fn is_only_redirections(s: &str) -> bool {
    static REDIR_RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:\s*(?:[0-9]*>&[0-9-]+|[0-9]*<&[0-9-]+|&>>?\s*\S+|[0-9]*>>?\s*\S+|[0-9]*<\s*\S+))*\s*$")
            .expect("redirection regex compiles")
    });
    REDIR_RE.is_match(s)
}

fn peel_single_quoted_arg(after_flags: &str) -> Option<&str> {
    if after_flags.len() < 2 {
        return None;
    }
    let quote = after_flags.as_bytes()[0];
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let inner = &after_flags[1..];
    let close = if quote == b'\'' {
        // POSIX single quotes: no escapes; first `'` closes.
        inner.find('\'')?
    } else {
        // Double quotes: honour `\"` so a title with quotes still peels.
        let mut chars = inner.char_indices();
        loop {
            let (i, ch) = chars.next()?;
            if ch == '\\' {
                chars.next(); // skip escaped char
            } else if ch == '"' {
                break i;
            }
        }
    };
    let after_close = inner[close + 1..].trim();
    if !after_close.is_empty() && !is_only_redirections(after_close) {
        return None;
    }
    Some(&inner[..close])
}

/// Split `command` on unquoted top-level shell delimiters (`&&`, `||`, `;`,
/// `|`, `\n`).
fn split_unquoted_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = command.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if c == b'\\' && !in_single {
            escaped = true;
            i += 1;
            continue;
        }
        if c == b'\'' && !in_double {
            in_single = !in_single;
            i += 1;
            continue;
        }
        if c == b'"' && !in_single {
            in_double = !in_double;
            i += 1;
            continue;
        }
        if !in_single && !in_double && matches!(c, b';' | b'&' | b'|' | b'\n') {
            // Do not split on `&` inside a shell redirection (`2>&1`, `<&0`, `&>/dev/null`).
            let is_redirection_amp = c == b'&'
                && (matches!(i.checked_sub(1).and_then(|idx| bytes.get(idx)), Some(b'>' | b'<'))
                    || bytes.get(i + 1) == Some(&b'>'));
            if is_redirection_amp {
                i += 1;
                continue;
            }
            let seg = command[start..i].trim();
            if !seg.is_empty() {
                segments.push(seg);
            }
            if matches!(c, b'&' | b'|') && bytes.get(i + 1) == Some(&c) {
                i += 1;
            }
            start = i + 1;
        }
        i += 1;
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

/// Recognize a Git push in command position, ignoring quoted argument text.
/// Environment assignments and shell delimiters may precede the executable.
pub fn is_git_push(command: &str) -> bool {
    static PUSH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|[;&|()\n])\s*(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*(?:jj\s+)?git\s+push(?:\s|$)")
            .expect("push command regex compiles")
    });
    let stripped = strip_quoted_string_contents(command);
    PUSH.find_iter(&stripped).any(|found| {
        let tail = &stripped[found.start()..];
        let invocation = tail
            .split([';', '&', '|', '\n'])
            .find(|part| !part.trim().is_empty())
            .unwrap_or(tail);
        !invocation.split_whitespace().any(|word| word == "--dry-run")
    })
}

/// Matches a pushing `cube pr` invocation (`update`, `ensure`, or `push`)
/// in command position, allowing leading env assignments, shell keywords
/// (`if`/`then`/`!`/...), common wrapper commands (`env`, `timeout N`,
/// `nohup`, `exec`) and a path prefix.
static CUBE_PR_PUSH_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[;&|()\n])\s*(?:(?:if|then|else|elif|do|while|until|!|time|nohup|exec)(?:\s+-\S+)*\s+|env(?:\s+-\S+)*(?:\s+[A-Za-z_][A-Za-z0-9_]*=\S+)*\s+|timeout(?:\s+-\S+)*\s+\S+\s+)*(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*(?:[^\s;&|()=]+/)?cube\s+pr\s+(?:update|ensure|push)\b",
    )
    .expect("cube pr push regex compiles")
});

/// Recognize a pushing `cube pr` invocation (`update`, `ensure`, or `push`)
/// in command position, ignoring quoted argument text.
pub fn is_cube_pr_push(command: &str) -> bool {
    let normalized = with_named_binaries_as_bare_names(command);
    let stripped = strip_quoted_string_contents(&normalized);
    CUBE_PR_PUSH_RE.is_match(&stripped)
}

/// Recognize a push command (`git push`, `jj git push`, or `cube pr
/// update|ensure|push`), including inside `shell -c`, `eval`, compound
/// commands (`cd x && bash -lc '...'`), and double-quoted `$(...)` command
/// substitutions.
pub fn is_push_command(command: &str) -> bool {
    fn check(cmd: &str, depth: u8) -> bool {
        if depth > 4 {
            return false;
        }
        if is_git_push(cmd) || is_cube_pr_push(cmd) {
            return true;
        }
        if let Some(inner) = peel_shell_c_payload(cmd).or_else(|| peel_eval_payload(cmd)) {
            return check(inner, depth + 1);
        }
        // Split with data-heredoc bodies removed, so a `git push` mentioned
        // in a commit-message heredoc is not mistaken for the command this
        // shell runs. Quote characters stay so a `-lc '…'` wrapper in a
        // segment can still be peeled.
        let deheredoced = strip_heredoc_bodies(cmd);
        let segments = split_unquoted_segments(&deheredoced);
        if segments.len() > 1 {
            return segments.into_iter().any(|seg| check(seg, depth + 1));
        }
        false
    }
    check(command, 0)
}

/// Whether a `gh` invocation targets pull requests or issues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GhNoun {
    Pr,
    Issue,
}

/// A classified `gh pr|issue <subcommand>` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhInvocation {
    pub noun: GhNoun,
    /// The subcommand token, lowercased as written (`create`, `edit`,
    /// `comment`, `review`, `view`, `list`, …).
    pub subcommand: String,
}

/// Matches `gh pr|issue <subcommand>` anywhere a real command would put
/// it: at the start of the command, after any number of `VAR=value`
/// env-assignment prefixes, or after a shell delimiter. The leading
/// `(?:^|[\s;&|()])` anchor prevents `notgh pr create` style false
/// positives — `gh` must begin a token.
static GH_INVOCATION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s;&|()])(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*gh\s+(pr|issue)\s+([a-z][a-z-]*)")
        .expect("gh invocation regex compiles")
});

/// Classify a Bash command string as a `gh pr` / `gh issue` invocation.
///
/// Returns `None` when the command is not a recognisable `gh pr` /
/// `gh issue` call (including non-`gh` commands, `gh` calls on other
/// nouns, and `gh pr`/`gh issue` with no subcommand). The first match in
/// the string wins, mirroring the substring semantics the PR-URL path
/// has always used.
///
/// Quoted argument values (e.g. `-m "gh pr create"`) are stripped before
/// matching so that a PR-creation phrase inside a commit message or
/// `--body` string does not falsely classify the command as a `gh`
/// invocation.
pub fn classify(command: &str) -> Option<GhInvocation> {
    let stripped = strip_quoted_string_contents(command);
    let caps = GH_INVOCATION_RE.captures(&stripped)?;
    let noun = match &caps[1] {
        "pr" => GhNoun::Pr,
        "issue" => GhNoun::Issue,
        _ => return None,
    };
    Some(GhInvocation {
        noun,
        subcommand: caps[2].to_owned(),
    })
}

/// Matches a PR-creating `cube pr` invocation anywhere it would appear as a
/// real command: at the start, after env-var assignments, or after a shell
/// delimiter. Covers `cube pr create` and the deprecated `cube pr ensure`
/// alias (both author a PR body); `cube pr update` is deliberately excluded
/// because it never creates and carries no body to audit.
static CUBE_PR_CREATE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s;&|()])(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*cube\s+pr\s+(?:create|ensure)\b")
        .expect("cube pr create regex compiles")
});

/// Matches a `gh` invocation as a real command token: at the start, after
/// any number of `VAR=value` env-assignment prefixes, or after a shell
/// delimiter. Mirrors [`GH_INVOCATION_RE`]'s prefix but does not require a
/// `pr`/`issue` noun, since [`is_editorial_candidate`] widens to every `gh`
/// subcommand. Anchoring on the token prevents words that merely end in
/// "gh" (`through `, `enough `, `high `) from matching a bare
/// `.contains("gh ")` substring check.
static GH_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\s;&|()])(?:[A-Za-z_][A-Za-z0-9_]*=\S+\s+)*gh\s").expect("gh token regex compiles")
});

/// Returns `true` when `command` is a PR-creating `cube pr` invocation
/// (`cube pr create` or the deprecated `cube pr ensure` alias).
///
/// Workers are instructed to create PRs via `cube pr create` rather than
/// calling `gh pr create` directly. `cube` shells out to `gh pr create`
/// internally, making that call invisible to the PreToolUse hook. This
/// predicate lets the editorial hook intercept the outer `cube pr create`
/// command and apply the same checks it would apply to a `gh pr create`.
///
/// Quoted argument values are stripped before matching so that a commit
/// message mentioning `cube pr create` does not produce a false positive.
pub fn is_cube_pr_create(command: &str) -> bool {
    let normalized = with_named_binaries_as_bare_names(command);
    let stripped = strip_quoted_string_contents(&normalized);
    CUBE_PR_CREATE_RE.is_match(&stripped)
}

/// Rewrite `"$CUBE_BIN"` / `$CUBE_BIN` / `"$BOSS_BIN"` / `$BOSS_BIN` (quoted
/// or braced) to the bare `cube` / `boss` token so command matchers that
/// look for `cube pr create` still see the named-binary form workers are
/// taught. Must run *before* [`strip_quoted_string_contents`]: that helper
/// would otherwise turn `"$CUBE_BIN" pr create` into `"" pr create`.
///
/// The one normaliser for "does this text name the boss/cube CLI by its
/// `$BOSS_BIN`/`$CUBE_BIN` contract" — [`crate::pr_url_capture::names_cube_pr`]
/// (in `boss_engine_core`) calls this rather than duplicating its own
/// substring set, so the two editorial-vs-PR-URL-capture surfaces can never
/// disagree on which quoting shapes count. `pub` for that cross-crate call.
pub fn with_named_binaries_as_bare_names(cmd: &str) -> String {
    let mut s = cmd.to_owned();
    // Longer / quoted forms first so `"$CUBE_BIN"` is not left as `""` after
    // replacing the inner `$CUBE_BIN`.
    for (needle, name) in [
        ("\"${CUBE_BIN}\"", "cube"),
        ("'${CUBE_BIN}'", "cube"),
        ("\"$CUBE_BIN\"", "cube"),
        ("'$CUBE_BIN'", "cube"),
        ("${CUBE_BIN}", "cube"),
        ("$CUBE_BIN", "cube"),
        ("\"${BOSS_BIN}\"", "boss"),
        ("'${BOSS_BIN}'", "boss"),
        ("\"$BOSS_BIN\"", "boss"),
        ("'$BOSS_BIN'", "boss"),
        ("${BOSS_BIN}", "boss"),
        ("$BOSS_BIN", "boss"),
    ] {
        s = s.replace(needle, name);
    }
    s
}

/// Fast pre-filter for the editorial PreToolUse audit path. Returns `true`
/// for any `gh` invocation, and for a PR-creating `cube pr {create,ensure}`.
///
/// This is a cheap regex check ([`GH_TOKEN_RE`]); the heavier [`classify`] /
/// [`is_cube_pr_create`] parsing follows only when this returns `true`.
///
/// # It gates recording, not verdicts
///
/// The `gh` arm is deliberately just "any `gh` token" — not `gh` *and*
/// ` pr `/` issue ` as it once was. The narrower form left a measurable blind
/// spot: on 2026-07-24, 302 of 1,545 worker `gh` invocations (~19.5%)
/// never reached `editorial_actions` at all, 265 of them `gh api` calls
/// that landed in the log only when their path happened to contain the
/// literal ` pr `. Since these rows are the only per-command record of
/// what workers spend against the GitHub API, that gap made ~a fifth of
/// worker traffic unattributable. Widening it to a bare `gh` token still
/// requires `gh` to begin a shell token (see [`GH_TOKEN_RE`]), so words
/// that merely end in "gh" (`through `, `enough `, `high `) do not match.
///
/// Widening this predicate cannot change any editorial *verdict*. The
/// caller inserts a row for every candidate regardless of outcome, but
/// the decision itself comes from [`crate::classify`] and
/// [`is_cube_pr_create`], both untouched here: a command this predicate
/// newly admits (`gh api …`, `gh repo view`, `gh auth status`) does not
/// classify as a `pr`/`issue` invocation, so the editorial evaluator has
/// no body or title to inspect and fails open to `allow`. The effect is
/// strictly "more is recorded", never "more is blocked or rewritten".
pub fn is_editorial_candidate(command: &str) -> bool {
    GH_TOKEN_RE.is_match(command)
        || (command.contains("cube ")
            && command.contains(" pr ")
            && (command.contains("create") || command.contains("ensure")))
}

// ── Subprocess spawn helpers ──────────────────────────────────────────────────
//
// The implementation lives in the shared `boss-github` crate so engine and
// the Contents helper share one copy. Re-exported here so `boss-engine` call
// sites reach them through this crate's `gh` vocabulary alongside
// [`gh_compare_jq`].
pub use boss_github::compare::{
    GH_COMPARE_ACCEPT, gh_compare_api_args, gh_compare_endpoint, gh_compare_jq, gh_compare_jq_blocking,
};
pub use boss_github::gh_runner::{gh_output, run_gh};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_gh_pr_create() {
        assert_eq!(
            classify("gh pr create --title 'x' --body 'y'"),
            Some(GhInvocation {
                noun: GhNoun::Pr,
                subcommand: "create".to_owned(),
            }),
        );
    }

    #[test]
    fn classifies_with_git_dir_prefix() {
        // jj-backed workspaces run gh with GIT_DIR set.
        assert_eq!(
            classify("GIT_DIR=.jj/repo/store/git gh pr edit 42 --body 'z'"),
            Some(GhInvocation {
                noun: GhNoun::Pr,
                subcommand: "edit".to_owned(),
            }),
        );
    }

    #[test]
    fn classifies_multiple_env_prefixes() {
        assert_eq!(
            classify("A=1 GIT_DIR=x gh issue comment 9 --body 'hi'"),
            Some(GhInvocation {
                noun: GhNoun::Issue,
                subcommand: "comment".to_owned(),
            }),
        );
    }

    #[test]
    fn classifies_gh_issue_create() {
        assert_eq!(
            classify("gh issue create --title t --body b").map(|i| (i.noun, i.subcommand)),
            Some((GhNoun::Issue, "create".to_owned())),
        );
    }

    #[test]
    fn classifies_pr_review_and_comment() {
        assert_eq!(classify("gh pr review --approve").unwrap().subcommand, "review");
        assert_eq!(classify("gh pr comment 3 -b hey").unwrap().subcommand, "comment");
    }

    #[test]
    fn classifies_after_shell_delimiter() {
        // A worker that chains `cd … && gh pr create` still classifies.
        let inv = classify("cd repo && gh pr create --body x").unwrap();
        assert_eq!(inv.noun, GhNoun::Pr);
        assert_eq!(inv.subcommand, "create");
    }

    #[test]
    fn leading_whitespace_is_tolerated() {
        assert_eq!(classify("   gh pr view").unwrap().subcommand, "view");
    }

    #[test]
    fn rejects_non_gh_command() {
        assert_eq!(classify("bossctl task show task_123"), None);
        assert_eq!(classify("cat chore.md"), None);
        assert_eq!(classify("grep -r 'pull/' . | head -5"), None);
    }

    #[test]
    fn rejects_gh_other_noun() {
        // `gh repo`, `gh release` are not pr/issue invocations.
        assert_eq!(classify("gh repo clone foo/bar"), None);
        assert_eq!(classify("gh release create v1"), None);
    }

    #[test]
    fn rejects_gh_pr_with_no_subcommand() {
        assert_eq!(classify("gh pr"), None);
        assert_eq!(classify("gh pr "), None);
    }

    #[test]
    fn rejects_token_ending_in_gh() {
        // `highgh pr` must not match — `gh` has to begin a token.
        assert_eq!(classify("highgh pr create"), None);
    }

    // --- is_cube_pr_create ---

    #[test]
    fn detects_cube_pr_create() {
        assert!(is_cube_pr_create("cube pr create --branch feat/foo --title 'My PR'"));
    }

    #[test]
    fn detects_named_cube_bin_pr_create() {
        for command in [
            r#""$CUBE_BIN" pr create --branch feat/foo --title 'My PR'"#,
            r#"$CUBE_BIN pr create --branch feat/foo"#,
            r#""${CUBE_BIN}" pr create --branch feat/foo"#,
        ] {
            assert!(is_cube_pr_create(command), "must detect named-binary create: {command}");
        }
    }

    #[test]
    fn detects_deprecated_cube_pr_ensure() {
        // The deprecated alias still create-or-reuses, so it must still be
        // intercepted for editorial enforcement.
        assert!(is_cube_pr_create("cube pr ensure --branch feat/foo --title 'My PR'"));
    }

    #[test]
    fn rejects_cube_pr_update() {
        // `cube pr update` never creates and carries no body — not a create.
        assert!(!is_cube_pr_create("cube pr update --branch feat/foo"));
    }

    #[test]
    fn detects_cube_pr_create_after_shell_delimiter() {
        assert!(is_cube_pr_create("jj describe -m 'msg' && cube pr create --branch b"));
    }

    #[test]
    fn detects_cube_pr_create_with_env_prefix() {
        assert!(is_cube_pr_create("GIT_DIR=.git cube pr create --branch b"));
    }

    #[test]
    fn rejects_cube_pr_list() {
        // `cube pr list` is not create.
        assert!(!is_cube_pr_create("cube pr list"));
    }

    #[test]
    fn rejects_non_cube_command() {
        assert!(!is_cube_pr_create("gh pr create --title x"));
        assert!(!is_cube_pr_create("cube workspace lease mono"));
    }

    #[test]
    fn rejects_token_ending_in_cube() {
        // `notcube pr create` must not match.
        assert!(!is_cube_pr_create("notcube pr create --branch b"));
    }

    // ── is_editorial_candidate ───────────────────────────────────────────

    #[test]
    fn admits_bare_gh_api_invocations() {
        // The measured blind spot: `gh api` calls were only recorded when
        // their path happened to contain the literal " pr ".
        assert!(is_editorial_candidate("gh api rate_limit"));
        assert!(is_editorial_candidate("gh api graphql -f query='{ viewer { login } }'"));
        assert!(is_editorial_candidate("gh api repos/spinyfin/mono/commits/abc/status"));
    }

    #[test]
    fn admits_non_pr_gh_nouns() {
        assert!(is_editorial_candidate("gh repo view spinyfin/mono"));
        assert!(is_editorial_candidate("gh auth status"));
        assert!(is_editorial_candidate("gh release list"));
    }

    #[test]
    fn still_admits_everything_it_admitted_before() {
        for command in [
            "gh pr create --title x",
            "gh issue comment 9 --body hi",
            "GIT_DIR=.jj/repo/store/git gh pr edit 42 --body z",
            "cube pr create --branch b",
            "cube pr ensure --branch b",
        ] {
            assert!(is_editorial_candidate(command), "{command} must remain a candidate");
        }
    }

    #[test]
    fn still_rejects_commands_with_no_gh_or_cube_pr_create() {
        for command in [
            "jj describe -m 'msg'",
            "bazel test //tools/boss/...",
            "cube pr update --branch b",
        ] {
            assert!(!is_editorial_candidate(command), "{command} must not be a candidate");
        }
    }

    #[test]
    fn rejects_words_merely_ending_in_gh() {
        for command in [
            "jj describe -m 'route this through the shared helper'",
            "rg 'enough ' src/",
            "echo thorough review",
            "echo high priority",
            "echo walkthrough notes",
        ] {
            assert!(!is_editorial_candidate(command), "{command} must not be a candidate");
        }
    }

    #[test]
    fn widening_records_more_but_never_changes_a_verdict() {
        // The verdict path is `classify` / `is_cube_pr_create`, neither of
        // which this widening touches. Every newly-admitted command still
        // classifies as "not a pr/issue invocation", so the evaluator has
        // nothing to act on and fails open.
        for command in ["gh api rate_limit", "gh repo view spinyfin/mono", "gh auth status"] {
            assert!(is_editorial_candidate(command), "newly recorded: {command}");
            assert_eq!(
                classify(command),
                None,
                "{command} must not classify as a pr/issue invocation",
            );
            assert!(!is_cube_pr_create(command), "{command} must not read as a PR create");
        }
    }

    // ── false-positive regression tests ──────────────────────────────────
    //
    // These guard against the bug where a PR-creation phrase inside a
    // quoted argument (e.g. a commit message) caused a false positive.

    #[test]
    fn cube_pr_create_not_matched_inside_double_quoted_commit_message() {
        // A `pr create` phrase inside an -m "..." body must not be classified as an invocation.
        // The command here is `jj describe`.
        assert!(
            !is_cube_pr_create(
                r#"jj describe -m "fix(boss-engine): extend editorial hook to intercept cube pr create""#,
            ),
            "cube pr create inside a double-quoted commit message must not match",
        );
    }

    #[test]
    fn cube_pr_create_not_matched_inside_single_quoted_commit_message() {
        assert!(
            !is_cube_pr_create("jj describe -m 'fix: intercept cube pr create'"),
            "cube pr create inside a single-quoted commit message must not match",
        );
    }

    #[test]
    fn gh_pr_create_not_matched_inside_quoted_commit_message() {
        assert!(
            classify(r#"git commit -m "docs: explain gh pr create usage""#).is_none(),
            "gh pr create inside a quoted commit message must not classify as a gh invocation",
        );
    }

    #[test]
    fn cube_pr_create_still_matches_after_quoted_arg() {
        // A real `cube pr create` that happens to follow a quoted argument
        // (e.g. `jj describe -m "msg" && cube pr create`) must still be
        // caught. Stripping quotes must not suppress the real command.
        assert!(
            is_cube_pr_create(r#"jj describe -m "push fixes" && cube pr create --branch b"#),
            "cube pr create after a quoted arg must still match",
        );
    }

    #[test]
    fn gh_pr_create_still_matches_after_quoted_arg() {
        assert_eq!(
            classify(r#"jj describe -m "msg" && gh pr create --title "x""#).map(|i| i.subcommand),
            Some("create".to_owned()),
            "gh pr create after a quoted arg must still be classified",
        );
    }

    // ── strip_quoted_string_contents unit tests ───────────────────────────

    #[test]
    fn strip_removes_double_quoted_content() {
        assert_eq!(
            strip_quoted_string_contents(r#"foo -m "hello world" bar"#),
            r#"foo -m "" bar"#,
        );
    }

    #[test]
    fn strip_removes_single_quoted_content() {
        assert_eq!(
            strip_quoted_string_contents("foo -m 'hello world' bar"),
            "foo -m '' bar",
        );
    }

    #[test]
    fn strip_handles_backslash_escape_in_double_quotes() {
        // `\"` inside a double-quoted string does not end the string.
        assert_eq!(strip_quoted_string_contents(r#"cmd "a\"b" rest"#), r#"cmd "" rest"#,);
    }

    #[test]
    fn strip_preserves_unquoted_content() {
        let s = "cube pr ensure --branch foo";
        assert_eq!(strip_quoted_string_contents(s), s);
    }

    #[test]
    fn strip_fast_path_no_quotes() {
        // No allocation when there are no quotes.
        let s = "plain command arg1 arg2";
        let result = strip_quoted_string_contents(s);
        assert!(matches!(result, std::borrow::Cow::Borrowed(_)));
    }

    #[test]
    fn strip_preserves_command_substitution_in_double_quotes() {
        assert_eq!(
            strip_quoted_string_contents(r#"OUT="$(cube pr update --branch b)""#),
            r#"OUT="$(cube pr update --branch b)""#,
        );
    }

    #[test]
    fn is_push_command_matches_wrappers_and_rejects_quotes() {
        for command in [
            "bash -lc 'git push origin branch'",
            "bash -lc 'cube pr update --branch b'",
            "bash -lc 'cube pr update' 2>&1 | tail",
            "bash -lc 'git push' 2>&1 | tail",
            "bin/cube pr update --branch b",
            "/usr/local/bin/cube pr update --branch b",
            r#"OUT="$(cube pr update --branch b)""#,
            "cd x && bash -lc 'cube pr update'",
            r#"eval "cube pr update""#,
            r#""$CUBE_BIN" pr update --branch b"#,
        ] {
            assert!(is_push_command(command), "expected push: {command}");
        }
        for command in [
            r#"rg "cube pr update" docs/"#,
            r#"grep -c 'cube pr update' file"#,
            r#"jj describe -m "cube pr update fix""#,
            "echo cube pr update --branch b",
            r#"out="$(rg 'run cube pr update' docs)""#,
            "git commit -m \"$(cat <<'EOF'\nrun cube pr update\ngit push\nEOF)\"",
            "git commit -m \"$(cat <<'EOF'\nrun cube pr update\ngit push\nEOF\n)\"",
            "git push --dry-run origin main",
        ] {
            assert!(!is_push_command(command), "expected non-push: {command}");
        }
    }

    #[test]
    fn cube_pr_push_allows_shell_keywords_and_prefix_commands() {
        for command in [
            "if cube pr update --branch b; then echo ok; fi",
            "then cube pr update --branch b",
            "else cube pr update --branch b",
            "do cube pr update --branch b",
            "! cube pr update --branch b",
            "time cube pr update --branch b",
            "env cube pr update --branch b",
            "env FOO=bar cube pr update --branch b",
            "timeout 600 cube pr update --branch b",
            "nohup cube pr update --branch b",
            "exec cube pr update --branch b",
        ] {
            assert!(is_cube_pr_push(command), "expected cube push: {command}");
            assert!(is_push_command(command), "expected push command: {command}");
        }
    }

    #[test]
    fn shell_fed_heredoc_bodies_stay_visible_to_classification() {
        assert_eq!(
            classify("bash <<'EOF'\ngh pr create --title 'x' --body 'y'\nEOF").map(|invocation| invocation.subcommand),
            Some("create".to_owned()),
        );
        assert!(is_cube_pr_create("sh <<EOF\ncube pr create --branch b --title t\nEOF"));
        assert!(is_push_command("bash <<'EOF'\ncube pr update --branch b\nEOF"));
        assert!(is_push_command("cat <<'EOF' | sh\ngit push origin main\nEOF"));
        assert!(is_push_command("cat <<EOF | bash\ncube pr update --branch b\nEOF"));
    }

    #[test]
    fn data_heredoc_bodies_stay_hidden_from_classification() {
        assert_eq!(classify("cat <<'EOF'\ngh pr create --title x\nEOF"), None);
        assert!(!is_cube_pr_create("cat <<'EOF'\ncube pr create --branch b\nEOF"));
        assert!(!is_push_command("cat <<'EOF'\ngit push origin main\nEOF"));
        assert!(!is_push_command("tee /tmp/script.sh <<'EOF'\ncube pr update\nEOF"));
    }

    #[test]
    fn quoted_heredoc_operator_is_not_a_heredoc() {
        // The `<<EOF` inside the quoted string is prose, not a redirection;
        // the real `gh` command on the next line still classifies.
        assert_eq!(
            classify("echo '<<EOF'\ngh pr view 1\nEOF").map(|invocation| invocation.subcommand),
            Some("view".to_owned()),
        );
    }

    #[test]
    fn compare_helpers_share_endpoint_and_args() {
        let endpoint = gh_compare_endpoint("org/repo", "abc", "def");
        assert_eq!(endpoint, "repos/org/repo/compare/abc...def");
        assert_eq!(
            gh_compare_api_args(&endpoint, ".files // []"),
            [
                "api",
                "repos/org/repo/compare/abc...def",
                "-H",
                "Accept: application/vnd.github+json",
                "--jq",
                ".files // []",
            ],
        );
    }
}
