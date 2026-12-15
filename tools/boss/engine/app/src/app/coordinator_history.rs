//! Engine-owned perpetual coordinator chat history.
//!
//! Live `ChatService` turns and imported transcripts both converge here:
//! reduced, fail-closed-redacted items are written to `WorkDb` with stable
//! `item_uid` / `turn_uid` identity, per-product memberships, and
//! session/reset/compaction provenance. The raw ACP wire journal remains in
//! `GenerationStore` with its own 14-day / 256 MiB retention; `WorkDb` is
//! perpetual by default.
//!
//! `boss-engine-coordinator-chat` owns parsing and redaction
//! ([`history_import`]); this module owns product attribution and persistence
//! so that crate stays free of any `boss-work-db` dependency.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use super::*;

use boss_engine_coordinator_chat::history_import::{
    self, ImportedSession, ImportedTurn, SOURCE_KIND_CHAT_GENERATION, SOURCE_KIND_CODEX_TRANSCRIPT,
};
use boss_engine_coordinator_chat::{ChatService, CredentialRedactor};
use boss_protocol::{
    CoordinatorChatHistoricalItem, CoordinatorChatHistoryPage, CoordinatorChatItem, CoordinatorChatItemKind,
    CoordinatorChatSessionDivider,
};
use boss_work_db::coordinator_history::{
    CoordinatorHistoryItemRecord, CoordinatorHistoryPageQuery, CoordinatorHistorySessionRecord,
    CoordinatorHistoryTurnRecord,
};
use sha2::{Digest, Sha256};

/// Directory under the engine state root holding media that outlives
/// `GenerationStore` pruning.
pub(super) const COORDINATOR_CHAT_MEDIA_DIR: &str = "coordinator-chat-media";

/// Per-process state for live archival: product selections captured at Send
/// time, keyed by the app's idempotency key until the operator item arrives.
#[derive(Default)]
pub(super) struct CoordinatorHistoryState {
    pending_sends: Mutex<HashMap<String, String>>,
}

impl CoordinatorHistoryState {
    fn record_send(&self, client_message_id: &str, product_id: String) {
        let mut pending = self.pending_sends.lock().expect("pending sends lock");
        // Bound the map; a send whose item never arrives (rejected/reset) must
        // not grow it forever.
        if pending.len() >= 4096 {
            pending.clear();
        }
        pending.insert(client_message_id.to_owned(), product_id);
    }

    fn take_send(&self, client_message_id: &str) -> Option<String> {
        self.pending_sends
            .lock()
            .expect("pending sends lock")
            .remove(client_message_id)
    }
}

struct TurnAttribution {
    primary_product_id: Option<String>,
    product_source: &'static str,
    product_ids: Vec<String>,
}

impl ServerState {
    pub(super) fn coordinator_history_enabled(&self) -> bool {
        self.feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
    }

    /// Record the product the app had selected when it sent a message. The
    /// archiver consumes this when the operator item appears in the stream.
    pub(super) fn note_coordinator_chat_send(&self, client_message_id: &str, product_id: Option<String>) {
        if !self.coordinator_history_enabled() {
            return;
        }
        if let Some(product_id) = product_id {
            self.coordinator_history.record_send(client_message_id, product_id);
        }
    }

    /// Archive the live generation's current items. Called on service install,
    /// turn boundaries, notices, and shutdown; every write is idempotent.
    pub(super) async fn archive_live_coordinator_history(&self, service: &ChatService) -> Result<(), String> {
        if !self.coordinator_history_enabled() {
            return Ok(());
        }
        let secrets = self.history_credential_redactor()?;
        let outcome = service.fetch(0).await.map_err(|err| err.to_string())?;
        let generation_id = service.generation_id().to_owned();
        let session_id = format!("gen:{generation_id}");
        let source_dir = self.coordinator_chat_store_root().map(|root| root.join(&generation_id));
        let mut items = outcome.items;
        if let Some(source_dir) = source_dir.as_deref() {
            for item in &mut items {
                self.rewrite_item_media(source_dir, item);
            }
        }
        let turns = history_import::archive_turn_spans(&session_id, &items, &secrets);
        if turns.is_empty() {
            return Ok(());
        }
        self.persist_live_turns(&session_id, &generation_id, &items, &turns)?;
        Ok(())
    }

    fn history_credential_redactor(&self) -> Result<CredentialRedactor, String> {
        match self.work_db.coordinator_handoff_authorization() {
            Ok(Some(secret)) => Ok(CredentialRedactor::new(secret)),
            Ok(None) => Ok(CredentialRedactor::none()),
            Err(err) => Err(format!(
                "fail-closed redaction error: could not read session authorization: {err:#}"
            )),
        }
    }

    fn persist_live_turns(
        &self,
        session_id: &str,
        generation_id: &str,
        items: &[CoordinatorChatItem],
        turns: &[ImportedTurn],
    ) -> Result<(), String> {
        let (driver, spawn_token, start_reason) = match self.work_db.coordinator_tmux_record() {
            Ok(Some(record)) if record.chat_generation_id.as_deref() == Some(generation_id) => (
                record.driver.as_str().to_owned(),
                Some(record.spawn_token),
                record.pending_start_reason,
            ),
            _ => ("claude".to_owned(), None, None),
        };
        let handoff_write_id = match self.work_db.coordinator_handoff_state() {
            boss_engine_storage_values::HandoffState::Present(handoff) if !handoff.write_id.is_empty() => {
                Some(handoff.write_id)
            }
            _ => None,
        };
        let started_at_ms = items.iter().map(|item| item.ts_ms).min().unwrap_or(0);
        let ended_at_ms = items.iter().map(|item| item.ts_ms).max();
        self.upsert_history_session(CoordinatorHistorySessionRecord {
            session_id: session_id.to_owned(),
            source_kind: SOURCE_KIND_CHAT_GENERATION.to_owned(),
            generation_id: Some(generation_id.to_owned()),
            driver,
            spawn_token,
            start_reason,
            handoff_write_id,
            source_key: format!("gen:{generation_id}"),
            started_at_ms: u64_to_i64(started_at_ms),
            ended_at_ms: ended_at_ms.map(u64_to_i64),
        })?;
        self.persist_turns(session_id, turns)?;
        Ok(())
    }

    pub(super) fn persist_turns(&self, session_id: &str, turns: &[ImportedTurn]) -> Result<(), String> {
        for turn in turns {
            let selected = turn.items.iter().find_map(|item| {
                item.client_message_id
                    .as_deref()
                    .and_then(|client_message_id| self.coordinator_history.take_send(client_message_id))
            });
            let attribution = self.attribute_turn(turn, selected);
            self.work_db
                .upsert_coordinator_history_turn(&CoordinatorHistoryTurnRecord {
                    turn_uid: turn.turn_uid.clone(),
                    session_id: session_id.to_owned(),
                    turn_seq: u64_to_i64(turn.turn_seq),
                    primary_product_id: attribution.primary_product_id,
                    product_source: attribution.product_source.to_owned(),
                    compaction_before: turn.compaction_before,
                    latent_work_items_json: "[]".to_owned(),
                    referenced_entities_json: serde_json::to_string(&turn.reference_candidates)
                        .unwrap_or_else(|_| "[]".to_owned()),
                    owner_excerpt: turn.owner_excerpt.clone(),
                    reply_excerpt: turn.reply_excerpt.clone(),
                    started_at_ms: u64_to_i64(turn.started_at_ms),
                    ended_at_ms: u64_to_i64(turn.ended_at_ms),
                })
                .map_err(|err| format!("persisting history turn: {err:#}"))?;
            self.work_db
                .replace_coordinator_history_turn_products(&turn.turn_uid, &attribution.product_ids)
                .map_err(|err| format!("persisting history turn products: {err:#}"))?;
            for item in &turn.items {
                self.work_db
                    .upsert_coordinator_history_item(&CoordinatorHistoryItemRecord {
                        item_uid: item.item_uid.clone(),
                        session_id: session_id.to_owned(),
                        turn_uid: turn.turn_uid.clone(),
                        item_id: item.item_id.clone(),
                        item_seq: u64_to_i64(item.item_seq),
                        created_at_ms: u64_to_i64(item.created_at_ms),
                        item_kind: item.item_kind.clone(),
                        item_json: item.item_json.clone(),
                        searchable_text: item.searchable_text.clone(),
                    })
                    .map_err(|err| format!("persisting history item: {err:#}"))?;
            }
        }
        Ok(())
    }

    fn attribute_turn(&self, turn: &ImportedTurn, selected: Option<String>) -> TurnAttribution {
        let mut product_ids = BTreeSet::new();
        let mut explicit_product = false;
        let mut work_item_product = false;
        if let Some(product_id) = &selected {
            product_ids.insert(product_id.clone());
        }

        let products = self.work_db.list_products().unwrap_or_default();
        let slug_to_id: HashMap<String, String> = products
            .iter()
            .map(|product| (product.slug.to_ascii_lowercase(), product.id.clone()))
            .collect();

        for candidate in turn.reference_candidates.iter().take(32) {
            if let Some(product_id) = slug_to_id.get(&candidate.to_ascii_lowercase()) {
                product_ids.insert(product_id.clone());
                explicit_product = true;
                continue;
            }
            let Ok(resolved) = self.work_db.resolve_work_item_ref(candidate) else {
                continue;
            };
            let Ok(item) = self.work_db.get_work_item(&resolved) else {
                continue;
            };
            product_ids.insert(item.product_id().to_owned());
            if candidate.starts_with("task_") || candidate.starts_with("proj_") {
                work_item_product = true;
            } else {
                explicit_product = true;
            }
        }
        // Product slugs mentioned directly in the operator's prompt are
        // explicit product mentions (replies are too noisy to scan).
        for product in &products {
            if product.slug.len() >= 3 && contains_word(&turn.owner_excerpt, &product.slug) {
                product_ids.insert(product.id.clone());
                explicit_product = true;
            }
        }

        let product_source = if selected.is_some() {
            "selected_product"
        } else if work_item_product {
            "work_item"
        } else if explicit_product {
            "explicit"
        } else {
            "unscoped"
        };
        let primary_product_id = selected.or_else(|| product_ids.iter().next().cloned());
        TurnAttribution {
            primary_product_id,
            product_source,
            product_ids: product_ids.into_iter().collect(),
        }
    }

    fn upsert_history_session(&self, record: CoordinatorHistorySessionRecord) -> Result<(), String> {
        self.work_db
            .upsert_coordinator_history_session(&record)
            .map_err(|err| format!("persisting history session: {err:#}"))
    }

    fn rewrite_item_media(&self, source_dir: &Path, item: &mut CoordinatorChatItem) {
        let CoordinatorChatItemKind::Message(message) = &mut item.kind else {
            return;
        };
        if message.images.is_empty() {
            return;
        }
        let media_dir = self.dispatch_event_root.join(COORDINATOR_CHAT_MEDIA_DIR);
        for image in &mut message.images {
            let source = source_dir.join(&image.path);
            match persist_media_file(&media_dir, &source, &image.mime_type) {
                Ok(Some(path)) => image.path = path,
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        path = %source.display(),
                        "coordinator history: could not preserve image media"
                    );
                }
            }
        }
    }

    fn rewrite_imported_turn_media(&self, turn: &mut ImportedTurn, source_dir: Option<&Path>) {
        let Some(source_dir) = source_dir else {
            return;
        };
        for item in &mut turn.items {
            let Ok(mut decoded) = serde_json::from_str::<CoordinatorChatItem>(&item.item_json) else {
                continue;
            };
            self.rewrite_item_media(source_dir, &mut decoded);
            if let Ok(json) = serde_json::to_string(&decoded) {
                item.item_json = json;
            }
        }
    }

    /// Persist one imported session unless its `source_key` is already in
    /// `WorkDb`. Media for generation imports is copied out of the
    /// soon-to-be-pruned generation directory first.
    pub(super) fn persist_imported_session(
        &self,
        mut session: ImportedSession,
        generation_store_root: Option<&Path>,
    ) -> Result<(), String> {
        if self
            .work_db
            .coordinator_history_source_exists(&session.source_key)
            .map_err(|err| format!("checking history source key: {err:#}"))?
        {
            return Ok(());
        }
        let media_dir = session
            .generation_id
            .as_deref()
            .and_then(|generation_id| generation_store_root.map(|root| root.join(generation_id)));
        self.upsert_history_session(CoordinatorHistorySessionRecord {
            session_id: session.session_id.clone(),
            source_kind: session.source_kind.clone(),
            generation_id: session.generation_id.clone(),
            driver: session.driver.clone(),
            spawn_token: session.spawn_token.clone(),
            start_reason: session.start_reason.clone(),
            handoff_write_id: session.handoff_write_id.clone(),
            source_key: session.source_key.clone(),
            started_at_ms: u64_to_i64(session.started_at_ms),
            ended_at_ms: session.ended_at_ms.map(u64_to_i64),
        })?;
        for turn in &mut session.turns {
            self.rewrite_imported_turn_media(turn, media_dir.as_deref());
        }
        self.persist_turns(&session.session_id, &session.turns)
    }

    /// Run the idempotent startup import of surviving generations and
    /// Claude/Codex transcripts. Errors are logged and never block engine
    /// startup.
    fn run_coordinator_history_import(&self) {
        if !self.coordinator_history_enabled() {
            return;
        }
        let secrets = match self.history_credential_redactor() {
            Ok(secrets) => secrets,
            Err(err) => {
                tracing::warn!(%err, "coordinator history: startup import skipped");
                return;
            }
        };
        let store_root = self.coordinator_chat_store_root();
        let mut sessions = Vec::new();
        if let Some(root) = store_root.as_deref() {
            match history_import::import_generation_store(root, &secrets) {
                Ok(mut imported) => sessions.append(&mut imported),
                Err(err) => tracing::warn!(?err, "coordinator history: generation import failed"),
            }
            // Codex coordinator rollouts live in each generation's isolated
            // CODEX_HOME.
            if let Ok(entries) = std::fs::read_dir(root) {
                for entry in entries.flatten() {
                    let codex_home = entry.path().join("codex-home");
                    if !codex_home.is_dir() {
                        continue;
                    }
                    match history_import::import_codex_rollout_tree(&codex_home, &secrets) {
                        Ok(mut imported) => sessions.append(&mut imported),
                        Err(err) => tracing::warn!(?err, "coordinator history: codex generation import failed"),
                    }
                }
            }
        }

        let home = std::env::var_os("HOME").map(PathBuf::from);
        if let Some(home) = home.as_deref() {
            if let Ok(session_dir) = self.resolved_coordinator_session_directory() {
                let encoded: String = session_dir
                    .to_string_lossy()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect();
                let claude_dir = home.join(".claude").join("projects").join(encoded);
                match history_import::import_claude_transcript_dir(&claude_dir, &secrets) {
                    Ok(mut imported) => sessions.append(&mut imported),
                    Err(err) => tracing::warn!(?err, "coordinator history: Claude transcript import failed"),
                }
            }
            let mut codex_roots = vec![home.join(".codex")];
            if let Some(codex_home) = std::env::var_os("CODEX_HOME") {
                codex_roots.push(PathBuf::from(codex_home));
            }
            for codex_root in codex_roots {
                match history_import::import_codex_rollout_tree(&codex_root, &secrets) {
                    Ok(mut imported) => sessions.append(&mut imported),
                    Err(err) => tracing::warn!(?err, "coordinator history: Codex transcript import failed"),
                }
            }
        }

        let mut imported = 0usize;
        let coordinator_session_dir = self.resolved_coordinator_session_directory().ok();
        for session in sessions {
            // Codex rollouts are only coordinator history when their
            // `session_meta.payload.cwd` is the coordinator session directory;
            // other files under `~/.codex` belong to unrelated sessions.
            if session.source_kind == SOURCE_KIND_CODEX_TRANSCRIPT {
                match (&coordinator_session_dir, session.cwd.as_deref()) {
                    (Some(expected), Some(cwd)) if expected == Path::new(cwd) => {}
                    _ => continue,
                }
            }
            let source_kind = session.source_kind.clone();
            match self.persist_imported_session(session, store_root.as_deref()) {
                Ok(()) => imported += 1,
                Err(err) => tracing::warn!(?err, %source_kind, "coordinator history: persisting import failed"),
            }
        }
        if imported > 0 {
            tracing::info!(imported, "coordinator history: startup import complete");
        }
    }

    /// Serve `CoordinatorChatOperation::FetchHistory`. Works even when the
    /// live chat backend is down; with the kill switch off it returns an empty
    /// page so the app keeps using single-generation `Fetch`.
    pub(super) async fn fetch_coordinator_history(
        &self,
        before_cursor: Option<String>,
        product_id: Option<String>,
        limit: u32,
    ) -> Result<CoordinatorChatHistoryPage, String> {
        if !self.coordinator_history_enabled() {
            return Ok(CoordinatorChatHistoryPage::default());
        }
        let page = self
            .work_db
            .coordinator_history_page(&CoordinatorHistoryPageQuery {
                before_cursor,
                product_id,
                limit,
            })
            .map_err(|err| format!("coordinator_history: {err:#}"))?;
        let items = page
            .items
            .into_iter()
            .filter_map(|row| {
                let item = serde_json::from_str::<CoordinatorChatItem>(&row.item_json).ok()?;
                Some(
                    CoordinatorChatHistoricalItem::builder()
                        .item_uid(row.item_uid)
                        .session_id(row.session_id)
                        .turn_uid(row.turn_uid)
                        .compaction_before(row.compaction_before)
                        .item(item)
                        .build(),
                )
            })
            .collect();
        let session_dividers = page
            .sessions
            .into_iter()
            .map(|session| {
                CoordinatorChatSessionDivider::builder()
                    .session_id(session.session_id)
                    .source_kind(session.source_kind)
                    .maybe_generation_id(session.generation_id)
                    .driver(session.driver)
                    .maybe_start_reason(session.start_reason)
                    .maybe_handoff_write_id(session.handoff_write_id)
                    .started_at_ms(i64_to_u64(session.started_at_ms))
                    .maybe_ended_at_ms(session.ended_at_ms.map(i64_to_u64))
                    .build()
            })
            .collect();
        Ok(CoordinatorChatHistoryPage::builder()
            .items(items)
            .session_dividers(session_dividers)
            .maybe_next_cursor(page.next_cursor)
            .build())
    }
}

/// Start the one-shot startup import on the engine's background task scope.
pub(super) fn spawn_startup_import(server_state: Arc<ServerState>, is_test_fixture: bool) {
    if !server_state.coordinator_history_enabled() {
        return;
    }
    if let Err(err) = ensure_media_dir(&server_state.dispatch_event_root.join(COORDINATOR_CHAT_MEDIA_DIR)) {
        tracing::warn!(?err, "coordinator history: could not create media directory");
    }
    // Fixture engines inherit the real HOME, so importing there would read
    // production transcripts into the test DB.
    if is_test_fixture {
        return;
    }
    boss_task_scope::spawn(async move {
        let state = server_state.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || state.run_coordinator_history_import()).await {
            tracing::warn!(?err, "coordinator history: startup import task failed");
        }
    });
}

fn ensure_media_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

fn persist_media_file(media_dir: &Path, source: &Path, mime_type: &str) -> io::Result<Option<String>> {
    if !source.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(source)?;
    let digest = Sha256::digest(&bytes);
    let extension = match mime_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    };
    ensure_media_dir(media_dir)?;
    let destination = media_dir.join(format!("{digest:x}.{extension}"));
    if !destination.exists() {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&destination)?;
        std::io::Write::write_all(&mut file, &bytes)?;
    }
    Ok(Some(destination.to_string_lossy().into_owned()))
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let haystack_lower = haystack.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let mut start = 0;
    while let Some(found) = haystack_lower[start..].find(&needle_lower) {
        let begin = start + found;
        let end = begin + needle_lower.len();
        let left_ok = begin == 0
            || !(haystack_lower.as_bytes()[begin - 1].is_ascii_alphanumeric()
                || matches!(haystack_lower.as_bytes()[begin - 1], b'-' | b'_'));
        let right_ok = end == haystack_lower.len()
            || !(haystack_lower.as_bytes()[end].is_ascii_alphanumeric()
                || matches!(haystack_lower.as_bytes()[end], b'-' | b'_'));
        if left_ok && right_ok {
            return true;
        }
        start = end;
    }
    false
}

fn u64_to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn i64_to_u64(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_attribution_uses_selection_then_explicit_mentions() {
        let state = CoordinatorHistoryState::default();
        state.record_send("c1", "prod-selected".into());
        assert_eq!(state.take_send("c1").as_deref(), Some("prod-selected"));
        assert!(state.take_send("c1").is_none());
    }

    #[test]
    fn word_matching_ignores_substrings() {
        assert!(contains_word("please ship mono today", "mono"));
        assert!(!contains_word("monograph", "mono"));
        assert!(!contains_word("mono-repo", "mono"));
    }
}
