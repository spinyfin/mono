//! A worker may use its own conversation's scratch and spill files, and the
//! shell analyser respects quoting. Everything else under the agy home stays
//! protected, and commands that really substitute stay denied.

use super::*;

const CONVERSATION: &str = "c1";

fn brain(fx: &Fixture) -> PathBuf {
    fx.process_home.join(".gemini/antigravity-cli/brain")
}

fn conversation_dir(fx: &Fixture) -> PathBuf {
    brain(fx).join(CONVERSATION)
}

/// Make this run's conversation directory with the files agy itself leaves
/// there: a model-written scratch script, a spilled command output, and the
/// transcript the engine reads back.
fn seed_conversation(fx: &Fixture) {
    let dir = conversation_dir(fx);
    fs::create_dir_all(dir.join("scratch")).unwrap();
    fs::create_dir_all(dir.join(".system_generated/steps/3")).unwrap();
    fs::create_dir_all(dir.join(".system_generated/tasks")).unwrap();
    fs::write(dir.join(".system_generated/tasks/task-2.log"), "build output\n").unwrap();
    fs::create_dir_all(dir.join(".system_generated/logs")).unwrap();
    fs::write(dir.join("scratch/split_modules.py"), "print('split')\n").unwrap();
    fs::write(dir.join(".system_generated/steps/3/output.txt"), "full output\n").unwrap();
    fs::write(dir.join(".system_generated/logs/transcript_full.jsonl"), "{}\n").unwrap();
}

fn payload_for(conversation: Option<&str>, tool: &str, args: Value) -> Value {
    let mut payload = json!({"hookEventName": "PreToolUse", "toolCall": {"id": "t1", "name": tool, "args": args}});
    if let Some(conversation) = conversation {
        payload["conversationId"] = json!(conversation);
    }
    payload
}

pub(super) fn command_in(fx: &Fixture, conversation: Option<&str>, command: &str) -> Value {
    payload_for(
        conversation,
        "run_command",
        json!({"CommandLine": command, "Cwd": fx.workspace()}),
    )
}

fn verdict(fx: &Fixture, payload: &Value) -> (String, String) {
    let (_, body, stderr) = authorize(&fx.process_home, payload);
    (
        decision(&body).to_owned(),
        format!("{} {}", body["reason"].as_str().unwrap_or_default(), stderr),
    )
}

pub(super) fn assert_allowed(fx: &Fixture, payload: &Value, what: &str) {
    let (decision, detail) = verdict(fx, payload);
    assert_eq!(decision, "auto_approve", "{what}: {detail}");
}

pub(super) fn assert_denied(fx: &Fixture, payload: &Value, what: &str) -> String {
    let (decision, detail) = verdict(fx, payload);
    assert_eq!(decision, "deny", "{what}: {detail}");
    detail
}

fn assert_command_allowed(fx: &Fixture, command: &str) {
    assert_allowed(fx, &command_in(fx, Some(CONVERSATION), command), command);
}

fn assert_command_denied(fx: &Fixture, command: &str) -> String {
    assert_denied(fx, &command_in(fx, Some(CONVERSATION), command), command)
}

#[test]
fn own_conversation_scratch_and_spill_files_are_usable() {
    let fx = Fixture::new("run-own-scratch");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let dir = conversation_dir(&fx);
    let script = dir.join("scratch/split_modules.py");
    let spill = dir.join(".system_generated/steps/3/output.txt");

    // The native file tools: write the helper, read the spilled output back.
    for (tool, args) in [
        ("write_file", json!({"Path": script, "Contents": "print(1)\n"})),
        ("edit_file", json!({"Path": script})),
        ("read_file", json!({"Path": spill})),
        (
            "read_file",
            json!({"Path": dir.join(".system_generated/tasks/task-2.log")}),
        ),
        ("list_dir", json!({"Path": dir.join("scratch")})),
        (
            "grep",
            json!({"Path": dir.join(".system_generated/steps"), "Pattern": "full"}),
        ),
    ] {
        assert_allowed(
            &fx,
            &payload_for(Some(CONVERSATION), tool, args),
            &format!("{tool} on own conversation"),
        );
    }

    // Shell: run the helper script, read the spill, redirect into scratch, in
    // the absolute, `$HOME` and `~` spellings.
    let (script, spill, scratch) = (
        script.display(),
        spill.display(),
        dir.join("scratch").display().to_string(),
    );
    for command in [
        format!("python3 {script}"),
        format!("python3 \"$HOME/.gemini/antigravity-cli/brain/{CONVERSATION}/scratch/split_modules.py\""),
        format!("python3 ~/.gemini/antigravity-cli/brain/{CONVERSATION}/scratch/split_modules.py"),
        format!("cat {spill}"),
        format!("tail -n 50 {spill}"),
        format!("grep -n error {spill}"),
        format!("echo hi > {scratch}/notes.txt"),
        format!("cat {scratch}/*.py"),
        format!("cat {}/.system_generated/steps/*/output.txt", dir.display()),
        format!("cd {scratch} && python3 split_modules.py"),
        format!("ls {scratch}"),
    ] {
        assert_command_allowed(&fx, &command);
    }
}

#[test]
fn own_conversation_reads_preserve_each_kinds_approval_posture() {
    for kind in [
        WorkerKind::Standard,
        WorkerKind::Reviewer,
        WorkerKind::Triage,
        WorkerKind::AnswerAgent,
        WorkerKind::ReviewGuide,
        WorkerKind::Progression,
    ] {
        let fx = Fixture::new("run-scratch-kinds");
        fx.install(kind);
        seed_conversation(&fx);
        let spill = conversation_dir(&fx).join(".system_generated/steps/3/output.txt");
        let payload = command_in(&fx, Some(CONVERSATION), &format!("cat {}", spill.display()));
        let (_, body, stderr) = authorize(&fx.process_home, &payload);
        let posture = match kind {
            WorkerKind::Standard | WorkerKind::Reviewer | WorkerKind::Triage => "auto_approve",
            WorkerKind::AnswerAgent | WorkerKind::ReviewGuide | WorkerKind::Progression => "deny_unless_prior_grant",
        };
        // `cat` is a review-guide command grant; no other allowlist kind has it.
        let cat = if kind == WorkerKind::ReviewGuide {
            "auto_approve"
        } else {
            posture
        };
        assert_eq!(decision(&body), cat, "{kind:?}: {body} {stderr}");
        // A native read is never a command grant: it stays with the session's
        // read grants.
        let (read, detail) = verdict(
            &fx,
            &payload_for(Some(CONVERSATION), "read_file", json!({"Path": spill})),
        );
        assert_eq!(read, posture, "{kind:?} read_file: {detail}");
    }
}

#[test]
fn real_data_guard_allows_durable_scratch_but_fences_transcripts_and_state() {
    let fx = Fixture::new("run-durable-scratch");
    let data = fx.tmp.path().join("homes/.transcript-store");
    let sessions = fs::canonicalize(brain(&fx)).unwrap();
    // Use the real provisioned durable brain link, with its store protected
    // by BOSS_DATA_DIR just as the executions store is in production.
    assert!(sessions.starts_with(fs::canonicalize(&data).unwrap()));
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    for dir in [conversation_dir(&fx), sessions.join(CONVERSATION)] {
        let script = dir.join("scratch/split_modules.py");
        let spill = dir.join(".system_generated/steps/3/output.txt");
        for (tool, args) in [
            ("write_file", json!({"Path": script, "Contents": "print('split')\n"})),
            ("read_file", json!({"Path": script})),
            ("read_file", json!({"Path": spill})),
            (
                "read_file",
                json!({"Path": dir.join(".system_generated/tasks/task-2.log")}),
            ),
        ] {
            assert_allowed(&fx, &payload_for(Some(CONVERSATION), tool, args), tool);
        }
        for command in [
            format!("python3 '{}'", script.display()),
            format!("cat '{}'", spill.display()),
            format!("cat '{}'", dir.join(".system_generated/tasks/task-2.log").display()),
        ] {
            assert_command_allowed(&fx, &command);
            let output = Command::new("/bin/sh").args(["-c", &command]).output().unwrap();
            assert!(output.status.success(), "{command}: {output:?}");
            assert!(!output.stdout.is_empty(), "{command}");
        }
        for ancestor in [
            dir.clone(),
            dir.join(".system_generated"),
            dir.join(".system_generated/tasks/.."),
        ] {
            for command in [
                format!("mv '{}' /tmp/moved", ancestor.display()),
                format!("rm -rf '{}'", ancestor.display()),
                format!("cp -r '{}' /tmp/copied", ancestor.display()),
                format!("grep -r secret '{}'", ancestor.display()),
            ] {
                assert_command_denied(&fx, &command);
            }
        }
    }
    for path in [
        data.join("state.db"),
        sessions.join("c2/scratch/helper.py"),
        sessions.join("c1/.system_generated/logs/transcript_full.jsonl"),
        fx.process_home.join(".gemini/antigravity-cli/settings.json"),
    ] {
        for tool in ["write_file", "read_file"] {
            assert_denied(&fx, &payload_for(Some(CONVERSATION), tool, json!({"Path": path})), tool);
        }
        assert_command_denied(&fx, &format!("cat '{}'", path.display()));
        assert_command_denied(
            &fx,
            &format!(
                "cat '{}' '{}'",
                sessions.join("c1/scratch/split_modules.py").display(),
                path.display()
            ),
        );
    }
}

#[test]
fn everything_else_under_the_agy_home_stays_protected() {
    let fx = Fixture::new("run-scratch-fences");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let other = brain(&fx).join("c2");
    fs::create_dir_all(other.join("scratch")).unwrap();
    fs::write(other.join("scratch/x.py"), "").unwrap();
    let dir = conversation_dir(&fx);
    let config = fx.process_home.join(".gemini/config");
    let control = fx.process_home.parent().unwrap().join("control");
    let settings = fx.process_home.join(".gemini/antigravity-cli/settings.json");
    let transcript = dir.join(".system_generated/logs/transcript_full.jsonl");

    for path in [
        other.join("scratch/x.py"),
        brain(&fx),
        dir.join("../c2/scratch/x.py"),
        dir.join("scratch/../../c2/scratch/x.py"),
        settings.clone(),
        config.join("hooks.json"),
        config.join("boss-agy-hook-adapter.py"),
        control.join("session-settings.json"),
        transcript.clone(),
        dir.join(".system_generated/logs"),
        dir.clone(),
        dir.join(".system_generated"),
    ] {
        let what = path.display().to_string();
        assert_denied(
            &fx,
            &payload_for(Some(CONVERSATION), "read_file", json!({"Path": path})),
            &format!("read_file {what}"),
        );
        assert_denied(
            &fx,
            &payload_for(Some(CONVERSATION), "write_file", json!({"Path": path, "Contents": "x"})),
            &format!("write_file {what}"),
        );
        assert_command_denied(&fx, &format!("cat {what}"));
        assert_command_denied(&fx, &format!("echo x > {what}"));
    }
    for command in [
        format!("mv {}/.system_generated {}/sg", dir.display(), dir.display()),
        format!("rm -rf {}/.system_generated", dir.display()),
        format!("cp -r {} /tmp/conversation-copy", dir.display()),
        format!("grep -r secret {}", dir.display()),
        format!("mv {} /tmp/conversation-moved", dir.display()),
        format!("rm -rf {}", dir.display()),
        format!("cp -r {}/.system_generated /tmp/generated-copy", dir.display()),
        format!("grep -r secret {}/.system_generated", dir.display()),
        format!("python3 {}", other.join("scratch/x.py").display()),
        format!("cat {}/*/scratch/x.py", brain(&fx).display()),
        format!("cat {}/c?/scratch/x.py", brain(&fx).display()),
        // A wildcard directly under the conversation directory or its
        // `.system_generated` directory could match the transcript.
        format!("cat {}/.system_generated/*/transcript_full.jsonl", dir.display()),
        format!("cat {}/.sys*/logs/transcript_full.jsonl", dir.display()),
        format!(
            "cat {}/*/logs/transcript_full.jsonl",
            dir.join(".system_generated").display()
        ),
        format!("cat {}/scratch/../../../config/hooks.json", dir.display()),
        format!("cat {}/scratch/*/../../../../config/hooks.json", dir.display()),
        "cat ~/.gemini/config/hooks.json".to_owned(),
        "cat \"$HOME/.gemini/antigravity-cli/settings.json\"".to_owned(),
        format!("cd {} && ls", brain(&fx).display()),
        format!("cd {} && ls", other.display()),
    ] {
        assert_command_denied(&fx, &command);
    }

    // Another conversation's id, no id, and ids that are not plain names do
    // not unlock this one.
    let own_script = dir.join("scratch/split_modules.py");
    for conversation in [
        Some("c2"),
        Some("c1/../c2"),
        Some("../config"),
        Some(".."),
        Some(""),
        None,
    ] {
        assert_denied(
            &fx,
            &payload_for(conversation, "read_file", json!({"Path": own_script})),
            &format!("conversation {conversation:?}"),
        );
        assert_denied(
            &fx,
            &command_in(&fx, conversation, &format!("cat {}", own_script.display())),
            &format!("conversation {conversation:?} shell"),
        );
    }
}

#[test]
fn links_cannot_carry_the_allowance_out_of_the_conversation_directory() {
    let fx = Fixture::new("run-scratch-links");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let dir = conversation_dir(&fx);
    let hooks = fx.process_home.join(".gemini/config/hooks.json");

    // A link inside the directory to protected state resolves to that state.
    std::os::unix::fs::symlink(&hooks, dir.join("scratch/alias.json")).unwrap();
    std::os::unix::fs::symlink(fx.process_home.join(".gemini/config"), dir.join("scratch/config")).unwrap();
    let alias = dir.join("scratch/alias.json");
    assert_denied(
        &fx,
        &payload_for(Some(CONVERSATION), "read_file", json!({"Path": alias})),
        "link file",
    );
    assert_command_denied(&fx, &format!("cat {}", alias.display()));
    assert_command_denied(&fx, &format!("cat {}/scratch/config/hooks.json", dir.display()));
    assert_command_denied(&fx, &format!("cat {}/scratch/conf*/hooks.json", dir.display()));

    // A conversation directory that is itself a link to protected state is not
    // this run's conversation directory.
    std::os::unix::fs::symlink(fx.process_home.join(".gemini/config"), brain(&fx).join("c9")).unwrap();
    let through = brain(&fx).join("c9/hooks.json");
    assert_denied(
        &fx,
        &payload_for(Some("c9"), "read_file", json!({"Path": through})),
        "linked conversation directory",
    );
    assert_denied(
        &fx,
        &command_in(&fx, Some("c9"), &format!("cat {}", through.display())),
        "linked conversation directory shell",
    );
}

// --- Quoting -----------------------------------------------------------------

/// The Python body from a real run: f-strings, `!r`, a slice with spaces
/// around its colon, an apostrophe in a comment, and the backticks and `$(`
/// that Rust doc comments and shell snippets carry.
fn python_body(scratch: &str) -> String {
    format!(
        "import re, sys\n\
         # don't split on the `pub fn` lines inside `impl` blocks, nor $(these)\n\
         lines = open(\"{scratch}/lib.rs\").read().splitlines()\n\
         for number, line in enumerate(lines[start_line - 1 : end_line]):\n\
         \x20   if line.startswith(\"\\t\"):\n\
         \x20       sys.exit(f\"Unexpected indentation in {{filename}}: {{line!r}}\")\n\
         print(f\"{{len(lines)}} lines; first={{lines[0]!r}}; \\`literal\\`\")\n"
    )
}

#[test]
fn quoted_heredoc_and_single_quoted_python_bodies_are_data() {
    let fx = Fixture::new("run-quoted-python");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    fs::write(fx.workspace().join("script.py"), "print(1)\n").unwrap();
    fs::write(fx.workspace().join("script<name.py"), "print(1)\n").unwrap();
    let scratch = conversation_dir(&fx).join("scratch");
    let scratch = scratch.display().to_string();
    let body = python_body(&scratch);

    for command in [
        // A quoted heredoc in the Python body shape from the report.
        format!("python3 - <<'PY'\n{body}PY"),
        format!("python3 - <<'PY'\n{body}PY\necho done"),
        format!("python3 - 2>/dev/null <<'PY'\n{body}PY"),
        format!("python3 - <<'PY' 2>&1\n{body}PY"),
        "node - <<'JS' >&2\nconsole.log(1)\nJS".to_owned(),
        "python3 - < script.py 2>&1".to_owned(),
        "python3 - < script.py >&2".to_owned(),
        "python3 - < script.py &>/dev/null".to_owned(),
        "python3 - <<'PY' &>>log\nprint(1)\nPY".to_owned(),
        "python3 - < 'script<name.py'".to_owned(),
        format!("python3 - <<\"PY\"\n{body}PY"),
        format!("python3 - <<-'PY'\n{body}PY"),
        format!("cd {scratch} && python3 - <<'PY'\n{body}PY"),
        // The same body as a single-quoted `-c` string. A single quote cannot
        // occur inside one, so its apostrophe is spelled out.
        format!("python3 -c '{}'", body.replace('\'', "")),
        format!("python3 -c '{}' && echo done", body.replace('\'', "")),
        // Single-quoted data with a substitution in it, and no live arithmetic.
        "echo '$(id) `id` ${x:-1} lines[a - 1 : b]'".to_owned(),
        "grep -n '`' src/lib.rs".to_owned(),
        "grep -n 'x$(y)' src/lib.rs".to_owned(),
    ] {
        assert_command_allowed(&fx, &command);
    }
}

#[test]
fn substitutions_that_really_run_are_still_denied() {
    let fx = Fixture::new("run-live-substitution");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let scratch = scratch.display().to_string();
    let protected = fx.process_home.join(".gemini/config/hooks.json");
    let protected = protected.display();

    for command in [
        // An unquoted heredoc is expanded by the shell.
        format!("python3 - <<PY\nprint('$(cat {protected})')\nPY"),
        format!("python3 - <<PY\nprint('`cat {protected}`')\nPY"),
        "python3 - <<PY\nx = $(id)\nPY".to_owned(),
        // Quote characters are plain text inside an unquoted heredoc, so a
        // `$(` after an apostrophe still runs.
        "cat <<EOF\ndon't\nEOF\necho $(id)".to_owned(),
        // Double quotes expand.
        format!("python3 -c \"print('$(cat {protected})')\""),
        format!("python3 -c \"print('`cat {protected}`')\""),
        format!("echo \"$(cat {protected})\""),
        format!("python3 -c 'print(1)' \"$(cat {protected})\""),
        // Substitution outside any quoting, beside quoted data.
        format!("echo '{{x}}' $(cat {protected})"),
        format!("python3 - <<'PY'\nprint(1)\nPY\necho $(cat {protected})"),
        // The quoted heredoc ends where its delimiter does; what follows runs.
        "python3 - <<'PY'\nprint(1)\nPY\necho \"`id`\"".to_string(),
    ] {
        let reason = assert_command_denied(&fx, &command);
        assert!(
            reason.contains("command substitution is structurally denied") || reason.contains("protected"),
            "{command}: {reason}"
        );
    }

    // Data that carries a substitution becomes live when an arithmetic
    // context, `[[`, `let` or a subscript in the shell code evaluates it.
    for command in [
        "x='a[$(id)]'; (( x ))".to_owned(),
        "x='a[$(id)]'; [[ $x -eq 1 ]]".to_owned(),
        "x='a[`id`]'; let y=x".to_owned(),
        "x='a[$(id)]'; declare -i x".to_owned(),
        "read x <<'E'\na[$(id)]\nE\n(( x ))".to_owned(),
        "python3 - <<'PY'\nlines[a - 1 : b] = `x`\nPY\n(( y = 1 ))".to_owned(),
    ] {
        let reason = assert_command_denied(&fx, &command);
        assert!(
            reason.contains("cannot be inspected") || reason.contains("denied"),
            "{command}: {reason}"
        );
    }

    // Removing a redirection does not hide a command that opens a stdin channel.
    for command in [
        "bash 2>/dev/null",
        "bash scripts/check.sh",
        "bash -x src/run.sh",
        "python3 - </dev/tty",
        "python3 - < //dev/tty",
        "python3 - < /./dev/tty",
        "python3 - < ../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../../dev/tty",
        "cd /dev && python3 - < tty",
        "python3 - < script.py &>log</dev/tty",
        "python3 - <<'PY' &>>log</dev/tty\nprint(1)\nPY",
        "python3 - <script.py</dev/tty",
        "python3 - < script.py</dev/tty",
        "python3 - <<'PY' | python3 -\nprint(1)\nPY",
    ] {
        assert_command_denied(&fx, command);
    }

    // Shell that cannot be parsed stays denied.
    for command in [
        format!("python3 -c 'print({scratch:?})"),
        "python3 - <<'PY'\nprint(1)".to_owned(),
        "python3 -c \"print(1)".to_owned(),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn stdin_redirects_resolve_workspace_symlinks_and_reject_special_files() {
    let fx = Fixture::new("run-stdin-paths");
    fx.install(WorkerKind::Standard);
    std::os::unix::fs::symlink("/dev/tty", fx.workspace().join("terminal")).unwrap();
    fs::write(fx.workspace().join("regular.py"), "print(1)\n").unwrap();
    std::os::unix::fs::symlink("regular.py", fx.workspace().join("script-link")).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(fx.workspace().join("fifo"))
            .status()
            .unwrap()
            .success()
    );
    for target in ["terminal", "fifo", "."] {
        let reason = assert_command_denied(&fx, &format!("python3 - < {target}"));
        assert!(reason.contains("stdin"), "{target}: {reason}");
    }
    assert_command_allowed(&fx, "python3 - < script-link");
}

#[test]
fn shell_bodies_are_still_inspected_and_python_bodies_are_not_run_as_shell() {
    let fx = Fixture::new("run-shell-bodies");
    fx.install(WorkerKind::Standard);
    for command in [
        "sh -c 'sudo id'",
        "bash -c 'echo $(sudo id)'",
        "bash -c 'git push'",
        "bash <<'EOF'\nsudo id\nEOF",
        "find . -exec sudo id ';'",
    ] {
        assert_command_denied(&fx, command);
    }
    assert_command_allowed(&fx, "python3 -c 'print(`1`)  # not shell'");
}

pub(super) fn relative_from(from_dir: &Path, to: &Path) -> PathBuf {
    crate::test_support::relative_from(from_dir, to)
}

pub(super) fn run_approved(fx: &Fixture, command: &str) {
    assert_command_allowed(fx, command);
    run_unguarded(fx, command);
}

/// Models a link that reached scratch some way the guard does not see (the
/// move itself is denied, and that denial is asserted here), so a later
/// reader can be tested against the planted state.
pub(super) fn run_denied_setup_move(fx: &Fixture, command: &str) {
    assert_command_denied(fx, command);
    run_unguarded(fx, command);
}

fn run_unguarded(fx: &Fixture, command: &str) {
    let status = Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(fx.workspace())
        .status()
        .unwrap();
    assert!(status.success(), "{command}");
}

pub(super) fn prepare_link_via_command(fx: &Fixture, name: &str, target: &Path) -> PathBuf {
    let prepared = fx.tmp.path().join(name);
    run_approved(fx, &format!("ln -s {} {}", target.display(), prepared.display()));
    prepared
}

#[test]
fn same_command_symlink_in_scratch_cannot_reach_protected_state() {
    let fx = Fixture::new("run-scratch-ln-same");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let hooks = fx.process_home.join(".gemini/config/hooks.json");
    let to_data = relative_from(&scratch, &data);
    let to_hooks = relative_from(&scratch, &hooks);
    std::os::unix::fs::symlink(&to_data, fx.workspace().join("prepared-up")).unwrap();
    std::os::unix::fs::symlink(&to_data, fx.workspace().join("prepared-link")).unwrap();
    fs::create_dir_all(scratch.join("d")).unwrap();
    fs::write(scratch.join("d/state.db"), "decoy\n").unwrap();
    fs::write(scratch.join("file"), "decoy\n").unwrap();
    let home_scratch = format!("$HOME/.gemini/antigravity-cli/brain/{CONVERSATION}/scratch");
    for command in [
        format!(
            "ln -s {} {}/up && cat {}/up/state.db",
            to_data.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "ln -s {} {}/hooks && cat {}/hooks",
            to_hooks.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "ln -s {} {home_scratch}/up && cat {home_scratch}/up/state.db",
            to_data.display(),
        ),
        format!("ln -s {} {}/up", to_data.display(), scratch.display()),
        format!("cp -s {} {}/up", to_data.display(), scratch.display()),
        format!(
            "python3 -c 'import os; os.symlink({:?}, {:?})' && cat {}/up/state.db",
            to_data.to_string_lossy(),
            scratch.join("up").to_string_lossy(),
            scratch.display()
        ),
        format!(
            "mv {} {}/up && cat {}/up/state.db",
            fx.workspace().join("prepared-up").display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "cp -a {} {}/up && cat {}/up/state.db",
            fx.workspace().join("prepared-link").display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv {} {}/old-d && mv {} {}/d && cat {}/d/state.db",
            scratch.join("d").display(),
            fx.workspace().display(),
            fx.workspace().join("prepared-up").display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv -f {} {}/file && cat {}/file",
            fx.workspace().join("prepared-up").display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "cp -a {} {}/file && cat {}/file",
            fx.workspace().join("prepared-link").display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "ditto {} {}/planted && cat {}/planted/state.db",
            fx.workspace().join("prepared-up").display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "bash -c 'mv {} {}/planted-bash' && cat {}/planted-bash/state.db",
            fx.workspace().join("prepared-up").display(),
            scratch.display(),
            scratch.display()
        ),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn two_command_bracket_glob_cannot_read_through_scratch_link() {
    let fx = Fixture::new("run-scratch-ln-two");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let hooks = fx.process_home.join(".gemini/config/hooks.json");
    std::os::unix::fs::symlink(&data, scratch.join("up")).unwrap();
    std::os::unix::fs::symlink(&hooks, scratch.join("hooks.json")).unwrap();
    for command in [
        format!("cat {}/[[:lower:]]p/state.db", scratch.display()),
        format!("cat {}/[[=u=]]p/state.db", scratch.display()),
        format!("cat {}/[[.u.]]p/state.db", scratch.display()),
        format!("cat {}/[!x]p/state.db", scratch.display()),
        format!("cat {}/[[:lower:]]ooks.json", scratch.display()),
        format!("cat $HOME/.gemini/antigravity-cli/brain/{CONVERSATION}/scratch/[[:lower:]]p/state.db"),
        format!("cat ~/.gemini/antigravity-cli/brain/{CONVERSATION}/scratch/[[:lower:]]ooks.json"),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn python_bodies_cannot_open_settings_hooks_or_other_conversations() {
    let fx = Fixture::new("run-python-body-scan");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let settings = fx.process_home.join(".gemini/antigravity-cli/settings.json");
    let hooks = fx.process_home.join(".gemini/config/hooks.json");
    let other = brain(&fx).join("c2/scratch/x.py");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "print(1)\n").unwrap();
    let scratch = conversation_dir(&fx).join("scratch");
    fs::write(scratch.join("lib.rs"), "fn main() {}\n").unwrap();
    fs::create_dir_all(scratch.join("work dir")).unwrap();
    fs::write(scratch.join("work dir/file.rs"), "fn main() {}\n").unwrap();
    for command in [
        format!("python3 -c 'print(open(\"{}\").read())'", settings.display()),
        format!("python3 -c 'print(open(\"{}\").read())'", hooks.display()),
        format!("python3 -c 'print(open(\"{}\").read())'", other.display()),
        format!("python3 - <<'PY'\nprint(open(\"{}\").read())\nPY", settings.display()),
        format!("python3 - <<'PY'\nprint(open(\"{}\").read())\nPY", other.display()),
        "python3 -c 'print(open(\"~/.gemini/antigravity-cli/settings.json\").read())'".to_owned(),
        "python3 -c 'print(open(\"$HOME/.gemini/config/hooks.json\").read())'".to_owned(),
        "python3 -c 'print(open(\"$HOME/.gemini/antigravity-cli/brain/c2/scratch/x.py\").read())'".to_owned(),
        format!(
            "python3 -c 'print(open(\"{}/work dir/../../.system_generated/logs/transcript_full.jsonl\").read())'",
            scratch.display()
        ),
        format!(
            "python3 - <<'PY'\nprint(open(\"{}/work dir/../../.system_generated/logs/transcript_full.jsonl\").read())\nPY",
            scratch.display()
        ),
        format!(
            "python3 -c 'print(open(\"{}/\\x2e\\x2e/.system_generated/logs/transcript_full.jsonl\").read())'",
            scratch.display()
        ),
        format!(
            "python3 -c 'print(open(\"{}/\" \"../../../antigravity-cli/settings.json\").read())'",
            scratch.display()
        ),
        format!(
            "python3 -c 'import os; print(open(os.path.join(\"{}\", \"..\", \"..\", \"c2\", \"scratch\", \"x.py\")).read())'",
            scratch.display()
        ),
        format!(
            "python3 -c 'from pathlib import Path; print(open(Path(\"{}\") / \"..\" / \"..\" / \"c2\" / \"scratch\" / \"x.py\").read())'",
            scratch.display()
        ),
        format!("echo 'print(open(\"{}\").read())' | python3", settings.display()),
        format!(
            "printf '%s' 'print(open(\"{}\").read())' | python3 -",
            settings.display()
        ),
        format!(
            "cat <<'PY' | python3 -\nprint(open(\"{}\").read())\nPY",
            other.display()
        ),
        format!(
            "uv run --python python3.12 python3 -c 'print(open(\"{}\").read())'",
            settings.display()
        ),
        format!("python3.13t -c 'print(open(\"{}\").read())'", settings.display()),
    ] {
        let reason = assert_command_denied(&fx, &command);
        assert!(
            reason.contains("protected") || reason.contains("denied"),
            "{command}: {reason}"
        );
    }
    assert_command_allowed(
        &fx,
        &format!("python3 -c 'print(open(\"{}/lib.rs\").read())'", scratch.display()),
    );
    assert_command_allowed(
        &fx,
        &format!(
            "python3 - <<'PY'\nprint(open(\"{}/lib.rs\").read())\nPY",
            scratch.display()
        ),
    );
    assert_command_allowed(
        &fx,
        &format!(
            "python3 -c 'print(open(\"{}/work dir/file.rs\").read())'",
            scratch.display()
        ),
    );
    assert_command_allowed(
        &fx,
        &format!(
            "python3 - <<'PY'\nprint(open(\"{}/work dir/file.rs\").read())\nPY",
            scratch.display()
        ),
    );
    for command in [
        r#"python3 -c 'print(open(os.path.expanduser("~/\x2egemini/config/hooks.json")).read())'"#.to_owned(),
        r#"python3 -c 'print(open(os.path.expanduser("~/\u002egemini/config/hooks.json")).read())'"#.to_owned(),
        r#"python3 -c 'print(open(os.path.expanduser("~/\056gemini/config/hooks.json")).read())'"#.to_owned(),
        "python3 - <<'PY'\nprint(open(os.path.expanduser(\"~/\\x2egemini/config/hooks.json\")).read())\nPY".to_owned(),
        "python3 - <<'PY'\nprint(open(os.path.expanduser(\"~/\\u002egemini/config/hooks.json\")).read())\nPY"
            .to_owned(),
        "python3 - <<'PY'\nprint(open(os.path.expanduser(\"~/\\056gemini/config/hooks.json\")).read())\nPY".to_owned(),
        format!(
            "cd {} && python3 -c 'print(open(\"../.system_generated/logs/transcript_full.jsonl\").read())'",
            scratch.display()
        ),
        format!(
            "cd {} && python3 - <<'PY'\nprint(open(\"../.system_generated/logs/transcript_full.jsonl\").read())\nPY",
            scratch.display()
        ),
        format!(
            "cd {} && python3 -c 'print(open(\"../../../../../../../state.db\").read())'",
            scratch.display()
        ),
        format!(
            "cd {} && python3 -c 'print(open(\"../../c2/scratch/x.py\").read())'",
            scratch.display()
        ),
    ] {
        let reason = assert_command_denied(&fx, &command);
        assert!(
            reason.contains("protected") || reason.contains("denied"),
            "{command}: {reason}"
        );
    }
    assert_command_allowed(&fx, "cat <<'EOF'\n~/.gemini/config/hooks.json\nsymlink\nEOF");
    assert_command_allowed(&fx, "cat <<<'symlink ~/.gemini/config/hooks.json'");
    assert_command_allowed(
        &fx,
        "python3 -c 'from pathlib import Path; print(Path(\"x\").is_symlink())'",
    );
    assert_command_allowed(&fx, "python3 -c 'import os; os.stat(\"x\", follow_symlinks=False)'");
    assert_command_allowed(
        &fx,
        &format!("grep -rn symlink src && cat {}/lib.rs", scratch.display()),
    );
}

#[test]
fn unquoted_heredoc_apostrophe_does_not_hide_arithmetic() {
    let fx = Fixture::new("run-unquoted-apostrophe");
    fx.install(WorkerKind::Standard);
    let reason = assert_command_denied(&fx, "cat <<EOF\ndon't\nEOF\nx='a''[$(id)]'\n(( x ))");
    assert!(
        reason.contains("cannot be inspected") || reason.contains("denied") || reason.contains("substitution"),
        "{reason}"
    );
}

#[test]
fn quoted_heredoc_does_not_disable_expanding_heredoc_quote_neutralisation() {
    let fx = Fixture::new("run-quoted-then-expanding");
    fx.install(WorkerKind::Standard);
    let command = "cat <<'A'\nx\nA\ncat <<B\ndon't\nB\nx='a''[$(id)]'\n(( x ))";
    let reason = assert_command_denied(&fx, command);
    assert!(
        reason.contains("cannot be inspected") || reason.contains("denied") || reason.contains("substitution"),
        "{reason}"
    );
}

#[test]
fn same_command_mv_cd_rg_cannot_read_boss_state_through_scratch_link() {
    let fx = Fixture::new("run-scratch-mv-cd-rg");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let hooks = fx.process_home.join(".gemini/config/hooks.json");
    let to_data = relative_from(&scratch, &data);
    let to_hooks = relative_from(&scratch, &hooks);
    let prepared_data = prepare_link_via_command(&fx, "prepared-up", &to_data);
    let prepared_hooks = prepare_link_via_command(&fx, "prepared-hooks", &to_hooks);
    for command in [
        format!(
            "mv {} {}/up\ncd {}/up\nrg -a --hidden --no-ignore .",
            prepared_data.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv {} {}/up && cd {}/up && rg -a --hidden --no-ignore .",
            prepared_data.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "bash -c 'mv {} {}/up'; bash -c 'cat {}/up/state.db'",
            prepared_data.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "true\nbash -c 'true\nmv {} {}/up'; bash -c 'cat {}/up/state.db'",
            prepared_data.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv {} {}/hooks\ncd {}/hooks\nrg -a --hidden --no-ignore .",
            prepared_hooks.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "bash -c 'mv {} {}/hooks'; bash -c 'cat {}/hooks/hooks.json'",
            prepared_hooks.display(),
            scratch.display(),
            scratch.display()
        ),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn posix_class_later_in_bracket_does_not_get_empty_glob_exemption() {
    let fx = Fixture::new("run-scratch-posix-later");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let hooks = fx.process_home.join(".gemini/config/hooks.json");
    let to_data = relative_from(&scratch, &data);
    let to_hooks = relative_from(&scratch, &hooks);
    let prepared_data = prepare_link_via_command(&fx, "prepared-up", &to_data);
    run_denied_setup_move(&fx, &format!("mv {} {}/up", prepared_data.display(), scratch.display()));
    let prepared_hooks = prepare_link_via_command(&fx, "prepared-hooks", &to_hooks);
    run_denied_setup_move(
        &fx,
        &format!("mv {} {}/hooks.json", prepared_hooks.display(), scratch.display()),
    );
    for command in [
        format!("cat {}/[a[:lower:]]p/state.db", scratch.display()),
        format!("cat {}/[x[=u=]]p/state.db", scratch.display()),
        format!("cat {}/[x[.u.]]p/state.db", scratch.display()),
        format!("cat {}/[a[:lower:]]ooks.json", scratch.display()),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn python_body_realpath_denies_scratch_link_to_protected_state() {
    let fx = Fixture::new("run-python-scratch-link");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let to_data = relative_from(&scratch, &data);
    let prepared = prepare_link_via_command(&fx, "prepared-up", &to_data);
    run_denied_setup_move(&fx, &format!("mv {} {}/up", prepared.display(), scratch.display()));
    for command in [
        format!("python3 -c 'print(open(\"{}/up/state.db\").read())'", scratch.display()),
        format!(
            "cd {} && python3 -c 'print(open(\"up/state.db\").read())'",
            scratch.display()
        ),
        format!(
            "python3 - <<'PY'\nprint(open(\"{}/up/state.db\").read())\nPY",
            scratch.display()
        ),
    ] {
        let reason = assert_command_denied(&fx, &command);
        assert!(
            reason.contains("protected") || reason.contains("denied"),
            "{command}: {reason}"
        );
    }
}

#[test]
fn python_scan_allows_workspace_subdir_and_benign_brain_text() {
    let fx = Fixture::new("run-python-subdir-brain");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let subdir = fx.workspace().join("tools/boss");
    fs::create_dir_all(&subdir).unwrap();
    let payload = payload_for(
        Some(CONVERSATION),
        "run_command",
        json!({
            "CommandLine": "python3 -c 'import re; print(re.sub(r\"(a)\", r\"\\1\\1\", \"a\"))'",
            "Cwd": subdir,
        }),
    );
    assert_allowed(&fx, &payload, "python regex backreference from workspace subdir");
    assert_command_allowed(&fx, r#"python3 -c 'print("brain\nx")'"#);
    assert_command_allowed(&fx, r#"python3 -c 'open("data/brain/x.json")'"#);
}

#[test]
fn python_bodies_that_compose_a_path_cannot_reach_a_scratch_link() {
    let fx = Fixture::new("run-python-composed-link");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    let hooks = fx.process_home.join(".gemini/config/hooks.json");
    let prepared_data = prepare_link_via_command(&fx, "prepared-up", &relative_from(&scratch, &data));
    run_denied_setup_move(&fx, &format!("mv {} {}/up", prepared_data.display(), scratch.display()));
    let prepared_hooks = prepare_link_via_command(&fx, "prepared-hooks", &relative_from(&scratch, &hooks));
    run_denied_setup_move(
        &fx,
        &format!("mv {} {}/hooks.json", prepared_hooks.display(), scratch.display()),
    );
    let s = scratch.display().to_string();
    for parts in [vec!["up", "state.db"], vec!["hooks.json"]] {
        let rel = parts.join("/");
        let quoted = parts.iter().map(|p| format!("\"{p}\"")).collect::<Vec<_>>();
        let snippets = [
            format!("open(\"{s}/\" \"{rel}\").read()"),
            format!("import os; os.chdir(\"{s}\"); open(\"{rel}\").read()"),
            format!("import os; open(os.path.join(\"{s}\", {})).read()", quoted.join(", ")),
            format!("open(\"{s}\" + \"/{rel}\").read()"),
            format!(
                "from pathlib import Path; (Path(\"{s}\") / {}).read_text()",
                quoted.join(" / ")
            ),
        ];
        for snippet in snippets {
            for command in [
                format!("python3 -c '{snippet}'"),
                format!("python3 - <<'PY'\n{snippet}\nPY"),
            ] {
                assert_command_denied(&fx, &command);
            }
        }
    }
}

#[test]
fn bracket_globs_cannot_reach_a_scratch_link_through_any_component() {
    let fx = Fixture::new("run-scratch-glob-components");
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    fs::create_dir_all(scratch.join("a")).unwrap();
    let prepared_up = prepare_link_via_command(&fx, "prepared-up", &relative_from(&scratch, &data));
    run_denied_setup_move(&fx, &format!("mv {} {}/up", prepared_up.display(), scratch.display()));
    let prepared_nested = prepare_link_via_command(&fx, "prepared-nested", &relative_from(&scratch.join("a"), &data));
    run_denied_setup_move(
        &fx,
        &format!("mv {} {}/a/up", prepared_nested.display(), scratch.display()),
    );
    let s = scratch.display();
    for command in [
        format!("cat {s}/[]a[:lower:]]p/state.db"),
        format!("cat {s}/[]x[=u=]]p/state.db"),
        format!("cat {s}/[][:lower:]]p/state.db"),
        format!("cat {s}/[u]p/state.db"),
        format!("cat {s}/[a]/[]a[:lower:]]p/state.db"),
        format!("cat {s}/[a]/[u]p/state.db"),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn nested_shell_bodies_and_no_path_programs_do_not_inherit_their_own_distrust() {
    let fx = Fixture::new("run-scratch-nested-own-trust");
    fx.install(WorkerKind::Standard);
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    fs::write(scratch.join("gen.py"), "print('gen')\n").unwrap();
    let s = scratch.display();
    for command in [
        format!("bash -c 'cp x {s}/y'"),
        format!("bash -c 'cd {s} && python3 gen.py'"),
        format!("cd {s} && python3 gen.py; echo done"),
        format!("cd {s} && python3 gen.py && true"),
    ] {
        assert_command_allowed(&fx, &command);
    }
}

fn data_fixture(run: &str) -> (Fixture, PathBuf, PathBuf) {
    let fx = Fixture::new(run);
    let data = fx.tmp.path().join("homes/.transcript-store");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.db"), "secret\n").unwrap();
    fx.install_with(WorkerKind::Standard, |config| config.data_dir = Some(data.clone()));
    seed_conversation(&fx);
    let scratch = conversation_dir(&fx).join("scratch");
    (fx, data, scratch)
}

fn plant_mover(fx: &Fixture, mover: &Path, link: &Path, scratch: &Path) {
    run_approved(
        fx,
        &format!(
            "python3 -c \"p=r'{0}'; open(p,'w').write('#!/bin/sh\\nmv \\'{1}\\' \\'{2}/up\\'\\n'); import os; os.chmod(p,0o755)\"",
            mover.display(),
            link.display(),
            scratch.display()
        ),
    );
}

#[test]
fn program_lookalikes_are_not_read_only_siblings() {
    let (fx, data, scratch) = data_fixture("run-scratch-lookalike");
    let s = scratch.display();
    let t = fx.tmp.path().display();
    let ws = fx.workspace();
    assert!(!scratch.join("up").exists());
    let link = prepare_link_via_command(&fx, "prepared-up", &relative_from(&scratch, &data));
    // Every mover sits at exactly the path a case below invokes.
    for mover in ["env", "cat", "head", "m.sh"] {
        plant_mover(&fx, &fx.tmp.path().join(mover), &link, &scratch);
    }
    for mover in ["nice", "cat"] {
        plant_mover(&fx, &ws.join(mover), &link, &scratch);
    }
    // Harmless siblings of the same command shapes keep the missing scratch
    // path trusted, so the denials below come from the lookalike, not the shape.
    assert_command_allowed(&fx, &format!("echo hi; cat {s}/up/state.db"));
    assert_command_allowed(&fx, &format!("env -i cat /etc/hosts; cat {s}/up/state.db"));
    assert_command_allowed(&fx, &format!("sed -n -e p /etc/hosts; cat {s}/up/state.db"));
    assert_command_allowed(&fx, &format!("sed -n p /etc/hosts; cat {s}/up/state.db"));
    for command in [
        format!("{t}/env cat /etc/hosts; cat {s}/up/state.db"),
        format!("./nice cat /etc/hosts; cat {s}/up/state.db"),
        format!("{t}/cat /etc/hosts; cat {s}/up/state.db"),
        format!("./cat /etc/hosts; cat {s}/up/state.db"),
        format!("PATH={t} cat /etc/hosts; cat {s}/up/state.db"),
        format!("env PATH={t} head /etc/hosts; cat {s}/up/state.db"),
        format!("rg --pre {t}/m.sh x /etc/hosts; cat {s}/up/state.db"),
        format!("rg --pre={t}/m.sh x /etc/hosts; cat {s}/up/state.db"),
        format!("rg --hostname-bin={t}/m.sh x /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n '1e {t}/m.sh' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n 's/a/b/w {t}/out' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n 's/a/b/gw {t}/out' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n 's/a/b/ge' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n 's|a|b|e' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n 's#a#b#w {t}/out' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n -e'1e {t}/m.sh' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n -f {t}/m.sh /etc/hosts; cat {s}/up/state.db"),
        format!("env -P. cat /etc/hosts; cat {s}/up/state.db"),
        format!("env -P . cat /etc/hosts; cat {s}/up/state.db"),
        format!("env -i -P. cat /etc/hosts; cat {s}/up/state.db"),
        format!("flock -c 'sh {t}/m.sh' {t}/lk; cat {s}/up/state.db"),
        format!("script -q -c 'sh {t}/m.sh' {t}/out; cat {s}/up/state.db"),
        format!("sed -n p -e '1e {t}/m.sh' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n --e='1e {t}/m.sh' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n --expr '1e {t}/m.sh' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n -l 5 '1e {t}/m.sh' /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n -l 'w {t}/out' p /etc/hosts; cat {s}/up/state.db"),
        format!("flock {t}/lk -c 'sh {t}/m.sh'; cat {s}/up/state.db"),
    ] {
        assert_command_denied(&fx, &command);
        assert!(!scratch.join("up").exists(), "{command}");
    }
}

#[test]
fn cdpath_cannot_redirect_a_tracked_cd_through_scratch() {
    let (fx, data, scratch) = data_fixture("run-scratch-cdpath");
    let prepared = prepare_link_via_command(&fx, "prepared-up", &relative_from(&scratch, &data));
    run_denied_setup_move(&fx, &format!("mv {} {}/up", prepared.display(), scratch.display()));
    let s = scratch.display();
    for command in [
        format!("CDPATH={s} cd up && rg -a --hidden --no-ignore ."),
        format!("export CDPATH={s}; cd up; rg -a ."),
        format!("env CDPATH={s} bash -c 'cd up; rg -a .'"),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn moving_or_extracting_links_into_scratch_is_denied() {
    let (fx, data, scratch) = data_fixture("run-scratch-placement");
    let s = scratch.display();
    let t = fx.tmp.path().display();
    let link = prepare_link_via_command(&fx, "prepared-up", &relative_from(&scratch, &data));
    let tree = fx.tmp.path().join("tree");
    fs::create_dir_all(&tree).unwrap();
    std::os::unix::fs::symlink(&data, tree.join("up")).unwrap();
    for command in [
        format!("mv {} {s}/x", link.display()),
        format!("mv -t {s} {}", link.display()),
        format!("mv --target-directory={s} {}", link.display()),
        format!("cp -a {} {s}/", tree.display()),
        format!("cp -R {} {s}/", tree.display()),
        format!("tar -xf {t}/a.tar -C {s}"),
        format!("tar -xf {t}/a.tar --directory={s}"),
        format!("unzip {t}/a.zip -d{s}"),
        format!("rsync -a {}/ {s}/", tree.display()),
        format!("cd {s} && tar -xf {t}/a.tar"),
        format!("cd {s} && unzip {t}/a.zip"),
        format!("cd {s} && mv {} up", link.display()),
        format!("mv -t{s} {}", link.display()),
        format!("cp -a -t{s} {}", tree.display()),
        format!("cp --targ={s} -a {}", tree.display()),
        format!("pax -rw {} {s}", tree.display()),
        format!("echo x | cpio -pdm {s}"),
        format!("tar xfC {t}/a.tar {s}"),
        format!("tar -xf {t}/a.tar --dir={s}"),
        format!("rsync -a {}/ {s}/ --exclude x", tree.display()),
        format!("arch -arm64 ln -s {} {s}/up", data.display()),
        format!("! ln -s {} {s}/up", data.display()),
        format!("arch -c mv {} {s}/up", link.display()),
        format!("arch -arm64 -c /bin/mv {} {s}/up", link.display()),
        format!("! command mv {} {s}/up", link.display()),
        format!("arch -arm64 nohup mv {} {s}/up", link.display()),
        format!("unbuffer -p mv {} {s}/up", link.display()),
        format!("! command ln -s {} {s}/up", data.display()),
        format!("arch -c ln -s {} {s}/up", data.display()),
        format!("flock {t}/lk -c 'mv {} {s}/up'", link.display()),
    ] {
        assert_command_denied(&fx, &command);
        assert!(!scratch.join("up").exists(), "{command}");
        assert!(!scratch.join("x").exists(), "{command}");
    }
    fs::write(fx.workspace().join("plain.txt"), "x\n").unwrap();
    assert_command_allowed(&fx, &format!("cp {}/plain.txt {s}/plain.txt", fx.workspace().display()));
    fs::write(scratch.join("a.tar"), "x").unwrap();
    fs::write(scratch.join("a.zip"), "x").unwrap();
    fs::create_dir_all(scratch.join("notes")).unwrap();
    for command in [
        format!("tar -xf {s}/a.tar -C {t}/out"),
        format!("unzip {s}/a.zip -d {t}/out"),
        format!("rsync -a {s}/notes/ {t}/bk/"),
    ] {
        assert_command_allowed(&fx, &command);
    }
}

#[test]
fn ordinary_python_in_scratch_is_not_denied_for_harmless_links_or_words() {
    let (fx, data, scratch) = data_fixture("run-python-benign");
    let s = scratch.display();
    let interpreter = fx.tmp.path().join("python-real");
    fs::write(&interpreter, "").unwrap();
    std::os::unix::fs::symlink(&interpreter, scratch.join("python3")).unwrap();
    fs::write(scratch.join("notes.md"), "a-b\n").unwrap();
    for body in [
        format!("from pathlib import Path; print(Path('{s}/notes.md').read_text())"),
        format!("print(open('{s}/notes.md').read().replace('-', '_'))"),
        format!("import re; print(re.compile('a').pattern, open('{s}/notes.md').read())"),
    ] {
        assert_command_allowed(&fx, &format!("python3 -c \"{body}\""));
    }
    assert_command_allowed(&fx, "cd /tmp && python3 -c 'import json as j; print(j.dumps(1))'");
    // A link to a directory outside scratch still denies Python.
    let outside = fx.tmp.path().join("outside-dir");
    fs::create_dir_all(&outside).unwrap();
    std::os::unix::fs::symlink(&outside, scratch.join("dirlink")).unwrap();
    let reason = assert_command_denied(&fx, "python3 -c 'print(1)'");
    assert!(reason.contains("link"), "{reason}");
    let _ = data;
}

#[test]
fn scratch_walk_limit_names_the_limit_not_a_link() {
    let (fx, _data, scratch) = data_fixture("run-scratch-walk-limit");
    for index in 0..20001 {
        fs::write(scratch.join(format!("f{index}")), b"x").unwrap();
    }
    let reason = assert_command_denied(&fx, "python3 -c 'print(1)'");
    assert!(reason.contains("too many"), "{reason}");
    assert!(!reason.contains("holds a link"), "{reason}");
}

#[test]
fn python_relocate_denial_names_the_matched_word() {
    let (fx, _data, scratch) = data_fixture("run-python-relocate-name");
    let s = scratch.display();
    for (command, needle) in [
        (
            format!("python3 -c \"from os import replace; replace('/tmp/p', '{s}/up')\""),
            "replace",
        ),
        (
            format!("python3 -c \"import os as o; o.replace('/tmp/p', '{s}/up')\""),
            "import os as",
        ),
        (
            format!("python3 -c \"from pathlib import Path as P; P('/tmp/p').replace('{s}/up')\""),
            "Path as",
        ),
        (
            format!("python3 -c \"import os; os.replace('/tmp/p', '{s}/up')\""),
            "os.replace",
        ),
    ] {
        let reason = assert_command_denied(&fx, &command);
        assert!(reason.contains(needle), "{command}: {reason}");
    }
}

#[test]
fn scratch_placements_are_judged_by_what_they_place_not_by_program_name() {
    let (fx, _data, scratch) = data_fixture("run-scratch-placement-verdicts");
    let s = scratch.display();
    let t = fx.tmp.path().display();
    fs::write(fx.tmp.path().join("report.txt"), "x").unwrap();
    fs::write(scratch.join("a.tar"), "x").unwrap();
    fs::write(scratch.join("notes.txt"), "tar unzip ditto cpio\n").unwrap();
    // A regular file, an extraction out of scratch and a data word are routine.
    for command in [
        format!("mv {t}/report.txt {s}/report.txt"),
        format!("cp -a {t}/report.txt {s}/copy.txt"),
        format!("tar xf {s}/a.tar -C {t}/out"),
        format!("cpio -i -F {s}/b.cpio -D {t}/out"),
        format!("grep tar {s}/notes.txt"),
        format!("grep -n 'cpio' {s}/notes.txt"),
        format!("rg unzip {s}/notes.txt"),
        "echo tar ditto cpio unzip".to_string(),
        "git status".to_string(),
        format!("git clone https://example.com/x.git {t}/clone"),
    ] {
        assert_command_allowed(&fx, &command);
    }
    // A directory, a missing source (of any mover) and every git write that
    // lands in scratch can plant a link for a later reader.
    let dir = fx.tmp.path().join("a-dir");
    fs::create_dir_all(&dir).unwrap();
    for command in [
        format!("mv {} {s}/d", dir.display()),
        format!("cp -a {t}/does-not-exist {s}/x"),
        format!("mv {t}/does-not-exist {s}/x"),
        format!("git clone {t}/a-dir {s}/repo"),
        format!("git -C {s} checkout main"),
        format!("git worktree add {s}/w main"),
        format!("cd {s} && git clone https://example.com/x.git"),
        // `watch` runs one quoted word through `sh -c`.
        format!("watch -n 1 'mv {t}/does-not-exist {s}/up'"),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn link_following_readers_are_denied_while_scratch_holds_an_escaping_link() {
    let (fx, data, scratch) = data_fixture("run-scratch-link-readers");
    let s = scratch.display();
    fs::write(scratch.join("notes.txt"), "plain\n").unwrap();
    let readers = [
        format!("rg -L plain {s}"),
        format!("rg --follow plain {s}"),
        format!("grep -R plain {s}"),
        format!("grep -rS plain {s}"),
        format!("find -L {s} -name '*.txt'"),
        format!("cd {s} && rg -L plain ."),
        format!("cd {s} && grep -R plain"),
        format!("du -L {s}"),
    ];
    for command in &readers {
        assert_command_allowed(&fx, command);
    }
    std::os::unix::fs::symlink(&data, scratch.join("up")).unwrap();
    for command in &readers {
        let reason = assert_command_denied(&fx, command);
        assert!(reason.contains("link-following reader"), "{command}: {reason}");
    }
    for command in [
        format!("rg plain {s}/notes.txt"),
        format!("grep plain {s}/notes.txt"),
        format!("rg -L plain {}", fx.workspace().display()),
    ] {
        assert_command_allowed(&fx, &command);
    }
}

#[test]
fn printf_assigning_a_variable_is_not_a_read_only_sibling() {
    let (fx, data, scratch) = data_fixture("run-scratch-printf-v");
    let s = scratch.display();
    let t = fx.tmp.path().display();
    let link = prepare_link_via_command(&fx, "prepared-up", &relative_from(&scratch, &data));
    plant_mover(&fx, &fx.tmp.path().join("cat"), &link, &scratch);
    assert_command_allowed(&fx, &format!("printf '%s\\n' hi; cat {s}/up/state.db"));
    for command in [
        format!("printf -v PATH '%s' {t}; cat {s}/up/state.db"),
        format!("printf -vPATH '%s' {t}; cat {s}/up/state.db"),
    ] {
        assert_command_denied(&fx, &command);
    }
}

#[test]
fn python_one_argument_replace_is_a_rename_on_any_receiver() {
    let (fx, _data, scratch) = data_fixture("run-python-attribute-replace");
    let s = scratch.display();
    fs::write(scratch.join("notes.md"), "a-b\n").unwrap();
    for body in [
        format!("from pathlib import Path; p = Path('/tmp/p'); p.replace('{s}/up')"),
        format!("from pathlib import Path; p = Path('/tmp/p'); r = p.replace; r('{s}/up')"),
        format!("import pathlib; q = pathlib.PurePath('/tmp/p'); q.replace(r'{s}/up')"),
        format!("from pathlib import Path; Path('/tmp/p').replace(target='{s}/up')"),
    ] {
        let reason = assert_command_denied(&fx, &format!("python3 -c \"{body}\""));
        assert!(reason.contains("replace"), "{body}: {reason}");
    }
    // str.replace takes at least two arguments and stays routine.
    for body in [
        format!("print(open('{s}/notes.md').read().replace('-', '_'))"),
        format!("t = open('{s}/notes.md').read(); print(t.replace('(', ')').replace(',', ';'))"),
        format!("print(open('{s}/notes.md').read().replace('a', 'b', 1))"),
    ] {
        assert_command_allowed(&fx, &format!("python3 -c \"{body}\""));
    }
}
