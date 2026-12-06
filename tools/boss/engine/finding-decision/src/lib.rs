//! Plain-language finding decisions. The model can change prose only, never answers.
use std::{future::Future, time::Duration};

use anyhow::{Context, Result, ensure};
use boss_claude_client::{CallConfig, RetryPolicy, send_messages_raw};
use boss_engine_utility_model::{UtilityModel, UtilityTask};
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

fn apply(original: &OperatorQuestion, output: Value) -> Result<OperatorQuestion> {
    let entries: Vec<Explanation> = serde_json::from_value(output["decisions"].clone())?;
    let (ids, choices) = match &original.answer_type {
        OperatorAnswerType::PerItemChoice { items, choices, .. } => {
            (items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), choices)
        }
        OperatorAnswerType::MultipleChoice { choices, .. } => (vec!["confirmation"], choices),
        _ => anyhow::bail!("not a finding decision"),
    };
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
            let lower = text.to_ascii_lowercase();
            ensure!(
                !["disposition", "finding id", "rejected_premise", "scope_disposition"]
                    .iter()
                    .any(|term| lower.contains(term))
                    && !text.split(|c: char| !c.is_alphanumeric()).any(|word| {
                        word.eq_ignore_ascii_case("leaf")
                            || word
                                .strip_prefix('C')
                                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
                    }),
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

async fn validated<F, Fut>(original: &OperatorQuestion, mut call: F) -> Result<OperatorQuestion>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Value>>,
{
    let mut feedback = String::new();
    for attempt in 1..=ATTEMPTS {
        match call(feedback.clone()).await.and_then(|value| apply(original, value)) {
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
    let config = CallConfig::new(Duration::from_secs(45))
        .with_endpoint(call.endpoint.clone())
        .with_retry(RetryPolicy::new(2, Duration::from_millis(250), Duration::from_secs(1)));
    validated(original, |feedback| {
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
