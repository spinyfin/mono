//! Pure Markdown runbook definitions. Parsing never reads files, runs commands,
//! contacts services, or interprets Markdown ticks as verified completion.
//! Call [`parse`] to inspect legacy documents; [`lint`] enforces v1 authoring.

mod act_spec;
mod check_spec;
mod front_matter;
mod lint;
mod markdown;
mod parser;

pub use act_spec::{ActKind, ActSpec};
pub use check_spec::{CheckKind, CheckSpec};
pub use front_matter::{FrontMatter, Host, HostClass, Order};
pub use lint::lint;
pub use parser::parse;

use std::collections::BTreeMap;

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Diagnostic {
    pub line: usize,
    pub code: &'static str,
    pub message: String,
}

impl Diagnostic {
    pub(crate) fn new(line: usize, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            line,
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActorKind {
    Person { location: Option<String> },
    Agent,
    Either,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Approval {
    #[default]
    Required,
    Auto,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandBlock {
    pub language: String,
    pub text: String,
    pub placeholders: Vec<String>,
}

#[derive(Debug, Clone, Serialize, bon::Builder)]
#[builder(on(String, into))]
pub struct Step {
    pub id: String,
    pub title: String,
    pub line: usize,
    pub actor: ActorKind,
    /// Author preference only; external mutation runners must require approval.
    pub approval: Approval,
    /// Explicit edges, or the union of previous applicable steps for each host.
    pub after: Vec<String>,
    /// Exact per-host edges (implicit sequential edges may differ by host).
    pub after_by_host: BTreeMap<String, Vec<String>>,
    pub hosts: Vec<String>,
    pub prose: String,
    pub commands: Vec<CommandBlock>,
    pub placeholders: Vec<String>,
    pub check: Option<CheckSpec>,
    pub act: Option<ActSpec>,
    pub prose_sha256: String,
    pub check_fingerprint_sha256: Option<String>,
    pub act_fingerprint_sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Runbook {
    pub front_matter: FrontMatter,
    pub steps: Vec<Step>,
    /// Command blocks that belong to no step, in document order.
    pub commands_outside_steps: Vec<CommandBlock>,
    pub is_runbook: bool,
    /// Parseable legacy documents may still fail authoring validation.
    pub diagnostics: Vec<Diagnostic>,
}
