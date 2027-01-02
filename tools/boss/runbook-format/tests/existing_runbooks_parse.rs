use boss_runbook_format::{ActKind, ActorKind, CheckKind, lint, parse};

const CI: &str = include_str!("../../../remote-execution/runbooks/ci-worker-runbook.md");
const TESTFLIGHT: &str = include_str!("../../docs/runbooks/boss-ios-testflight-release.md");
const DESIGN: &str = include_str!("../../docs/designs/runbooks-steps-that-check-themselves-and-that-agents-can-do.md");

fn step(id: &str, check: &str) -> String {
    format!(
        "- [ ] Complete setup {{#{id} who=person}}\n\n  ```runbook-check\n{}  ```\n",
        check.lines().map(|line| format!("  {line}\n")).collect::<String>()
    )
}

fn codes(source: &str) -> Vec<&'static str> {
    match parse(source) {
        Ok(book) => lint(&book).iter().map(|d| d.code).collect(),
        Err(errors) => errors.iter().map(|d| d.code).collect(),
    }
}

#[test]
fn release_spec_is_explicit_complete_and_cannot_discard_children() {
    let release = "kind: composite\nmode: testflight_release\norg: flunge\npipeline: release\nbranch: main\nenabled_env: ENABLED\nbundle_id: dev.example.app\nmarketing_version: '1.0.0'";
    assert!(parse(&step("release", release)).is_ok());
    for invalid in [
        release.replace("mode: testflight_release\n", ""),
        release.replace("mode: testflight_release", "mode: other"),
        release.replace("org: flunge\n", ""),
        release.replace("pipeline: release\n", ""),
        release.replace("branch: main\n", ""),
        release.replace("enabled_env: ENABLED\n", ""),
        release.replace("bundle_id: dev.example.app\n", ""),
        release.replace("marketing_version: '1.0.0'", "marketing_version: ''"),
        format!("{release}\nall_of:\n  - kind: buildkite_api\n    pipeline: ignored"),
        format!("{release}\nunrecognized: true"),
    ] {
        assert!(codes(&step("release", &invalid)).contains(&"check-spec"), "{invalid}");
    }
    assert!(
        parse(&step(
            "composite",
            "kind: composite\nall_of:\n  - kind: buildkite_api\n    pipeline: release"
        ))
        .is_ok()
    );
}

#[test]
fn existing_ci_headers_hosts_commands_and_legacy_lint() {
    let book = parse(CI).unwrap();
    assert!(book.is_runbook);
    let azure = book.steps.iter().find(|s| s.id == "a16").unwrap();
    assert_eq!(azure.hosts, ["balveda", "horza"]);
    assert_eq!(
        azure.actor,
        ActorKind::Person {
            location: Some("laptop".into())
        }
    );
    assert!(!azure.commands.is_empty());
    let config = book.steps.iter().find(|s| s.id == "j3").unwrap();
    assert_eq!(config.actor, ActorKind::Agent);
    assert!(config.hosts.contains(&"gravitas".into()));
    assert!(!config.hosts.contains(&"horza".into()));
    // The fenced syntax example must not create a second j3 step.
    assert!(!lint(&book).iter().any(|d| d.code == "duplicate-step-id"));
    assert!(lint(&book).iter().any(|d| d.code == "missing-check"));
}

#[test]
fn testflight_legacy_prose_needs_conversion_but_design_example_parses() {
    let legacy = parse(TESTFLIGHT).unwrap();
    assert!(!legacy.is_runbook);
    assert!(lint(&legacy).iter().any(|d| d.code == "missing-steps"));
    let sample = DESIGN
        .split("````markdown\n")
        .nth(1)
        .unwrap()
        .split("````")
        .next()
        .unwrap();
    let book = parse(sample).unwrap();
    let app_id = &book.steps[0];
    assert_eq!(app_id.id, "app-id");
    assert_eq!(app_id.check.as_ref().unwrap().kind, CheckKind::AscApi);
    assert_eq!(app_id.after, ["agreements"]);
    assert!(!app_id.prose.contains("runbook-check"));
    // The published excerpt references an earlier step outside the excerpt.
    assert_eq!(
        lint(&book).iter().map(|d| d.code).collect::<Vec<_>>(),
        ["unknown-after"]
    );
}

#[test]
fn v1_check_kinds_and_actions_round_trip_as_definitions() {
    let source = format!(
        "{}{}{}{}{}{}",
        step(
            "agreements",
            "kind: asc_api\nendpoint: /v1/profiles?limit=1\nexpect: {status: 200}"
        ),
        step("signing", "kind: apple_signing_files\nexpect: {team_id: 6ZYE3S7J62}"),
        step(
            "secrets",
            "kind: buildkite_api\nexpect: {pipeline_slug: mono-boss-ios-release}"
        ),
        step(
            "release",
            "kind: composite\nall_of:\n  - kind: buildkite_api\n    expect: {state: passed}\n  - kind: asc_api\n    expect: {processingState: VALID}"
        ),
        step(
            "phone",
            "kind: engine_state\nquery: paired_device_connected\nfrom_step_evidence: release"
        ),
        step(
            "cable",
            "kind: none\nreason: Physical cable seating has no observable sensor"
        )
    );
    assert!(codes(&source).is_empty());
    for (action, kind) in [
        ("asc.create_internal_beta_group", ActKind::AscCreateInternalBetaGroup),
        ("buildkite.upsert_pipeline", ActKind::BuildkiteUpsertPipeline),
        (
            "buildkite.set_env_and_create_build",
            ActKind::BuildkiteSetEnvAndCreateBuild,
        ),
    ] {
        let source = format!(
            "{}\n  ```runbook-act\n  kind: {action}\n  target: boss-ios\n  ```\n",
            step("action", "kind: engine_state\nquery: ready")
        );
        let book = parse(&source).unwrap();
        assert_eq!(book.steps[0].act.as_ref().unwrap().kind, kind);
        assert!(book.steps[0].act_fingerprint_sha256.is_some());
    }
}

#[test]
fn prose_and_yaml_key_order_do_not_change_check_or_action_fingerprints() {
    let base = format!(
        "{}\n  ```runbook-act\n  kind: buildkite.upsert_pipeline\n  target: {{org: flunge, slug: release}}\n  ```\n",
        step(
            "pipeline",
            "kind: buildkite_api\nexpect: {branch: main, enabled: false}"
        )
    );
    let edited = base
        .replace("Complete setup", "Set up the release pipeline")
        .replace("{branch: main, enabled: false}", "{enabled: false, branch: main}")
        .replace("{org: flunge, slug: release}", "{slug: release, org: flunge}");
    let a = &parse(&base).unwrap().steps[0];
    let b = &parse(&edited).unwrap().steps[0];
    assert_ne!(a.prose_sha256, b.prose_sha256);
    assert_eq!(a.check_fingerprint_sha256, b.check_fingerprint_sha256);
    assert_eq!(a.act_fingerprint_sha256, b.act_fingerprint_sha256);
    let changed = parse(&base.replace("enabled: false", "enabled: true")).unwrap();
    assert_ne!(a.check_fingerprint_sha256, changed.steps[0].check_fingerprint_sha256);
    assert_eq!(a.prose_sha256, changed.steps[0].prose_sha256);
    let changed = parse(&base.replace("slug: release", "slug: beta")).unwrap();
    assert_ne!(a.act_fingerprint_sha256, changed.steps[0].act_fingerprint_sha256);
}

#[test]
fn rejects_executable_specs_including_nested_composites() {
    for kind in ["command_probe", "ssh_probe"] {
        assert_eq!(
            codes(&step("probe", &format!("kind: {kind}\ncommand: echo yes"))),
            ["unsupported-executable-v1"]
        );
        assert_eq!(
            codes(&step(
                "probe",
                &format!("kind: composite\nall_of:\n  - kind: {kind}\n    command: echo yes")
            )),
            ["unsupported-executable-v1"]
        );
    }
    for kind in ["shell", "bash", "shell_action"] {
        let source = format!(
            "{}\n  ```runbook-act\n  kind: {kind}\n  command: echo yes\n  ```\n",
            step("action", "kind: engine_state")
        );
        assert_eq!(codes(&source), ["unsupported-executable-v1"]);
    }
    assert_eq!(codes(&step("unknown", "kind: github_api")), ["check-spec"]);
    assert_eq!(codes(&step("empty", "kind: composite\nall_of: []")), ["check-spec"]);
}

#[test]
fn lint_rejects_invalid_ids_edges_and_uncheckable_verification() {
    assert!(codes(&step("INVALID", "kind: engine_state")).contains(&"invalid-step-id"));
    assert!(
        codes(&(step("same", "kind: engine_state") + &step("same", "kind: engine_state")))
            .contains(&"duplicate-step-id")
    );
    let cycle =
        step("a", "kind: engine_state").replace("who=person", "who=person after=b") + &step("b", "kind: engine_state");
    assert!(codes(&cycle).contains(&"after-cycle"));
    assert!(codes("- [ ] Please verify Buildkite works {#verify who=person}\n").contains(&"missing-check"));
    assert!(codes(&step("a", "kind: none\nreason: ' '")).contains(&"none-reason"));
    assert!(
        codes(
            &step("a", "kind: none\nreason: Cannot automate this task yet")
                .replace("Complete setup", "Please verify Buildkite works")
        )
        .contains(&"checkable-prose")
    );
    assert!(codes("- [ ] Please verify the release\n").contains(&"missing-step-id"));
}

#[test]
fn resolves_previous_applicable_step_per_host_and_explicit_independence() {
    let source = "---\nclasses:\n  desktop: {os: mac}\nhosts:\n  mac: {class: desktop}\n  linux: {os: linux}\n---\n- [ ] Mac {#mac who=at-mac hosts=mac}\n- [ ] Linux {#linux who=agent hosts=linux}\n- [ ] Both {#both who=either}\n- [ ] Early {#early who=agent after=none}\n";
    let book = parse(source).unwrap();
    assert!(book.steps[1].after.is_empty());
    assert_eq!(book.steps[2].after_by_host["mac"], ["mac"]);
    assert_eq!(book.steps[2].after_by_host["linux"], ["linux"]);
    assert!(book.steps[3].after.is_empty());
    assert_eq!(codes(&source.replace("hosts=mac", "hosts=typo")), ["host-selector"]);
    let parallel = parse(&source.replace("classes:", "order: parallel\nclasses:")).unwrap();
    assert!(parallel.steps.iter().all(|s| s.after.is_empty()));
}

#[test]
fn commands_keep_exact_content_and_xml_tags_are_not_fill_ins() {
    let source = "- [x] Configure <host> {#configure who=claude}\n\n  Instructions.\n\n  ~~~~bash\n  ssh <host> cat <path-to-file>\n  ```\n  ~~~~\n\n  ```console\n  <string>value</string> <key>Label</key> <missing>\n  ```\n\nOutside the step.\n";
    let book = parse(source).unwrap();
    let step = &book.steps[0];
    assert_eq!(step.commands[0].text, "ssh <host> cat <path-to-file>\n```\n");
    assert_eq!(step.commands[0].placeholders, ["host", "path-to-file"]);
    assert_eq!(step.commands[1].placeholders, ["missing"]);
    assert!(!step.prose.contains("Outside"));
    assert_eq!(
        parse(&source.replace('\n', "\r\n")).unwrap().steps[0].prose_sha256,
        step.prose_sha256
    );
}

#[test]
fn declarations_cannot_hide_outside_steps_or_replace_each_other() {
    assert_eq!(codes("```runbook-check\nkind: engine_state\n```\n"), ["orphan-spec"]);
    let duplicate = step("a", "kind: engine_state")
        + "\n  ```runbook-check\n  kind: none\n  reason: This is not observable\n  ```\n";
    assert_eq!(codes(&duplicate), ["duplicate-check"]);
    let source =
        step("a", "kind: engine_state") + "\n  ```sh\n  echo <host>\n  ```\n\n  ```xml\n  <host>name</host>\n  ```\n";
    assert_eq!(parse(&source).unwrap().steps[0].placeholders, ["host"]);
}

#[test]
fn commands_outside_steps_are_kept_apart_in_document_order() {
    let source = "```sh\nbefore <host>\n```\n\n- [ ] Step {#a who=person}\n\n  ```sh\n  inside\n  ```\n\n## After\n\n```python\nnot a command\n```\n\n> ```bash\n> cat <<'EOF'\n>   indented\n>\n> EOF\n> ```\n";
    let book = parse(source).unwrap();
    let outside: Vec<_> = book.commands_outside_steps.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(outside, ["before <host>\n", "cat <<'EOF'\n  indented\n\nEOF\n"]);
    assert_eq!(book.commands_outside_steps[0].placeholders, ["host"]);
    assert_eq!(book.steps[0].commands.len(), 1);
    assert_eq!(book.steps[0].commands[0].text, "inside\n");
}

#[test]
fn host_order_follows_the_document_while_hosts_stay_sorted() {
    let source = "---\nhosts:\n  zebra: {os: linux}\n  aardvark: {os: linux}\n---\n- [ ] Step {#a who=agent}\n";
    let book = parse(source).unwrap();
    assert_eq!(book.front_matter.host_order, ["zebra", "aardvark"]);
    assert_eq!(book.steps[0].hosts, ["aardvark", "zebra"]);
    assert!(
        parse("- [ ] Step {#a who=agent}\n")
            .unwrap()
            .front_matter
            .host_order
            .is_empty()
    );
}
