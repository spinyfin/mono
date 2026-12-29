//! The list of history sources on disk, each stamped with a fingerprint.
//!
//! Listing only reads directory entries and file metadata, never file
//! contents, so it stays cheap however large the history is. The importer
//! compares each [`SourceMarker`] with the one it stored after the last
//! complete import and skips the sources that still match.
//!
//! A fingerprint is taken before the source is read. Anything appended after
//! that moment changes the file again, so the next pass imports it.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use boss_engine_live_status_redact::CREDENTIAL_RULES_VERSION;

use crate::conversation::CONVERSATION_REDACTION_RULES_VERSION;
use crate::history_import::HistoryImportError;
use crate::retention::{Generation, GenerationStore};
use crate::snapshot::SNAPSHOT_SCHEMA_VERSION;

/// Bump when the parsers or the persisted shape change, so that sources which
/// have not changed on disk are imported again.
pub const HISTORY_IMPORT_VERSION: u32 = 1;

/// Identity of one source and the state it was in when it was listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMarker {
    pub key: String,
    pub fingerprint: String,
}

/// One `claude` or `codex` transcript file.
#[derive(Debug, Clone)]
pub struct TranscriptSource {
    pub path: PathBuf,
    /// The working directory a Codex rollout must belong to.
    pub filter_cwd: Option<PathBuf>,
    /// `None` when the file cannot be inspected: it is always imported.
    pub marker: Option<SourceMarker>,
}

/// One chat generation directory.
#[derive(Debug, Clone)]
pub struct GenerationSource {
    pub generation: Generation,
    /// `None` when the generation has no journal, or one cannot be inspected.
    pub marker: Option<SourceMarker>,
    /// Rollouts in the generation's own `codex-home`, imported only when the
    /// generation itself yields no session.
    pub rollouts: Vec<TranscriptSource>,
}

/// Every history source present at one moment.
#[derive(Debug, Default)]
pub struct HistoryInventory {
    /// Oldest first.
    pub generations: Vec<GenerationSource>,
    pub claude: Vec<TranscriptSource>,
    pub codex: Vec<TranscriptSource>,
    /// Locations that could not be listed.
    pub errors: Vec<(PathBuf, HistoryImportError)>,
}

impl HistoryInventory {
    /// List the sources under the given roots. `context` names whatever else
    /// changes what an import writes; changing it imports everything again.
    pub fn capture(
        generation_store_root: Option<&Path>,
        claude_dir: Option<&Path>,
        codex_homes: &[(PathBuf, Option<PathBuf>)],
        context: &str,
    ) -> Self {
        let context = format!(
            "v{HISTORY_IMPORT_VERSION}.{SNAPSHOT_SCHEMA_VERSION}.r{CONVERSATION_REDACTION_RULES_VERSION}.c{CREDENTIAL_RULES_VERSION};{context}"
        );
        let mut inventory = Self::default();
        if let Some(root) = generation_store_root {
            inventory.capture_generations(root, &context);
        }
        if let Some(dir) = claude_dir {
            match list_claude_transcripts(dir) {
                Ok(paths) => inventory
                    .claude
                    .extend(paths.into_iter().map(|path| transcript("claude", path, None, &context))),
                Err(err) => inventory.errors.push((dir.to_path_buf(), err.into())),
            }
        }
        for (home, filter_cwd) in codex_homes {
            match list_codex_rollouts(home) {
                Ok(paths) => inventory.codex.extend(
                    paths
                        .into_iter()
                        .map(|path| transcript("codex", path, filter_cwd.as_deref(), &context)),
                ),
                Err(err) => inventory.errors.push((home.clone(), err.into())),
            }
        }
        inventory
    }

    fn capture_generations(&mut self, root: &Path, context: &str) {
        let generations = match GenerationStore::new(root).list_generations() {
            Ok(generations) => generations,
            Err(err) => {
                self.errors.push((root.to_path_buf(), err.into()));
                return;
            }
        };
        for generation in generations {
            let marker = journal_fingerprint(&generation).map(|journals| SourceMarker {
                key: format!("gen:{}", generation.id()),
                fingerprint: format!("{context};{journals}"),
            });
            let codex_home = generation.dir().join("codex-home");
            let rollouts = match list_codex_rollouts(&codex_home) {
                Ok(paths) => paths
                    .into_iter()
                    .map(|path| transcript("codex", path, None, context))
                    .collect(),
                Err(err) => {
                    self.errors.push((codex_home, err.into()));
                    Vec::new()
                }
            };
            self.generations.push(GenerationSource {
                generation,
                marker,
                rollouts,
            });
        }
    }
}

fn transcript(kind: &str, path: PathBuf, filter_cwd: Option<&Path>, context: &str) -> TranscriptSource {
    let marker = fs::metadata(&path)
        .ok()
        .and_then(|meta| stamp(&meta))
        .map(|stamp| SourceMarker {
            key: format!("{kind}:{}", path.display()),
            fingerprint: match filter_cwd {
                Some(cwd) => format!("{context};{stamp};cwd={}", cwd.display()),
                None => format!("{context};{stamp}"),
            },
        });
    TranscriptSource {
        path,
        filter_cwd: filter_cwd.map(Path::to_path_buf),
        marker,
    }
}

fn journal_fingerprint(generation: &Generation) -> Option<String> {
    let mut parts = Vec::with_capacity(2);
    let mut present = false;
    for path in [generation.wire_path(), generation.intent_path()] {
        match fs::metadata(&path) {
            Ok(meta) => {
                present = true;
                parts.push(stamp(&meta)?);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => parts.push("-".to_owned()),
            Err(_) => return None,
        }
    }
    present.then(|| parts.join("|"))
}

/// Length and modification time: what changes when a journal is appended to.
fn stamp(meta: &fs::Metadata) -> Option<String> {
    let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(format!("{}:{}", meta.len(), modified.as_nanos()))
}

/// Root `*.jsonl` files in `projects_dir`, sorted. Not recursive, so nested
/// subagent transcripts are skipped.
pub(crate) fn list_claude_transcripts(projects_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(projects_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut paths = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file()) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
}

/// `rollout-*.jsonl` files under `<codex_home>/{sessions,archived_sessions}`,
/// sorted. Symlinks are skipped.
pub(crate) fn list_codex_rollouts(codex_home: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::symlink_metadata(codex_home) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    }
    let mut dirs = vec![codex_home.join("sessions"), codex_home.join("archived_sessions")];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        if !fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.is_file()
                && entry.file_name().to_string_lossy().starts_with("rollout-")
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generation_marker_changes_when_a_journal_grows_and_not_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let store = GenerationStore::new(dir.path());
        let generation = store.create().unwrap();
        let marker = |context: &str| {
            HistoryInventory::capture(Some(dir.path()), None, &[], context)
                .generations
                .remove(0)
                .marker
        };
        assert_eq!(marker("a"), None, "no journal yet");

        fs::write(generation.wire_path(), "one\n").unwrap();
        let first = marker("a").expect("journal present");
        assert_eq!(marker("a"), Some(first.clone()));
        assert_ne!(marker("b"), Some(first.clone()));

        fs::write(generation.intent_path(), "intent\n").unwrap();
        let with_intent = marker("a").unwrap();
        assert_ne!(with_intent, first);

        fs::write(generation.wire_path(), "one\ntwo\n").unwrap();
        assert_ne!(marker("a").unwrap(), with_intent);
    }
}
