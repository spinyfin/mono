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

#[test]
fn cas_health_requires_the_written_blob_and_finds_it() {
    let expected = blob(PAYLOAD.to_vec());
    let digest = expected.digest.clone().unwrap();
    let good = ReadResponse {
        digest: Some(digest.clone()),
        data: expected.data.clone(),
        compressor: 0,
        status: Some(wire::Status {
            code: 0,
            message: String::new(),
        }),
    };
    assert!(verify_cas_read(&expected, std::slice::from_ref(&good)).is_ok());
    assert!(verify_found(&[], &digest).is_ok());

    let mut wrong = good.clone();
    wrong.data = b"different".to_vec();
    assert!(verify_cas_read(&expected, &[wrong]).is_err());
    assert!(verify_found(std::slice::from_ref(&digest), &digest).is_err());
}

#[test]
fn cas_reads_decode_reapi_status_and_compressor_fields() {
    // Protobuf wire fixtures encoded directly from REAPI v2's
    // BatchReadBlobsResponse.Response schema: digest=1, data=2,
    // google.rpc.Status status=3, Compressor.Value compressor=4.
    // These deliberately do not use ReadResponse to encode the fixtures.
    let expected = Blob {
        digest: Some(Digest {
            hash: "a".into(),
            size_bytes: 1,
        }),
        data: b"x".to_vec(),
    };
    let missing = BatchReadBlobsResponse::decode(
        &b"\x0a\x17\x0a\x05\x0a\x01a\x10\x01\x12\x01x\x1a\x0b\x08\x05\x12\x07missing"[..],
    )
    .unwrap();
    let error = verify_cas_read(&expected, &missing.responses).unwrap_err().to_string();
    assert!(error.contains("CAS read failed"), "{error}");
    assert!(error.contains("missing"), "{error}");

    // OK status can carry a message; it is not a compressor string.
    let ok =
        BatchReadBlobsResponse::decode(&b"\x0a\x10\x0a\x05\x0a\x01a\x10\x01\x12\x01x\x1a\x04\x12\x02ok"[..]).unwrap();
    assert!(verify_cas_read(&expected, &ok.responses).is_ok());
    let zstd = BatchReadBlobsResponse::decode(&b"\x0a\x0c\x0a\x05\x0a\x01a\x10\x01\x12\x01x\x20\x01"[..]).unwrap();
    let error = verify_cas_read(&expected, &zstd.responses).unwrap_err().to_string();
    assert!(error.contains("unexpected CAS read compressor: 1"), "{error}");
}

#[test]
fn find_missing_encodes_the_reapi_digest_function_tag() {
    let request = FindMissingBlobsRequest {
        instance_name: String::new(),
        blob_digests: vec![],
        digest_function: 1,
    };
    assert_eq!(request.encode_to_vec(), b"\x18\x01");
}
