//! What survives clearing the chat.

use boss_protocol::{
    CoordinatorChatAgentStatus, CoordinatorChatClearPoint, CoordinatorChatItemKind, CoordinatorChatKeptItem,
    CoordinatorChatPermissionResolution,
};

use super::ConversationReducer;

impl ConversationReducer {
    /// The clear point for a chat cleared at `now_ms`: everything created so
    /// far is hidden, except what is still live — an unanswered question or
    /// permission request, a reply or thought still arriving, and a running
    /// agent.
    pub(crate) fn clear_point(&self, now_ms: u64) -> CoordinatorChatClearPoint {
        let items = &self.items.items;
        let live = items.iter().filter(|item| match &item.kind {
            CoordinatorChatItemKind::PermissionRequest(request) => {
                matches!(request.resolution, CoordinatorChatPermissionResolution::Pending)
            }
            CoordinatorChatItemKind::Agent(agent) => agent.status == CoordinatorChatAgentStatus::Running,
            _ => false,
        });
        let streaming = [&self.items.streaming.message, &self.items.streaming.thought];
        let kept = live
            .map(|item| (item.id.clone(), item.ts_ms))
            .chain(
                streaming
                    .into_iter()
                    .flatten()
                    .map(|active| (active.meta.item_id.clone(), active.meta.ts_ms)),
            )
            .map(|(item_id, ts_ms)| CoordinatorChatKeptItem { item_id, ts_ms })
            .collect();
        CoordinatorChatClearPoint {
            // The host's clock may run ahead of the engine's.
            cleared_before_ms: items.iter().map(|item| item.ts_ms).max().unwrap_or(0).max(now_ms),
            kept,
        }
    }
}

#[cfg(test)]
mod tests {
    use boss_acp_client::schema::SessionUpdate;
    use boss_agent_host::journal::{Direction, WireRecord, read_records};
    use boss_protocol::{CoordinatorChatItemKind, CoordinatorChatPermissionResolution};
    use serde_json::json;

    use crate::{ConversationReducer, CredentialRedactor};

    const PERMISSION_CANCEL_FIXTURE: &str = include_str!("../../testdata/permission_and_cancel.jsonl");
    /// The fixture's first permission request is still waiting after this record.
    const PERMISSION_PENDING_SEQ: u64 = 22;

    fn chunk(seq: u64, text: &str) -> WireRecord {
        let update: SessionUpdate = serde_json::from_value(
            json!({"sessionUpdate":"agent_message_chunk","messageId":"m1","content":{"type":"text","text":text}}),
        )
        .unwrap();
        WireRecord {
            seq,
            ts_ms: 1_795_000_000_000 + seq,
            dir: Direction::FromAgent,
            line: json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":update}})
                .to_string(),
            invalid: None,
        }
    }

    #[test]
    fn a_pending_question_survives_clearing_and_keeps_its_place_once_answered() {
        let records = read_records(PERMISSION_CANCEL_FIXTURE.as_bytes()).unwrap();
        let mut reducer = ConversationReducer::new(CredentialRedactor::none());
        let split = records.iter().position(|r| r.seq == PERMISSION_PENDING_SEQ).unwrap() + 1;
        for record in &records[..split] {
            reducer.apply_record(record);
        }
        let pending = reducer
            .items()
            .iter()
            .find(|item| {
                matches!(&item.kind, CoordinatorChatItemKind::PermissionRequest(request)
                    if request.resolution == CoordinatorChatPermissionResolution::Pending)
            })
            .expect("a question is waiting")
            .clone();
        let older = reducer.items()[0].clone();

        let point = reducer.clear_point(0);
        assert!(point.shows(&pending.id, pending.ts_ms));
        assert!(!point.shows(&older.id, older.ts_ms));

        // The answer updates the item in place, so it stays where it was.
        for record in &records[split..] {
            reducer.apply_record(record);
        }
        assert!(point.shows(&pending.id, reducer.item_by_id(&pending.id).unwrap().ts_ms));
    }

    #[test]
    fn a_reply_still_arriving_is_shown_when_it_finishes() {
        let mut reducer = ConversationReducer::new(CredentialRedactor::none());
        reducer.apply_record(&chunk(1, "An answer that is still "));
        let arriving = reducer.in_progress_message().expect("a reply is arriving");

        let point = reducer.clear_point(1_900_000_000_000);
        reducer.apply_record(&chunk(2, "arriving."));
        let finished = reducer.in_progress_message().expect("still arriving");
        assert_eq!(finished.item_id, arriving.item_id);
        assert!(point.shows(&finished.item_id, 1_795_000_000_001));
        assert!(!point.shows("item:not-kept", 1_795_000_000_001));
    }

    #[test]
    fn a_host_clock_ahead_of_the_engine_still_hides_what_is_on_screen() {
        let records = read_records(PERMISSION_CANCEL_FIXTURE.as_bytes()).unwrap();
        let mut reducer = ConversationReducer::new(CredentialRedactor::none());
        for record in &records {
            reducer.apply_record(record);
        }
        let point = reducer.clear_point(1);
        assert!(reducer.items().iter().all(|item| !point.shows(&item.id, item.ts_ms)));
    }
}
