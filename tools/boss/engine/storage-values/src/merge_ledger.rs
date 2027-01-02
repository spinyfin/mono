//! Event names of the merge lifecycle ledger (`merge_intent` audit rows).
//!
//! Writers take [`MergeLedgerEvent`] rather than a string and the history
//! mapper matches it exhaustively, so a new name cannot be written without a
//! mapping. Names written by the `merge_lifecycle_*` SQL triggers are read
//! back from the installed schema and checked against
//! [`MergeLedgerEvent::parse`] in the work-db audit tests.

macro_rules! merge_ledger_events {
    ($($variant:ident => $name:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum MergeLedgerEvent { $($variant),+ }

        impl MergeLedgerEvent {
            /// The stored `event` value.
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $name),+ }
            }

            pub fn parse(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

merge_ledger_events! {
    Requested => "requested",
    OwnerOverride => "owner_override",
    ConfirmationRequired => "confirmation_required",
    MergeAttempted => "merge_attempted",
    AttemptFailed => "attempt_failed",
    DisarmFailed => "disarm_failed",
    Accepted => "accepted",
    Deferred => "deferred",
    Enqueued => "enqueued",
    AttemptRecorded => "attempt_recorded",
    QueueState => "queue_state",
    Dequeued => "dequeued",
    Merged => "merged",
    Cleared => "cleared",
    AttemptEnded => "attempt_ended",
    BrokenMainTestContinued => "broken_main_test_continued",
    HistoricalState => "historical_state",
}
