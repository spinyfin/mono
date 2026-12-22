use super::*;
use std::sync::{Arc, Mutex};
use tracing::{
    Event, Metadata, Subscriber,
    field::Visit,
    span::{Attributes, Id, Record},
};

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<String>>);

struct Fields<'a>(&'a mut String);
impl Visit for Fields<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        use std::fmt::Write;
        write!(self.0, "{}={value:?};", field.name()).unwrap();
    }
}

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        event.record(&mut Fields(&mut self.0.lock().unwrap()));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[test]
fn emitted_provenance_contains_correlation_and_signals_without_wire_content() {
    let reducer = super::tests::running();
    let record = super::tests::record(
        7,
        Direction::FromAgent,
        serde_json::json!({
            "id":3, "result":{"stopReason":"cancelled", "text":"private transcript",
            "_meta":{"bossCancellation":{"turnId":"native", "clientCancelRequested":true,
            "requestAborted":false, "sessionClosing":false, "secret":"private-credential"}}}
        }),
    );
    let capture = Capture::default();
    let redactor = CredentialRedactor::new("private-credential");
    tracing::subscriber::with_default(capture.clone(), || {
        Target::capture(&reducer).log(
            "generation",
            &redactor,
            6,
            "cancel_requested",
            Some(Initiator::ClientStop),
        );
        Target::capture(&reducer).log(
            "generation",
            &redactor,
            6,
            "cancel_requested",
            Some(Initiator::EnginePrompt),
        );
        observe_terminal(&reducer, &record, "generation", &redactor, true);
    });
    let output = capture.0.lock().unwrap();
    assert!(output.contains("client_stop"));
    assert!(output.contains("engine_prompt"));
    assert!(output.contains("native"));
    assert!(output.contains("wire_seq=7"));
    assert!(output.contains("matched_prompt=true"));
    assert!(output.contains("adapter_client_cancel=true"));
    assert!(output.contains("replay=true"));
    assert!(!output.contains("private transcript"));
    assert!(!output.contains("private-credential"));
    assert!(!output.contains("private prompt"));
}
