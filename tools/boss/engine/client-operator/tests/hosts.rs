use super::*;
use boss_feature_flags::OPERATOR_HOST_PROVISIONING_FLAG;
use boss_protocol::WrapperPushOutcome;
use boss_protocol_client_convert::wrapper_push_from_proto;
use boss_protocol_client_operator::v1::*;

fn add(id: &str, skip_wrapper_push: bool) -> AddHostRequest {
    AddHostRequest {
        id: id.into(),
        ssh_target: "user@host".into(),
        pool_size: 3,
        tags: vec!["rack=west".into()],
        skip_wrapper_push,
    }
}

#[tokio::test]
async fn hosts_crud_and_provisioning_preserve_registry_state() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut client = clients.hosts;
    let added = client
        .add_host(req(add("remote", false), None))
        .await
        .unwrap()
        .into_inner();
    let host = added.host.unwrap();
    assert!(host.enabled && host.last_seen_at.is_some());
    assert!(
        host.capabilities
            .iter()
            .any(|cap| cap.capability == "rack=west" && cap.source == "user")
    );
    assert!(
        host.capabilities
            .iter()
            .any(|cap| cap.capability == "os=linux" && cap.source == "auto")
    );
    assert_eq!(
        wrapper_push_from_proto(added.wrapper_push.unwrap()).unwrap(),
        WrapperPushOutcome::Ok {
            version: "engine-wrapper-version".into(),
            capabilities: vec!["os=linux".into()],
        }
    );
    let duplicate = client.add_host(req(add("remote", false), None)).await.unwrap_err();
    assert!(duplicate.message().contains("already exists"));
    client
        .set_host_enabled(req(
            SetHostEnabledRequest {
                id: "remote".into(),
                enabled: false,
            },
            None,
        ))
        .await
        .unwrap();
    let enabled = client
        .list_hosts(req(ListHostsRequest { only_enabled: true }, None))
        .await
        .unwrap()
        .into_inner();
    assert!(!enabled.hosts.iter().any(|host| host.id == "remote"));
    let all = client
        .list_hosts(req(ListHostsRequest { only_enabled: false }, None))
        .await
        .unwrap()
        .into_inner();
    assert!(all.hosts.iter().any(|host| host.id == "remote" && !host.enabled));
    client
        .update_host_tags(req(
            UpdateHostTagsRequest {
                id: "remote".into(),
                add: vec!["rack=east".into()],
                remove: vec!["rack=west".into()],
            },
            None,
        ))
        .await
        .unwrap();
    let protected = client
        .update_host_tags(req(
            UpdateHostTagsRequest {
                id: "remote".into(),
                add: Vec::new(),
                remove: vec!["os=linux".into()],
            },
            None,
        ))
        .await
        .unwrap_err();
    assert!(
        protected
            .message()
            .contains("auto-discovered and cannot be removed manually")
    );
    let host = client
        .get_host(req(GetHostRequest { id: "remote".into() }, None))
        .await
        .unwrap()
        .into_inner()
        .host
        .unwrap();
    assert!(!host.capabilities.iter().any(|cap| cap.capability == "rack=west"));
    assert!(
        host.capabilities
            .iter()
            .any(|cap| cap.capability == "rack=east" && cap.source == "user")
    );
    assert!(
        host.capabilities
            .iter()
            .any(|cap| cap.capability == "os=linux" && cap.source == "auto")
    );

    *clients.hooks.provisioning.lock().unwrap() = WrapperPushOutcome::Failed {
        kind: "connection_lost".into(),
        detail: "SSH refused".into(),
    };
    let failed = client
        .probe_host(req(ProbeHostRequest { id: "remote".into() }, None))
        .await
        .unwrap()
        .into_inner();
    let host = failed.host.unwrap();
    assert!(!host.enabled);
    assert_eq!(host.last_error_text.as_deref(), Some("SSH refused"));
    assert!(
        matches!(wrapper_push_from_proto(failed.wrapper_push.unwrap()).unwrap(), WrapperPushOutcome::Failed { kind, .. } if kind == "connection_lost")
    );
    fixture
        .db
        .record_host_dispatch_failure("remote", "old failure")
        .unwrap();
    *clients.hooks.provisioning.lock().unwrap() = WrapperPushOutcome::Ok {
        version: "new-version".into(),
        capabilities: vec!["arch=arm64".into()],
    };
    let recovered = client
        .probe_host(req(ProbeHostRequest { id: "remote".into() }, None))
        .await
        .unwrap()
        .into_inner()
        .host
        .unwrap();
    assert!(recovered.enabled && recovered.last_seen_at.is_some());
    assert_eq!(recovered.last_error_text, None);
    assert_eq!(recovered.consecutive_failures, 0);
    assert!(!recovered.capabilities.iter().any(|cap| cap.capability == "os=linux"));
    assert!(recovered.capabilities.iter().any(|cap| cap.capability == "rack=east"));

    let skipped = client
        .add_host(req(add("offline", true), None))
        .await
        .unwrap()
        .into_inner();
    assert!(skipped.wrapper_push.is_none());
    assert!(skipped.host.unwrap().last_seen_at.is_none());
    client
        .remove_host(req(RemoveHostRequest { id: "remote".into() }, None))
        .await
        .unwrap();
    assert!(
        client
            .get_host(req(GetHostRequest { id: "remote".into() }, None))
            .await
            .unwrap()
            .into_inner()
            .host
            .is_none()
    );
    assert!(
        client
            .remove_host(req(RemoveHostRequest { id: "local".into() }, None))
            .await
            .is_err()
    );
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn provisioning_switch_refuses_before_mutation_and_leaves_other_host_operations_live() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut client = clients.hosts;
    assert!(fixture.flags.is_enabled(OPERATOR_HOST_PROVISIONING_FLAG));
    fixture.db.add_host("existing", "user@host", 1, &[]).unwrap();
    fixture.flags.set(OPERATOR_HOST_PROVISIONING_FLAG, false).unwrap();
    for skip in [true, false] {
        let status = client.add_host(req(add("new", skip), None)).await.unwrap_err();
        assert_eq!(status.code(), Code::FailedPrecondition);
        assert_eq!(
            status.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
            OPERATOR_HOST_PROVISIONING_FLAG
        );
        assert!(fixture.db.get_host("new").unwrap().is_none());
    }
    let status = client
        .probe_host(req(ProbeHostRequest { id: "existing".into() }, None))
        .await
        .unwrap_err();
    assert_eq!(
        status.metadata().get(DISABLED_FLAG_TRAILER).unwrap(),
        OPERATOR_HOST_PROVISIONING_FLAG
    );
    assert!(fixture.db.get_host("existing").unwrap().unwrap().last_seen_at.is_none());
    client
        .set_host_enabled(req(
            SetHostEnabledRequest {
                id: "existing".into(),
                enabled: false,
            },
            None,
        ))
        .await
        .unwrap();
    assert!(!fixture.db.get_host("existing").unwrap().unwrap().enabled);
    fixture.server.shutdown().await;
}

#[tokio::test]
async fn workers_and_background_mutations_are_refused_even_when_switches_are_off() {
    for (class, bg_pid) in [
        (LocalPeerClass::Worker, None),
        (LocalPeerClass::Coordinator, Some(std::process::id() as i32)),
    ] {
        let (fixture, clients) = Fixture::start(class, bg_pid).await;
        let mut client = clients.hosts;
        for enabled in [true, false] {
            fixture.flags.set(CLIENT_OPERATOR_API_FLAG, enabled).unwrap();
            fixture.flags.set(OPERATOR_HOST_PROVISIONING_FLAG, enabled).unwrap();
            assert_eq!(
                client
                    .add_host(req(add("denied", false), None))
                    .await
                    .unwrap_err()
                    .code(),
                Code::PermissionDenied
            );
            assert_eq!(
                client
                    .probe_host(req(ProbeHostRequest { id: "denied".into() }, None))
                    .await
                    .unwrap_err()
                    .code(),
                Code::PermissionDenied
            );
            assert!(fixture.db.get_host("denied").unwrap().is_none());
        }
        fixture.server.shutdown().await;
    }
}

#[tokio::test]
async fn handler_admission_refusal_returns_permission_denied_without_writing() {
    let (fixture, clients) = Fixture::start(LocalPeerClass::Operator, None).await;
    let mut client = clients.hosts;
    fixture
        .db
        .add_host("existing", "user@host", 1, &["keep".into()])
        .unwrap();

    *clients.hooks.admit_denial.lock().unwrap() = Some(Box::new(|request| match request {
        FrontendRequest::ListHosts
        | FrontendRequest::GetHost { .. }
        | FrontendRequest::AddHost { .. }
        | FrontendRequest::SetHostEnabled { .. }
        | FrontendRequest::RemoveHost { .. }
        | FrontendRequest::RemoveHostTag { .. } => Some("carried request denied".into()),
        // Allow AddHostTag so UpdateHostTags only fails on the later RemoveHostTag admission.
        _ => None,
    }));

    assert_eq!(
        client
            .list_hosts(req(ListHostsRequest { only_enabled: false }, None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        client
            .get_host(req(GetHostRequest { id: "existing".into() }, None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        client
            .add_host(req(add("denied-add", true), None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert!(fixture.db.get_host("denied-add").unwrap().is_none());

    assert_eq!(
        client
            .set_host_enabled(req(
                SetHostEnabledRequest {
                    id: "existing".into(),
                    enabled: false,
                },
                None,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert!(fixture.db.get_host("existing").unwrap().unwrap().enabled);

    assert_eq!(
        client
            .remove_host(req(RemoveHostRequest { id: "existing".into() }, None))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    assert!(fixture.db.get_host("existing").unwrap().is_some());

    assert_eq!(
        client
            .update_host_tags(req(
                UpdateHostTagsRequest {
                    id: "existing".into(),
                    add: vec!["should-not-write".into()],
                    remove: vec!["keep".into()],
                },
                None,
            ))
            .await
            .unwrap_err()
            .code(),
        Code::PermissionDenied
    );
    let caps = fixture.db.list_host_capabilities("existing").unwrap();
    assert!(caps.iter().any(|cap| cap.capability == "keep"));
    assert!(!caps.iter().any(|cap| cap.capability == "should-not-write"));

    fixture.server.shutdown().await;
}

#[test]
fn host_error_preserves_anyhow_error_chain() {
    let err = anyhow::anyhow!("sqlite busy").context("add_host: re-query after insert");
    let status = boss_client_operator::host_lifecycle::host_error(err);
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert!(
        status.message().contains("add_host: re-query after insert"),
        "{}",
        status.message()
    );
    assert!(status.message().contains("sqlite busy"), "{}", status.message());
}
