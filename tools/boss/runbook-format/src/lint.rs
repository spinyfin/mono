use std::collections::{BTreeMap, BTreeSet};

use crate::{CheckKind, Diagnostic, Runbook};

/// Validate a parsed document for v1 authoring. No phrase can replace a check;
/// genuinely unobservable physical/portal work must explain `kind: none`.
pub fn lint(runbook: &Runbook) -> Vec<Diagnostic> {
    let mut errors = runbook.diagnostics.clone();
    let mut ids = BTreeMap::new();
    for step in &runbook.steps {
        if !valid_id(&step.id) {
            errors.push(Diagnostic::new(
                step.line,
                "invalid-step-id",
                "Step id must match [a-z0-9][a-z0-9_-]{0,47}",
            ));
        }
        if ids.insert(step.id.as_str(), step).is_some() {
            errors.push(Diagnostic::new(
                step.line,
                "duplicate-step-id",
                format!("Duplicate step id {}", step.id),
            ));
        }
        match &step.check {
            None => errors.push(Diagnostic::new(
                step.line,
                "missing-check",
                "Step needs a runbook-check; asking a person to verify is not a check",
            )),
            Some(check) if check.kind == CheckKind::None => {
                if check.reason.as_deref().unwrap_or_default().trim().chars().count() < 15 {
                    errors.push(Diagnostic::new(
                        step.line,
                        "none-reason",
                        "kind: none needs a specific non-empty reason of at least 15 characters",
                    ));
                }
                let text = format!("{} {}", step.title, step.prose).to_lowercase();
                let verification = ["verify", "confirm", "check", "inspect", "review"]
                    .iter()
                    .any(|word| text.contains(word));
                let digital = [
                    "buildkite",
                    "app store connect",
                    "git tag",
                    "file",
                    "path",
                    "pipeline",
                    "pull request",
                    " pr ",
                    "code review",
                    "ui alignment",
                ]
                .iter()
                .any(|word| text.contains(word));
                if text.contains("bazel test") || (verification && digital) || text.contains("please verify") {
                    errors.push(Diagnostic::new(
                        step.line,
                        "checkable-prose",
                        "Digital verification requires a machine check, not kind: none",
                    ));
                }
            }
            _ => {}
        }
    }
    for step in &runbook.steps {
        for dependency in &step.after {
            if !ids.contains_key(dependency.as_str()) {
                errors.push(Diagnostic::new(
                    step.line,
                    "unknown-after",
                    format!("Unknown prerequisite {dependency}"),
                ));
            }
        }
    }
    // Kahn's algorithm avoids recursive traversal on untrusted long documents.
    let mut remaining: BTreeMap<_, BTreeSet<_>> = ids
        .iter()
        .map(|(id, step)| {
            (
                *id,
                step.after
                    .iter()
                    .map(String::as_str)
                    .filter(|id| ids.contains_key(id))
                    .collect(),
            )
        })
        .collect();
    loop {
        let ready: Vec<_> = remaining
            .iter()
            .filter(|(_, deps)| deps.is_empty())
            .map(|(id, _)| *id)
            .collect();
        if ready.is_empty() {
            break;
        }
        for id in ready {
            remaining.remove(id);
            for deps in remaining.values_mut() {
                deps.remove(id);
            }
        }
    }
    if let Some((id, _)) = remaining.first_key_value() {
        errors.push(Diagnostic::new(
            ids[id].line,
            "after-cycle",
            format!(
                "after dependencies contain a cycle involving {}",
                remaining.keys().copied().collect::<Vec<_>>().join(", ")
            ),
        ));
    }
    errors
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 48
        && id
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
}
