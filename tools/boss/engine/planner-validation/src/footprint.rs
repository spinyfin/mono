//! Deterministic validation of the footprint declared by a design author.

/// Maximum major deliverables a single implementation entry may declare.
pub const MAX_MAJOR_DELIVERABLES: usize = 3;
/// Maximum estimated files a single implementation entry may declare. This is
/// below the repository's enforced PR file limit to leave margin. Mechanical
/// refactors may exceed it with an explicit recorded bypass.
pub const MAX_ESTIMATED_FILES: usize = boss_protocol::PR_FILE_TARGET as usize;
/// Maximum changed lines an entry may estimate, excluding declared
/// [`GeneratedDeletions`].
pub const MAX_CHANGED_LINES: usize = 1_500;

/// Generated lockfiles whose whole-file deletion may be reported separately
/// from the changed-line estimate. Matched on the path's basename only.
const GENERATED_LOCKFILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Cargo.lock",
    "MODULE.bazel.lock",
    "go.sum",
    "poetry.lock",
    "uv.lock",
    "Gemfile.lock",
];

/// Whole-file deletions of generated lockfiles, declared with
/// `Generated deletions: ~K lines (<path>, <path>)`. The lines are reported
/// separately and do not count against the changed-line limit; the files still
/// count toward the file limit.
#[derive(Debug, PartialEq, Eq)]
pub struct GeneratedDeletions {
    pub lines: usize,
    pub paths: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct TaskFootprint {
    pub deliverables: Vec<String>,
    pub likely_changed_files: Vec<String>,
    pub files: usize,
    /// Changed lines excluding any [`GeneratedDeletions`].
    pub changed_lines: usize,
    pub generated_deletions: Option<GeneratedDeletions>,
    /// Recorded mechanical-refactor plan, preserved for the implementation worker.
    pub mechanical_refactor_bypass: Option<String>,
}

impl TaskFootprint {
    pub fn brief(&self) -> String {
        let files = self.likely_changed_files.join("\n- ");
        let mut brief = format!(
            "Likely changed files:\n- {files}\n\nEstimated size: ~{} files / ~{} changed lines",
            self.files, self.changed_lines
        );
        if let Some(generated) = &self.generated_deletions {
            brief.push_str(&format!(
                "\nGenerated deletions: ~{} lines ({})",
                generated.lines,
                generated.paths.join(", ")
            ));
        }
        if let Some(bypass) = &self.mechanical_refactor_bypass {
            brief.push_str(&format!("\n{bypass}"));
        }
        brief
    }
}

/// Runtime options for [`validate_task_footprint_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskFootprintValidationOptions {
    /// When true, a recorded non-empty `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor:`
    /// line skips only the estimated-file limit. When false, over-limit entries
    /// are always rejected and bypass lines are not interpreted.
    pub allow_mechanical_refactor_file_count_bypass: bool,
}

impl Default for TaskFootprintValidationOptions {
    fn default() -> Self {
        Self {
            allow_mechanical_refactor_file_count_bypass: true,
        }
    }
}

const MECHANICAL_BYPASS_FORM: &str =
    "expected BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved> with a non-empty description of what moved";

/// Accept the documented field labels, including Markdown bold/bullet styling.
/// Fenced examples cannot satisfy a required field. Reject duplicate fields so
/// a second, larger estimate cannot be hidden behind the first.
pub fn parse_task_footprint(body: &str) -> Result<TaskFootprint, String> {
    parse_task_footprint_with_options(body, None, TaskFootprintValidationOptions::default())
}

/// [`parse_task_footprint`] with an optional extra bypass source and kill-switch options.
pub fn parse_task_footprint_with_options(
    body: &str,
    extra_bypass_source: Option<&str>,
    options: TaskFootprintValidationOptions,
) -> Result<TaskFootprint, String> {
    validate_task_footprint_with_options(body, extra_bypass_source, options).map_err(|errors| errors.join("; "))
}

/// Report independently detectable footprint violations together.
pub fn validate_task_footprint(body: &str) -> Result<TaskFootprint, Vec<String>> {
    validate_task_footprint_with_options(body, None, TaskFootprintValidationOptions::default())
}

/// Validate a structured footprint block, optionally combining a separately
/// extracted mechanical-refactor bypass from free-form prose.
///
/// `extra_bypass_source` is scanned only for bypass directives (closed fences
/// are skipped; an unclosed fence marker does not hide later lines). It is not
/// parsed for deliverables, file lists, or estimates. When the mechanical
/// bypass option is off, that source is ignored and `BYPASS_CHANGE_FILE_COUNT`
/// lines in `body` are ordinary text.
///
/// A `BYPASS_CHANGE_FILE_COUNT` line in `body` does not end the current
/// deliverable or file list. When the option is on, a line that uses that
/// prefix but is not the documented mechanical form is always an error,
/// including on under-limit entries: the prefix is a directive, not prose.
pub fn validate_task_footprint_with_options(
    body: &str,
    extra_bypass_source: Option<&str>,
    options: TaskFootprintValidationOptions,
) -> Result<TaskFootprint, Vec<String>> {
    let mut errors = Vec::new();
    let mut deliverables = Vec::new();
    let mut files = Vec::new();
    let mut estimate = None;
    let mut generated = None;
    let mut mechanical_refactor_bypass = None;
    let mut seen = std::collections::HashSet::new();
    let mut active = "";
    let mut in_fence = false;
    let mut deliverable_indent = None;
    for line in body.lines() {
        let indent = line.len() - line.trim_start().len();
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || line.is_empty() {
            continue;
        }
        let directive = normalize_directive_line(line);
        if options.allow_mechanical_refactor_file_count_bypass
            && let Some(parsed) = parse_mechanical_refactor_bypass_line(directive)
        {
            if !seen.insert("file-count bypass") {
                errors.push("duplicate file-count bypass field".to_owned());
            }
            match parsed {
                Ok(canonical) => mechanical_refactor_bypass = Some(canonical),
                Err(reason) => errors.push(reason),
            }
            continue;
        }
        let plain = line.trim_start_matches("- ");
        if !line.starts_with("- `")
            && !line.starts_with("* `")
            && !line.starts_with(|c: char| c.is_ascii_digit())
            && let Some((label, value)) = plain.split_once(':')
            && !label.contains(['/', '.', '`'])
        {
            let label = label.trim().trim_matches('*').to_ascii_lowercase();
            let value = value.trim_start_matches("**").trim();
            active = match label.as_str() {
                "major deliverables" | "deliverables" => "deliverables",
                "likely changed files" | "likely-changed files" => "files",
                "estimated size" => "estimate",
                "generated deletions" => "generated",
                "scope" | "effort" | "effort hint" | "dependencies" | "depends on" => "",
                _ => continue,
            };
            if !active.is_empty() {
                if !seen.insert(active) {
                    errors.push(format!("duplicate {label} field"));
                    continue;
                }
                match active {
                    "estimate" => match parse_estimate(value.trim_end_matches("**")) {
                        Ok(value) => estimate = Some(value),
                        Err(reason) => errors.push(reason),
                    },
                    "generated" => match parse_generated_deletions(value.trim_end_matches("**")) {
                        Ok(value) => generated = Some(value),
                        Err(reason) => errors.push(reason),
                    },
                    "files" if !value.trim().is_empty() => files.push(value.trim().to_owned()),
                    _ => {}
                }
                continue;
            }
        }
        match active {
            "deliverables" => {
                let marker_end = line.find(['.', ')']);
                if let Some(end) = marker_end
                    && line[..end].chars().all(|c| c.is_ascii_digit())
                    && end > 0
                    && line[end + 1..].starts_with(' ')
                    && !line[end + 1..].trim().is_empty()
                {
                    let top = *deliverable_indent.get_or_insert(indent);
                    if indent <= top {
                        if indent < top {
                            deliverables.clear();
                            deliverable_indent = Some(indent);
                        }
                        deliverables.push(line[end + 1..].trim().to_owned());
                    }
                }
            }
            "files" => {
                if let Some(path) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                    files.push(path.to_owned());
                }
            }
            _ => {}
        }
    }
    if options.allow_mechanical_refactor_file_count_bypass
        && let Some(source) = extra_bypass_source
    {
        match extract_mechanical_refactor_bypass(source) {
            Ok(Some(extra)) => {
                if !seen.insert("file-count bypass") {
                    errors.push("duplicate file-count bypass field".to_owned());
                } else {
                    mechanical_refactor_bypass = Some(extra);
                }
            }
            Ok(None) => {}
            Err(extra_errors) => errors.extend(extra_errors),
        }
    }
    if deliverables.is_empty() {
        errors.push("missing numbered Major deliverables list".to_owned());
    }
    if deliverables.len() > MAX_MAJOR_DELIVERABLES {
        errors.push(format!(
            "{} major deliverables exceeds limit of {MAX_MAJOR_DELIVERABLES}",
            deliverables.len()
        ));
    }
    if files.is_empty() {
        errors.push("missing Likely changed files list".to_owned());
    }
    let mut listed_files = 0usize;
    let mut deleted_paths = std::collections::HashSet::new();
    for item in &files {
        let parsed = validate_file_entry(item);
        match parsed {
            Ok((path, rest, count)) => {
                match listed_files.checked_add(count) {
                    Some(count) => listed_files = count,
                    None => errors.push("file count overflow".to_owned()),
                }
                if rest.trim_start().starts_with("(delete)") {
                    deleted_paths.insert(path);
                }
            }
            Err(reason) => errors.push(reason),
        }
    }
    let generated_deletions = match generated
        .map(|g| validate_generated_deletions(g, &deleted_paths))
        .transpose()
    {
        Ok(value) => value,
        Err(reason) => {
            errors.push(reason);
            None
        }
    };
    if !seen.contains("estimate") {
        errors.push("missing Estimated size: ~N files / ~M changed lines".to_owned());
    }
    if let Some((file_count, changed_lines)) = estimate {
        if file_count > MAX_ESTIMATED_FILES && mechanical_refactor_bypass.is_none() {
            errors.push(format!(
            "estimated {file_count} files / {changed_lines} changed lines exceeds limit of {MAX_ESTIMATED_FILES} files"
        ));
        }
        if changed_lines > MAX_CHANGED_LINES {
            errors.push(format!("estimated {file_count} files / {changed_lines} changed lines exceeds limit of {MAX_CHANGED_LINES} changed lines (whole-file deletions of generated lockfiles may be declared separately with `Generated deletions: ~K lines (<path>, <path>)`, each path also listed under Likely changed files as `(delete)` )"));
        }
        if listed_files > file_count {
            errors.push(format!(
                "file list covers ~{listed_files} files but estimate states ~{file_count}"
            ));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    let (file_count, changed_lines) = estimate.expect("valid footprint has an estimate");
    Ok(TaskFootprint {
        deliverables,
        likely_changed_files: files,
        files: file_count,
        changed_lines,
        generated_deletions,
        mechanical_refactor_bypass,
    })
}

fn normalize_directive_line(line: &str) -> &str {
    let mut directive = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line)
        .trim();
    while let Some(inner) = directive
        .strip_prefix("**")
        .and_then(|s| s.strip_suffix("**"))
        .or_else(|| directive.strip_prefix('`').and_then(|s| s.strip_suffix('`')))
    {
        directive = inner.trim();
    }
    directive
}

fn parse_mechanical_refactor_bypass_line(directive: &str) -> Option<Result<String, String>> {
    let value = directive
        .trim_start_matches(['*', '`'])
        .strip_prefix("BYPASS_CHANGE_FILE_COUNT")?;
    let moved = value
        .trim_start_matches(['*', '`'])
        .strip_prefix("=Mechanical refactor:")
        .map(|moved| moved.trim_start_matches(['*', '`']).trim())
        .filter(|moved| {
            !moved
                .trim_matches(|c: char| c.is_whitespace() || c == '*' || c == '`')
                .is_empty()
        });
    Some(match moved {
        Some(moved) => Ok(format!("BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: {moved}")),
        None => Err(MECHANICAL_BYPASS_FORM.to_owned()),
    })
}

/// Extract mechanical-refactor bypass directives from free-form prose.
/// Closed fenced regions are skipped so examples cannot supply a bypass; an
/// unpaired fence marker does not hide later lines.
pub fn extract_mechanical_refactor_bypass(source: &str) -> Result<Option<String>, Vec<String>> {
    let mut errors = Vec::new();
    let mut found = None;
    let mut seen = false;
    for line in unfenced_lines(source) {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(parsed) = parse_mechanical_refactor_bypass_line(normalize_directive_line(line)) else {
            continue;
        };
        if seen {
            errors.push("duplicate file-count bypass field".to_owned());
        }
        seen = true;
        match parsed {
            Ok(canonical) => found = Some(canonical),
            Err(reason) => errors.push(reason),
        }
    }
    if errors.is_empty() { Ok(found) } else { Err(errors) }
}

fn unfenced_lines(source: &str) -> Vec<&str> {
    let lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        let trimmed = lines[index].trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            if let Some(rel) = lines[index + 1..].iter().position(|candidate| {
                let text = candidate.trim();
                text.starts_with("```") || text.starts_with("~~~")
            }) {
                index += rel + 2;
                continue;
            }
            index += 1;
            continue;
        }
        out.push(lines[index]);
        index += 1;
    }
    out
}

fn validate_file_entry(item: &str) -> Result<(&str, &str, usize), String> {
    let (path, rest) = if let Some(quoted) = item.strip_prefix('`') {
        quoted
            .split_once('`')
            .ok_or_else(|| format!("unclosed backtick in file path: {item}"))?
    } else {
        item.split_once(' ').unwrap_or((item, ""))
    };
    if path.is_empty()
        || path.chars().any(char::is_whitespace)
        || (!item.starts_with('`') && !path.contains('/') && !path.contains('.'))
    {
        return Err(format!("expected explicit file path or glob, got {item}"));
    }
    let count = if path.contains(['*', '?', '[']) {
        parse_glob_file_count(rest, item)?
    } else {
        1
    };
    Ok((path, rest, count))
}

fn parse_estimate(value: &str) -> Result<(usize, usize), String> {
    let (files, lines) = value
        .trim()
        .split_once(" files / ")
        .ok_or("expected Estimated size: ~N files / ~M changed lines")?;
    let lines = lines
        .strip_suffix(" changed lines")
        .ok_or("estimate must include changed lines")?;
    Ok((parse_count(files)?, parse_count(lines)?))
}

/// Parse `~K lines (<path>, <path>)`; paths may be wrapped in backticks.
fn parse_generated_deletions(value: &str) -> Result<GeneratedDeletions, String> {
    const FORMAT: &str = "expected Generated deletions: ~K lines (<path>, <path>)";
    let (count, paths) = value.trim().split_once('(').ok_or(FORMAT)?;
    let count = count.trim().strip_suffix("lines").ok_or(FORMAT)?;
    let paths = paths.trim().strip_suffix(')').ok_or(FORMAT)?;
    let paths: Vec<String> = paths
        .split(',')
        .map(|path| path.trim().trim_matches('`').trim().to_owned())
        .collect();
    if paths.iter().any(String::is_empty) {
        return Err(format!("Generated deletions has an empty path; {FORMAT}"));
    }
    Ok(GeneratedDeletions {
        lines: parse_count(count)?,
        paths,
    })
}

/// Every declared path must be listed under Likely changed files as `(delete)`
/// and be a known generated lockfile; anything else is rejected by name.
fn validate_generated_deletions(
    generated: GeneratedDeletions,
    deleted_paths: &std::collections::HashSet<&str>,
) -> Result<GeneratedDeletions, String> {
    let mut seen = std::collections::HashSet::new();
    for path in &generated.paths {
        if !seen.insert(path.as_str()) {
            return Err(format!("Generated deletions lists {path} more than once"));
        }
        if !deleted_paths.contains(path.as_str()) {
            return Err(format!(
                "Generated deletions path {path} is not listed under Likely changed files marked (delete)"
            ));
        }
        let basename = path.rsplit('/').next().unwrap_or(path);
        if !GENERATED_LOCKFILES.contains(&basename) {
            return Err(format!(
                "Generated deletions path {path} is not an allowed generated lockfile (allowed basenames: {})",
                GENERATED_LOCKFILES.join(", ")
            ));
        }
    }
    Ok(generated)
}

/// Read the approximate count from a glob's parenthetical, e.g. `(~3 files)`,
/// `(~3 new files)`, or `(~6 new evidence files)`. Extra words before `files`
/// are allowed; the first integer is the count.
fn parse_glob_file_count(rest: &str, item: &str) -> Result<usize, String> {
    let inner = rest
        .trim()
        .trim_start_matches('(')
        .split(')')
        .next()
        .unwrap_or("")
        .trim();
    let inner = inner.trim_start_matches('~').trim();
    let Some(before_files) = inner.strip_suffix(" files") else {
        return Err(format!("file glob needs (~N files), could not parse {item}"));
    };
    let number = before_files.split_whitespace().next().unwrap_or("");
    parse_count(number).map_err(|reason| format!("{reason} on {item}"))
}

fn parse_count(value: &str) -> Result<usize, String> {
    let value = value.trim().trim_start_matches('~').replace(',', "");
    let count = value
        .parse::<usize>()
        .map_err(|_| "estimate counts must be positive integers")?;
    if count == 0 {
        return Err("estimate counts must be positive integers".to_owned());
    }
    Ok(count)
}

#[cfg(test)]
mod tests;
