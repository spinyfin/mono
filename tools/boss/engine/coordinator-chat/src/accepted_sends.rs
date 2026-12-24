//! Instance-scoped accepted-send receipts. They outlive a generation so a
//! retry after RecreateInstance returns the original result.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use serde::{Deserialize, Serialize};
#[cfg(test)]
use sha2::{Digest, Sha256};

#[cfg(test)]
use crate::images::{ImageSource, read_stored};
use crate::retention::Generation;

pub const ACCEPTED_SENDS_FILE: &str = "accepted-sends.jsonl";
/// Live receipts kept after compaction. Current-generation receipts are kept
/// first so a busy generation is not truncated to make room for retired ones.
pub const MAX_ACCEPTED_SENDS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptedSend {
    #[serde(default)]
    pub device_id: String,
    pub client_message_id: String,
    pub digest: String,
    pub message_id: String,
    #[serde(default)]
    pub generation_id: String,
}

impl AcceptedSend {
    pub fn key(&self) -> (String, String) {
        (self.device_id.clone(), self.client_message_id.clone())
    }
}

pub fn store_path(generation: &Generation) -> Option<PathBuf> {
    generation.dir().parent().map(|parent| parent.join(ACCEPTED_SENDS_FILE))
}

pub fn load(path: &Path) -> io::Result<HashMap<(String, String), AcceptedSend>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    let mut by_key = HashMap::new();
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<AcceptedSend>(line) else {
            continue;
        };
        if record.message_id.is_empty() {
            by_key.remove(&record.key());
            continue;
        }
        by_key.insert(record.key(), record);
    }
    Ok(by_key)
}

/// Keep same-generation receipts: the recovered queue still owns them.
/// Retired logs release only prompts known never to have been dispatched.
/// Missing/pruned logs cannot prove non-delivery, so keep those receipts.
pub fn load_for_generation(generation: &Generation) -> io::Result<HashMap<(String, String), AcceptedSend>> {
    let Some(path) = store_path(generation) else {
        return Ok(HashMap::new());
    };
    let mut receipts = load(&path)?;
    let mut abandoned = HashMap::new();
    let store = crate::retention::GenerationStore::new(generation.dir().parent().unwrap());
    for receipt in receipts.values() {
        if receipt.generation_id.is_empty()
            || receipt.generation_id == generation.id()
            || abandoned.contains_key(&receipt.generation_id)
        {
            continue;
        }
        let messages = match store.open(&receipt.generation_id) {
            Ok(retired) => match crate::intent::read_intent_file_if_exists(&retired.intent_path()) {
                Ok(records) => undispatched_messages(&records),
                Err(error) => {
                    tracing::warn!(
                        generation_id = %receipt.generation_id,
                        %error,
                        "could not read retired intent log; keeping accepted send receipts"
                    );
                    Default::default()
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => {
                tracing::warn!(
                    generation_id = %receipt.generation_id,
                    %error,
                    "could not open retired generation; keeping accepted send receipts"
                );
                Default::default()
            }
        };
        abandoned.insert(receipt.generation_id.clone(), messages);
    }
    let mut released = Vec::new();
    receipts.retain(|_, receipt| {
        let should_release = abandoned
            .get(&receipt.generation_id)
            .is_some_and(|ids| ids.contains(&receipt.message_id));
        if should_release {
            let mut tombstone = receipt.clone();
            tombstone.message_id.clear();
            released.push(tombstone);
        }
        !should_release
    });
    for tombstone in released {
        if let Err(error) = append(&path, &tombstone) {
            tracing::warn!(%error, "could not persist released accepted send receipt");
        }
    }
    if receipts.len() > MAX_ACCEPTED_SENDS {
        let current = generation.id().to_owned();
        let mut entries: Vec<_> = receipts.into_iter().collect();
        entries.sort_by(|(left_key, left), (right_key, right)| {
            (left.generation_id != current)
                .cmp(&(right.generation_id != current))
                .then(left_key.cmp(right_key))
        });
        entries.truncate(MAX_ACCEPTED_SENDS);
        receipts = entries.into_iter().collect();
    }
    if let Err(error) = compact(&path, &receipts) {
        tracing::warn!(%error, "could not compact accepted send receipts");
    }
    Ok(receipts)
}

fn undispatched_messages(records: &[crate::intent::IntentRecord]) -> std::collections::HashSet<String> {
    use crate::intent::{IntentRecordKind, WithdrawReason};
    let mut prompts = HashMap::new();
    for record in records {
        match &record.kind {
            IntentRecordKind::Queued {
                intent_id,
                message_id: Some(id),
                ..
            } => {
                prompts.insert(*intent_id, (id.clone(), false));
            }
            IntentRecordKind::Sent { intent_id, .. } | IntentRecordKind::Steering { intent_id, .. } => {
                if let Some((_, dispatched)) = prompts.get_mut(intent_id) {
                    *dispatched = true;
                }
            }
            IntentRecordKind::Requeued { intent_id } => {
                if let Some((_, dispatched)) = prompts.get_mut(intent_id) {
                    *dispatched = false;
                }
            }
            IntentRecordKind::Withdrawn {
                intent_id,
                reason: WithdrawReason::OperatorCancelled,
            } => {
                prompts.remove(intent_id);
            }
            _ => {}
        }
    }
    prompts
        .into_values()
        .filter_map(|(id, dispatched)| (!dispatched).then_some(id))
        .collect()
}

pub fn append(path: &Path, record: &AcceptedSend) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).mode(0o600).open(path)?;
    serde_json::to_writer(&mut file, record)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

/// Rewrite `path` from the live map so tombstones and duplicate appends do not
/// accumulate. Callers already bounded the map.
pub fn compact(path: &Path, receipts: &HashMap<(String, String), AcceptedSend>) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut records: Vec<&AcceptedSend> = receipts.values().collect();
    records.sort_by_key(|record| (&record.device_id, &record.client_message_id));
    let mut body = Vec::new();
    for record in records {
        serde_json::to_writer(&mut body, record).map_err(io::Error::other)?;
        body.push(b'\n');
    }
    write_blob_atomic_with_mode(path, &body, 0o600)
}

#[cfg(test)]
pub fn payload_digest(text: &str, sources: &[ImageSource], generation: &Generation) -> Option<String> {
    let mut hasher = Sha256::new();
    hasher.update((text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    hasher.update((sources.len() as u64).to_le_bytes());
    for source in sources {
        match source {
            // Caller paths are digested only after `images::validate` has
            // bounded the read. Use `store_sources_with_digest` on the send path.
            ImageSource::Path(_) => return None,
            ImageSource::Bytes { data, .. } => hash_bytes(&mut hasher, data),
            ImageSource::Stored { image_id } => {
                hasher.update((image_id.len() as u64).to_le_bytes());
                hasher.update(image_id.as_bytes());
                let (bytes, _) = read_stored(generation, image_id).ok()?;
                hash_bytes(&mut hasher, &bytes);
            }
        }
    }
    Some(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
fn hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::images::ImageSource;

    #[test]
    fn payload_digest_changes_with_text_or_image_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
            .create()
            .unwrap();
        let a = payload_digest("hello", &[], &generation).unwrap();
        let b = payload_digest("hello!", &[], &generation).unwrap();
        assert_ne!(a, b);
        let image = ImageSource::Bytes {
            data: vec![1, 2, 3],
            mime_type: "image/png".into(),
            filename: None,
        };
        let with_image = payload_digest("hello", &[image], &generation).unwrap();
        assert_ne!(a, with_image);
    }

    #[test]
    fn append_and_load_round_trip_device_scoped_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ACCEPTED_SENDS_FILE);
        let first = AcceptedSend {
            device_id: "phone".into(),
            client_message_id: "cm-1".into(),
            digest: "aaa".into(),
            generation_id: "generation".into(),
            message_id: "intent-1".into(),
        };
        let second = AcceptedSend {
            device_id: "tablet".into(),
            client_message_id: "cm-1".into(),
            digest: "bbb".into(),
            generation_id: "generation".into(),
            message_id: "intent-2".into(),
        };
        append(&path, &first).unwrap();
        append(&path, &second).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(
            loaded.get(&("phone".into(), "cm-1".into())).unwrap().message_id,
            "intent-1"
        );
        assert_eq!(
            loaded.get(&("tablet".into(), "cm-1".into())).unwrap().message_id,
            "intent-2"
        );
    }

    #[test]
    fn empty_message_id_tombstone_releases_an_accepted_send() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ACCEPTED_SENDS_FILE);
        let accepted = AcceptedSend {
            device_id: String::new(),
            client_message_id: "cm-1".into(),
            digest: "aaa".into(),
            generation_id: "generation".into(),
            message_id: "intent-1".into(),
        };
        append(&path, &accepted).unwrap();
        let mut released = accepted.clone();
        released.message_id.clear();
        append(&path, &released).unwrap();
        let loaded = load(&path).unwrap();
        assert!(!loaded.contains_key(&(String::new(), "cm-1".into())));
    }

    #[test]
    fn rejected_steering_requeued_is_released_and_persisted_across_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let retired = store.create().unwrap();
        let mut log = crate::intent::IntentLog::open(&retired.intent_path()).unwrap();
        let queued = log
            .append_queued_operator("steer me", "cm-steer".into(), vec![], None, false)
            .unwrap();
        let message_id = match &queued.kind {
            crate::intent::IntentRecordKind::Queued {
                message_id: Some(id), ..
            } => id.clone(),
            _ => panic!("expected queued message_id"),
        };
        log.append_steering(
            queued.intent_id(),
            boss_acp_client::schema::RequestId::Number(4),
            "turn-1".into(),
        )
        .unwrap();
        log.append_requeued(queued.intent_id()).unwrap();

        let receipt = AcceptedSend {
            device_id: String::new(),
            client_message_id: "cm-steer".into(),
            digest: "aaa".into(),
            generation_id: retired.id().to_owned(),
            message_id,
        };
        append(&store_path(&retired).unwrap(), &receipt).unwrap();

        let next = store.create().unwrap();
        let loaded = load_for_generation(&next).unwrap();
        assert!(!loaded.contains_key(&(String::new(), "cm-steer".into())));

        // Once retention prunes the retired generation, the persisted tombstone
        // keeps the receipt released.
        std::fs::remove_dir_all(retired.dir()).unwrap();
        let after_prune = load_for_generation(&next).unwrap();
        assert!(!after_prune.contains_key(&(String::new(), "cm-steer".into())));
    }

    #[test]
    fn uncertain_steering_without_requeued_keeps_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let retired = store.create().unwrap();
        let mut log = crate::intent::IntentLog::open(&retired.intent_path()).unwrap();
        let queued = log
            .append_queued_operator("uncertain steer", "cm-uncertain".into(), vec![], None, false)
            .unwrap();
        let message_id = match &queued.kind {
            crate::intent::IntentRecordKind::Queued {
                message_id: Some(id), ..
            } => id.clone(),
            _ => panic!("expected queued message_id"),
        };
        log.append_steering(
            queued.intent_id(),
            boss_acp_client::schema::RequestId::Number(4),
            "turn-1".into(),
        )
        .unwrap();

        let receipt = AcceptedSend {
            device_id: String::new(),
            client_message_id: "cm-uncertain".into(),
            digest: "aaa".into(),
            generation_id: retired.id().to_owned(),
            message_id,
        };
        append(&store_path(&retired).unwrap(), &receipt).unwrap();

        let next = store.create().unwrap();
        let loaded = load_for_generation(&next).unwrap();
        assert!(loaded.contains_key(&(String::new(), "cm-uncertain".into())));
    }

    #[test]
    fn operator_cancelled_prompt_keeps_receipt_on_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let retired = store.create().unwrap();
        let mut log = crate::intent::IntentLog::open(&retired.intent_path()).unwrap();
        let queued = log
            .append_queued_operator("cancel me", "cm-cancel".into(), vec![], None, false)
            .unwrap();
        let message_id = match &queued.kind {
            crate::intent::IntentRecordKind::Queued {
                message_id: Some(id), ..
            } => id.clone(),
            _ => panic!("expected queued message_id"),
        };
        log.append_withdrawn(queued.intent_id(), crate::intent::WithdrawReason::OperatorCancelled)
            .unwrap();

        let receipt = AcceptedSend {
            device_id: String::new(),
            client_message_id: "cm-cancel".into(),
            digest: "aaa".into(),
            generation_id: retired.id().to_owned(),
            message_id,
        };
        append(&store_path(&retired).unwrap(), &receipt).unwrap();

        let next = store.create().unwrap();
        let loaded = load_for_generation(&next).unwrap();
        assert!(loaded.contains_key(&(String::new(), "cm-cancel".into())));
    }

    #[test]
    fn corrupt_retired_intent_log_keeps_receipt_without_failing_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let retired = store.create().unwrap();
        std::fs::write(retired.intent_path(), b"{not json\n{}\n").unwrap();

        let receipt = AcceptedSend {
            device_id: String::new(),
            client_message_id: "cm-corrupt".into(),
            digest: "aaa".into(),
            generation_id: retired.id().to_owned(),
            message_id: format!("prompt-{}-1", retired.id()),
        };
        append(&store_path(&retired).unwrap(), &receipt).unwrap();

        let next = store.create().unwrap();
        let loaded = load_for_generation(&next).unwrap();
        assert!(loaded.contains_key(&(String::new(), "cm-corrupt".into())));
    }

    #[test]
    fn compact_rewrites_live_receipts_and_drops_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(ACCEPTED_SENDS_FILE);
        let live = AcceptedSend {
            device_id: "phone".into(),
            client_message_id: "cm-1".into(),
            digest: "aaa".into(),
            generation_id: "generation".into(),
            message_id: "intent-1".into(),
        };
        append(&path, &live).unwrap();
        append(&path, &live).unwrap();
        let mut tombstone = live.clone();
        tombstone.message_id.clear();
        append(&path, &tombstone).unwrap();
        let other = AcceptedSend {
            device_id: "tablet".into(),
            client_message_id: "cm-1".into(),
            digest: "bbb".into(),
            generation_id: "generation".into(),
            message_id: "intent-2".into(),
        };
        append(&path, &other).unwrap();
        let loaded = load(&path).unwrap();
        compact(&path, &loaded).unwrap();
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert_eq!(rewritten.lines().count(), 1);
        let compacted = load(&path).unwrap();
        assert_eq!(
            compacted.get(&("tablet".into(), "cm-1".into())).unwrap().message_id,
            "intent-2"
        );
        assert!(!compacted.contains_key(&("phone".into(), "cm-1".into())));
    }

    #[test]
    fn load_for_generation_compacts_duplicate_appends() {
        let dir = tempfile::tempdir().unwrap();
        let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
            .create()
            .unwrap();
        let path = store_path(&generation).unwrap();
        let live = AcceptedSend {
            device_id: "phone".into(),
            client_message_id: "cm-load".into(),
            digest: "aaa".into(),
            generation_id: generation.id().to_owned(),
            message_id: "intent-1".into(),
        };
        append(&path, &live).unwrap();
        append(&path, &live).unwrap();
        let loaded = load_for_generation(&generation).unwrap();
        assert_eq!(loaded.len(), 1);
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert_eq!(rewritten.lines().count(), 1);
    }

    #[test]
    fn payload_digest_does_not_read_caller_paths() {
        let dir = tempfile::tempdir().unwrap();
        let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
            .create()
            .unwrap();
        let fifo = dir.path().join("would-hang");
        assert!(
            payload_digest(
                "hello",
                &[ImageSource::Path(fifo.to_string_lossy().into_owned())],
                &generation
            )
            .is_none()
        );
    }
}
