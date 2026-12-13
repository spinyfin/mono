use super::PATH_GUARD_SCRIPT;
use serde_json::{Value, json};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn verdict(data: &Path, brain: &Path, payload: Value) -> String {
    let mut child = Command::new("python3")
        .args(["-c", PATH_GUARD_SCRIPT])
        .env("BOSS_DATA_DIR", data)
        .env("BOSS_AGY_SCRATCH_ROOT", brain)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    result["decision"].as_str().unwrap().to_owned()
}

#[test]
fn conversation_allowance_is_scoped_in_both_path_and_substring_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    std::fs::create_dir_all(sessions.join("c1/scratch")).unwrap();
    std::fs::create_dir_all(sessions.join("c1/.system_generated/steps/3")).unwrap();
    let brain = tmp.path().join("brain");
    std::os::unix::fs::symlink(&sessions, &brain).unwrap();
    for base in [&brain, &sessions] {
        let safe = base.join("c1/scratch/helper.py");
        let spill = base.join("c1/.system_generated/steps/3/output.txt");
        let task = base.join("c1/.system_generated/tasks/task-2.log");
        for path in [&safe, &spill, &task] {
            for tool in ["Read", "Write"] {
                assert_eq!(
                    verdict(
                        &data,
                        &brain,
                        json!({
                            "session_id": "c1", "tool_name": tool, "tool_input": {"file_path": path}
                        })
                    ),
                    "approve"
                );
            }
            assert_eq!(
                verdict(
                    &data,
                    &brain,
                    json!({
                        "session_id": "c1", "tool_name": "Bash",
                        "tool_input": {"command": format!("cat '{}'", path.display())}
                    })
                ),
                "approve"
            );
        }
        for path in [
            base.join("c1"),
            base.join("c1/.system_generated"),
            base.join("c1/.system_generated/tasks/.."),
            base.join("c1/.system_generated/logs/transcript_full.jsonl"),
            base.join("c2/scratch/helper.py"),
            data.join("settings.json"),
            base.join("c1/scratch/../.system_generated/logs/transcript_full.jsonl"),
        ] {
            let physical = path
                .strip_prefix(&brain)
                .map_or_else(|_| path.clone(), |suffix| sessions.join(suffix));
            for command in [
                format!("cat '{}'", path.display()),
                format!("cat '{}' '{}'", safe.display(), path.display()),
                format!("cat '{}'; P='{}'; cat \"$P\"", safe.display(), physical.display()),
            ] {
                assert_eq!(
                    verdict(
                        &data,
                        &brain,
                        json!({
                            "session_id": "c1", "tool_name": "Bash", "tool_input": {"command": command}
                        })
                    ),
                    "block",
                    "{command}"
                );
            }
        }
        for session in ["c2", "../c1", "c1/../c1", ""] {
            assert_eq!(
                verdict(
                    &data,
                    &brain,
                    json!({
                        "session_id": session, "tool_name": "Read", "tool_input": {"file_path": safe}
                    })
                ),
                "block"
            );
        }
        // A safe operand elsewhere in the call must not mask the prefix of
        // a quoted assignment whose concatenated suffix escapes scratch.
        if base == &sessions {
            let command = format!(
                "cat '{}'; P='{}'/../../.system_generated/logs/transcript_full.jsonl; cat \"$P\"",
                safe.display(),
                safe.display()
            );
            assert_eq!(
                verdict(
                    &data,
                    &brain,
                    json!({
                        "session_id": "c1", "tool_name": "Bash", "tool_input": {"command": command}
                    })
                ),
                "block"
            );
        }
    }
    std::os::unix::fs::symlink(data.join("settings.json"), sessions.join("c1/scratch/alias")).unwrap();
    assert_eq!(
        verdict(
            &data,
            &brain,
            json!({
                "session_id": "c1", "tool_name": "Read",
                "tool_input": {"file_path": brain.join("c1/scratch/alias")}
            })
        ),
        "block"
    );
}

fn relative_from(from_dir: &Path, to: &Path) -> std::path::PathBuf {
    crate::test_support::relative_from(from_dir, to)
}

fn run_approved(data: &Path, brain: &Path, command: &str) {
    assert_eq!(
        verdict(
            data,
            brain,
            json!({
                "session_id": "c1", "tool_name": "Bash",
                "tool_input": {"command": command}
            })
        ),
        "approve",
        "{command}"
    );
    run_unguarded(command);
}

/// Models a link that reached scratch some way the guard does not see (the
/// move itself is blocked, and that block is asserted here), so a later
/// reader can be tested against the planted state.
fn run_denied_setup_move(data: &Path, brain: &Path, command: &str) {
    assert_eq!(
        verdict(
            data,
            brain,
            json!({
                "session_id": "c1", "tool_name": "Bash",
                "tool_input": {"command": command}
            })
        ),
        "block",
        "{command}"
    );
    run_unguarded(command);
}

fn run_unguarded(command: &str) {
    let status = Command::new("bash").arg("-c").arg(command).status().unwrap();
    assert!(status.success(), "{command}");
}

#[test]
fn link_creation_and_unmodeled_bracket_globs_do_not_skip_scratch() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    std::fs::create_dir_all(sessions.join("c1/scratch")).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    let brain = tmp.path().join("brain");
    std::os::unix::fs::symlink(&sessions, &brain).unwrap();
    let scratch = brain.join("c1/scratch");
    // Relative target that, from tmp, stays outside data, but after a move
    // into scratch resolves at data. Destination names are absent so the
    // skip cannot lean on a pre-existing scratch/up link.
    let to_data = relative_from(&scratch, &data);
    std::os::unix::fs::symlink(&to_data, tmp.path().join("prepared-up")).unwrap();
    std::os::unix::fs::symlink(&to_data, tmp.path().join("prepared-link")).unwrap();
    std::fs::create_dir_all(sessions.join("c1/scratch/d")).unwrap();
    std::fs::write(sessions.join("c1/scratch/d/state.db"), "decoy\n").unwrap();
    std::fs::write(sessions.join("c1/scratch/file"), "decoy\n").unwrap();
    let prepared_up = tmp.path().join("prepared-up");
    let prepared_link = tmp.path().join("prepared-link");
    let old_dir = tmp.path().join("old-d");
    for command in [
        format!("ln -s ../../../../../../.. {}/climb", scratch.display()),
        format!("echo ok\nln -s ../../../../../../.. {}/climb", scratch.display()),
        format!("FOO=1 ln -s ../../../../../../.. {}/climb", scratch.display()),
        format!("env ln -s ../../../../../../.. {}/climb", scratch.display()),
        format!("command ln -s ../../../../../../.. {}/climb", scratch.display()),
        format!("(ln -s ../../../../../../.. {}/climb)", scratch.display()),
        format!("env cp -s ../../../../../../.. {}/climb", scratch.display()),
        format!("cat {}/[[:lower:]]p/state.db", scratch.display()),
        format!("cat {}/[[=u=]]p/state.db", scratch.display()),
        format!("cat {}/[[.u.]]p/state.db", scratch.display()),
        format!("cat {}/[!x]p/state.db", scratch.display()),
        format!(
            "ln -s ../../../../../../.. {}/climb && cat {}/climb/state.db",
            scratch.display(),
            scratch.display()
        ),
        format!(
            "python3 -c 'import os; os.symlink(\"../../../../../../..\", \"{}/climb\")' && cat {}/climb/state.db",
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv {} {}/planted && cat {}/planted/state.db",
            prepared_up.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "cp -a {} {}/planted-cp && cat {}/planted-cp/state.db",
            prepared_link.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv {} {} && mv {} {}/d && cat {}/d/state.db",
            scratch.join("d").display(),
            old_dir.display(),
            prepared_up.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "mv -f {} {}/file && cat {}/file",
            prepared_up.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "cp -a {} {}/file && cat {}/file",
            prepared_link.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "ditto {} {}/planted-ditto && cat {}/planted-ditto/state.db",
            prepared_up.display(),
            scratch.display(),
            scratch.display()
        ),
        format!(
            "bash -c 'mv {} {}/planted-bash' && cat {}/planted-bash/state.db",
            prepared_up.display(),
            scratch.display(),
            scratch.display()
        ),
    ] {
        assert_eq!(
            verdict(
                &data,
                &brain,
                json!({
                    "session_id": "c1", "tool_name": "Bash",
                    "tool_input": {"command": command}
                })
            ),
            "block",
            "{command}"
        );
    }
}

#[test]
fn same_command_mv_cd_rg_and_nested_bodies_do_not_skip_scratch() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    std::fs::create_dir_all(sessions.join("c1/scratch")).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    let brain = tmp.path().join("brain");
    std::os::unix::fs::symlink(&sessions, &brain).unwrap();
    let scratch = brain.join("c1/scratch");
    let hooks_dir = tmp.path().join("gemini-config");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    std::fs::write(hooks_dir.join("hooks.json"), "{}\n").unwrap();
    let to_data = relative_from(&scratch, &data);
    let to_hooks = relative_from(&scratch, &hooks_dir);
    let prepared_data = tmp.path().join("prepared-up");
    let prepared_hooks = tmp.path().join("prepared-hooks");
    run_approved(
        &data,
        &brain,
        &format!("ln -s {} {}", to_data.display(), prepared_data.display()),
    );
    run_approved(
        &data,
        &brain,
        &format!("ln -s {} {}", to_hooks.display(), prepared_hooks.display()),
    );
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
        assert_eq!(
            verdict(
                &data,
                &brain,
                json!({
                    "session_id": "c1", "tool_name": "Bash",
                    "tool_input": {"command": command}
                })
            ),
            "block",
            "{command}"
        );
    }
}

#[test]
fn posix_class_later_in_bracket_does_not_skip_scratch_after_mv() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    std::fs::create_dir_all(sessions.join("c1/scratch")).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    let brain = tmp.path().join("brain");
    std::os::unix::fs::symlink(&sessions, &brain).unwrap();
    let scratch = brain.join("c1/scratch");
    let hooks_dir = tmp.path().join("gemini-config");
    std::fs::create_dir_all(&hooks_dir).unwrap();
    std::fs::write(hooks_dir.join("hooks.json"), "{}\n").unwrap();
    let to_data = relative_from(&scratch, &data);
    let to_hooks = relative_from(&scratch, &hooks_dir);
    let prepared_data = tmp.path().join("prepared-up");
    let prepared_hooks = tmp.path().join("prepared-hooks");
    run_approved(
        &data,
        &brain,
        &format!("ln -s {} {}", to_data.display(), prepared_data.display()),
    );
    run_denied_setup_move(
        &data,
        &brain,
        &format!("mv {} {}/up", prepared_data.display(), scratch.display()),
    );
    run_approved(
        &data,
        &brain,
        &format!("ln -s {} {}", to_hooks.display(), prepared_hooks.display()),
    );
    run_denied_setup_move(
        &data,
        &brain,
        &format!("mv {} {}/hooks.json", prepared_hooks.display(), scratch.display()),
    );
    for command in [
        format!("cat {}/[a[:lower:]]p/state.db", scratch.display()),
        format!("cat {}/[x[=u=]]p/state.db", scratch.display()),
        format!("cat {}/[x[.u.]]p/state.db", scratch.display()),
        format!("cat {}/[a[:lower:]]ooks.json", scratch.display()),
    ] {
        assert_eq!(
            verdict(
                &data,
                &brain,
                json!({
                    "session_id": "c1", "tool_name": "Bash",
                    "tool_input": {"command": command}
                })
            ),
            "block",
            "{command}"
        );
    }
}

fn bash_verdict(data: &Path, brain: &Path, command: &str) -> String {
    verdict(
        data,
        brain,
        json!({
            "session_id": "c1", "tool_name": "Bash",
            "tool_input": {"command": command}
        }),
    )
}

#[test]
fn wildcard_candidates_are_expanded_through_scratch_links() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    std::fs::create_dir_all(sessions.join("c1/scratch/a")).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    std::fs::write(sessions.join("c1/scratch/helper.py"), "print(1)\n").unwrap();
    let brain = tmp.path().join("brain");
    std::os::unix::fs::symlink(&sessions, &brain).unwrap();
    let scratch = brain.join("c1/scratch");
    let command = format!("cat {}/*.py", scratch.display());
    assert_eq!(bash_verdict(&data, &brain, &command), "approve", "{command}");
    for (name, from) in [("up", scratch.clone()), ("a/up", scratch.join("a"))] {
        let prepared = tmp.path().join(format!("prepared-{}", name.replace('/', "-")));
        run_approved(
            &data,
            &brain,
            &format!("ln -s {} {}", relative_from(&from, &data).display(), prepared.display()),
        );
        run_denied_setup_move(
            &data,
            &brain,
            &format!("mv {} {}/{name}", prepared.display(), scratch.display()),
        );
    }
    let s = scratch.display();
    for command in [
        format!("cat {s}/[u]p/state.db"),
        format!("cat {s}/[]a[:lower:]]p/state.db"),
        format!("cat {s}/[][:lower:]]p/state.db"),
        format!("cat {s}/[a]/[]a[:lower:]]p/state.db"),
        format!("cat {s}/[a]/[u]p/state.db"),
        format!("cat {s}/*/state.db"),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
    }
}

#[test]
fn executable_heredoc_bodies_are_inspected_but_data_heredocs_are_not() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    let brain = tmp.path().join("brain");
    std::fs::create_dir_all(&brain).unwrap();
    let alias = tmp.path().join("boss-alias");
    std::os::unix::fs::symlink(&data, &alias).unwrap();
    let target = alias.join("state.db");
    for command in [
        format!("bash <<'EOF'\ncat {}\nEOF", target.display()),
        format!("sh -s <<EOF\ncat {}\nEOF", target.display()),
        format!("python3 - <<'EOF'\nprint(open(\"{}\").read())\nEOF", target.display()),
        format!("bash <<'EOF'\nbash -c 'cat {}'\nEOF", target.display()),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
    }
    let command = format!("cat <<'EOF'\n{}\nEOF", target.display());
    assert_eq!(bash_verdict(&data, &brain, &command), "approve", "{command}");
    assert_eq!(bash_verdict(&data, &brain, "bash <<'EOF'\necho hi\nEOF"), "approve");
}

fn data_fixture() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    let brain = tmp.path().join("brain");
    std::fs::create_dir_all(&brain).unwrap();
    (tmp, data, brain)
}

#[test]
fn heredocs_piped_into_executors_or_written_then_run_are_inspected() {
    let (tmp, data, brain) = data_fixture();
    let alias = tmp.path().join("boss-alias");
    std::os::unix::fs::symlink(&data, &alias).unwrap();
    let target = alias.join("state.db");
    let t = target.display();
    for command in [
        format!("cat <<'EOF' | bash\ncat {t}\nEOF"),
        format!("cat <<EOF | sh\ncat {t}\nEOF"),
        format!("tee /dev/null <<'EOF' | bash\ncat {t}\nEOF"),
        format!("cat <<'EOF' | python3 -\nprint(open(\"{t}\").read())\nEOF"),
        format!("cat <<'EOF' > s.sh\ncat {t}\nEOF\nbash s.sh"),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
    }
    for command in [
        format!("cat <<'EOF' | grep x\n{t}\nEOF"),
        "cat <<'EOF' | bash\necho hi\nEOF".to_owned(),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "approve", "{command}");
    }
}

#[test]
fn heredocs_for_unlisted_consumers_and_spaced_aliases_are_inspected() {
    let (tmp, data, brain) = data_fixture();
    let alias = tmp.path().join("boss-alias");
    std::os::unix::fs::symlink(&data, &alias).unwrap();
    let spaced = tmp.path().join("boss alias");
    std::os::unix::fs::symlink(&data, &spaced).unwrap();
    let t = alias.join("state.db");
    let t = t.display();
    let st = spaced.join("state.db");
    let st = st.display();
    for command in [
        format!("xargs cat <<'EOF'\n{t}\nEOF"),
        format!("cat <<'EOF' | xargs cat\n{t}\nEOF"),
        format!("cat <<'EOF' | awk '{{system($0)}}'\ncat {t}\nEOF"),
        format!("cat <<'EOF' | sqlite3\n.open {t}\nEOF"),
        format!("cat <<'EOF' > s.sh\ncat {t}\nEOF\n./s.sh"),
        format!("cat <<'EOF' | python3 -\nprint(open(\"{st}\").read())\nEOF"),
        format!("cat <<'EOF' > s.sh\ncat '{st}'\nEOF\nbash s.sh"),
        format!(
            "cat <<'EOF' > s.sh\ncat {}\nEOF\nbash s.sh",
            st.to_string().replace(' ', "\\ ")
        ),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
    }
    for command in [
        format!("cat <<'EOF' > notes.txt\n{t}\nEOF"),
        format!("cat <<'EOF' | grep x\n{st}\nEOF"),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "approve", "{command}");
    }
}

#[test]
fn wildcards_keep_the_literal_check_and_native_paths_are_not_expanded() {
    let (tmp, data, brain) = data_fixture();
    let d = data.display();
    for command in [
        format!("touch {d}/x*"),
        format!("mkdir {d}/d?"),
        format!("touch {d}/[n]ew"),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
    }
    // Same-command plant-and-read: the expansion is empty when the guard runs.
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    std::fs::create_dir_all(sessions.join("c1/scratch")).unwrap();
    std::os::unix::fs::symlink(&sessions, tmp.path().join("brain2")).unwrap();
    let brain2 = tmp.path().join("brain2");
    let s = brain2.join("c1/scratch");
    let s = s.display();
    for command in [
        format!("mv /tmp/p {s}/up; cat {s}/u*/state.db"),
        format!("mv /tmp/p {s}/up; cat {s}/[u]p/state.db"),
    ] {
        assert_eq!(bash_verdict(&data, &brain2, &command), "block", "{command}");
    }
    // A native tool's path is a literal name: a bracket is not a wildcard.
    let alias = tmp.path().join("alias1");
    std::os::unix::fs::symlink(data.join("state.db"), &alias).unwrap();
    let bracketed = tmp.path().join("alias[1]");
    std::os::unix::fs::symlink(data.join("state.db"), &bracketed).unwrap();
    let native = |tool: &str, key: &str, path: &Path| {
        verdict(
            &data,
            &brain,
            json!({"session_id": "c1", "tool_name": tool, "tool_input": {key: path}}),
        )
    };
    assert_eq!(native("Read", "file_path", &bracketed), "block");
    assert_eq!(native("Write", "file_path", &data.join("new[1].txt")), "block");
    assert_eq!(native("Write", "file_path", &data.join("new*.txt")), "block");
    assert_eq!(
        native("NotebookEdit", "notebook_path", &data.join("n[1].ipynb")),
        "block"
    );
    let patch = format!("*** Begin Patch\n*** Add File: {}/p[1].txt\n+x\n*** End Patch", d);
    assert_eq!(
        verdict(
            &data,
            &brain,
            json!({"session_id": "c1", "tool_name": "apply_patch", "tool_input": {"input": patch}}),
        ),
        "block"
    );
    assert_eq!(native("Read", "file_path", &tmp.path().join("plain[1].txt")), "approve");
}

#[test]
fn glob_expansion_past_the_limit_fails_closed() {
    let (tmp, data, brain) = data_fixture();
    let aliases = tmp.path().join("aliases");
    for index in 0..2001 {
        std::fs::create_dir_all(aliases.join(format!("d{index:04}"))).unwrap();
    }
    std::os::unix::fs::symlink(&data, aliases.join("zz")).unwrap();
    let command = format!("cat {}/*/state.db", aliases.display());
    assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
}

fn bash_verdict_at(data: &Path, brain: &Path, command: &str, cwd: &Path) -> String {
    verdict(
        data,
        brain,
        json!({
            "session_id": "c1",
            "tool_name": "Bash",
            "cwd": cwd,
            "tool_input": {"command": command}
        }),
    )
}

/// Production-shaped layout: the conversation scratch lives under the data
/// directory, so a missing `scratch/up` is only approvable through the scratch
/// skip and a distrusted spelling falls through to the data-dir check.
fn production_fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("Boss state");
    let sessions = data.join("executions/run/transcripts/agy/sessions");
    let scratch = sessions.join("c1/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    std::fs::write(data.join("state.db"), "secret\n").unwrap();
    let brain = tmp.path().join("brain");
    std::os::unix::fs::symlink(&sessions, &brain).unwrap();
    (tmp, data, brain, scratch)
}

/// Creates the mover through an approved command, then returns. The script
/// names the scratch path relative to its own directory and quotes it, because
/// the data directory name contains a space and an approved command may not
/// spell the data directory's absolute path.
fn plant_mover(data: &Path, brain: &Path, mover: &Path, link: &Path, scratch: &Path) {
    let dir = mover.parent().unwrap();
    let rel_scratch = relative_from(dir, scratch);
    let rel_link = std::path::PathBuf::from(link.file_name().unwrap());
    run_approved(
        data,
        brain,
        &format!(
            "printf '%s\\n' '#!/bin/sh' 'cd \"$(dirname \"$0\")\" || exit 1' \"mv '{}' '{}/up'\" > '{}' && chmod 755 '{}'",
            rel_link.display(),
            rel_scratch.display(),
            mover.display(),
            mover.display()
        ),
    );
}

#[test]
fn a_planted_mover_really_moves_the_link() {
    let (tmp, data, brain, scratch) = production_fixture();
    let link = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            link.display()
        ),
    );
    let mover = tmp.path().join("m.sh");
    plant_mover(&data, &brain, &mover, &link, &scratch);
    assert!(!scratch.join("up").exists());
    let status = Command::new(&mover).status().unwrap();
    assert!(status.success());
    assert!(scratch.join("up").symlink_metadata().unwrap().file_type().is_symlink());
}

#[test]
fn lookalike_programs_are_not_read_only_siblings() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    let t = tmp.path().display();
    let link = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            link.display()
        ),
    );
    // Every mover sits at exactly the path a case below invokes; scratch/up
    // stays absent so only the sibling classifier decides the verdict.
    for mover in ["env", "nice", "cat", "head", "m.sh"] {
        plant_mover(&data, &brain, &tmp.path().join(mover), &link, &scratch);
    }
    let cwd = tmp.path();
    for command in [
        format!("echo hi; cat {s}/up/state.db"),
        format!("env -i cat /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n -e p /etc/hosts; cat {s}/up/state.db"),
        format!("sed -n p /etc/hosts; cat {s}/up/state.db"),
    ] {
        assert_eq!(bash_verdict_at(&data, &brain, &command, cwd), "approve", "{command}");
    }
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
        assert_eq!(bash_verdict_at(&data, &brain, &command, cwd), "block", "{command}");
        assert!(!scratch.join("up").exists(), "{command}");
    }
}

#[test]
fn launchers_the_wrapper_list_misses_do_not_hide_link_creation() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    for command in [
        format!("ln -s '{}' {s}/up", data.display()),
        format!("arch -arm64 ln -s '{}' {s}/up", data.display()),
        format!("arch -arch arm64 ln -s '{}' {s}/up", data.display()),
        format!("unbuffer ln -s '{}' {s}/up", data.display()),
        format!("! ln -s '{}' {s}/up", data.display()),
        format!("coproc ln -s '{}' {s}/up", data.display()),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "block",
            "{command}"
        );
        assert!(!scratch.join("up").exists(), "{command}");
    }
}

#[test]
fn cdpath_cannot_redirect_a_tracked_cd_through_scratch() {
    let (tmp, data, brain) = data_fixture();
    let scratch = brain.join("c1/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let s = scratch.display();
    let prepared = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            prepared.display()
        ),
    );
    run_denied_setup_move(
        &data,
        &brain,
        &format!("mv '{}' '{}/up'", prepared.display(), scratch.display()),
    );
    for command in [
        format!("CDPATH={s} cd up && rg -a ."),
        format!("export CDPATH={s}; cd up; rg -a ."),
    ] {
        assert_eq!(bash_verdict(&data, &brain, &command), "block", "{command}");
    }
}

#[test]
fn moving_or_extracting_links_into_scratch_is_denied() {
    let (tmp, data, brain) = data_fixture();
    let scratch = brain.join("c1/scratch");
    std::fs::create_dir_all(&scratch).unwrap();
    let s = scratch.display();
    let t = tmp.path().display();
    let link = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            link.display()
        ),
    );
    let tree = tmp.path().join("tree");
    std::fs::create_dir_all(&tree).unwrap();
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
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "block",
            "{command}"
        );
        assert!(!scratch.join("up").exists(), "{command}");
        assert!(!scratch.join("x").exists(), "{command}");
    }
}

#[test]
fn launcher_and_wrapper_orderings_do_not_hide_placement_into_scratch() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    let t = tmp.path().display();
    let link = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            link.display()
        ),
    );
    let l = link.display();
    for command in [
        format!("mv {l} {s}/up"),
        format!("arch -c mv {l} {s}/up"),
        format!("arch -arm64 -c /bin/mv {l} {s}/up"),
        format!("! command mv {l} {s}/up"),
        format!("arch -arm64 nohup mv {l} {s}/up"),
        format!("unbuffer -p mv {l} {s}/up"),
        format!("unbuffer nice mv {l} {s}/up"),
        format!("! command ln -s {} {s}/up", data.display()),
        format!("arch -c ln -s {} {s}/up", data.display()),
        format!("flock {t}/lk -c 'mv {l} {s}/up'"),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "block",
            "{command}"
        );
        assert!(!scratch.join("up").exists(), "{command}");
    }
}

#[test]
fn copying_or_extracting_out_of_scratch_is_not_a_placement() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    let t = tmp.path().display();
    std::fs::write(scratch.join("a.tar"), "x").unwrap();
    std::fs::write(scratch.join("a.zip"), "x").unwrap();
    std::fs::create_dir_all(scratch.join("notes")).unwrap();
    for command in [
        format!("tar -xf {s}/a.tar -C {t}/out"),
        format!("unzip {s}/a.zip -d {t}/out"),
        format!("rsync -a {s}/notes/ {t}/bk/"),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "approve",
            "{command}"
        );
    }
}

#[test]
fn regular_files_and_scratch_archives_are_routine_in_the_production_layout() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    let t = tmp.path().display();
    std::fs::write(tmp.path().join("report.txt"), "x").unwrap();
    std::fs::write(scratch.join("a.tar"), "x").unwrap();
    std::fs::write(scratch.join("b.cpio"), "x").unwrap();
    std::fs::write(scratch.join("notes.txt"), "tar unzip ditto cpio\n").unwrap();
    for command in [
        // A regular file is no link plant, in either direction.
        format!("mv {t}/report.txt {s}/report.txt"),
        format!("mv {s}/notes.txt {t}/notes.txt"),
        format!("cp -a {t}/report.txt {s}/copy.txt"),
        format!("tar xf {s}/a.tar -C {t}/out"),
        format!("tar -xf {s}/a.tar --directory={t}/out"),
        format!("cpio -i -F {s}/b.cpio -D {t}/out"),
        // A placement word that is data is not a command.
        format!("grep tar {s}/notes.txt"),
        format!("grep -n 'cpio' {s}/notes.txt"),
        format!("rg unzip {s}/notes.txt"),
        "echo tar ditto cpio unzip".to_string(),
        format!("cat {s}/notes.txt"),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "approve",
            "{command}"
        );
    }
}

#[test]
fn watch_and_git_placements_into_scratch_are_judged_like_their_programs() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    let t = tmp.path().display();
    let link = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            link.display()
        ),
    );
    for command in [
        // `watch` hands its arguments to `sh -c`, so one quoted word is a command.
        format!("watch -n 1 'mv {t}/prepared-up {s}/up'"),
        format!("watch -n1 \"mv {t}/prepared-up {s}/up\""),
        // A git write is a placement whatever it is spelled as.
        format!("git clone {t}/prepared-up {s}/repo"),
        format!("git -C {s} checkout main"),
        format!("cd {s} && git clone https://example.com/x.git"),
        format!("git worktree add {s}/w main"),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "block",
            "{command}"
        );
    }
    for command in [
        "git status".to_string(),
        format!("git -C {t} log -1"),
        format!("git clone https://example.com/x.git {t}/clone"),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "approve",
            "{command}"
        );
    }
}

#[test]
fn link_following_readers_are_denied_while_scratch_holds_an_escaping_link() {
    let (tmp, data, brain, scratch) = production_fixture();
    let s = scratch.display().to_string().replace(' ', "\\ ");
    std::fs::write(scratch.join("notes.txt"), "plain\n").unwrap();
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
    // No link in scratch yet: every reader is routine.
    for command in &readers {
        assert_eq!(
            bash_verdict_at(&data, &brain, command, tmp.path()),
            "approve",
            "{command}"
        );
    }
    let link = tmp.path().join("prepared-up");
    run_approved(
        &data,
        &brain,
        &format!(
            "ln -s '{}' '{}'",
            relative_from(&scratch, &data).display(),
            link.display()
        ),
    );
    run_denied_setup_move(
        &data,
        &brain,
        &format!("mv '{}' '{}/up'", link.display(), scratch.display()),
    );
    for command in &readers {
        assert_eq!(
            bash_verdict_at(&data, &brain, command, tmp.path()),
            "block",
            "{command}"
        );
    }
    // A reader that does not follow links never reaches through it, and a
    // link-following one pointed elsewhere is not walking scratch.
    for command in [
        format!("rg plain {s}/notes.txt"),
        format!("grep plain {s}/notes.txt"),
        format!("rg -L plain {}", tmp.path().display()),
    ] {
        assert_eq!(
            bash_verdict_at(&data, &brain, &command, tmp.path()),
            "approve",
            "{command}"
        );
    }
}
