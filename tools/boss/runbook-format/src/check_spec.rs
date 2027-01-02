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
            if self.all_of.is_empty() {
                return Err(Diagnostic::new(
                    line,
                    "check-spec",
                    "composite requires non-empty all_of",
                ));
            }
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
