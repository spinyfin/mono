//! Pure policy preflight. No transport, database, clock, or merge side effects.
//! A passing result still requires category content analysis, semantic judgment,
//! and all engine admission gates (exact-head review/CI, ownership, writers,
//! veto, freshness and backend head binding). Mode never grants authority here.

mod schema;
pub use schema::*;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("policy is absent")]
    Missing,
    #[error("invalid policy JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported policy schema version: {0}")]
    UnsupportedVersion(u32),
    #[error("invalid policy: {0}")]
    Invalid(&'static str),
    #[error("invalid policy glob {pattern:?}: {source}")]
    Glob { pattern: String, source: globset::Error },
}

/// Immutable validated document plus matchers; the digest hashes exact input
/// bytes, so even a change without a friendly version bump has a new identity.
pub struct Policy {
    document: PolicyDocument,
    bytes: Vec<u8>,
    digest: String,
    allow: Vec<(Category, GlobSet)>,
    deny: GlobSet,
}

impl Policy {
    pub fn parse(bytes: Option<&[u8]>) -> Result<Self, PolicyError> {
        let bytes = bytes.ok_or(PolicyError::Missing)?;
        let document: PolicyDocument = serde_json::from_slice(bytes)?;
        validate(&document)?;
        let allow = document
            .categories
            .iter()
            .map(|rule| Ok((rule.kind, compile(&rule.paths)?)))
            .collect::<Result<_, PolicyError>>()?;
        let deny = compile(&document.deny_paths)?;
        Ok(Self {
            document,
            bytes: bytes.to_vec(),
            digest: format!("sha256:{:x}", Sha256::digest(bytes)),
            allow,
            deny,
        })
    }

    pub fn document(&self) -> &PolicyDocument {
        &self.document
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }

    pub fn evaluate(&self, input: &Input) -> Evaluation {
        let mut result = self.evaluate_inventory(&input.inventory);
        if matches!(input.root_kind, RootKind::Other | RootKind::Unknown)
            || !self.document.allowed_root_kinds.contains(&input.root_kind)
        {
            result.reasons.push(Reason::RootKind);
        }
        if matches!(input.effort, Effort::Other | Effort::Unknown)
            || !self.document.allowed_efforts.contains(&input.effort)
        {
            result.reasons.push(Reason::Effort);
        }
        match &input.repairs {
            None => result.reasons.push(Reason::UnknownRepairHistory),
            Some(repairs) if repairs.iter().any(|r| self.document.excluded_repairs.contains(r)) => {
                result.reasons.push(Reason::RepairHistory);
            }
            Some(_) => {}
        }
        finish(result)
    }

    /// Inventory-only prefilter, also usable for historical calibration. It
    /// deliberately makes no claims about root effort, repairs or readiness.
    pub fn evaluate_inventory(&self, input: &Inventory) -> Evaluation {
        let mut reasons = Vec::new();
        let mut categories = BTreeSet::new();
        let mut paths = BTreeSet::new();
        if !input.complete || input.reported_files != input.files.len() as u64 {
            reasons.push(Reason::IncompleteInventory);
        }
        if input.files.is_empty()
            || input.reported_files > self.document.max_files
            || input.files.len() as u64 > self.document.max_files
        {
            reasons.push(Reason::FileCount);
        }
        let lines = input
            .files
            .iter()
            .try_fold(0_u64, |sum, f| sum.checked_add(f.additions)?.checked_add(f.deletions));
        if lines.is_none_or(|n| n > self.document.max_changed_lines) {
            reasons.push(Reason::ChangedLines);
        }
        for file in &input.files {
            if !paths.insert(&file.path) {
                reasons.push(Reason::DuplicatePath(file.path.clone()));
            }
            if !matches!(file.change, Change::Added | Change::Modified) || file.previous_path.is_some() {
                reasons.push(Reason::UnsupportedChange(file.path.clone()));
            }
            if file.kind != FileKind::RegularText {
                reasons.push(Reason::UnsupportedFileKind(file.path.clone()));
            }
            if !file.patch_complete {
                reasons.push(Reason::IncompletePatch(file.path.clone()));
            }
            // Renames count once for size, but neither old nor new path escapes
            // classification, even though renames are excluded by this version.
            for path in std::iter::once(&file.path).chain(file.previous_path.iter()) {
                if !valid_path(path) {
                    reasons.push(Reason::InvalidPath(path.clone()));
                } else if self.deny.is_match(path) {
                    reasons.push(Reason::DeniedPath(path.clone()));
                } else {
                    let matches: Vec<_> = self.allow.iter().filter(|(_, set)| set.is_match(path)).collect();
                    match matches.as_slice() {
                        [] => reasons.push(Reason::UnlistedPath(path.clone())),
                        [(kind, _)] => {
                            categories.insert(*kind);
                        }
                        _ => reasons.push(Reason::AmbiguousCategory(path.clone())),
                    }
                }
            }
        }
        finish(Evaluation {
            verdict: Verdict::ManualRequired,
            mode: self.document.mode,
            policy_digest: self.digest.clone(),
            categories: categories.into_iter().collect(),
            reasons,
        })
    }
}

fn finish(mut result: Evaluation) -> Evaluation {
    result.reasons.sort();
    result.reasons.dedup();
    result.verdict = if result.reasons.is_empty() {
        Verdict::EligibleForFurtherReview
    } else {
        Verdict::ManualRequired
    };
    result
}

fn valid_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && !path.chars().any(char::is_control)
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn compile(patterns: &[String]) -> Result<GlobSet, PolicyError> {
    let mut set = GlobSetBuilder::new();
    for pattern in patterns {
        if !valid_path(pattern) {
            return Err(PolicyError::Invalid("globs must be repository-relative slash paths"));
        }
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .map_err(|source| PolicyError::Glob {
                pattern: pattern.clone(),
                source,
            })?;
        set.add(glob);
    }
    set.build().map_err(|source| PolicyError::Glob {
        pattern: "combined patterns".into(),
        source,
    })
}

fn validate(doc: &PolicyDocument) -> Result<(), PolicyError> {
    if doc.schema_version != 1 {
        return Err(PolicyError::UnsupportedVersion(doc.schema_version));
    }
    if doc.criteria_version.trim().is_empty()
        || doc.semantic_rubric.trim().is_empty()
        || doc.max_files == 0
        || doc.max_changed_lines == 0
        || doc.categories.is_empty()
        || doc.deny_paths.is_empty()
        || doc.allowed_root_kinds.is_empty()
        || doc.allowed_efforts.is_empty()
    {
        return Err(PolicyError::Invalid(
            "versions, rubric, ceilings and allow/deny rules must be nonempty",
        ));
    }
    if doc
        .allowed_root_kinds
        .iter()
        .any(|k| matches!(k, RootKind::Other | RootKind::Unknown))
        || doc
            .allowed_efforts
            .iter()
            .any(|e| matches!(e, Effort::Other | Effort::Unknown))
    {
        return Err(PolicyError::Invalid("unknown/other work cannot be allowed"));
    }
    let mut categories = BTreeSet::new();
    let mut patterns = BTreeSet::new();
    for rule in &doc.categories {
        if !categories.insert(rule.kind)
            || rule.paths.is_empty()
            || rule.rubric.trim().is_empty()
            || rule.paths.iter().any(|p| !patterns.insert(p))
        {
            return Err(PolicyError::Invalid(
                "duplicate category/path or empty category definition",
            ));
        }
    }
    // Distinct globs can overlap. Evaluation rejects any ambiguous match instead
    // of relying on category ordering or pretending glob intersection is trivial.
    Ok(())
}

#[cfg(test)]
mod tests;
