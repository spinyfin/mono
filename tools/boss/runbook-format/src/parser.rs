use std::collections::{BTreeMap, BTreeSet};

use crate::{
    ActSpec, ActorKind, Approval, CheckSpec, CommandBlock, Diagnostic, FrontMatter, Order, Runbook, Step, markdown,
};

/// Parse a definition regardless of whether it came from a task or repository.
/// Syntax errors and executable declarations fail closed. Authoring diagnostics
/// (including invalid IDs and missing checks) are returned by [`crate::lint`].
pub fn parse(source: &str) -> Result<Runbook, Vec<Diagnostic>> {
    parse_inner(&source.replace("\r\n", "\n")).map_err(|e| vec![e])
}

fn parse_inner(source: &str) -> Result<Runbook, Diagnostic> {
    let (front_matter, start) = FrontMatter::parse(source)?;
    let code = markdown::fences(&source[start..]);
    let mut runbook = Runbook {
        is_runbook: front_matter.kind.as_deref() == Some("runbook"),
        front_matter,
        steps: Vec::new(),
        commands_outside_steps: Vec::new(),
        diagnostics: Vec::new(),
    };
    let lines: Vec<_> = source[start..].split_inclusive('\n').collect();
    let first_line = source[..start].bytes().filter(|b| *b == b'\n').count() + 1;
    let mut offset = 0;
    let mut index = 0;
    let mut step_ranges = Vec::new();
    while index < lines.len() {
        let line = lines[index].trim_end();
        let in_code = code.iter().any(|f| f.range.contains(&offset));
        if !in_code && let Some(header) = task_header(line) {
            let line_number = first_line + index;
            if header.contains("{#") {
                let step_start = offset;
                let (mut step, explicit_after, selectors) = header_step(header, line_number)?;
                runbook.is_runbook = true;
                step.hosts = runbook.front_matter.resolve_hosts(&selectors, line_number)?;
                let mut body = String::new();
                offset += lines[index].len();
                index += 1;
                while index < lines.len() && (lines[index].trim().is_empty() || lines[index].starts_with("  ")) {
                    body.push_str(lines[index].strip_prefix("  ").unwrap_or(lines[index]));
                    offset += lines[index].len();
                    index += 1;
                }
                parse_body(&mut step, &body)?;
                step_ranges.push(step_start..offset);
                resolve_after(&mut step, explicit_after, &runbook);
                runbook.steps.push(step);
                continue;
            }
            runbook.diagnostics.push(Diagnostic::new(
                line_number,
                "missing-step-id",
                "Task-list step needs {#id who=...} and a runbook-check declaration",
            ));
        }
        offset += lines[index].len();
        index += 1;
    }
    for fence in &code {
        let line = first_line
            + source[start..start + fence.range.start]
                .bytes()
                .filter(|b| *b == b'\n')
                .count();
        if matches!(fence.language.as_str(), "command_probe" | "ssh_probe" | "shell_action") {
            return Err(Diagnostic::new(
                line,
                "unsupported-executable-v1",
                "Executable probes and shell actions are not supported in runbook v1",
            ));
        }
        if matches!(fence.language.as_str(), "runbook-check" | "runbook-act")
            && !step_ranges.iter().any(|range| range.contains(&fence.range.start))
        {
            return Err(Diagnostic::new(
                line,
                "orphan-spec",
                "Runbook specs must be indented inside a step",
            ));
        }
    }
    runbook.commands_outside_steps = code
        .iter()
        .filter(|fence| !step_ranges.iter().any(|range| range.contains(&fence.range.start)))
        .filter(|fence| is_command(&fence.language))
        .map(|fence| command_block(&fence.language, &fence.text))
        .collect();
    if runbook.front_matter.title.is_none() {
        runbook.front_matter.title = lines.iter().enumerate().find_map(|(i, line)| {
            let offset: usize = lines[..i].iter().map(|s| s.len()).sum();
            if code.iter().any(|f| f.range.contains(&offset)) {
                return None;
            }
            line.trim_end().strip_prefix("# ").map(str::to_owned)
        });
    }
    if runbook.steps.is_empty() {
        runbook.diagnostics.push(Diagnostic::new(
            first_line,
            "missing-steps",
            "Runbook needs {#id who=...} steps with checks; prose-only verification lists are not checkable",
        ));
    }
    Ok(runbook)
}

fn task_header(line: &str) -> Option<&str> {
    // Steps are document-level list items. Nested task lists are instructional
    // prose, and examples in code blocks are excluded by the Markdown parser.
    ["- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "* [x] ", "+ [ ] ", "+ [x] "]
        .iter()
        .find_map(|prefix| line.strip_prefix(prefix))
}

type Header = (Step, Option<Vec<String>>, Vec<String>);

fn header_step(header: &str, line: usize) -> Result<Header, Diagnostic> {
    let error = |message: &str| Diagnostic::new(line, "step-header", message);
    let (title, attrs) = header.rsplit_once("{#").ok_or_else(|| error("Missing step id"))?;
    let attrs = attrs
        .strip_suffix('}')
        .ok_or_else(|| error("Unclosed step attributes"))?;
    let mut parts = attrs.split_whitespace();
    let id = parts.next().ok_or_else(|| error("Missing step id"))?.to_owned();
    let mut values = BTreeMap::new();
    for part in parts {
        let (key, value) = part
            .split_once('=')
            .ok_or_else(|| error("Expected key=value step attribute"))?;
        if !matches!(key, "who" | "after" | "approval" | "hosts")
            || value.is_empty()
            || values.insert(key, value).is_some()
        {
            return Err(error("Unknown, empty, or duplicate step attribute"));
        }
    }
    let actor = match values.get("who").copied() {
        Some("person") => ActorKind::Person { location: None },
        Some(location @ ("at-mac" | "laptop" | "browser" | "screen-sharing")) => ActorKind::Person {
            location: Some(location.into()),
        },
        Some("agent" | "claude") => ActorKind::Agent,
        Some("either") => ActorKind::Either,
        _ => return Err(error("who must be person, agent, either, or a supported location")),
    };
    let approval = match values.get("approval").copied() {
        None | Some("required") => Approval::Required,
        Some("auto") => Approval::Auto,
        _ => return Err(error("approval must be required or auto")),
    };
    let list = |value: &&str| -> Result<Vec<String>, Diagnostic> {
        if value.split(',').any(str::is_empty) {
            return Err(error("Empty list attribute entry"));
        }
        Ok(value.split(',').map(str::to_owned).collect())
    };
    let after = values
        .get("after")
        .map(|v| if *v == "none" { Ok(Vec::new()) } else { list(v) })
        .transpose()?;
    let hosts = values.get("hosts").map(list).transpose()?.unwrap_or_default();
    if title.trim().is_empty() {
        return Err(error("Step title must not be empty"));
    }
    Ok((
        Step {
            id,
            title: title.trim().to_owned(),
            line,
            actor,
            approval,
            after: Vec::new(),
            after_by_host: BTreeMap::new(),
            hosts: Vec::new(),
            prose: String::new(),
            commands: Vec::new(),
            placeholders: Vec::new(),
            check: None,
            act: None,
            prose_sha256: String::new(),
            check_fingerprint_sha256: None,
            act_fingerprint_sha256: None,
        },
        after,
        hosts,
    ))
}

fn parse_body(step: &mut Step, body: &str) -> Result<(), Diagnostic> {
    let mut prose = String::new();
    let mut cursor = 0;
    for fence in markdown::fences(body) {
        let line = step.line + 1 + body[..fence.range.start].bytes().filter(|b| *b == b'\n').count();
        match fence.language.as_str() {
            "runbook-check" | "runbook-act" => {
                prose.push_str(&body[cursor..fence.range.start]);
                cursor = fence.range.end;
                if fence.language == "runbook-check" {
                    if step.check.is_some() {
                        return Err(Diagnostic::new(
                            line,
                            "duplicate-check",
                            "Only one runbook-check block is allowed per step",
                        ));
                    }
                    step.check = Some(CheckSpec::parse(&fence.text, line)?);
                } else {
                    if step.act.is_some() {
                        return Err(Diagnostic::new(
                            line,
                            "duplicate-act",
                            "Only one runbook-act block is allowed per step",
                        ));
                    }
                    step.act = Some(ActSpec::parse(&fence.text, line)?);
                }
            }
            "command_probe" | "ssh_probe" | "shell_action" => {
                return Err(Diagnostic::new(
                    line,
                    "unsupported-executable-v1",
                    "Executable probes and shell actions are not supported in runbook v1",
                ));
            }
            language if is_command(language) => step.commands.push(command_block(language, &fence.text)),
            _ => {}
        }
    }
    prose.push_str(&body[cursor..]);
    step.prose = prose.trim().to_owned();
    step.placeholders = markdown::step_placeholders(&format!("{}\n\n{}", step.title, step.prose));
    step.prose_sha256 = markdown::sha256(&format!("{}\n{}", step.title, step.prose));
    step.check_fingerprint_sha256 = step.check.as_ref().map(markdown::fingerprint);
    step.act_fingerprint_sha256 = step.act.as_ref().map(markdown::fingerprint);
    Ok(())
}

fn is_command(language: &str) -> bool {
    matches!(language, "sh" | "bash" | "zsh" | "console")
}

fn command_block(language: &str, text: &str) -> CommandBlock {
    CommandBlock {
        language: language.to_owned(),
        text: text.to_owned(),
        placeholders: markdown::placeholders(text),
    }
}

fn resolve_after(step: &mut Step, explicit: Option<Vec<String>>, runbook: &Runbook) {
    let edges = |host: Option<&str>| {
        explicit.clone().unwrap_or_else(|| {
            if runbook.front_matter.order == Order::Parallel {
                return Vec::new();
            }
            runbook
                .steps
                .iter()
                .rev()
                .find(|previous| host.is_none_or(|h| previous.hosts.iter().any(|p| p == h)))
                .map(|previous| vec![previous.id.clone()])
                .unwrap_or_default()
        })
    };
    for host in &step.hosts {
        step.after_by_host.insert(host.clone(), edges(Some(host)));
    }
    step.after = if step.hosts.is_empty() {
        edges(None)
    } else {
        step.after_by_host
            .values()
            .flatten()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    };
}
