//! Instance-scoped accepted-send receipts. They outlive a generation so a
//! retry after RecreateInstance returns the original result.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::images::{ImageSource, read_stored};
use crate::retention::Generation;

pub const ACCEPTED_SENDS_FILE: &str = "accepted-sends.jsonl";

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
            Ok(retired) => undispatched_messages(&crate::intent::read_intent_file_if_exists(&retired.intent_path())?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(error) => return Err(error),
        };
        abandoned.insert(receipt.generation_id.clone(), messages);
    }
    receipts.retain(|_, receipt| {
        !abandoned
            .get(&receipt.generation_id)
            .is_some_and(|ids| ids.contains(&receipt.message_id))
    });
    Ok(receipts)
}

fn undispatched_messages(records: &[crate::intent::IntentRecord]) -> std::collections::HashSet<String> {
    use crate::intent::IntentRecordKind;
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

pub fn payload_digest(text: &str, sources: &[ImageSource], generation: &Generation) -> Option<String> {
    let mut hasher = Sha256::new();
    hasher.update((text.len() as u64).to_le_bytes());
    hasher.update(text.as_bytes());
    hasher.update((sources.len() as u64).to_le_bytes());
    for source in sources {
        match source {
            ImageSource::Path(path) => hash_bytes(&mut hasher, &std::fs::read(path).ok()?),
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
}
