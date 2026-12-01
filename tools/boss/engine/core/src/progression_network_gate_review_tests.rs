#[tokio::test]
async fn resource_links_on_the_failing_line_never_confirm_recovery() {
    for error in ["connection timed out", "DNS resolution failed", "TLS handshake failed"] {
        let fx = fx();
        let item = fx.failed(
            "Failure with context",
            &format!("Revision for https://github.com/acme/repo/pull/12: {error}"),
        );
        let (gated, _) = fx.pass(NOW).await;
        assert!(gated.cleared.contains(&item));
        assert_eq!(gated.retried, 0);
        assert_eq!(fx.prober.calls(), 0);
    }
    let fx = fx();
    let item = fx.failed("Service failure", "Revision for https://github.com/acme/repo/pull/12: curl https://service.example.net/status failed: connection timed out");
    fx.pass(NOW).await;
    assert_eq!(fx.prober.probed("https://github.com:443"), 0);
    assert_eq!(fx.prober.probed("https://service.example.net:443"), 1);
    assert_eq!(
        fx.db.progression_network_record(&item).unwrap().unwrap().endpoint,
        "https://service.example.net:443"
    );
}

#[tokio::test]
async fn registered_drivers_resolve_model_failures_despite_a_pr_link() {
    let registry = boss_engine_driver::DriverRegistry::shared();
    for slug in registry.slugs() {
        let fx = fx();
        let item = fx.failed(
            "Model service failure",
            "Revision for https://github.com/acme/repo/pull/12: API Error: Can't reach the API server (ENOTFOUND)",
        );
        fx.sql(
            "UPDATE work_executions SET driver = ?1 WHERE work_item_id = ?2",
            rusqlite::params![slug, item],
        );
        let expected = Endpoint::parse(&registry.get(slug).unwrap().model_api_base_url(&|_| None).unwrap()).unwrap();
        fx.pass(NOW).await;
        assert_eq!(fx.prober.probed(&expected.key()), 1, "{slug}");
        assert_eq!(fx.prober.probed("https://github.com:443"), 0);
    }
    for (slug, variable) in [
        ("claude", "ANTHROPIC_BASE_URL"),
        ("codex", "OPENAI_BASE_URL"),
        ("grok", "GROK_CLI_CHAT_PROXY_BASE_URL"),
    ] {
        assert_eq!(
            registry
                .get(slug)
                .unwrap()
                .model_api_base_url(&|name| (name == variable).then(|| "https://proxy.example.net".into()))
                .as_deref(),
            Some("https://proxy.example.net")
        );
    }
}

#[tokio::test]
async fn an_unconfigured_grpc_host_receives_no_executor_credentials() {
    let fx = fx_with_source(
        NetworkGateConfig::default(),
        Arc::new(|_, _| {
            Some(BazelRemoteEndpoints {
                executor: Endpoint::parse(HUB),
                instance_name: "private-instance".into(),
                executor_headers: boss_engine_network_verification::RemoteHeaders::from_pairs([(
                    "authorization".into(),
                    "private-token".into(),
                )]),
                ..BazelRemoteEndpoints::default()
            })
        }),
    );
    fx.failed(
        "Another executor",
        "bazel test //...\nremote execution capabilities: grpcs://other.example.net:443 connection timed out",
    );
    fx.pass(NOW).await;
    assert_eq!(
        fx.prober.options_for("grpcs://other.example.net:443"),
        [ProbeOptions::default()]
    );
}

#[tokio::test]
async fn application_probe_sharing_and_storage_require_matching_request_options() {
    let fx = fx();
    let endpoint = Endpoint::parse(HUB).unwrap();
    let options = [
        ProbeOptions {
            instance_name: "first".into(),
            ..ProbeOptions::default()
        },
        ProbeOptions {
            instance_name: "second".into(),
            ..ProbeOptions::default()
        },
        ProbeOptions {
            instance_name: "first".into(),
            headers: vec![("authorization".into(), "different-secret".into())],
        },
    ];
    let mut book = ProbeBook::new();
    let mut fresh = 0;
    fx.prober
        .request_options_failing
        .lock()
        .unwrap()
        .insert(probe_key(&endpoint, &options[1]));
    fx.prober
        .request_options_failing
        .lock()
        .unwrap()
        .insert(probe_key(&endpoint, &options[2]));
    fx.gate
        .shared_probes(
            &fx.db,
            options.iter().map(|option| (&endpoint, option)).collect(),
            NOW,
            &mut book,
            &mut fresh,
        )
        .await;
    assert_eq!(fresh, 3);
    assert_eq!(book.len(), 3);
    assert!(book[&probe_key(&endpoint, &options[0])].as_ref().unwrap().reachable());
    assert!(!book[&probe_key(&endpoint, &options[1])].as_ref().unwrap().reachable());
    assert!(!book[&probe_key(&endpoint, &options[2])].as_ref().unwrap().reachable());
    assert_eq!(fx.prober.options_for(HUB).len(), 3);
    for option in &options {
        let key = probe_key(&endpoint, option);
        assert!(!key.contains("different-secret"));
        let stored = fx.db.network_probe_result("local", &key).unwrap().unwrap();
        assert!(!stored.evidence_json.contains("different-secret"));
    }
    book.clear();
    fx.gate
        .shared_probes(
            &fx.db,
            options.iter().map(|option| (&endpoint, option)).collect(),
            NOW + 1,
            &mut book,
            &mut fresh,
        )
        .await;
    assert_eq!(fresh, 3, "matching stored results are reused");
    assert!(book[&probe_key(&endpoint, &options[0])].as_ref().unwrap().reachable());
    assert!(!book[&probe_key(&endpoint, &options[1])].as_ref().unwrap().reachable());
    assert!(!book[&probe_key(&endpoint, &options[2])].as_ref().unwrap().reachable());
    let changed = ProbeOptions {
        instance_name: "third".into(),
        ..ProbeOptions::default()
    };
    fx.gate
        .shared_probes(&fx.db, vec![(&endpoint, &changed)], NOW + 2, &mut book, &mut fresh)
        .await;
    assert_eq!(fresh, 4, "a configuration change requires new evidence");
}
