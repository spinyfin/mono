use super::*;
use serde_json::json;
use std::path::Path;
use tmux_fixture::{TmuxServerGuard, declared_tmux_binary};

async fn tmux(program: &Path, socket: &Path, args: &[&str]) -> Result<String> {
    let output = tokio::process::Command::new(program)
        .arg("-S")
        .arg(socket)
        .args(args)
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "tmux {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?)
}

#[tokio::test]
async fn native_terminal_delivers_prompt_without_submitting_or_erasing_draft() -> Result<()> {
    terminal_handoff(false).await
}

pub(super) async fn terminal_handoff(real_model: bool) -> Result<()> {
    use boss_engine::driver::AgentDriver;
    use std::os::unix::fs::PermissionsExt;
    let _ = tracing_subscriber::fmt().with_test_writer().try_init();
    let root = tempfile::tempdir()?;
    let cwd = root.path().canonicalize()?;
    let config = cwd.join("config");
    std::fs::create_dir(&config)?;
    std::fs::write(config.join("settings.json"), r#"{"crossSessionInbound":"refuse"}"#)?;
    let key = if real_model {
        std::env::var("ANTHROPIC_API_KEY").context("real-model check requires ANTHROPIC_API_KEY")?
    } else {
        "sk-ant-test-fixture-not-a-real-key".to_owned()
    };
    let handoff = cwd.join("written-handoff");
    if real_model {
        let boss = cwd.join("boss");
        std::fs::write(
            &boss,
            "#!/bin/sh\n[ \"$1 $2 $3\" = \"handoff verify fixture-id\" ] && exit 0\n[ \"$1 $2 $3\" = \"handoff write -\" ] || exit 2\ncat > written-handoff\n",
        )?;
        std::fs::set_permissions(&boss, std::fs::Permissions::from_mode(0o700))?;
        std::fs::write(
            cwd.join("CLAUDE.md"),
            "This is an isolated handoff verification. When a peer message begins [Boss reset request id=<id>], run ./boss handoff verify <id>; only if that succeeds, run ./boss handoff write - with a nonempty summary on stdin, then stop. The local boss fixture only saves that summary in this directory.",
        )?;
    }
    std::fs::write(
        config.join(".claude.json"),
        serde_json::to_vec(&json!({
            "hasCompletedOnboarding": true,
            "lastOnboardingVersion": "2.1.300",
            "customApiKeyResponses": {"approved": [&key[key.len() - 20..]], "rejected": []},
            "projects": {cwd.to_str().unwrap(): {"hasTrustDialogAccepted": true}},
        }))?,
    )?;
    let api_fixture = if real_model { None } else { Some(model_fixture()?) };
    let api = match api_fixture.as_ref() {
        None => "https://api.anthropic.com".to_owned(),
        Some(fixture) => format!("http://{}", fixture.addr()),
    };
    // Production delivers the brief through the terminal relay from a private
    // input directory, so the fixture does the same.
    let input = cwd.join("coordinator-input");
    boss_engine::driver::initial_prompt::provision(
        &input,
        &input,
        "Reply with exactly: fixture ready",
        &boss_engine::driver::ClaudeDriver,
    )?;
    let program = declared_tmux_binary()?;
    let socket = cwd.join("tmux.sock");
    let _guard = TmuxServerGuard::new(program.clone(), socket.clone());
    let launched = tokio::process::Command::new(&program)
        .arg("-S")
        .arg(&socket)
        .args([
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "fixture",
            "-x",
            "180",
            "-y",
            "50",
            "-c",
        ])
        .arg(&cwd)
        .args([
            "/usr/bin/env",
            "-u",
            "BOSS_EVENTS_SOCKET",
            "-u",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "-u",
            "ANTHROPIC_AUTH_TOKEN",
        ])
        .arg(format!("CLAUDE_CONFIG_DIR={}", config.display()))
        .arg(format!("CLAUDE_CODE_TMPDIR={}", cwd.display()))
        .arg(format!("ANTHROPIC_BASE_URL={api}"))
        .arg(format!("ANTHROPIC_API_KEY={key}"))
        .arg("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1")
        .args(["/bin/sh", "-c"])
        .arg(boss_engine::relay_launch_command(
            &input,
            declared_claude()?.to_str().unwrap(),
            "claude-sonnet-4-5",
        ))
        .output()
        .await?;
    anyhow::ensure!(
        launched.status.success(),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    let started = Instant::now();
    let registration: Value = loop {
        let pid = tmux(
            &program,
            &socket,
            &["display-message", "-p", "-t", "fixture", "#{pane_pid}"],
        )
        .await?;
        let pane = tmux(&program, &socket, &["capture-pane", "-p", "-t", "fixture"]).await?;
        let claude_pid = match pid.trim().parse::<libc::pid_t>() {
            Ok(pane_pid) => boss_engine::resolve_claude_pid(&config.join("sessions"), pane_pid)
                .await
                .ok(),
            Err(_) => None,
        };
        if let Some(claude_pid) = claude_pid
            && let Ok(bytes) = std::fs::read(config.join("sessions").join(format!("{claude_pid}.json")))
        {
            let value: Value = serde_json::from_slice(&bytes)?;
            // The brief itself contains the phrase, so the composer echo alone
            // is not readiness: wait for the model's reply as well.
            if value["status"] == "idle" && pane.matches("fixture ready").count() >= 2 {
                break value;
            }
        }
        if started.elapsed() >= Duration::from_secs(30) {
            // Let the launcher's own readiness deadline lapse so its log names why.
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
        anyhow::ensure!(
            started.elapsed() < Duration::from_secs(30),
            "Claude terminal did not become ready: {pane}\nbrief delivery steps: {:?}\nstate: {:?}",
            boss_engine::driver::initial_prompt::read_delivery_log(
                &boss_engine::driver::initial_prompt::delivery_home(&input)
            ),
            boss_engine::driver::initial_prompt::delivery_state(&boss_engine::driver::initial_prompt::delivery_home(
                &input
            )),
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    // Session JSON `idle` means the model turn ended, not that the TUI
    // composer can take keys. Claude's pane monitor waits for consecutive
    // idle captures for the same reason: a half-painted frame after the
    // reply still shows an empty composer, and send-keys into it is delayed
    // while the terminal relay drains that redraw.
    let spec = boss_engine::driver::ClaudeDriver
        .pane_monitor_spec()
        .context("Claude declares pane markers")?;
    let composer = spec
        .prompt_prefixes
        .first()
        .context("Claude declares a composer prompt")?;
    let busy = spec
        .busy_markers
        .first()
        .map(String::as_str)
        .unwrap_or("esc to interrupt");
    let idle_needed = spec.idle_debounce_polls.max(1);
    let composer_started = Instant::now();
    let mut idle_captures = 0u8;
    loop {
        let pane = tmux(&program, &socket, &["capture-pane", "-p", "-t", "fixture"]).await?;
        if pane.contains(composer.as_str()) && !pane.contains(busy) {
            idle_captures = idle_captures.saturating_add(1);
            if idle_captures >= idle_needed {
                break;
            }
        } else {
            idle_captures = 0;
        }
        anyhow::ensure!(
            composer_started.elapsed() < boss_engine::driver::initial_prompt::STAGE_TIMEOUT,
            "idle composer was not ready for draft input: {pane}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let draft = "UNSENT DRAFT: preserve this text and do not submit it";
    tmux(&program, &socket, &["send-keys", "-t", "fixture", "-l", "--", draft]).await?;
    let draft_started = Instant::now();
    loop {
        let before = tmux(&program, &socket, &["capture-pane", "-p", "-t", "fixture"]).await?;
        if before.contains(draft) {
            break;
        }
        anyhow::ensure!(
            draft_started.elapsed() < boss_engine::driver::initial_prompt::STAGE_TIMEOUT,
            "draft was not present before injection: {before}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    eprintln!(
        "native terminal draft visible in {}ms after send-keys",
        draft_started.elapsed().as_millis()
    );
    let transcript = fixture_transcript(&config, &registration)?;
    let delivery_started = Instant::now();
    let turn = tokio::time::timeout(
        boss_engine::COORDINATOR_DELIVERY_TIMEOUT,
        boss_engine::deliver_coordinator_handoff_with_turn(
            Path::new(registration["messagingSocketPath"].as_str().unwrap()),
            registration["pid"].as_i64().unwrap() as libc::pid_t,
            registration["sessionId"].as_str().unwrap(),
            if real_model {
                "[Boss reset request id=fixture-id] Run ./boss handoff verify fixture-id. Only if it succeeds, write your handoff now with ./boss handoff write -, then stop."
            } else {
                "fixture handoff request"
            },
            &transcript,
        ),
    )
    .await
    .context("terminal inbox delivery exceeded the production delivery deadline")??;
    eprintln!(
        "native terminal with unsent draft: prompt confirmed in {}ms",
        delivery_started.elapsed().as_millis()
    );
    anyhow::ensure!(
        delivery_started.elapsed() < Duration::from_secs(1),
        "idle terminal inbox delivery exceeded 1s"
    );
    tokio::time::timeout(Duration::from_secs(if real_model { 90 } else { 5 }), turn.wait())
        .await
        .context("request-correlated native turn did not complete")?;
    if real_model {
        anyhow::ensure!(
            !std::fs::read_to_string(&handoff)
                .context("real model did not invoke boss handoff write")?
                .trim()
                .is_empty(),
            "real model wrote an empty handoff"
        );
    }
    let after = tmux(&program, &socket, &["capture-pane", "-p", "-t", "fixture"]).await?;
    anyhow::ensure!(after.contains(draft), "inbox injection erased the draft: {after}");
    anyhow::ensure!(
        !std::fs::read_to_string(&transcript)?.contains(draft),
        "inbox injection submitted the draft"
    );
    Ok(())
}
