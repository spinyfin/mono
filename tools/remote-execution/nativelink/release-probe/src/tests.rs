use super::*;

fn completed_as(worker: &str, cached: bool, exit: i32, path: &str, content: Vec<u8>) -> Operation {
    Operation {
        done: true,
        error: None,
        response: Some(prost_types::Any {
            type_url: "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse".into(),
            value: ExecuteResponse {
                result: Some(wire::ActionResult {
                    output_files: vec![wire::OutputFile {
                        path: path.into(),
                        digest: blob(content).digest,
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

fn completed(worker: &str, cached: bool, exit: i32) -> Operation {
    completed_as(worker, cached, exit, "health", PAYLOAD.to_vec())
}

#[test]
fn only_a_successful_action_from_the_new_worker_proves_health() {
    assert!(verify(completed("mac-new", false, 0), "mac-new", Kind::Health).is_ok());
    assert!(verify(completed("mac-old", false, 0), "mac-new", Kind::Health).is_err());
    assert!(verify(completed("other-new", false, 0), "mac-new", Kind::Health).is_err());
    assert!(verify(completed("mac-new", true, 0), "mac-new", Kind::Health).is_err());
    assert!(verify(completed("mac-new", false, 1), "mac-new", Kind::Health).is_err());
    assert!(verify(Operation::default(), "mac-new", Kind::Health).is_err());
}

#[test]
fn health_inputs_are_content_addressed_and_host_pinned() {
    let (upload, execute) = request("anaplian", "macos", Kind::Health);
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
fn fresh_executable_action_proves_the_whole_batch_ran_on_the_named_worker() {
    let kind = Kind::FreshExecutables(100);
    let ok = || completed_as("mac-new", false, 0, "batch-done", b"100\n".to_vec());
    assert!(verify(ok(), "mac-new", kind).is_ok());
    assert!(verify(ok(), "mac-old", kind).is_err());
    // A health result, or a batch that stopped early, is not the batch.
    assert!(verify(completed("mac-new", false, 0), "mac-new", kind).is_err());
    let short = completed_as("mac-new", false, 0, "batch-done", b"99\n".to_vec());
    assert!(verify(short, "mac-new", kind).is_err());
    assert!(
        verify(
            completed_as("mac-new", false, 1, "batch-done", b"100\n".to_vec()),
            "mac-new",
            kind
        )
        .is_err()
    );

    let (upload, execute) = request("anaplian", "macos", kind);
    let action = Action::decode(upload.requests[2].data.as_slice()).unwrap();
    assert_eq!(execute.action_digest, upload.requests[2].digest);
    assert!(action.do_not_cache && execute.skip_cache_lookup);
    let command = Command::decode(upload.requests[0].data.as_slice()).unwrap();
    assert_eq!(command.output_paths, vec!["batch-done".to_string()]);
    let script = &command.arguments[2];
    assert!(script.contains("-lt 100 ") && script.contains("echo 100 > batch-done"));
    assert!(script.contains("/usr/bin/codesign -f -s - -i"));
}

#[test]
fn arguments_select_the_action_and_reject_nonsense() {
    let args = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
    let plain = args(&["http://127.0.0.1:19782", "anaplian", "macos", "worker"]);
    assert_eq!(parse_args(&plain).unwrap().0, Kind::Health);
    let batch = args(&[
        "--fresh-executables",
        "100",
        "http://127.0.0.1:19782",
        "anaplian",
        "macos",
        "worker",
    ]);
    assert_eq!(parse_args(&batch).unwrap().0, Kind::FreshExecutables(100));
    assert!(parse_args(&args(&["--fresh-executables", "0", "e", "h", "macos", "w"])).is_err());
    assert!(parse_args(&args(&["--fresh-executables", "x", "e", "h", "macos", "w"])).is_err());
    assert!(parse_args(&args(&["--fresh-executables", "5", "e", "h", "linux", "w"])).is_err());
    assert!(parse_args(&args(&["e", "h", "macos"])).is_err());
}

fn uploaded(digest: Option<Digest>, code: Option<i32>, message: &str) -> wire::UploadedBlob {
    wire::UploadedBlob {
        digest,
        status: code.map(|code| wire::Status {
            code,
            message: message.into(),
        }),
    }
}

#[test]
fn upload_check_names_each_unacknowledged_blob_and_its_status() {
    let (upload, _) = request("anaplian", "macos", Kind::Health);
    let expected: Vec<_> = upload.requests.iter().map(|b| b.digest.clone()).collect();
    let all_ok: Vec<_> = expected.iter().map(|d| uploaded(d.clone(), Some(0), "")).collect();
    assert!(check_upload(&expected, &all_ok).is_ok());

    let enospc = "No space left on device (os error 28) : Failed to rename temp file to final path";
    let mut rows = all_ok.clone();
    rows[1] = uploaded(expected[1].clone(), Some(13), enospc);
    rows[2] = uploaded(expected[2].clone(), None, "");
    rows.pop();
    let error = check_upload(&expected, &rows).unwrap_err().to_string();
    let named = |i: usize| {
        let digest = expected[i].as_ref().unwrap();
        format!("{}/{}", digest.hash, digest.size_bytes)
    };
    assert!(error.starts_with("CAS upload did not acknowledge every health-action input (3 of 4 rows returned)"));
    assert!(error.contains(&format!("{}: code=13 message={enospc:?}", named(1))));
    assert!(error.contains(&format!("{}: no status", named(2))));
    assert!(error.contains(&format!("{}: missing from the response", named(3))));
    assert!(!error.contains(&named(0)));
}

#[test]
fn upload_check_rejects_rows_for_blobs_that_were_not_sent() {
    let (upload, _) = request("anaplian", "macos", Kind::Health);
    let expected: Vec<_> = upload.requests.iter().map(|b| b.digest.clone()).collect();
    let mut rows: Vec<_> = expected.iter().map(|d| uploaded(d.clone(), Some(0), "")).collect();
    rows.push(uploaded(blob(b"other".to_vec()).digest, Some(0), ""));
    let error = check_upload(&expected, &rows).unwrap_err().to_string();
    assert!(error.contains("not a health-action input"));
}
