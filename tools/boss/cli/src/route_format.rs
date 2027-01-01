//! Presentation of stored router reports, without re-running routing policy.
use std::collections::BTreeMap;

use boss_protocol::{RouteDecision, RouterStateReport};
use serde::Serialize;
use serde_json::Value;

use crate::route_cmds::GroupBy;

#[derive(Serialize, bon::Builder)]
pub(crate) struct DecisionReport {
    group_by: Vec<GroupBy>,
    returned: usize,
    limit: u32,
    possibly_truncated: bool,
    decisions: Vec<RouteDecision>,
    groups: Vec<DecisionGroup>,
}

#[derive(Serialize)]
pub(crate) struct DecisionGroup {
    keys: BTreeMap<String, Option<String>>,
    count: usize,
}

pub(crate) fn decisions(rows: Vec<RouteDecision>, dimensions: &[GroupBy], limit: u32) -> DecisionReport {
    let mut counts = BTreeMap::<Vec<Option<String>>, usize>::new();
    if !dimensions.is_empty() {
        for row in &rows {
            let key = dimensions
                .iter()
                .map(|dimension| match dimension {
                    GroupBy::Class => Some(row.work_class.clone()),
                    GroupBy::Driver => row.chosen_driver.clone(),
                    GroupBy::Basis => Some(row.basis.clone()),
                    GroupBy::Mode => Some(row.mode.clone()),
                })
                .collect();
            *counts.entry(key).or_default() += 1;
        }
    }
    let groups = counts
        .into_iter()
        .map(|(values, count)| DecisionGroup {
            keys: dimensions
                .iter()
                .zip(values)
                .map(|(d, v)| (d.name().to_owned(), v))
                .collect(),
            count,
        })
        .collect();
    DecisionReport {
        group_by: dimensions.to_vec(),
        returned: rows.len(),
        limit,
        possibly_truncated: rows.len() >= limit as usize,
        decisions: if dimensions.is_empty() { rows } else { vec![] },
        groups,
    }
}

fn optional(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or("(unset)")
}

pub(crate) fn decisions_text(report: &DecisionReport) -> String {
    let mut lines = vec![format!(
        "{} decision rows returned (limit {}). Counts are decisions, not unique executions.",
        report.returned, report.limit
    )];
    if report.possibly_truncated {
        lines.push("Limit reached: these rows and counts may omit older matching decisions. Narrow --since/--until or increase --limit (maximum 10000).".into());
    }
    if report.returned == 0 {
        lines.push("No routing decisions matched.".into());
    }
    for row in &report.decisions {
        lines.push(format!(
            "#{} {} at {}: {} / {} / {}; {} {} {}; basis {}; mode {}; launch {}",
            row.id,
            row.execution_id,
            row.decided_at,
            row.work_class,
            row.band,
            row.tier,
            optional(&row.chosen_driver),
            optional(&row.chosen_model),
            optional(&row.chosen_effort),
            row.basis,
            row.mode,
            optional(&row.launch_outcome)
        ));
        if let Some(reason) = &row.wait_reason {
            lines.push(format!(
                "  Waiting: {reason}; next eligible: {}",
                epoch(row.next_eligible_at)
            ));
        }
    }
    for group in &report.groups {
        let keys = report
            .group_by
            .iter()
            .map(|d| format!("{}={}", d.name(), optional(&group.keys[d.name()])))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("{keys}: {}", group.count));
    }
    lines.join("\n")
}

#[derive(Serialize)]
pub(crate) struct ExplanationReport {
    execution_id: String,
    decisions: Vec<Explanation>,
}

#[derive(Serialize)]
struct Explanation {
    #[serde(flatten)]
    row: RouteDecision,
    snapshot: Option<Value>,
    snapshot_status: &'static str,
}

pub(crate) fn explain(execution_id: &str, rows: Vec<RouteDecision>) -> ExplanationReport {
    ExplanationReport {
        execution_id: execution_id.into(),
        decisions: rows
            .into_iter()
            .map(|row| {
                let snapshot = row
                    .snapshot_json
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                let snapshot_status = match (&row.snapshot_json, &snapshot) {
                    (None, _) => "unavailable",
                    (_, Some(s)) if s.get("decision").is_some_and(Value::is_object) => "available",
                    _ => "invalid",
                };
                Explanation {
                    row,
                    snapshot,
                    snapshot_status,
                }
            })
            .collect(),
    }
}

fn basis_reason(basis: &str) -> &str {
    match basis {
        "pin" => "an explicit routing override determined the choice",
        "only_candidate" => "only one candidate was eligible in the selected preference group",
        "weighted" => "the weighted selection picked this candidate from the eligible preference group",
        "next_group" => "an earlier preference group could not route, so the router used a later group",
        "wait" => "no candidate could be selected now",
        other => other,
    }
}

fn field<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("(unset)")
}

fn epoch(value: Option<i64>) -> String {
    value.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into())
}

// Render all saved input fields, including future additions, without requiring
// the CLI to link the router implementation or silently dropping unknown data.
fn details(lines: &mut Vec<String>, label: &str, value: &Value, indent: usize) {
    let prefix = " ".repeat(indent);
    match value {
        Value::Object(fields) if !fields.is_empty() => {
            lines.push(format!("{prefix}{label}:"));
            for (key, value) in fields {
                details(lines, &key.replace('_', " "), value, indent + 2);
            }
        }
        Value::Array(items) if !items.is_empty() => {
            lines.push(format!("{prefix}{label}:"));
            for (i, value) in items.iter().enumerate() {
                details(lines, &format!("{}", i + 1), value, indent + 2);
            }
        }
        Value::Null => lines.push(format!("{prefix}{label}: not recorded")),
        Value::String(s) => lines.push(format!("{prefix}{label}: {s}")),
        other => lines.push(format!("{prefix}{label}: {other}")),
    }
}

pub(crate) fn explain_text(report: &ExplanationReport) -> String {
    let mut lines = vec![format!("Routing history for {} (oldest first)", report.execution_id)];
    if report.decisions.is_empty() {
        lines.push("No routing decisions recorded for this execution.".into());
    }
    for explanation in &report.decisions {
        let row = &explanation.row;
        lines.push(format!(
            "Decision #{} at {}: mode {}; policy {}",
            row.id, row.decided_at, row.mode, row.policy_digest
        ));
        lines.push(format!(
            "Inputs: work class {}; band {}; tier {}.",
            row.work_class, row.band, row.tier
        ));
        lines.push(format!(
            "Router choice: {} / {} / {} because {}.",
            optional(&row.chosen_driver),
            optional(&row.chosen_model),
            optional(&row.chosen_effort),
            basis_reason(&row.basis)
        ));
        if row.mode == "shadow" {
            lines.push("This was a shadow recommendation; it did not control the launch.".into());
        }
        lines.push(format!(
            "Legacy driver: {}; launch outcome: {}.",
            optional(&row.legacy_driver),
            optional(&row.launch_outcome)
        ));
        if let Some(reason) = &row.wait_reason {
            lines.push(format!(
                "Waiting: {reason}; next eligible epoch: {}.",
                epoch(row.next_eligible_at)
            ));
        }
        if explanation.snapshot_status != "available" {
            lines.push(if explanation.snapshot_status == "unavailable" {
                "Saved inputs and candidates unavailable (snapshots are cleared after 30 days); the durable decision above remains."
            } else {
                "Saved snapshot is invalid or unrecognized; inputs and candidates cannot be explained."
            }.into());
            continue;
        }
        let snapshot = explanation.snapshot.as_ref().expect("available snapshot");
        let decision = &snapshot["decision"];
        for (key, label) in [
            ("signals", "Saved inputs"),
            ("pins", "Routing overrides"),
            ("overlays", "Policy overlays"),
            ("pick", "Weighted selection"),
            ("admission", "Admission state"),
        ] {
            details(&mut lines, label, &decision[key], 2);
        }
        if let Some(candidates) = decision["candidates"].as_array() {
            if candidates.is_empty() {
                lines.push("  No candidates recorded.".into());
            }
            for candidate in candidates {
                let why = match field(candidate, "verdict") {
                    "chosen" => basis_reason(&row.basis),
                    "admissible" => "eligible, but not selected by the preference-group and weighted selection",
                    "rejected" => candidate["reason"]
                        .as_str()
                        .or(candidate["rejection"].as_str())
                        .unwrap_or("no rejection reason recorded"),
                    _ => "unrecognized candidate verdict",
                };
                lines.push(format!(
                    "  Candidate {} / {} / {}: {} — {}.",
                    field(candidate, "driver"),
                    field(candidate, "model"),
                    field(candidate, "effort"),
                    field(candidate, "verdict"),
                    why
                ));
                details(&mut lines, "Recorded candidate", candidate, 4);
            }
        } else {
            lines.push("  Candidate details unavailable in this snapshot.".into());
        }
        details(&mut lines, "Legacy decision", &snapshot["legacy"], 2);
    }
    lines.join("\n")
}

pub(crate) fn state_text(report: &RouterStateReport) -> String {
    let mut lines = vec![
        format!(
            "Router state at epoch {} (engine observations; no provider probes)",
            report.generated_at_epoch_s
        ),
        format!("Policy: {}", report.policy_digest),
    ];
    if report.drivers.is_empty() {
        lines.push("No drivers recorded.".into());
    }
    for driver in &report.drivers {
        // The protocol's serializable report is also the JSON output contract.
        details(
            &mut lines,
            &format!("Driver {}", driver.driver),
            &serde_json::to_value(driver).expect("serializable driver report"),
            0,
        );
    }
    lines.push("Single-driver classes (policy fit, regardless of temporary capacity):".into());
    if report.single_driver_classes.is_empty() {
        lines.push("  None.".into());
    }
    for class in &report.single_driver_classes {
        lines.push(format!("  {}: {}", class.work_class, class.driver));
    }
    lines.join("\n")
}
