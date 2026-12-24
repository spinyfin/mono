//! Instance-scoped accepted-send receipts. They outlive a generation so a
//! retry after RecreateInstance returns the original result.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::retention::Generation;
use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use serde::{Deserialize, Serialize};

pub const ACCEPTED_SENDS_FILE: &str = "accepted-sends.jsonl";
/// Live receipts kept after compaction. Receipts of the current generation are
/// never evicted; retired ones fill what is left, oldest evicted first.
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

#[cfg(test)]
fn load(path: &Path) -> io::Result<HashMap<(String, String), AcceptedSend>> {
    Ok(load_in_append_order(path)?
        .into_iter()
        .map(|record| (record.key(), record))
        .collect())
}

/// Live receipts, oldest first. A key's age is that of its latest append.
fn load_in_append_order(path: &Path) -> io::Result<Vec<AcceptedSend>> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut by_key = HashMap::new();
    for (position, line) in bytes.split(|b| *b == b'\n').enumerate() {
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
        by_key.insert(record.key(), (position, record));
    }
    let mut ordered: Vec<_> = by_key.into_values().collect();
    ordered.sort_by_key(|(position, _)| *position);
    Ok(ordered.into_iter().map(|(_, record)| record).collect())
}

/// Keep same-generation receipts: the recovered queue still owns them.
/// Retired logs release only prompts known never to have been dispatched.
/// Missing/pruned logs cannot prove non-delivery, so keep those receipts.
///
/// With `bounded` set, retired receipts beyond [`MAX_ACCEPTED_SENDS`] are
/// evicted and the file is compacted. Without it the file is only appended to.
pub fn load_for_generation(
    generation: &Generation,
    bounded: bool,
) -> io::Result<HashMap<(String, String), AcceptedSend>> {
    let Some(path) = store_path(generation) else {
        return Ok(HashMap::new());
    };
    let mut receipts = load_in_append_order(&path)?;
    let mut abandoned = HashMap::new();
    let store = crate::retention::GenerationStore::new(generation.dir().parent().unwrap());
    for receipt in &receipts {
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
    receipts.retain(|receipt| {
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
    if bounded {
        evict_oldest_retired(&mut receipts, generation.id());
        // No file means nothing to rewrite; do not create an empty one.
        if path.exists()
            && let Err(error) = compact(&path, &receipts)
        {
            tracing::warn!(%error, "could not compact accepted send receipts");
        }
    }
    Ok(receipts.into_iter().map(|record| (record.key(), record)).collect())
}

/// Drop the oldest retired receipts while the total exceeds the cap. `receipts`
/// is in append order and stays that way.
fn evict_oldest_retired(receipts: &mut Vec<AcceptedSend>, current_generation: &str) {
    let mut excess = receipts.len().saturating_sub(MAX_ACCEPTED_SENDS);
    receipts.retain(|receipt| {
        let evict = excess > 0 && receipt.generation_id != current_generation;
        if evict {
            excess -= 1;
        }
        !evict
    });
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

/// Rewrite `path` from the live receipts, oldest first, so tombstones and
/// duplicate appends do not accumulate. Callers already bounded the list.
pub fn compact(path: &Path, receipts: &[AcceptedSend]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = Vec::new();
    for record in receipts {
        serde_json::to_writer(&mut body, record).map_err(io::Error::other)?;
        body.push(b'\n');
    }
    write_blob_atomic_with_mode(path, &body, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let loaded = load_for_generation(&next, true).unwrap();
        assert!(!loaded.contains_key(&(String::new(), "cm-steer".into())));

        // Once retention prunes the retired generation, the persisted tombstone
        // keeps the receipt released.
        std::fs::remove_dir_all(retired.dir()).unwrap();
        let after_prune = load_for_generation(&next, true).unwrap();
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
        let loaded = load_for_generation(&next, true).unwrap();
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
        let loaded = load_for_generation(&next, true).unwrap();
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
        let loaded = load_for_generation(&next, true).unwrap();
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
        compact(&path, &load_in_append_order(&path).unwrap()).unwrap();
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
        let loaded = load_for_generation(&generation, true).unwrap();
        assert_eq!(loaded.len(), 1);
        let rewritten = std::fs::read_to_string(&path).unwrap();
        assert_eq!(rewritten.lines().count(), 1);
    }

    fn receipt(client_message_id: &str, generation_id: &str) -> AcceptedSend {
        AcceptedSend {
            device_id: String::new(),
            client_message_id: client_message_id.to_owned(),
            digest: "aaa".into(),
            message_id: format!("prompt-{client_message_id}"),
            generation_id: generation_id.to_owned(),
        }
    }

    fn write_receipts(path: &Path, receipts: &[AcceptedSend]) {
        compact(path, receipts).unwrap();
    }

    #[test]
    fn over_the_cap_the_oldest_retired_receipts_are_evicted_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let generation = store.create().unwrap();
        let path = store_path(&generation).unwrap();
        // Ids descend while age ascends, so id order and age order disagree.
        let written: Vec<_> = (0..MAX_ACCEPTED_SENDS + 2)
            .map(|age| receipt(&format!("cm-{:05}", 99_999 - age), "pruned"))
            .collect();
        write_receipts(&path, &written);

        let loaded = load_for_generation(&generation, true).unwrap();

        assert_eq!(loaded.len(), MAX_ACCEPTED_SENDS);
        assert!(!loaded.contains_key(&written[0].key()));
        assert!(!loaded.contains_key(&written[1].key()));
        assert!(loaded.contains_key(&written[2].key()));
        assert_eq!(load_in_append_order(&path).unwrap(), written[2..]);
    }

    #[test]
    fn current_generation_receipts_are_never_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let generation = store.create().unwrap();
        let path = store_path(&generation).unwrap();
        let mut written = vec![receipt("cm-retired", "pruned")];
        written.extend((0..MAX_ACCEPTED_SENDS + 1).map(|n| receipt(&format!("cm-{n}"), generation.id())));
        write_receipts(&path, &written);

        let loaded = load_for_generation(&generation, true).unwrap();

        assert_eq!(loaded.len(), MAX_ACCEPTED_SENDS + 1);
        assert!(!loaded.contains_key(&written[0].key()));
    }

    #[test]
    fn unbounded_load_neither_evicts_nor_rewrites() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::retention::GenerationStore::new(dir.path().join("chat"));
        let generation = store.create().unwrap();
        let path = store_path(&generation).unwrap();
        let written: Vec<_> = (0..MAX_ACCEPTED_SENDS + 1)
            .map(|n| receipt(&format!("cm-{n}"), "pruned"))
            .collect();
        write_receipts(&path, &written);
        append(&path, &written[0]).unwrap();
        let before = std::fs::read(&path).unwrap();

        let loaded = load_for_generation(&generation, false).unwrap();

        assert_eq!(loaded.len(), MAX_ACCEPTED_SENDS + 1);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn loading_without_receipts_creates_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let generation = crate::retention::GenerationStore::new(dir.path().join("chat"))
            .create()
            .unwrap();
        assert!(load_for_generation(&generation, true).unwrap().is_empty());
        assert!(!store_path(&generation).unwrap().exists());
    }
}
