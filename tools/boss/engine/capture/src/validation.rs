use crate::{invalid, refusal};
use boss_protocol::{CaptureRefusal, CaptureRefusalCode, CaptureSourceKind};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) const MAX_WATCH_MS: u64 = 30_000;
pub(crate) const FALLBACK_FRESH_MS: u64 = 5 * 60_000;

pub(crate) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedTimeouts {
    pub wait_ms: u64,
    pub preparation_ms: u64,
    pub build_ms: u64,
    pub capture_ms: u64,
    pub cleanup_ms: u64,
}

impl ResolvedTimeouts {
    pub fn resolve(wait_ms: u64, build_ms: Option<u64>, capture_ms: Option<u64>) -> Result<Self, CaptureRefusal> {
        let value = Self {
            wait_ms,
            preparation_ms: 30 * 60_000,
            build_ms: build_ms.unwrap_or(2 * 60 * 60_000),
            capture_ms: capture_ms.unwrap_or(10 * 60_000),
            cleanup_ms: 60_000,
        };
        if wait_ms == 0
            || wait_ms > 30 * 60_000
            || value.build_ms == 0
            || value.build_ms > 2 * 60 * 60_000
            || value.capture_ms == 0
            || value.capture_ms > 10 * 60_000
        {
            return Err(invalid("capture timeouts must be positive and within service limits"));
        }
        Ok(value)
    }

    pub fn deadlines(&self, now: u64) -> capture_protocol::v1::Deadlines {
        capture_protocol::v1::Deadlines {
            absolute_unix_ms: now
                + self.wait_ms
                + self.preparation_ms
                + self.build_ms
                + self.capture_ms
                + self.cleanup_ms,
            preparation_ms: self.preparation_ms,
            build_ms: self.build_ms,
            capture_ms: self.capture_ms,
            cleanup_ms: self.cleanup_ms,
        }
    }
}

/// Exactly the execution-affecting inputs, shared by replay and local fallback.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct RequestIdentity {
    pub repository: String,
    pub commit_sha: String,
    pub source: CaptureSourceKind,
    pub tree_digest: Option<String>,
    pub plan_json: Vec<u8>,
    pub required_render_profile: String,
    pub timeouts: ResolvedTimeouts,
    pub output_dir: PathBuf,
}

pub fn canonical_slug(value: &str) -> Option<String> {
    boss_github::pr_url::parse_product_slug(value).or_else(|| {
        let value = value.trim().trim_end_matches(".git");
        let (owner, repo) = value.split_once('/')?;
        let valid = |s: &str| {
            !s.is_empty()
                && s != "."
                && s != ".."
                && !s.starts_with('-')
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        };
        (valid(owner) && valid(repo)).then(|| value.to_ascii_lowercase())
    })
}

pub(crate) fn uuid(id: &str) -> Result<String, CaptureRefusal> {
    capture_client::request_uuid(id).map_err(|_| invalid("request_id must be a UUID"))
}

pub(crate) fn effective_plan(json: &str, selected: &[String]) -> Result<Vec<u8>, CaptureRefusal> {
    let mut plan = capture_protocol::plan::CapturePlan::decode(json.as_bytes()).map_err(|e| {
        tracing::debug!(error = %e, "invalid capture plan");
        invalid("invalid capture plan")
    })?;
    if !selected.is_empty() {
        let names: BTreeSet<_> = selected.iter().collect();
        if names.len() != selected.len()
            || names
                .iter()
                .any(|name| !plan.states.iter().any(|state| &state.name == *name))
        {
            return Err(invalid("selected capture states must exist and be unique"));
        }
        let mut previous_selected = false;
        plan.states = plan
            .states
            .into_iter()
            .filter_map(|mut state| {
                let keep = names.contains(&state.name);
                // A skipped predecessor did not launch an app. Start this state's
                // declared command rather than silently capturing an extra state.
                state.reuse_previous_app &= previous_selected;
                previous_selected = keep;
                keep.then_some(state)
            })
            .collect();
    }
    plan.validate().map_err(|_| invalid("invalid effective capture plan"))?;
    serde_json::to_vec(&plan).map_err(crate::internal)
}

pub(crate) fn confine_output_dir(workspace: &Path, output: &str) -> Result<PathBuf, CaptureRefusal> {
    let confinement = || {
        refusal(
            CaptureRefusalCode::Confinement,
            "output_dir must stay inside the workspace",
        )
    };
    if output.is_empty()
        || Path::new(output)
            .components()
            .any(|c| !matches!(c, Component::Normal(_) | Component::RootDir | Component::Prefix(_)))
    {
        return Err(confinement());
    }
    let workspace = workspace.canonicalize().map_err(|e| {
        tracing::warn!(error = %e, "capture workspace unreadable");
        confinement()
    })?;
    let candidate = workspace.join(output);
    let mut existing = candidate.as_path();
    let mut missing = Vec::new();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // NotFound may mean a dangling symlink in an ancestor, so walk
                // one component at a time until that symlink is inspected.
                let name = existing.file_name().ok_or_else(confinement)?;
                missing.push(name.to_owned());
                existing = existing.parent().ok_or_else(confinement)?;
            }
            Err(e) => {
                tracing::warn!(error = %e, "capture output metadata failed");
                return Err(confinement());
            }
        }
    }
    let mut resolved = existing.canonicalize().map_err(|e| {
        tracing::debug!(error = %e, "capture output cannot be resolved");
        confinement()
    })?;
    if !resolved.starts_with(&workspace) {
        return Err(confinement());
    }
    for name in missing.into_iter().rev() {
        resolved.push(name);
    }
    Ok(resolved)
}
