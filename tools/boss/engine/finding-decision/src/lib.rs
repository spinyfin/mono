//! Plain-language finding decisions. The model can change prose only, never answers.
use std::{collections::HashSet, future::Future, time::Duration};

use anyhow::{Context, Result, anyhow};
use boss_claude_client::{RetryPolicy, send_messages_raw};
use boss_engine_utility_model::{UtilityAttribution, UtilityModel, UtilityTask};
use boss_protocol::{FindingDecisionEntry, OperatorAnswerType, OperatorQuestion, ProposalFieldError};
use serde_json::{Value, json};

const PROMPT: &str = include_str!("prompt.txt");
/// System prompt for the short workspace-less `boss propose finding-decision` agent run.
pub const AGENT_SYSTEM_PROMPT: &str = include_str!("agent_prompt.txt");
const TOOL: &str = "explain_finding_decision";
const ATTEMPTS: usize = 3;
const INLINE_INPUT_MAX_BYTES: usize = 32_768;

fn render_entry(entry: &FindingDecisionEntry, details: &str) -> String {
    format!(
        "What this question is asking:\n{}\n\nWhat the finding wants:\n{}\n\nWhat the scope increase would be:\n{}\n\nWhat happens if you drop it:\n{}\n\nRecommendation:\n{}\n{}\n\nDetails:\n{}",
        entry.asking.trim(),
        entry.wants.trim(),
        entry.increase.trim(),
        entry.drop.trim(),
        entry.choice,
        entry.reason.trim(),
        details
    )
}

fn finding_ids(original: &OperatorQuestion, context: &Value) -> HashSet<String> {
    let mut ids = HashSet::new();
    if let OperatorAnswerType::PerItemChoice { items, .. } = &original.answer_type {
        for item in items {
            if item.id != "confirmation" {
                ids.insert(item.id.clone());
            }
        }
    }
    if let Some(rows) = context.get("dispositions").and_then(|value| value.as_array()) {
        for row in rows {
            if let Some(id) = row
                .get("finding_id")
                .and_then(|value| value.as_str())
                .filter(|id| !id.is_empty())
            {
                ids.insert(id.to_owned());
            }
        }
    }
    if let Some(text) = context.get("findings_and_rationale").and_then(|value| value.as_str()) {
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("**Finding id:**") {
                let id = rest.trim().trim_matches('`').trim();
                if !id.is_empty() {
                    ids.insert(id.to_owned());
                }
            }
        }
    }
    ids
}

fn has_internal_vocabulary(text: &str, finding_ids: &HashSet<String>) -> bool {
    let lower = text.to_ascii_lowercase();
    const PHRASES: &[&str] = &[
        "finding id",
        "rejected_premise",
        "scope_disposition",
        "scope disposition",
        "review leaf",
        "leaf finding",
    ];
    if PHRASES.iter().any(|phrase| lower.contains(phrase)) {
        return true;
    }
    if lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word == "disposition")
    {
        return true;
    }
    let tokens: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect();
    finding_ids
        .iter()
        .any(|id| tokens.iter().any(|token| token.eq_ignore_ascii_case(id)))
}

/// Validate `entries` against `original` and `context`, returning every
/// offending field as a [`ProposalFieldError`] so a short agent run can fix all
/// domain issues in a single retry without changing the offered options.
pub fn validate_and_apply(
    original: &OperatorQuestion,
    entries: &[FindingDecisionEntry],
    context: &Value,
) -> std::result::Result<OperatorQuestion, Vec<ProposalFieldError>> {
    let (ids, choices) = match &original.answer_type {
        OperatorAnswerType::PerItemChoice { items, choices, .. } => {
            (items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), choices)
        }
        OperatorAnswerType::MultipleChoice { choices, .. } => (vec!["confirmation"], choices),
        _ => {
            return Err(vec![ProposalFieldError::new(
                "question_id",
                "target question is not a finding decision",
            )]);
        }
    };
    let ids_in_context = finding_ids(original, context);
    let mut errors = Vec::new();
    if entries.len() != ids.len() {
        errors.push(ProposalFieldError::new(
            "decisions",
            format!(
                "return every decision exactly once in order {:?}; got {} entry(ies)",
                ids,
                entries.len()
            ),
        ));
    }
    for (index, entry) in entries.iter().enumerate() {
        if let Some(&expected_id) = ids.get(index)
            && entry.id != expected_id
        {
            errors.push(ProposalFieldError::new(
                format!("decisions[{index}].id"),
                format!(
                    "decision ids or order changed: expected `{expected_id}`, got `{}`",
                    entry.id
                ),
            ));
        }
        if !choices.contains(&entry.choice) {
            errors.push(ProposalFieldError::new(
                format!("decisions[{index}].choice"),
                format!(
                    "recommend exactly one offered option verbatim from {:?}; got `{}`",
                    choices, entry.choice
                ),
            ));
        }
        for (name, text) in [
            ("title", &entry.title),
            ("asking", &entry.asking),
            ("wants", &entry.wants),
            ("increase", &entry.increase),
            ("drop", &entry.drop),
            ("reason", &entry.reason),
        ] {
            let path = format!("decisions[{index}].{name}");
            if text.trim().is_empty() {
                errors.push(ProposalFieldError::new(&path, format!("{name} must be non-empty")));
            }
            if has_internal_vocabulary(text, &ids_in_context) {
                errors.push(ProposalFieldError::new(
                    &path,
                    format!("internal review vocabulary or supplied finding id in {name}"),
                ));
            }
            if text.lines().any(|line| {
                [
                    "What this question is asking:",
                    "What the finding wants:",
                    "What the scope increase would be:",
                    "What happens if you drop it:",
                    "Details:",
                    "Recommendation:",
                ]
                .contains(&line.trim())
            }) {
                errors.push(ProposalFieldError::new(
                    &path,
                    format!("unexpected section heading in {name}; supply only the section body"),
                ));
            }
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    let mut question = original.clone();
    if let OperatorAnswerType::PerItemChoice { items, .. } = &mut question.answer_type {
        for (item, entry) in items.iter_mut().zip(entries) {
            let details = format!(
                "{}\n{}\n{}",
                item.label,
                item.file.as_deref().unwrap_or(""),
                item.detail.as_deref().unwrap_or("")
            );
            item.label = entry.title.clone();
            item.file = None;
            item.detail = Some(render_entry(entry, &details));
            // The rewritten detail carries the single recommendation; keep the
            // item's own recommendation fields in step with it.
            item.recommended_choice = Some(entry.choice.clone());
            item.recommendation = Some(entry.reason.trim().to_owned());
        }
    } else {
        let entry = &entries[0];
        question.text = entry.title.clone();
        question.explanation = render_entry(entry, &original.explanation);
    }
    Ok(question)
}

/// Build the structured JSON input bundle written to `input.json` for one
/// finding-decision short agent run.
pub fn agent_input(question_id: &str, original: &OperatorQuestion, context: &Value) -> Value {
    let required_ids: Vec<&str> = match &original.answer_type {
        OperatorAnswerType::PerItemChoice { items, .. } => items.iter().map(|i| i.id.as_str()).collect(),
        OperatorAnswerType::MultipleChoice { .. } => vec!["confirmation"],
        _ => Vec::new(),
    };
    json!({
        "question_id": question_id,
        "required_decision_ids": required_ids,
        "original_question": original,
        "context": context,
    })
}

/// Compose the user turn for the short finding-decision agent run.
///
/// Small inputs are included directly so the agent can write
/// `scratch/decisions.json` with `Write` and call `"$BOSS_BIN" propose finding-decision`
/// without paying an extra `Read` round-trip; oversize inputs refer to
/// `input.json` in the run directory.
pub fn compose_agent_user_prompt(question_id: &str, input: &Value) -> String {
    let encoded = serde_json::to_string(input).unwrap_or_default();
    if encoded.len() <= INLINE_INPUT_MAX_BYTES {
        format!(
            "1. Use the `Write` tool to write `scratch/decisions.json` for finding-decision batch `{question_id}`.\n\
             2. Use the `Bash` tool to submit it with this exact single command (no `&&` or redirects):\n\
             `\"$BOSS_BIN\" propose finding-decision --question-id {question_id} --file scratch/decisions.json`\n\n\
             Input data (also saved at `input.json`):\n{encoded}"
        )
    } else {
        format!(
            "1. Use `Read` to read `input.json` in the current directory.\n\
             2. Use `Write` to write `scratch/decisions.json` for finding-decision batch `{question_id}`.\n\
             3. Use `Bash` to submit it with this exact single command (no `&&` or redirects):\n\
             `\"$BOSS_BIN\" propose finding-decision --question-id {question_id} --file scratch/decisions.json`"
        )
    }
}

fn apply(original: &OperatorQuestion, output: Value, context: &Value) -> Result<OperatorQuestion> {
    let entries: Vec<FindingDecisionEntry> = serde_json::from_value(output["decisions"].clone())?;
    validate_and_apply(original, &entries, context).map_err(|errors| {
        let summary = errors
            .into_iter()
            .map(|err| format!("{}: {}", err.field, err.message))
            .collect::<Vec<_>>()
            .join("; ");
        anyhow!("{summary}")
    })
}

fn schema() -> Value {
    let fields = ["id", "title", "asking", "wants", "increase", "drop", "choice", "reason"];
    let properties: serde_json::Map<String, Value> = fields
        .iter()
        .map(|key| ((*key).to_owned(), json!({"type":"string", "minLength":1})))
        .collect();
    json!({"type":"object", "additionalProperties":false, "required":["decisions"], "properties":{
        "decisions":{"type":"array", "items":{"type":"object", "additionalProperties":false,
        "required":fields, "properties":properties}}
    }})
}

async fn validated<F, Fut>(original: &OperatorQuestion, context: &Value, mut call: F) -> Result<OperatorQuestion>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let mut feedback = String::new();
    for attempt in 1..=ATTEMPTS {
        match call(feedback.clone())
            .await
            .and_then(|value| apply(original, value, context))
        {
            Ok(question) => return Ok(question),
            Err(err) => {
                feedback = format!(
                    "Previous attempt was invalid: {err}. Return all five non-empty parts and exactly one offered recommendation for each decision."
                );
                tracing::warn!(attempt, %err, "finding decision explanation attempt failed");
            }
        }
    }
    anyhow::bail!("{feedback}")
}

/// Legacy forced-tool-call fallback retained behind the runtime kill switch.
/// Errors mean the caller must restore the durable original and log fallback.
pub async fn explain(
    utility: &dyn UtilityModel,
    original: &OperatorQuestion,
    context: &Value,
) -> Result<OperatorQuestion> {
    explain_for_owner(utility, original, context, None).await
}

/// [`explain`] with explicit owning-task attribution for the utility-call ledger.
pub async fn explain_for_owner(
    utility: &dyn UtilityModel,
    original: &OperatorQuestion,
    context: &Value,
    owner_task_id: Option<&str>,
) -> Result<OperatorQuestion> {
    let call = utility.resolve(UtilityTask::FindingDecision)?;
    let mut attribution = match owner_task_id.filter(|id| !id.is_empty()) {
        Some(task_id) => UtilityAttribution::for_task(task_id),
        None => UtilityAttribution::unattributed(),
    };
    if let Some(pr_url) = context.get("pr_url").and_then(Value::as_str).filter(|u| !u.is_empty()) {
        attribution.pr_url = Some(pr_url.to_owned());
    }
    let config = call
        .config(Duration::from_secs(45), attribution)
        .with_retry(RetryPolicy::new(2, Duration::from_millis(250), Duration::from_secs(1)));
    validated(original, context, |feedback| {
        let body = json!({
            "model":call.model, "max_tokens":8192, "system":PROMPT,
            "messages":[{"role":"user","content":json!({"context":context,"original_question":original,"validation_feedback":feedback}).to_string()}],
            "tools":[{"name":TOOL,"description":"Explain the decision and recommend an offered option","input_schema":schema()}],
            "tool_choice":{"type":"tool","name":TOOL}
        });
        let config = &config;
        let key = &call.api_key;
        async move {
            let response = send_messages_raw(key, &body, config).await?;
            response.tool_use_input(TOOL).cloned().context("missing decision tool output")
        }
    })
    .await
}

#[cfg(test)]
mod tests;
