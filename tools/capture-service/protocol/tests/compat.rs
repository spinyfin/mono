use capture_protocol::plan::{Argument, CapturePlan, required_modes};
use capture_protocol::v1::{HealthResponse, Job, JobReference, SlotState, job_reference};
use prost::Message;
use serde_json::{Value, json};

fn plan() -> Value {
    json!({
        "version": 1,
        "build": {"targets": ["//app:app"], "argv": ["--jobs=2"], "artifacts": {
            "app": {"target": "//app:app", "kind": "executable", "path": "app"}
        }},
        "fixtures": [{"name": "engine", "timeout_ms": 1000, "command": {
            "executable": {"kind": "path", "root": "workspace", "path": "fixtures/start"},
            "cwd": ".", "argv": [{"kind": "fixture_socket", "fixture": "engine"}]
        }}],
        "states": [{"name": "empty", "app": {
            "executable": {"kind": "path", "root": "artifacts", "path": "app"},
            "cwd": ".", "env": {"LANG": "en_US.UTF-8"}, "argv": [
                {"kind": "literal", "value": "--capture-to"},
                {"kind": "path", "root": "output", "path": "empty.png"},
                {"kind": "literal", "value": "$(touch never-executed)"}
            ]
        }, "capture": {"mode": "app_produced"}, "output_png": "empty.png", "timeout_ms": 1000}]
    })
}

fn decode(value: &Value) -> Result<CapturePlan, capture_protocol::plan::PlanError> {
    CapturePlan::decode(&serde_json::to_vec(value).unwrap())
}

#[test]
fn plan_round_trip_preserves_literal_argv_and_structured_paths() {
    let decoded = decode(&plan()).unwrap();
    assert_eq!(decode(&serde_json::to_value(&decoded).unwrap()).unwrap(), decoded);
    assert_eq!(
        decoded.states[0].app.argv[2],
        Argument::Literal {
            value: "$(touch never-executed)".into()
        }
    );
    let mut window = plan();
    window["states"][0]["capture"] = json!({"mode": "window", "driver": window["fixtures"][0]["command"], "window": {"kind": "exact_title", "value": "Fixture"}});
    decode(&window).unwrap();
}

#[test]
fn rejects_future_versions_unknown_fields_and_unsafe_execution() {
    for (pointer, bad) in [
        ("/version", json!(2)),
        ("/states/0/app/cwd", json!("../outside")),
        (
            "/states/0/app/executable",
            json!({"kind": "literal", "value": "sh -c evil"}),
        ),
        ("/states/0/app/argv/1/path", json!("/tmp/escape")),
        ("/states/0/app/argv/1/path", json!("a/../../escape")),
        ("/states/0/app/argv/1/path", json!("C:\\escape")),
        (
            "/states/0/app/argv/1",
            json!({"kind": "fixture_socket", "fixture": "missing"}),
        ),
        ("/states/0/timeout_ms", json!(0)),
        ("/states/0/output_png", json!("../escape.png")),
        ("/states/0/output_png", json!("image.jpg")),
        ("/build/argv", json!(["--remote_accept_cached=false"])),
        ("/build/argv", json!(["--action_env=TOKEN=secret"])),
        ("/build/artifacts/app/path", json!("../app")),
        ("/build/targets", json!([])),
        ("/states", json!([])),
    ] {
        let mut value = plan();
        *value.pointer_mut(pointer).unwrap() = bad;
        assert!(decode(&value).is_err(), "accepted {pointer}: {value}");
    }
    let mut unknown = plan();
    unknown["shell"] = json!("echo ignored?");
    assert!(decode(&unknown).is_err());
    assert!(CapturePlan::decode(&vec![b' '; capture_protocol::MAX_PLAN_BYTES + 1]).is_err());
}

#[test]
fn refuses_secrets_service_controls_and_duplicate_outputs() {
    for key in [
        "GITHUB_TOKEN",
        "SSH_AUTH_SOCK",
        "AWS_SECRET_ACCESS_KEY",
        "CAPTURE_TLS_KEY",
        "BOSS_EVENTS_SOCKET",
        "BOSS_ENGINE_AUTOSTART",
        "DYLD_INSERT_LIBRARIES",
        "UNREVIEWED_APP_SETTING",
    ] {
        let mut value = plan();
        value["states"][0]["app"]["env"][key] = json!("secret");
        assert!(decode(&value).is_err(), "accepted {key}");
    }
    let mut value = plan();
    let mut second = value["states"][0].clone();
    second["name"] = json!("different");
    value["states"].as_array_mut().unwrap().push(second);
    assert!(decode(&value).is_err());
}

#[test]
fn validates_app_reuse_across_capture_modes() {
    let window_capture = |p: &Value| {
        json!({
            "mode": "window",
            "driver": p["fixtures"][0]["command"],
            "window": {"kind": "exact_title", "value": "Fixture"}
        })
    };

    // Reject: AppProduced followed by Window with reuse_previous_app=true.
    let mut after_app_produced = plan();
    let mut second = after_app_produced["states"][0].clone();
    second["name"] = json!("second");
    second["output_png"] = json!("second.png");
    second["reuse_previous_app"] = json!(true);
    second["capture"] = window_capture(&after_app_produced);
    after_app_produced["states"].as_array_mut().unwrap().push(second);
    assert!(decode(&after_app_produced).is_err());

    // Accept: Window followed by Window with reuse_previous_app=true, matching app, distinct outputs.
    let mut window_reuse = plan();
    window_reuse["states"][0]["capture"] = window_capture(&window_reuse);
    let mut second = window_reuse["states"][0].clone();
    second["name"] = json!("second");
    second["output_png"] = json!("second.png");
    second["reuse_previous_app"] = json!(true);
    window_reuse["states"].as_array_mut().unwrap().push(second);
    let decoded = decode(&window_reuse).unwrap();
    assert_eq!(decoded.states.len(), 2);
    assert!(decoded.states[1].reuse_previous_app);

    // Reject: Window followed by AppProduced with reuse_previous_app=true.
    let mut into_app_produced = window_reuse.clone();
    into_app_produced["states"][1]["capture"] = json!({"mode": "app_produced"});
    assert!(decode(&into_app_produced).is_err());

    // Reject: Window followed by Window with reuse_previous_app=true and different app command.
    let mut changed_app = window_reuse;
    changed_app["states"][1]["app"]["argv"][0]["value"] = json!("--different");
    assert!(decode(&changed_app).is_err());
}

#[test]
fn required_modes_include_fixtures_window_and_app_reuse() {
    assert_eq!(
        required_modes(&decode(&plan()).unwrap()),
        vec!["fixtures/1", "app-produced-capture/1"]
    );

    let mut window = plan();
    window["states"][0]["capture"] = json!({
        "mode": "window",
        "driver": window["fixtures"][0]["command"],
        "window": {"kind": "exact_title", "value": "Fixture"}
    });
    let mut second = window["states"][0].clone();
    second["name"] = json!("second");
    second["output_png"] = json!("second.png");
    second["reuse_previous_app"] = json!(true);
    window["states"].as_array_mut().unwrap().push(second);
    assert_eq!(
        required_modes(&decode(&window).unwrap()),
        vec!["fixtures/1", "window-capture/1", "app-reuse/1"]
    );

    let mut plain = plan();
    plain.as_object_mut().unwrap().remove("fixtures");
    plain["states"][0]["app"]["argv"] = json!([{"kind": "literal", "value": "--capture-to"}]);
    assert_eq!(required_modes(&decode(&plain).unwrap()), vec!["app-produced-capture/1"]);
}

#[test]
fn old_health_bytes_and_unknown_fields_remain_readable() {
    // A v1 peer that only knows service_version and ready.
    let mut wire = vec![0x0a, 3, b'1', b'.', b'0', 0x10, 1];
    wire.extend_from_slice(&[0xa0, 0x06, 0x01]); // unknown field 100
    let health = HealthResponse::decode(wire.as_slice()).unwrap();
    assert_eq!(health.service_version, "1.0");
    assert!(health.ready);
    assert!(!health.compatible); // absence must not claim negotiation succeeded
    assert!(health.limits.is_none());
    assert_eq!(health.slot(), SlotState::Unspecified);
}

#[test]
fn unknown_job_states_and_reference_variants_never_look_successful() {
    let job = Job::decode([0x18, 0xe7, 0x07].as_slice()).unwrap();
    assert_eq!(job.state, 999);
    assert!(!job.cleanup_verified);
    assert_eq!(Job::decode(job.encode_to_vec().as_slice()).unwrap().state, 999);
    let unknown = JobReference::decode([0x1a, 1, b'x'].as_slice()).unwrap();
    assert!(unknown.key.is_none());
    let by_request = JobReference::decode([0x12, 1, b'r'].as_slice()).unwrap();
    assert_eq!(by_request.key, Some(job_reference::Key::RequestUuid("r".into())));
}
