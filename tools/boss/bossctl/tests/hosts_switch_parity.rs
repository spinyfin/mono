use super::*;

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

fn redact_created_at(text: &str) -> String {
    const SAMPLE: &str = "1234567890";
    let mut out = String::new();
    let mut rest = text;
    while let Some(pos) = rest.find("created_at") {
        out.push_str(&rest[..pos]);
        out.push_str("created_at");
        rest = &rest[pos + "created_at".len()..];
        let skip = rest
            .bytes()
            .take_while(|byte| matches!(*byte, b':' | b' ' | b'"'))
            .count();
        out.push_str(&rest[..skip]);
        rest = &rest[skip..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits >= 10 {
            if &rest[..digits] == SAMPLE {
                out.push_str(SAMPLE);
            } else {
                out.push_str("<created_at>");
            }
            rest = &rest[digits..];
        }
    }
    out.push_str(rest);
    out
}

fn normalize_registration_time(output: &[u8], json: bool, db: &WorkDb, command: &[&str]) -> String {
    let text = String::from_utf8(output.to_vec()).unwrap();
    let text = if command[0] == "add" && db.get_host("new").unwrap().is_some() {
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
    } else {
        text
    };
    redact_created_at(&text)
}

fn cap_names(db: &WorkDb, id: &str) -> Vec<String> {
    let mut caps: Vec<String> = db
        .list_host_capabilities(id)
        .unwrap()
        .into_iter()
        .map(|cap| cap.capability)
        .collect();
    caps.sort();
    caps
}

fn assert_host_row_after(db: &WorkDb, command: &[&str]) {
    match command {
        ["add", "new", ..] => {
            let host = db.get_host("new").unwrap().expect("add must persist the host");
            assert_eq!(host.ssh_target.as_deref(), Some("user@new"));
            assert!(host.enabled, "added host starts enabled");
            if command.iter().any(|arg| *arg == "rack=north") {
                assert!(
                    cap_names(db, "new").iter().any(|cap| cap == "rack=north"),
                    "add --tag must persist the tag: {:?}",
                    cap_names(db, "new")
                );
            }
        }
        ["remove", "sample"] => {
            assert!(db.get_host("sample").unwrap().is_none(), "remove must delete the host");
        }
        ["enable", "sample"] => {
            assert!(db.get_host("sample").unwrap().unwrap().enabled);
        }
        ["disable", "sample"] => {
            assert!(!db.get_host("sample").unwrap().unwrap().enabled);
        }
        ["tag", "add", "sample", tag] => {
            assert!(
                cap_names(db, "sample").iter().any(|cap| cap == tag),
                "tag add must persist {tag}: {:?}",
                cap_names(db, "sample")
            );
        }
        ["tag", "remove", "sample", tag] => {
            assert!(
                !cap_names(db, "sample").iter().any(|cap| cap == *tag),
                "tag remove must drop {tag}: {:?}",
                cap_names(db, "sample")
            );
        }
        _ => {}
    }
}

#[tokio::test]
async fn every_host_command_goes_through_the_engine_api() {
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
    let mut recorded = String::new();
    for command in commands {
        let before = engine.reads();
        reset_host(&db);
        let text = run_hosts(&engine, dir.path(), command, false).await;
        let text_out = normalize_registration_time(&text.stdout, false, &db, command);
        assert_host_row_after(&db, command);
        reset_host(&db);
        let json = run_hosts(&engine, dir.path(), command, true).await;
        let json_out = normalize_registration_time(&json.stdout, true, &db, command);
        assert_host_row_after(&db, command);
        assert_eq!(
            engine.reads(),
            before + 2,
            "{command:?}: must go through the engine API"
        );
        let mut text_norm = text.clone();
        let mut json_norm = json.clone();
        text_norm.stdout = text_out.into_bytes();
        json_norm.stdout = json_out.into_bytes();
        append_recorded(
            &mut recorded,
            &command.join(" "),
            &text_norm,
            &json_norm,
            true,
            &|out: &str| out.to_owned(),
        );
    }
    assert_snapshot(&recorded, include_str!("snapshots/hosts.txt"), "hosts");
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
async fn host_domain_errors_exit_nonzero_without_stdout() {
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
    let mut recorded = String::new();
    for command in commands {
        reset_host(&db);
        let text = run_hosts(&engine, dir.path(), command, false).await;
        let json = run_hosts(&engine, dir.path(), command, true).await;
        append_recorded(&mut recorded, &command.join(" "), &text, &json, false, &|out: &str| {
            out.to_owned()
        });
    }
    assert_snapshot(&recorded, include_str!("snapshots/hosts_errors.txt"), "host-errors");
    engine.stop().await;
}
