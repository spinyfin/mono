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
    let (upload, execute) = request("anaplian", "macos", None);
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

#[test]
fn fresh_executable_action_is_host_pinned_uncached_and_unique_per_run() {
    let fresh = |nonce: &str| FreshExecutables {
        count: 3,
        nonce: nonce.into(),
    };
    let (upload, execute) = request("anaplian", "macos", Some(&fresh("9-1")));
    for value in &upload.requests {
        assert_eq!(blob(value.data.clone()).digest, value.digest);
    }
    let action = Action::decode(upload.requests[2].data.as_slice()).unwrap();
    assert_eq!(execute.action_digest, upload.requests[2].digest);
    assert!(action.do_not_cache && execute.skip_cache_lookup);
    assert_eq!(action.timeout.unwrap().seconds, FRESH_ACTION_TIMEOUT_SECS);
    assert_eq!(action.platform.unwrap().properties[2].value, "anaplian");
    let command = Command::decode(upload.requests[0].data.as_slice()).unwrap();
    let script = command.arguments.last().unwrap();
    assert!(script.contains("-lt 3 ]"), "{script}");
    assert!(script.contains("assessment.9-1.$i"), "{script}");
    assert!(script.ends_with("/bin/cp input health"), "{script}");
    let other = request("anaplian", "macos", Some(&fresh("9-2"))).0;
    assert_ne!(upload.requests[0].digest, other.requests[0].digest);
}

#[test]
fn fresh_executable_arguments_are_validated() {
    let flag = |count: &str| vec!["--fresh-executables".to_owned(), count.to_owned()];
    assert_eq!(parse_fresh(&[]).unwrap(), None);
    let parsed = parse_fresh(&flag("200")).unwrap().unwrap();
    assert_eq!(parsed.count, 200);
    assert!(!parsed.nonce.is_empty());
    for bad in ["0", "5001", "many", "-1"] {
        assert!(parse_fresh(&flag(bad)).is_err(), "{bad}");
    }
    assert!(parse_fresh(&["--other".to_owned()]).is_err());
}
