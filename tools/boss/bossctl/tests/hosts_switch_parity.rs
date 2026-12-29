use super::*;
use boss_feature_flags::OPERATOR_HOST_PROVISIONING_FLAG;

fn reset_host(db: &WorkDb) {
    for id in ["sample", "new"] {
        if db.get_host(id).unwrap().is_some() {
            db.remove_host(id).unwrap();
        }
    }
    db.add_host("sample", "user@sample", 3, &["rack=west".into()]).unwrap();
    db.replace_auto_host_capabilities("sample", &["os=linux".into()])
        .unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE hosts SET created_at = '1234567890' WHERE id = 'sample'", [])
        .unwrap();
}

async fn run_hosts(engine: &Engine, root: &Path, command: &[&str], json: bool) -> std::process::Output {
    let mut args = vec!["--socket-path", engine.frontend.to_str().unwrap()];
    if json {
        args.push("--json");
    }
    args.push("hosts");
    args.extend_from_slice(command);
    args.extend(["--state-root", root.to_str().unwrap()]);
    // Exercise the real terminal provisioner without starting SSH: its existing
    // HOME-unset branch reports Skipped, also returned by the engine test double.
    bossctl_with_home(&args, &[], true).await
}

fn normalize_registration_time(output: &[u8], json: bool, db: &WorkDb, command: &[&str]) -> String {
    let text = String::from_utf8(output.to_vec()).unwrap();
    if command[0] != "add" {
        return text;
    }
    let created = db.get_host("new").unwrap().unwrap().created_at;
    assert!(created.parse::<i64>().is_ok(), "registration has a real timestamp");
    if json {
        let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["created_at"], created);
        value["created_at"] = "<registration time>".into();
        value.to_string()
    } else {
        assert!(text.contains(&format!("  created_at:  {created}")));
        text.replace(
            &format!("  created_at:  {created}"),
            "  created_at:  <registration time>",
        )
    }
}

#[tokio::test]
async fn every_host_command_matches_with_operator_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db.clone()).await;
    let commands: &[&[&str]] = &[
        &["list"],
        &["list", "--enabled"],
        &["show", "sample"],
        &["show", "missing"],
        &[
            "add",
            "new",
            "--ssh-target",
            "user@new",
            "--tag",
            "rack=north",
            "--skip-wrapper-push",
        ],
        &["add", "new", "--ssh-target", "user@new"],
        &["probe", "sample"],
        &["tag", "add", "sample", "rack=east"],
        &["tag", "remove", "sample", "rack=west"],
        &["enable", "sample"],
        &["disable", "sample"],
        &["remove", "sample"],
    ];
    for command in commands {
        for json in [false, true] {
            let mut outputs = Vec::new();
            let mut states = Vec::new();
            for on in [true, false] {
                reset_host(&db);
                engine.set_switch(on);
                let before = engine.reads();
                let output = run_hosts(&engine, dir.path(), command, json).await;
                assert!(
                    output.status.success(),
                    "{command:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                assert_eq!(
                    engine.reads(),
                    before + usize::from(on),
                    "{command:?}: engine selected only with switch on"
                );
                outputs.push(normalize_registration_time(&output.stdout, json, &db, command));
                let mut hosts = db.list_hosts().unwrap();
                for host in &mut hosts {
                    if host.id == "new" {
                        host.created_at.clear();
                    }
                }
                let caps: Vec<_> = hosts
                    .iter()
                    .map(|host| db.list_host_capabilities(&host.id).unwrap())
                    .collect();
                // Derived Debug includes every storage field without requiring
                // serialization on the database's internal value types.
                states.push(format!("{hosts:?} {caps:?}"));
            }
            assert_eq!(outputs[0], outputs[1], "{command:?}, json={json}");
            assert_eq!(states[0], states[1], "persisted state: {command:?}");
        }
    }
    engine.stop().await;
}

#[tokio::test]
async fn provisioning_switch_selects_terminal_add_and_probe_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db.clone()).await;
    for command in [
        &["add", "new", "--ssh-target", "user@new"][..],
        &["probe", "sample"][..],
    ] {
        let mut outputs = Vec::new();
        for on in [true, false] {
            reset_host(&db);
            engine.flags.set(OPERATOR_HOST_PROVISIONING_FLAG, on).unwrap();
            let before = engine.reads();
            let output = run_hosts(&engine, dir.path(), command, true).await;
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            assert_eq!(engine.reads(), before + usize::from(on));
            outputs.push(normalize_registration_time(&output.stdout, true, &db, command));
        }
        assert_eq!(outputs[0], outputs[1]);
    }
    let before = engine.reads();
    assert!(
        run_hosts(&engine, dir.path(), &["show", "sample"], true)
            .await
            .status
            .success()
    );
    assert_eq!(
        engine.reads(),
        before + 1,
        "provisioning switch leaves reads on the API"
    );
    engine.stop().await;
}

#[tokio::test]
async fn host_commands_do_not_fall_back_when_api_is_missing_or_unimplemented() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    reset_host(&db);
    let frontend = dir.path().join("engine.sock");
    let frontend_task = bind_dummy_frontend(&frontend).await;
    let commands: &[&[&str]] = &[
        &["list"],
        &["show", "sample"],
        &["add", "new", "--ssh-target", "user@new", "--skip-wrapper-push"],
        &["probe", "sample"],
        &["tag", "add", "sample", "new=tag"],
        &["tag", "remove", "sample", "rack=west"],
        &["enable", "sample"],
        &["disable", "sample"],
        &["remove", "sample"],
    ];
    for unimplemented in [false, true] {
        let server = if unimplemented {
            let listener = tokio::net::UnixListener::bind(dir.path().join("engine.grpc.sock")).unwrap();
            Some(tokio::spawn(
                tonic::transport::Server::builder()
                    .add_routes(tonic::service::Routes::builder().routes())
                    .serve_with_incoming(UnixListenerStream::new(listener)),
            ))
        } else {
            None
        };
        for command in commands {
            let args = [
                &["--socket-path", frontend.to_str().unwrap(), "hosts"][..],
                command,
                &["--state-root", dir.path().to_str().unwrap()][..],
            ]
            .concat();
            let output = bossctl_with_home(&args, &[], true).await;
            assert!(!output.status.success() && output.stdout.is_empty(), "{command:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains(if unimplemented {
                    "older than this bossctl"
                } else {
                    "missing or unavailable"
                }),
                "{stderr}"
            );
        }
        if let Some(server) = server {
            server.abort();
        }
    }
    assert!(db.get_host("new").unwrap().is_none());
    assert!(db.get_host("sample").unwrap().unwrap().enabled);
    let caps = db.list_host_capabilities("sample").unwrap();
    assert!(caps.iter().any(|cap| cap.capability == "rack=west"));
    assert!(!caps.iter().any(|cap| cap.capability == "new=tag"));
    frontend_task.abort();
}

#[tokio::test]
async fn host_domain_errors_keep_their_text_and_exit_status_with_switch_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let db = WorkDb::open(dir.path().join("state.db")).unwrap();
    let engine = Engine::start(dir.path(), db.clone()).await;
    let commands: &[&[&str]] = &[
        &["add", "sample", "--ssh-target", "user@sample", "--skip-wrapper-push"],
        &["remove", "local"],
        &["remove", "missing"],
        &["probe", "missing"],
        &["disable", "missing"],
        &["enable", "missing"],
        &["tag", "remove", "sample", "os=linux"],
    ];
    for command in commands {
        let mut results = Vec::new();
        for on in [true, false] {
            reset_host(&db);
            engine.set_switch(on);
            let output = run_hosts(&engine, dir.path(), command, true).await;
            assert!(!output.status.success() && output.stdout.is_empty());
            results.push((output.status.code(), output.stderr));
        }
        assert_eq!(results[0], results[1], "{command:?}");
    }
    engine.stop().await;
}
