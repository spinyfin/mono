//! Kiro's provider context meter, not credit-derived billing tokens.
//!
//! Native contextUsage records report percentages after model responses.
//! Scale these by the qualified model window; ignore local post-compaction
//! estimates. The raw request log's inputSize is characters, not tokens.

use serde_json::Value;

use super::context_shape::{CallContext, ContextFigures, DistinctEvents, OrderedCalls, reduce};

#[derive(Debug, Clone, Default)]
pub(super) struct KiroContext {
    calls: OrderedCalls,
    compactions: DistinctEvents,
    observed: bool,
    window: Option<i64>,
    model_changed: bool,
}

impl KiroContext {
    pub(super) fn observe_session(&mut self, session: &Value) {
        let model = session.get("modelId").or_else(|| session.pointer("/metadata/modelId"));
        self.window = model.and_then(Value::as_str).and_then(qualified_window);
    }

    pub(super) fn observe(&mut self, raw: &Value) {
        // Only native Kiro envelopes. Other drivers also use a payload object.
        if raw.get("type").is_some() {
            return;
        }
        let Some(payload) = raw.get("payload") else { return };
        if payload.get("subExecutionId").is_some_and(|v| !v.is_null()) {
            return;
        }
        let identity = raw.get("id").and_then(Value::as_str);
        match payload.get("type").and_then(Value::as_str) {
            Some("turn_start" | "usage_summary") => self.observed = true,
            Some("model_route") => self.model_changed = true,
            Some("tombstone") if payload["kind"] == "summarization" => {
                self.observed = true;
                self.compactions.observe(identity);
            }
            Some("session_metadata") if payload["key"] == "contextUsage" => {
                if payload["value"]["estimated"] == true {
                    return;
                }
                self.observed = true;
                let percentage = payload["value"]["usagePercentage"]
                    .as_f64()
                    .filter(|n| n.is_finite() && (0.0..=100.0).contains(n));
                // Keep percentage millionths until the sidecar supplies the
                // model, which can arrive after the transcript on a poll.
                let call = CallContext {
                    context_tokens: percentage.map(|n| (n * 1_000_000.0).round() as i64),
                    cache_write_tokens: None,
                };
                let fallback = format!("anonymous:{}", self.calls.calls.len());
                self.calls.observe(identity.unwrap_or(&fallback), call);
            }
            _ => {}
        }
    }

    pub(super) fn figures(&self) -> Option<ContextFigures> {
        if !self.observed {
            return None;
        }
        let mut figures = reduce(&self.calls.calls, Some(self.compactions.count()));
        let convert = |value: Option<i64>| {
            let window = self.window.filter(|_| !self.model_changed)?;
            value.map(|n| n.saturating_mul(window) / 100_000_000)
        };
        figures.first_call_context_tokens = convert(figures.first_call_context_tokens);
        figures.peak_context_tokens = convert(figures.peak_context_tokens);
        Some(figures)
    }
}

fn qualified_window(model: &str) -> Option<i64> {
    // Authenticated CLI 3.10.2 --list-models, 2026-12-15. Do not extrapolate
    // to future models or auto routing. All three qualified models are 1M.
    match model {
        boss_engine_driver::kiro::KIRO_ERGO_MODEL
        | boss_engine_driver::kiro::KIRO_SONNET_MODEL
        | boss_engine_driver::kiro::KIRO_OPUS_MODEL => Some(1_000_000),
        _ => None,
    }
}
