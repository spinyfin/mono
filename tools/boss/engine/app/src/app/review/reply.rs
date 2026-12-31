//! Transport adapters for the shared, typed merge reply.
use super::*;
use boss_merge_request::SharedMergeOutcome;
use std::sync::Mutex;
use tokio::sync::oneshot;

pub(in crate::app) trait MergeReplySink: Send + Sync {
    fn reply(&self, request_id: &str, outcome: SharedMergeOutcome);
}

impl<T: MergeReplySink + ?Sized> MergeReplySink for Arc<T> {
    fn reply(&self, request_id: &str, outcome: SharedMergeOutcome) {
        (**self).reply(request_id, outcome);
    }
}

impl MergeReplySink for SessionSink {
    fn reply(&self, request_id: &str, outcome: SharedMergeOutcome) {
        let event = match outcome {
            SharedMergeOutcome::Accepted {
                work_item_id,
                pr_url,
                action,
                ..
            }
            | SharedMergeOutcome::AlreadyRequested {
                work_item_id,
                pr_url,
                action,
                ..
            }
            | SharedMergeOutcome::AlreadyMerged {
                work_item_id,
                pr_url,
                action,
                ..
            } => FrontendEvent::MergeWhenReadyAccepted {
                work_item_id,
                pr_url,
                action,
            },
            SharedMergeOutcome::ConfirmationRequired {
                work_item_id,
                revisions,
            } => FrontendEvent::MergeConfirmationRequired {
                work_item_id,
                revisions,
            },
            SharedMergeOutcome::Refused { detail, .. } => FrontendEvent::WorkError { message: detail },
            SharedMergeOutcome::StorageError { message } => FrontendEvent::WorkError { message },
        };
        send_response(self, request_id, event);
    }
}

struct PhoneReply(Mutex<Option<oneshot::Sender<SharedMergeOutcome>>>);

impl MergeReplySink for PhoneReply {
    fn reply(&self, _request_id: &str, outcome: SharedMergeOutcome) {
        if let Some(sender) = self.0.lock().expect("merge reply lock").take() {
            let _ = sender.send(outcome);
        }
    }
}

pub(super) fn phone_reply() -> (Arc<dyn MergeReplySink>, oneshot::Receiver<SharedMergeOutcome>) {
    let (sender, receiver) = oneshot::channel();
    (Arc::new(PhoneReply(Mutex::new(Some(sender)))), receiver)
}
