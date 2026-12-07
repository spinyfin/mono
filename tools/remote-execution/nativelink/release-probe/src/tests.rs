use super::*;

fn completed(worker: &str, cached: bool, exit: i32) -> Operation {
    Operation {
        done: true,
        error: None,
        response: Some(prost_types::Any {
            type_url: "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse".into(),
            value: ExecuteResponse {
                result: Some(wire::ActionResult {
                    output_files: vec![wire::OutputFile {
                        path: "health".into(),
                        digest: blob(PAYLOAD.to_vec()).digest,
                    }],
                    exit_code: exit,
                    execution_metadata: Some(wire::Metadata { worker: worker.into() }),
                }),
                cached_result: cached,
                status: Some(wire::Status {
                    code: 0,
                    message: String::new(),
                }),
            }
            .encode_to_vec(),
        }),
    }
}

#[test]
fn only_a_successful_action_from_the_new_worker_proves_health() {
    assert!(verify(completed("mac-new", false, 0), "mac-new").is_ok());
    assert!(verify(completed("mac-old", false, 0), "mac-new").is_err());
    assert!(verify(completed("other-new", false, 0), "mac-new").is_err());
    assert!(verify(completed("mac-new", true, 0), "mac-new").is_err());
    assert!(verify(completed("mac-new", false, 1), "mac-new").is_err());
    assert!(verify(Operation::default(), "mac-new").is_err());
}

#[test]
fn health_inputs_are_content_addressed_and_host_pinned() {
    let (upload, execute) = request("anaplian", "macos");
    for value in &upload.requests {
        assert_eq!(blob(value.data.clone()).digest, value.digest);
    }
    let action = Action::decode(upload.requests[2].data.as_slice()).unwrap();
    assert_eq!(execute.action_digest, upload.requests[2].digest);
    assert!(action.do_not_cache && execute.skip_cache_lookup);
    let properties = action.platform.unwrap().properties;
    assert_eq!(properties[0].value, "macos");
    assert_eq!(properties[2].value, "anaplian");
}
