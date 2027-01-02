use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Diagnostic;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckKind {
    EngineState,
    AscApi,
    BuildkiteApi,
    AppleSigningFiles,
    Composite,
    None,
}

/// Adapter-specific declarative parameters remain lossless JSON-compatible data.
/// Execution adapters validate their own expectation vocabulary before use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckSpec {
    pub kind: CheckKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all_of: Vec<CheckSpec>,
    #[serde(flatten)]
    pub parameters: BTreeMap<String, Value>,
}

impl CheckSpec {
    /// `composite` has two disjoint forms: ordinary `all_of` children, or
    /// `mode: testflight_release` with explicit release parameters and no children.
    /// The latter pins a matching Buildkite/ASC build for subsequent checks.
    pub fn validate_composite(&self) -> Result<(), String> {
        if let Some(mode) = self.parameters.get("mode") {
            if mode.as_str() != Some("testflight_release") {
                return Err("unsupported composite mode".into());
            }
            if !self.all_of.is_empty() {
                return Err("testflight_release must not declare all_of children".into());
            }
            for key in [
                "org",
                "pipeline",
                "branch",
                "enabled_env",
                "bundle_id",
                "marketing_version",
            ] {
                if !self
                    .parameters
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.trim().is_empty())
                {
                    return Err(format!("testflight_release requires a non-empty {key} string"));
                }
            }
            for (key, value) in &self.parameters {
                match key.as_str() {
                    "mode" | "org" | "pipeline" | "branch" | "enabled_env" | "bundle_id" | "marketing_version" => {}
                    "app_id" if value.as_str().is_some_and(|v| !v.trim().is_empty()) => {}
                    "timeout_seconds" if value.as_u64().is_some() => {}
                    _ => return Err(format!("unsupported testflight_release parameter: {key}")),
                }
            }
        } else {
            if self.all_of.is_empty() {
                return Err("composite requires non-empty all_of".into());
            }
            if self.parameters.keys().any(|key| key != "timeout_seconds") {
                return Err("ordinary composite accepts only all_of and timeout_seconds".into());
            }
        }
        Ok(())
    }

    pub(crate) fn parse(text: &str, line: usize) -> Result<Self, Diagnostic> {
        let value: Value =
            serde_yaml::from_str(text).map_err(|e| Diagnostic::new(line, "check-spec", e.to_string()))?;
        reject_executable(&value, line)?;
        let spec: Self =
            serde_json::from_value(value).map_err(|e| Diagnostic::new(line, "check-spec", e.to_string()))?;
        spec.validate(line)?;
        Ok(spec)
    }

    fn validate(&self, line: usize) -> Result<(), Diagnostic> {
        if self.kind == CheckKind::Composite {
            self.validate_composite()
                .map_err(|message| Diagnostic::new(line, "check-spec", message))?;
            for child in &self.all_of {
                child.validate(line)?;
                if child.kind == CheckKind::None {
                    return Err(Diagnostic::new(
                        line,
                        "check-spec",
                        "composite cannot contain kind: none",
                    ));
                }
            }
        } else if !self.all_of.is_empty() {
            return Err(Diagnostic::new(line, "check-spec", "all_of requires kind: composite"));
        }
        Ok(())
    }
}

pub(crate) fn reject_executable(value: &Value, line: usize) -> Result<(), Diagnostic> {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                if matches!(key.as_str(), "kind" | "action")
                    && value.as_str().is_some_and(|s| {
                        matches!(
                            s,
                            "command_probe" | "ssh_probe" | "shell" | "sh" | "bash" | "zsh" | "shell_action"
                        )
                    })
                {
                    return Err(Diagnostic::new(
                        line,
                        "unsupported-executable-v1",
                        "Executable probes and shell actions are not supported in runbook v1",
                    ));
                }
                reject_executable(value, line)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                reject_executable(value, line)?;
            }
        }
        _ => {}
    }
    Ok(())
}
