#[test]
fn a_github_resource_link_is_context_even_on_the_failing_line() {
    for path in ["pull/12", "issues/12", "blob/main/code.rs"] {
        let prefix = format!("Revision for https://github.com/acme/repo/{path}:");
        for error in [
            "connection timed out",
            "DNS resolution failed",
            "TLS handshake failed",
            "API Error: Can't reach the API server (ENOTFOUND)",
        ] {
            let failure = found(&format!("{prefix} {error}"));
            assert_ne!(failure.class, FailureClass::GitHub);
            assert_eq!(failure.endpoint, None);
        }
        assert_eq!(
            endpoint(&format!(
                "{prefix} curl https://service.example.net/status failed: connection timed out"
            )),
            "https://service.example.net:443"
        );
        assert_eq!(
            endpoint(&format!("{prefix} Could not resolve host: service.example.net")),
            "host://service.example.net"
        );
    }
    let ambiguous =
        found("https://api.github.com/repos/acme/repo and https://service.example.net: connection timed out");
    assert_ne!(ambiguous.class, FailureClass::GitHub);
    assert_eq!(ambiguous.endpoint, None);
}

#[test]
fn complete_command_headers_are_lexed_and_redacted() {
    let cache = found("bazel test --remote_header=x-key=private //...: remote cache connection timed out");
    assert!(cache.excerpt.contains("cache"), "cache selection survives redaction");
    assert!(!cache.excerpt.contains("private"));
    for text in [
        "bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...",
        "Ran `bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...` and failed",
        "\"bazel test --remote_header=x-key=secret --remote_exec_header='authorization=Bearer private token' //...\" failed",
    ] {
        let invocation = BazelInvocation::from_failure_text(text);
        assert!(!invocation.unmodelled);
        assert!(!format!("{invocation:?}").contains("secret"));
        assert!(!format!("{invocation:?}").contains("private token"));
        let remote = bazel_remote_endpoints(&[], None, &|_| RcFile::Missing, &invocation, "linux").unwrap();
        assert_eq!(
            remote.executor_headers.iter().collect::<Vec<_>>(),
            [("x-key", "secret"), ("authorization", "Bearer private token")]
        );
    }
    for text in [
        "bazel test --remote_header='authorization=Bearer unfinished",
        "bazel test --remote_header=authorization=Bearer... //...",
        "bazel test --remote_header --config=ci //...",
        "Ran `bazel test --remote_header=x-key=incomplete",
        "bazel test --remote_header=x-key=secret \\",
        "bazel test --remote_header='authorization=Bearer $TOKEN' //...",
    ] {
        assert!(BazelInvocation::from_failure_text(text).unmodelled);
    }
}
