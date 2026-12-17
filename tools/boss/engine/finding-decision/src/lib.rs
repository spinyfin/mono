//! Plain-language finding decisions. The model can change prose only, never answers.
use std::{collections::HashSet, future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use boss_claude_client::{RetryPolicy, send_messages_raw};
use boss_engine_utility_model::{UtilityAttribution, UtilityModel, UtilityTask};
use boss_protocol::{OperatorAnswerType, OperatorQuestion};
use serde::Deserialize;
use serde_json::{Value, json};

const PROMPT: &str = include_str!("prompt.txt");
const TOOL: &str = "explain_finding_decision";
const ATTEMPTS: usize = 3;

#[derive(Deserialize)]
struct Explanation {
    id: String,
    title: String,
    #[serde(flatten)]
    sections: ExplanationSections,
    choice: String,
    reason: String,
}

#[derive(Deserialize)]
struct ExplanationSections {
    asking: String,
    wants: String,
    increase: String,
    drop: String,
}

impl Explanation {
    fn render(&self, details: &str) -> String {
        format!(
            "What this question is asking:\n{}\n\nWhat the finding wants:\n{}\n\nWhat the scope increase would be:\n{}\n\nWhat happens if you drop it:\n{}\n\nRecommendation:\n{}\n{}\n\nDetails:\n{}",
            self.sections.asking.trim(),
            self.sections.wants.trim(),
            self.sections.increase.trim(),
            self.sections.drop.trim(),
            self.choice,
            self.reason.trim(),
            details
        )
    }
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

fn apply(original: &OperatorQuestion, output: Value, context: &Value) -> Result<OperatorQuestion> {
    let entries: Vec<Explanation> = serde_json::from_value(output["decisions"].clone())?;
    let (ids, choices) = match &original.answer_type {
        OperatorAnswerType::PerItemChoice { items, choices, .. } => {
            (items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), choices)
        }
        OperatorAnswerType::MultipleChoice { choices, .. } => (vec!["confirmation"], choices),
        _ => anyhow::bail!("not a finding decision"),
    };
    let ids_in_context = finding_ids(original, context);
    ensure!(entries.len() == ids.len(), "return every decision exactly once");
    for (entry, id) in entries.iter().zip(ids) {
        ensure!(entry.id == id, "decision ids or order changed");
        ensure!(choices.contains(&entry.choice), "recommend exactly one offered option");
        for (name, text) in [
            ("title", &entry.title),
            ("asking", &entry.sections.asking),
            ("wants", &entry.sections.wants),
            ("increase", &entry.sections.increase),
            ("drop", &entry.sections.drop),
            ("reason", &entry.reason),
        ] {
            ensure!(!text.trim().is_empty(), "{name} must be non-empty");
            ensure!(
                !has_internal_vocabulary(text, &ids_in_context),
                "internal review vocabulary in {name}"
            );
            ensure!(
                !text.lines().any(|line| [
                    "What this question is asking:",
                    "What the finding wants:",
                    "What the scope increase would be:",
                    "What happens if you drop it:",
                    "Details:",
                    "Recommendation:"
                ]
                .contains(&line.trim())),
                "unexpected section in {name}"
            );
        }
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
            item.detail = Some(entry.render(&details));
            // The rewritten detail carries the single recommendation; keep the
            // item's own recommendation fields in step with it.
            item.recommended_choice = Some(entry.choice.clone());
            item.recommendation = Some(entry.reason.trim().to_owned());
        }
    } else {
        let entry = &entries[0];
        question.text = entry.title.clone();
        question.explanation = entry.render(&original.explanation);
    }
    Ok(question)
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

/// Errors mean the caller must restore the durable original and log fallback.
pub async fn explain(
    utility: &dyn UtilityModel,
    original: &OperatorQuestion,
    context: &Value,
) -> Result<OperatorQuestion> {
    let call = utility.resolve(UtilityTask::FindingDecision)?;
    let attribution = context
        .get("pr_url")
        .and_then(Value::as_str)
        .map_or_else(UtilityAttribution::unattributed, UtilityAttribution::for_pr);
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
    }).await
}

#[cfg(test)]
mod tests;
