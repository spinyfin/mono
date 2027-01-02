use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Diagnostic, check_spec::reject_executable};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActKind {
    #[serde(rename = "asc.create_internal_beta_group")]
    AscCreateInternalBetaGroup,
    #[serde(rename = "buildkite.upsert_pipeline")]
    BuildkiteUpsertPipeline,
    #[serde(rename = "buildkite.set_env_and_create_build")]
    BuildkiteSetEnvAndCreateBuild,
}

/// Declarative service action only. This is a definition, never authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActSpec {
    #[serde(alias = "action")]
    pub kind: ActKind,
    #[serde(flatten)]
    pub parameters: BTreeMap<String, Value>,
}

impl ActSpec {
    pub(crate) fn parse(text: &str, line: usize) -> Result<Self, Diagnostic> {
        let value: Value = serde_yaml::from_str(text).map_err(|e| Diagnostic::new(line, "act-spec", e.to_string()))?;
        reject_executable(&value, line)?;
        serde_json::from_value(value).map_err(|e| Diagnostic::new(line, "act-spec", e.to_string()))
    }
}
