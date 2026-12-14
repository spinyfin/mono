//! GitHub repository settings & administration write guard (`PreToolUse` hook).
//!
//! Refuses worker shell commands that mutate GitHub repository settings or
//! administration (branch protection, rulesets, repo settings, Actions
//! permissions/secrets/variables, Dependabot secrets, environments, webhooks,
//! collaborators, deploy keys, pages, topics, security settings, transfers,
//! equivalent GraphQL mutations, and mutating `gh repo`/`gh ruleset`/
//! `gh secret`/`gh variable` subcommands). Read-only inspection and normal PR,
//! issue, check, and release workflows remain allowed.
//!
//! Runtime kill switch: controlled by the `github_repo_admin_guard` feature
//! flag (default ON). The hook is always installed. It reads
//! `BOSS_FEATURE_FLAGS_PATH` on every PreToolUse, so flipping the flag via
//! `bossctl flags set github_repo_admin_guard false` (or unsetting it) takes
//! effect at the next tool call with no code change, DB edit, or worker
//! restart. Local workers point at the resolved feature-flags file. Spoke
//! remote workers point at a replica next to the events socket
//! ([`replica_path`]); the spoke writes that replica from the `Spawn` payload
//! and updates it when the hub pushes the host-scoped `FeatureFlags` command
//! on flag changes. SSH remote workers receive no `BOSS_FEATURE_FLAGS_PATH`
//! and no replica, so their hook fails closed and keeps the guard enabled
//! regardless of the flag. A running spoke worker sees toggles only if its
//! hook command or environment carries `BOSS_FEATURE_FLAGS_PATH`.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use boss_ssh_transport::shell_quote;

/// Environment variable naming the engine's `feature-flags.toml` file so the
/// guard honors runtime toggles of
/// [`boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG`].
pub const FEATURE_FLAGS_PATH_ENV: &str = "BOSS_FEATURE_FLAGS_PATH";

/// Spawn.env payload carrying the current override TOML so a remote host can
/// materialise [`replica_path`] before the worker's first PreToolUse. Stripped
/// from the worker process environment after the file is written.
pub const FEATURE_FLAGS_TOML_ENV: &str = "BOSS_FEATURE_FLAGS_TOML";

/// Spawn.env payload carrying the monotonic snapshot generation for
/// [`FEATURE_FLAGS_TOML_ENV`], so an older `Spawn` payload cannot overwrite a
/// newer live `FeatureFlags` push on the spoke. Stripped from the worker
/// process environment after the replica is materialised.
pub const FEATURE_FLAGS_GENERATION_ENV: &str = "BOSS_FEATURE_FLAGS_GENERATION";

/// Feature-flag key checked in `feature-flags.toml`. Matches
/// `boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG`.
pub const GITHUB_REPO_ADMIN_GUARD_FLAG: &str = "github_repo_admin_guard";
/// Stable marker in the rendered guard script so hook-list inspection and
/// remote launch filtering can recognize this guard unambiguously.
pub const GUARD_MARKER: &str = boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG;

const TEMPLATE: &str = include_str!("github_repo_admin_guard.py");
const REVIEW_GUIDE_GUARD_PY: &str = crate::render_review_guide_guard!("", "");

static RENDERED_SCRIPT: LazyLock<String> = LazyLock::new(|| {
    crate::guard_python::with_command_tokenizer(
        &TEMPLATE
            .replace("# REVIEW_GUIDE_GUARD_FRAGMENT", REVIEW_GUIDE_GUARD_PY)
            .replace(
                "__GITHUB_REPO_ADMIN_GUARD_FLAG__",
                boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG,
            ),
    )
});

/// Full standalone Python script for the GitHub repo-admin write guard.
pub fn script() -> &'static str {
    &RENDERED_SCRIPT
}

/// Replica of `feature-flags.toml` living beside a remote events socket, so
/// PreToolUse hooks on that host read the same override map the engine store
/// persists. `/path/events.sock` → `/path/events.feature-flags.toml`.
pub fn replica_path(events_socket: &Path) -> PathBuf {
    events_socket.with_extension("feature-flags.toml")
}

/// Prefix a remote hook command with `BOSS_FEATURE_FLAGS_PATH` pointing at
/// [`replica_path`]. Commands that already assign the env var, or that are
/// not this guard, are returned unchanged. The guard script body mentions
/// the env var name, so the skip looks for the assignment form (`NAME=`).
pub fn with_remote_flags_path(command: &str, events_socket: &Path) -> String {
    if !command.contains(GUARD_MARKER) || command.contains(&format!("{FEATURE_FLAGS_PATH_ENV}=")) {
        return command.to_owned();
    }
    format!(
        "{FEATURE_FLAGS_PATH_ENV}={} {command}",
        shell_quote(&replica_path(events_socket).display().to_string()),
    )
}

/// Prefix every `PreToolUse` guard hook in `settings` with the spoke's own
/// `BOSS_FEATURE_FLAGS_PATH` derived from `events_socket`. Called on the spoke
/// so the spoke owns the replica path and live `FeatureFlags` pushes write to
/// the exact file every hook reads.
pub fn with_remote_flags_path_in_settings(settings: &mut serde_json::Value, events_socket: &Path) {
    let Some(entries) = settings
        .get_mut("hooks")
        .and_then(|hooks| hooks.get_mut("PreToolUse"))
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for entry in entries {
        let Some(commands) = entry.get_mut("hooks").and_then(serde_json::Value::as_array_mut) else {
            continue;
        };
        for hook in commands {
            if let Some(command) = hook.get("command").and_then(serde_json::Value::as_str) {
                let updated = with_remote_flags_path(command, events_socket);
                if updated != command {
                    hook["command"] = updated.into();
                }
            }
        }
    }
}

/// Atomically write a feature-flag replica. Rejects payloads larger than 64KiB.
pub fn write_replica(path: &Path, toml: &[u8]) -> std::io::Result<()> {
    const MAX: usize = 64 * 1024;
    if toml.len() > MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "feature flags replica exceeds 64KiB",
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, toml)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Write a feature-flag replica unless `last_generation` has already observed a
/// strictly newer snapshot. Returns `Ok(true)` when the file was written and
/// `Ok(false)` when the snapshot was stale and ignored.
pub fn apply_replica_if_fresh(
    path: &Path,
    toml: &[u8],
    generation: u64,
    last_generation: Option<&std::sync::atomic::AtomicU64>,
) -> std::io::Result<bool> {
    if let Some(tracker) = last_generation {
        let current = tracker.load(std::sync::atomic::Ordering::Acquire);
        if generation < current {
            return Ok(false);
        }
    }
    write_replica(path, toml)?;
    if let Some(tracker) = last_generation {
        tracker.fetch_max(generation, std::sync::atomic::Ordering::AcqRel);
    }
    Ok(true)
}

/// Shell command installed as a `PreToolUse` hook for Claude, Agy, Grok, and
/// Kiro. Passes the resolved feature-flags path through `BOSS_FEATURE_FLAGS_PATH`
/// when available (local workers). Remote settings pass `None` here; spoke
/// workers then call [`with_remote_flags_path_in_settings`] to point the same
/// env var at the replica, while SSH remote workers leave it unset and keep the
/// guard enabled regardless of the flag.
pub fn hook_command(feature_flags_path: Option<&Path>) -> String {
    let py = shell_quote(script());
    match feature_flags_path {
        Some(flags_path) => {
            format!(
                "{FEATURE_FLAGS_PATH_ENV}={} python3 -c {py}",
                shell_quote(&flags_path.display().to_string()),
            )
        }
        None => format!("python3 -c {py}"),
    }
}

/// Extra environment variable pair for Codex's materialised guard wrapper.
pub fn codex_extra_env(feature_flags_path: Option<&Path>) -> Vec<(&'static str, String)> {
    match feature_flags_path {
        Some(flags_path) => vec![(FEATURE_FLAGS_PATH_ENV, flags_path.display().to_string())],
        None => Vec::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    #[test]
    fn jq_query_sources_preserve_bindings_literals_and_pipeline_routing() {
        let mutation = "mutation { updateRepository(input: {}) { repository { id } } }";
        for name in ["q", "query"] {
            let cmd = format!(
                "{name}='{mutation}'; jq -n --arg {name} \"${name}\" '{{query: ${name}}}' | gh api graphql --input -"
            );
            assert_eq!(run_guard_with_flags(&cmd, None, None).0, "block", "{cmd}");
        }
        for (filter, bindings) in [
            (
                r#"{query: "mutation { updateRepository(input: {repositoryId: \"\($id)\", hasIssuesEnabled: false}) { repository { id } } }"}"#,
                "--arg id R_123",
            ),
            (
                r#"{query: "mutation { updateRepository(input: {repositoryId: \"" + $id + "\"}) { repository { id } } }"}"#,
                "--arg id R_123",
            ),
            ("{variables: {}} + {query: $q}", "--arg q"),
            ("$ARGS.named + {variables: {}}", "--arg query"),
            ("$p", "--argjson p"),
        ] {
            let value = if bindings == "--argjson p" {
                format!(r#" '{{"query":"{mutation}"}}'"#)
            } else if bindings == "--arg id R_123" {
                String::new()
            } else {
                format!(" '{mutation}'")
            };
            let cmd = format!("jq -n {bindings}{value} '{filter}' | gh api graphql --input -");
            assert_eq!(run_guard_with_flags(&cmd, None, None).0, "block", "{cmd}");
        }
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("input.txt");
        std::fs::write(&file, mutation).unwrap();
        for producer in [
            format!("cat {}", file.display()),
            format!("echo '{mutation}'"),
            format!("printf '%s' '{mutation}'"),
            format!("cat <<'EOF'\n{mutation}\nEOF\n"),
        ] {
            for (filter, expected) in [
                (
                    r#"{query: "mutation($b:String!){addComment(input:{subjectId:\"PR_1\",body:$b}){clientMutationId}}", variables: {b: .}}"#,
                    "approve",
                ),
                ("{query: .}", "block"),
            ] {
                // Put the pipe before the heredoc body, as required by shell syntax.
                let consumer = format!("jq -Rs '{filter}' | gh api graphql --input -");
                let cmd = if producer.starts_with("cat <<") {
                    producer.replacen("\n", &format!(" | {consumer}\n"), 1)
                } else {
                    format!("{producer} | {consumer}")
                };
                assert_eq!(run_guard_with_flags(&cmd, None, Some(tmp.path())).0, expected, "{cmd}");
            }
        }
    }

    pub(crate) fn run_guard_with_flags(
        command: &str,
        flags_path: Option<&Path>,
        cwd: Option<&Path>,
    ) -> (String, Option<String>) {
        let mut payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": command },
        });
        if let Some(dir) = cwd {
            payload["cwd"] = serde_json::Value::String(dir.display().to_string());
        }
        let mut proc = Command::new("python3");
        proc.args(["-c", script()])
            .env_remove(FEATURE_FLAGS_PATH_ENV)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(path) = flags_path {
            proc.env(FEATURE_FLAGS_PATH_ENV, path);
        }
        let mut child = proc.spawn().expect("spawn python3 for github_repo_admin_guard");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "guard exited {}: stderr={}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid guard JSON ({e}): stdout={:?} stderr={:?}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        let decision = parsed["decision"].as_str().unwrap().to_owned();
        let reason = parsed.get("reason").and_then(|v| v.as_str()).map(str::to_owned);
        (decision, reason)
    }

    pub(crate) fn blocked_cases() -> Vec<(&'static str, &'static str)> {
        vec![
            // Repo root PATCH / DELETE / PUT / POST.
            ("repo patch", "gh api -X PATCH repos/spinyfin/mono -f has_wiki=false"),
            ("repo delete", "gh api --method DELETE repos/spinyfin/mono"),
            (
                "repo patch --method=",
                "gh api --method=PATCH repos/{owner}/{repo} -f default_branch=main",
            ),
            (
                "repo implicit POST via -f",
                "gh api repos/spinyfin/mono -f allow_squash_merge=true",
            ),
            (
                "repo absolute URL",
                "gh api -X PATCH https://api.github.com/repos/spinyfin/mono -f archived=true",
            ),
            ("repo leading slash", "gh api -X DELETE /repos/spinyfin/mono"),
            (
                "repo numeric id alias",
                "gh api -X PATCH repositories/12345 -f description=x",
            ),
            // Branch protection & subpaths.
            (
                "branch protection PUT",
                "gh api -X PUT repos/spinyfin/mono/branches/main/protection --input body.json",
            ),
            (
                "branch protection --method=PUT",
                "gh api repos/spinyfin/mono/branches/main/protection --method=PUT -F enforce_admins=true",
            ),
            (
                "branch protection attached -XPUT",
                "gh api -XPUT repos/spinyfin/mono/branches/main/protection",
            ),
            (
                "branch protection short -X=POST",
                "gh api -X=POST repos/spinyfin/mono/branches/main/protection/enforce_admins",
            ),
            (
                "branch protection short -X=PUT",
                "gh api -X=PUT repos/spinyfin/mono/branches/main/protection -F enforce_admins=true",
            ),
            (
                "branch protection short -X=PATCH",
                "gh api -X=PATCH repos/spinyfin/mono/branches/main/protection/required_status_checks -F strict=true",
            ),
            (
                "branch protection short -X=DELETE",
                "gh api -X=DELETE repos/spinyfin/mono/branches/main/protection",
            ),
            (
                "branch protection implicit POST -f",
                "gh api repos/spinyfin/mono/branches/main/protection/required_status_checks/contexts -f 'contexts[]=ci'",
            ),
            (
                "branch protection PATCH required_status_checks",
                "gh api --method=PATCH repos/spinyfin/mono/branches/main/protection/required_status_checks -F strict=true",
            ),
            (
                "branch protection DELETE",
                "gh api -X DELETE repos/spinyfin/mono/branches/main/protection",
            ),
            (
                "branch protection enforce_admins",
                "gh api -X POST repos/spinyfin/mono/branches/main/protection/enforce_admins",
            ),
            (
                "branch protection slash branch name",
                "gh api -X PUT repos/spinyfin/mono/branches/release/v1/protection -F enforce_admins=true",
            ),
            (
                "branch protection encoded slash",
                "gh api -X PUT repos/spinyfin/mono/branches/release%2Fv1/protection -F enforce_admins=true",
            ),
            (
                "branch protection absolute URL with query",
                "gh api --method=PUT 'https://api.github.com/repos/spinyfin/mono/branches/main/protection?foo=bar' --input -",
            ),
            (
                "branch protection GHE v3 URL",
                "gh api -X PUT https://github.example.com/api/v3/repos/o/r/branches/main/protection -F strict=true",
            ),
            (
                "branch protection path traversal",
                "gh api -X PUT repos/spinyfin/mono/issues/../branches/main/protection -F strict=true",
            ),
            // Rulesets.
            (
                "rulesets implicit POST -f",
                "gh api repos/spinyfin/mono/rulesets -f name=protect-main",
            ),
            (
                "rulesets --raw-field=",
                "gh api /repos/spinyfin/mono/rulesets --raw-field=name=protect-main",
            ),
            (
                "rulesets --field",
                "gh api repos/spinyfin/mono/rulesets --field enforcement=active",
            ),
            (
                "rulesets PUT specific id",
                "gh api -X PUT repos/spinyfin/mono/rulesets/42 --input ruleset.json",
            ),
            ("rulesets DELETE", "gh api -X DELETE repos/spinyfin/mono/rulesets/42"),
            (
                "org rulesets POST",
                "gh api -X POST orgs/spinyfin/rulesets -f name=org-rule",
            ),
            // Actions permissions, secrets, variables.
            (
                "actions permissions PUT",
                "gh api -X PUT repos/spinyfin/mono/actions/permissions -F enabled=true",
            ),
            (
                "actions permissions workflow",
                "gh api -X PUT repos/spinyfin/mono/actions/permissions/workflow -f default_workflow_permissions=write",
            ),
            (
                "actions secrets PUT",
                "gh api -X PUT repos/spinyfin/mono/actions/secrets/MY_SECRET -f encrypted_value=abc",
            ),
            (
                "actions secrets DELETE",
                "gh api -X DELETE repos/spinyfin/mono/actions/secrets/MY_SECRET",
            ),
            (
                "actions variables POST",
                "gh api repos/spinyfin/mono/actions/variables -f name=FOO -f value=bar",
            ),
            (
                "actions variables PATCH",
                "gh api -X PATCH repos/spinyfin/mono/actions/variables/FOO -f value=baz",
            ),
            // Dependabot secrets.
            (
                "dependabot secrets PUT",
                "gh api -X PUT repos/spinyfin/mono/dependabot/secrets/TOKEN -f encrypted_value=abc",
            ),
            // Environments, hooks, collaborators, keys, pages, topics, security, transfer.
            (
                "environments PUT",
                "gh api -X PUT repos/spinyfin/mono/environments/prod",
            ),
            (
                "environments secrets",
                "gh api -X PUT repos/spinyfin/mono/environments/prod/secrets/S -f encrypted_value=abc",
            ),
            ("hooks POST", "gh api repos/spinyfin/mono/hooks -f name=web"),
            ("hooks DELETE", "gh api -X DELETE repos/spinyfin/mono/hooks/99"),
            (
                "collaborators PUT",
                "gh api -X PUT repos/spinyfin/mono/collaborators/octocat -f permission=admin",
            ),
            (
                "collaborators DELETE",
                "gh api -X DELETE repos/spinyfin/mono/collaborators/octocat",
            ),
            (
                "deploy keys POST",
                "gh api repos/spinyfin/mono/keys -f title=k -f key=ssh-ed25519",
            ),
            (
                "pages POST",
                "gh api -X POST repos/spinyfin/mono/pages -f build_type=workflow",
            ),
            (
                "topics PUT",
                "gh api -X PUT repos/spinyfin/mono/topics -f 'names[]=rust'",
            ),
            (
                "vulnerability-alerts PUT",
                "gh api -X PUT repos/spinyfin/mono/vulnerability-alerts",
            ),
            (
                "vulnerability-alerts DELETE",
                "gh api -X DELETE repos/spinyfin/mono/vulnerability-alerts",
            ),
            (
                "automated-security-fixes PUT",
                "gh api -X PUT repos/spinyfin/mono/automated-security-fixes",
            ),
            (
                "transfer POST",
                "gh api -X POST repos/spinyfin/mono/transfer -f new_owner=other",
            ),
            // Flag ordering & interleaved flags.
            (
                "flags before and after endpoint",
                "gh api -H 'Accept: application/vnd.github+json' repos/spinyfin/mono/branches/main/protection -q .url --method=PATCH -F strict=true",
            ),
            (
                "double dash before endpoint",
                "gh api -X DELETE -- repos/spinyfin/mono/branches/main/protection",
            ),
            // GraphQL mutations.
            (
                "graphql createBranchProtectionRule",
                "gh api graphql -f query='mutation { createBranchProtectionRule(input: {repositoryId: \"R\"}) { branchProtectionRule { id } } }'",
            ),
            (
                "graphql updateBranchProtectionRule",
                "gh api graphql -f query='mutation($id: ID!) { updateBranchProtectionRule(input: {branchProtectionRuleId: $id, requiresStrictStatusChecks: true}) { branchProtectionRule { id } } }'",
            ),
            (
                "graphql deleteBranchProtectionRule",
                "gh api /graphql --raw-field=query='mutation { deleteBranchProtectionRule(input: {branchProtectionRuleId: \"X\"}) { clientMutationId } }'",
            ),
            (
                "graphql updateRepository",
                "gh api https://api.github.com/graphql -f query='mutation { updateRepository(input: {repositoryId: \"R\", hasWikiEnabled: false}) { repository { id } } }'",
            ),
            (
                "graphql createRepositoryRuleset",
                "gh api graphql -f query='mutation { createRepositoryRuleset(input: {}) { ruleset { id } } }'",
            ),
            (
                "graphql updateRepositoryRuleset",
                "gh api graphql -f query='mutation { updateRepositoryRuleset(input: {}) { ruleset { id } } }'",
            ),
            (
                "graphql deleteRepositoryRuleset",
                "gh api graphql -f query='mutation { deleteRepositoryRuleset(input: {}) { clientMutationId } }'",
            ),
            (
                "graphql aliased administrative mutation",
                "gh api graphql -f query='mutation { myAlias: updateBranchProtectionRule(input: {branchProtectionRuleId: \"X\"}) { branchProtectionRule { id } } }'",
            ),
            (
                "graphql aliased updateRepository without space",
                "gh api graphql -f query='mutation { r:updateRepository(input: {repositoryId: \"R\", hasWikiEnabled: false}) { repository { id } } }'",
            ),
            (
                "graphql via heredoc stdin",
                "gh api graphql --input - <<'EOF'\n{\"query\": \"mutation { updateBranchProtectionRule(input: {}) { clientMutationId } }\"}\nEOF",
            ),
            (
                "graphql via heredoc stdin aliased",
                "gh api graphql --input - <<'EOF'\n{\"query\": \"mutation { fix: updateRepositoryRuleset(input: {}) { ruleset { id } } }\"}\nEOF",
            ),
            (
                "graphql via pipe stdin",
                "echo '{\"query\":\"mutation { updateRepository(input: {}) { repository { id } } }\"}' | gh api graphql --input -",
            ),
            (
                "graphql via jq JSON stdin",
                "jq -n '{\"query\":\"mutation { updateRepository(input: {}) { repository { id } } }\"}' | gh api graphql --input -",
            ),
            (
                "graphql via jq --arg into query object construction",
                "jq -n --arg q 'mutation { updateRepository(input: {repositoryId: \"R_123\", hasIssuesEnabled: false}) { repository { id } } }' '{query: $q}' | gh api graphql --input -",
            ),
            (
                "graphql via jq {$query} shorthand",
                "jq -n --arg query 'mutation { updateRepository(input: {}) { repository { id } } }' '{$query}' | gh api graphql --input -",
            ),
            (
                "graphql via jq $ARGS.named query binding",
                "jq -n --arg query 'mutation { updateRepository(input: {}) { repository { id } } }' '$ARGS.named' | gh api graphql --input -",
            ),
            (
                "graphql via jq -Rs query from heredoc",
                "jq -Rs '{query: .}' <<'EOF' | gh api graphql --input -\nmutation { updateRepository(input: {}) { repository { id } } }\nEOF",
            ),
            (
                "graphql via jq -n input from piped echo",
                "echo '{\"query\":\"mutation { updateRepository(input: {}) { repository { id } } }\"}' | jq -n input | gh api graphql --input -",
            ),
            (
                "graphql via jq -n --args positional",
                "jq -n '{query: $ARGS.positional[0]}' --args 'mutation { updateRepository(input: {}) { repository { id } } }' | gh api graphql --input -",
            ),
            (
                "graphql via jq -n --jsonargs positional string",
                "jq -n '{query: $ARGS.positional[0]}' --jsonargs '\"mutation { updateRepository(input: {}) { repository { id } } }\"' | gh api graphql --input -",
            ),
            (
                "graphql via jq -n --jsonargs positional payload object",
                "jq -n '$ARGS.positional[0]' --jsonargs '{\"query\":\"mutation { updateRepository(input: {}) { repository { id } } }\"}' | gh api graphql --input -",
            ),
            // Mutating `gh repo` / `gh ruleset` / `gh secret` / `gh variable`.
            ("gh repo edit", "gh repo edit spinyfin/mono --allow-update-branch"),
            (
                "gh repo edit -h separate homepage",
                "gh repo edit spinyfin/mono -h https://example.com --enable-auto-merge",
            ),
            (
                "gh repo edit -h attached homepage",
                "gh repo edit spinyfin/mono -hhttps://example.com",
            ),
            (
                "gh repo edit -h= homepage",
                "gh repo edit spinyfin/mono -h=https://example.com",
            ),
            ("gh -R repo edit", "gh -R spinyfin/mono repo edit --enable-auto-merge"),
            ("gh repo delete", "gh repo delete spinyfin/mono --yes"),
            ("gh repo rename", "gh repo rename new-name -R spinyfin/mono"),
            ("gh repo archive", "gh repo archive spinyfin/mono --yes"),
            ("gh repo unarchive", "gh repo unarchive spinyfin/mono --yes"),
            ("gh repo deploy-key add", "gh repo deploy-key add key.pub -t ci"),
            ("gh repo deploy-key delete", "gh repo deploy-key delete 12345"),
            ("gh ruleset create", "gh ruleset create --file ruleset.json"),
            ("gh ruleset edit", "gh ruleset edit 42"),
            ("gh ruleset delete", "gh ruleset delete 42"),
            ("gh secret set", "gh secret set MY_SECRET --body val"),
            ("gh secret delete", "gh secret delete MY_SECRET"),
            ("gh secret remove", "gh secret remove MY_SECRET"),
            ("gh variable set", "gh variable set MY_VAR --body val"),
            ("gh variable delete", "gh variable delete MY_VAR"),
            // Shell compounds, pipes, wrappers, subshells, variables, nested sh -c.
            (
                "shell && compound",
                "echo checking && gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true",
            ),
            (
                "shell pipe after gh",
                "gh api -X PATCH repos/spinyfin/mono -f has_wiki=false | jq .",
            ),
            (
                "wrapper env + full path",
                "GH_TOKEN=tok env /opt/homebrew/bin/gh repo edit --delete-branch-on-merge",
            ),
            ("subshell", "(cd /tmp && gh secret set FOO -b bar)"),
            (
                "nested bash -c",
                "bash -c 'gh api --method=DELETE repos/spinyfin/mono/rulesets/1'",
            ),
            (
                "command substitution",
                "OUT=$(gh api -X PUT repos/spinyfin/mono/topics -f 'names[]=x')",
            ),
            (
                "shell variable endpoint",
                "EP=repos/spinyfin/mono/branches/main/protection; gh api -X PUT \"$EP\" -F strict=true",
            ),
            (
                "shell variable graphql",
                "Q='mutation { updateBranchProtectionRule(input: {}) { clientMutationId } }'; gh api graphql -f query=\"$Q\"",
            ),
        ]
    }

    pub(crate) fn allowed_cases() -> Vec<(&'static str, &'static str)> {
        vec![
            // Read-only `gh api` calls.
            (
                "GET protection implicit",
                "gh api repos/spinyfin/mono/branches/main/protection",
            ),
            (
                "GET protection explicit -X",
                "gh api -X GET repos/spinyfin/mono/branches/main/protection",
            ),
            (
                "GET protection short -X=GET",
                "gh api -X=GET -f per_page=100 repos/spinyfin/mono/branches/main/protection",
            ),
            (
                "GET protection --method=GET with -f query param",
                "gh api --method=GET -f per_page=100 repos/spinyfin/mono/rulesets",
            ),
            ("GET repo root", "gh api repos/spinyfin/mono"),
            (
                "GET repo absolute URL",
                "gh api https://api.github.com/repos/spinyfin/mono/rulesets",
            ),
            (
                "GET protection piped to jq",
                "gh api repos/spinyfin/mono/branches/main/protection | jq .required_status_checks",
            ),
            ("HEAD repo", "gh api -X HEAD repos/spinyfin/mono"),
            // Normal PR / issue / check / release / workflow mutations via `gh api`.
            (
                "POST PR comment",
                "gh api -X POST repos/spinyfin/mono/issues/123/comments -f body=hello",
            ),
            (
                "POST PR review comment",
                "gh api repos/spinyfin/mono/pulls/123/comments -f body=nit",
            ),
            ("PUT PR merge", "gh api -X PUT repos/spinyfin/mono/pulls/123/merge"),
            (
                "POST release",
                "gh api -X POST repos/spinyfin/mono/releases -f tag_name=v1.0.0",
            ),
            ("POST check-run", "gh api repos/spinyfin/mono/check-runs -f name=ci"),
            (
                "POST workflow dispatch",
                "gh api -X POST repos/spinyfin/mono/actions/workflows/ci.yml/dispatches -f ref=main",
            ),
            (
                "POST actions run rerun",
                "gh api -X POST repos/spinyfin/mono/actions/runs/999/rerun",
            ),
            // Read-only GraphQL and normal PR GraphQL mutations.
            (
                "graphql read branchProtectionRules",
                "gh api graphql -f query='query { repository(owner: \"spinyfin\", name: \"mono\") { branchProtectionRules(first: 10) { nodes { pattern requiresStrictStatusChecks } } } }'",
            ),
            (
                "graphql PR comment mutation",
                "gh api graphql -f query='mutation { addComment(input: {subjectId: \"PR_1\", body: \"LGTM\"}) { clientMutationId } }'",
            ),
            (
                "graphql PR review mutation",
                "gh api graphql -f query='mutation { addPullRequestReview(input: {pullRequestId: \"PR_1\"}) { pullRequestReview { id } } }'",
            ),
            (
                "graphql PR comment mentioning blocked mutation in string literal",
                "gh api graphql -f query='mutation { addComment(input: {subjectId: \"PR_1\", body: \"Do not call updateRepository or updateBranchProtectionRule\"}) { clientMutationId } }'",
            ),
            (
                "graphql PR comment mentioning blocked mutation in # comment",
                "gh api graphql -f query='mutation {\n  # Note about updateBranchProtectionRule\n  addComment(input: {subjectId: \"PR_1\", body: \"ok\"}) { clientMutationId }\n}'",
            ),
            (
                "graphql PR comment mentioning blocked mutation in block string",
                "gh api graphql -f query='mutation { addComment(input: {subjectId: \"PR_1\", body: \"\"\"mentions deleteRepositoryRuleset\"\"\"}) { clientMutationId } }'",
            ),
            (
                "graphql JSON stdin comment mentioning blocked mutation",
                "echo '{\"query\":\"mutation { addComment(input: {subjectId: \\\"PR_1\\\", body: \\\"updateRepository\\\"}) { clientMutationId } }\",\"variables\":{\"note\":\"updateBranchProtectionRule\"}}' | gh api graphql --input -",
            ),
            (
                "graphql PR comment mutation with variable mentioning mutation and blocked name",
                "gh api graphql -f query='mutation($b:String!){addComment(input:{subjectId:\"PR_1\",body:$b}){clientMutationId}}' -f b='This mutation no longer calls updateRepository'",
            ),
            (
                "graphql PR comment mutation with --field variable mentioning blocked mutation",
                "gh api graphql --raw-field=query='mutation($b:String!){addComment(input:{subjectId:\"PR_1\",body:$b}){clientMutationId}}' --field=b='mutation { updateBranchProtectionRule(input: {}) { clientMutationId } }'",
            ),
            (
                "graphql PR comment piped from jq -n --arg body mentioning mutation and blocked name",
                "jq -n --arg body 'This mutation no longer calls updateRepository' '{query: \"mutation($b:String!){addComment(input:{subjectId:\\\"PR_1\\\",body:$b}){clientMutationId}}\", variables: {b: $body}}' | gh api graphql --input -",
            ),
            (
                "graphql PR comment piped from jq -n --arg query and --arg body",
                "jq -n --arg q 'mutation($b:String!){addComment(input:{subjectId:\"PR_1\",body:$b}){clientMutationId}}' --arg body 'This mutation no longer calls updateBranchProtectionRule' '{query: $q, variables: {b: $body}}' | gh api graphql --input -",
            ),
            (
                "graphql PR comment jq -Rs heredoc body as variable",
                "jq -Rs '{query: \"mutation($b:String!){addComment(input:{subjectId:\\\"PR_1\\\",body:$b}){clientMutationId}}\", variables: {b: .}}' <<'EOF' | gh api graphql --input -\nThis mutation no longer calls updateRepository\nEOF",
            ),
            (
                "graphql PR comment jq -Rs here-string body as variable",
                "jq -Rs '{query: \"mutation($b:String!){addComment(input:{subjectId:\\\"PR_1\\\",body:$b}){clientMutationId}}\", variables: {b: .}}' <<< 'This mutation no longer calls updateRepository' | gh api graphql --input -",
            ),
            (
                "graphql PR comment jq -n --args positional body as variable",
                "jq -n '{query: \"mutation($b:String!){addComment(input:{subjectId:\\\"PR_1\\\",body:$b}){clientMutationId}}\", variables: {b: $ARGS.positional[0]}}' --args 'This mutation no longer calls updateRepository' | gh api graphql --input -",
            ),
            // Read-only `gh repo` / `gh ruleset` / `gh secret` / `gh variable`.
            (
                "gh repo view",
                "gh repo view spinyfin/mono --json name,defaultBranchRef",
            ),
            ("gh repo list", "gh repo list spinyfin"),
            ("gh repo deploy-key list", "gh repo deploy-key list -R spinyfin/mono"),
            ("gh ruleset list", "gh ruleset list -R spinyfin/mono"),
            ("gh ruleset view", "gh ruleset view 42 -R spinyfin/mono"),
            ("gh ruleset check", "gh ruleset check main -R spinyfin/mono"),
            ("gh secret list", "gh secret list -R spinyfin/mono"),
            ("gh variable list", "gh variable list -R spinyfin/mono"),
            ("gh variable get", "gh variable get MY_VAR -R spinyfin/mono"),
            // Normal PR, issue, check, release CLI work.
            ("gh pr create", "gh pr create --title 'Fix' --body-file /tmp/body"),
            ("gh pr edit", "gh pr edit 42 --title 'Updated'"),
            ("gh pr comment", "gh pr comment 42 --body 'Done'"),
            ("gh pr merge", "gh pr merge 42 --squash"),
            ("gh pr view", "gh pr view 42 -R spinyfin/mono --json headRefOid"),
            ("gh pr checks", "gh pr checks 42 -R spinyfin/mono"),
            ("gh issue create", "gh issue create --title 'Bug' --body 'Details'"),
            ("gh release create", "gh release create v1.2.3 --notes 'Release'"),
            // Help flags never mutate.
            ("gh repo edit --help", "gh repo edit --help"),
            (
                "gh repo edit with homepage and --help",
                "gh repo edit spinyfin/mono -h https://example.com --help",
            ),
            ("gh repo delete -h", "gh repo delete spinyfin/mono -h"),
            ("gh repo -h", "gh repo -h"),
            ("gh api --help", "gh api --help"),
            // Non-gh commands mentioning blocked words in prose/arguments.
            (
                "echo prose",
                "echo 'gh api -X PUT repos/spinyfin/mono/branches/main/protection'",
            ),
            (
                "jj describe mentioning gh",
                "jj describe -m 'Block gh repo edit and gh api -X PUT repos/o/r/branches/main/protection'",
            ),
            ("normal push command", "git status && jj status"),
        ]
    }

    #[test]
    fn table_blocked_commands_are_refused_with_owner_message() {
        for (label, cmd) in blocked_cases() {
            let (decision, reason) = run_guard_with_flags(cmd, None, None);
            assert_eq!(decision, "block", "case {label:?} (`{cmd}`) should be blocked");
            let reason = reason.unwrap_or_default();
            assert!(
                reason.contains("repo owner"),
                "case {label:?} refusal must direct worker to the repo owner: {reason}"
            );
            assert!(
                reason.contains("question"),
                "case {label:?} refusal must tell worker to raise as a question: {reason}"
            );
        }
    }

    /// Bash ignores `-n` in an interactive shell, so the `-c` body runs.
    #[test]
    fn interactive_noexec_command_bodies_are_still_inspected() {
        for cmd in [
            "bash -n -i -c 'gh repo delete owner/repo --yes'",
            "bash -i -n -c 'gh repo delete owner/repo --yes'",
        ] {
            let (decision, reason) = run_guard_with_flags(cmd, None, None);
            assert_eq!(decision, "block", "`{cmd}` should be blocked, got {reason:?}");
        }
    }

    #[test]
    fn table_allowed_commands_pass() {
        for (label, cmd) in allowed_cases() {
            let (decision, reason) = run_guard_with_flags(cmd, None, None);
            assert_eq!(
                decision, "approve",
                "case {label:?} (`{cmd}`) should be allowed, got block: {reason:?}"
            );
        }
    }

    #[test]
    fn graphql_mutation_in_file_and_written_file_is_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let query_file = tmp.path().join("mutation.graphql");
        std::fs::write(
            &query_file,
            "mutation { updateBranchProtectionRule(input: {branchProtectionRuleId: \"X\"}) { clientMutationId } }",
        )
        .unwrap();
        let allowed_file = tmp.path().join("query.graphql");
        std::fs::write(
            &allowed_file,
            "query { repository(owner: \"spinyfin\", name: \"mono\") { name } }",
        )
        .unwrap();
        let payload_json = tmp.path().join("payload.json");
        std::fs::write(
            &payload_json,
            r#"{"query":"mutation { updateBranchProtectionRule(input: {branchProtectionRuleId: \"X\"}) { clientMutationId } }"}"#,
        )
        .unwrap();
        let allowed_json = tmp.path().join("allowed.json");
        std::fs::write(
            &allowed_json,
            r#"{"query":"mutation { addComment(input: {subjectId: \"PR_1\", body: \"mentions updateBranchProtectionRule\"}) { clientMutationId } }"}"#,
        )
        .unwrap();
        let comment_prose = tmp.path().join("comment.txt");
        std::fs::write(&comment_prose, "This mutation no longer calls updateRepository").unwrap();

        // `-F query=@file` and `-F=query=@file` (short-flag `=` form).
        for cmd in [
            format!("gh api graphql -F query=@{}", query_file.display()),
            format!("gh api graphql -F=query=@{}", query_file.display()),
            // Input redirection `< file` with `--input -` and `-F query=@-`.
            format!("gh api graphql --input - < {}", payload_json.display()),
            format!("gh api graphql -F query=@- < {}", query_file.display()),
            // Piped `cat file |` with `--input -` and `-F query=@-`.
            format!("cat {} | gh api graphql --input -", payload_json.display()),
            format!("cat {} | gh api graphql -F query=@-", query_file.display()),
            // Command substitution `$(cat file)` and `$(< file)`.
            format!("gh api graphql -f query=\"$(cat {})\"", query_file.display()),
            format!("gh api graphql -f query=\"$(< {})\"", query_file.display()),
            format!("Q=\"$(cat {})\"; gh api graphql -f query=\"$Q\"", query_file.display()),
            // Raw jq input becomes the GraphQL document when the filter is `{query: .}`.
            format!(
                "jq -Rs '{{query: .}}' < {} | gh api graphql --input -",
                query_file.display()
            ),
            // `jq -Rn` still reads stdin and file arguments through `inputs`.
            format!(
                r#"cat {} | jq -Rn '{{query: ([inputs] | join("\n"))}}' | gh api graphql --input -"#,
                query_file.display()
            ),
            format!(
                r#"jq -Rn '{{query: ([inputs] | join("\n"))}}' {} | gh api graphql --input -"#,
                query_file.display()
            ),
            // Positional `--args` values expand shell variables before GraphQL inspection.
            format!(
                "Q=\"$(cat {})\"; jq -n '{{query: $ARGS.positional[0]}}' --args \"$Q\" | gh api graphql --input -",
                query_file.display()
            ),
        ] {
            let (decision, reason) = run_guard_with_flags(&cmd, None, Some(tmp.path()));
            assert_eq!(decision, "block", "expected block for `{cmd}`, got {reason:?}");
        }

        // Allowed queries / non-admin comment mutations through the exact same spellings.
        for cmd in [
            format!("gh api graphql -F=query=@{}", allowed_file.display()),
            format!("gh api graphql --input - < {}", allowed_json.display()),
            format!("gh api graphql -F query=@- < {}", allowed_file.display()),
            format!("cat {} | gh api graphql --input -", allowed_json.display()),
            format!("cat {} | gh api graphql -F query=@-", allowed_file.display()),
            format!("gh api graphql -f query=\"$(cat {})\"", allowed_file.display()),
            format!("gh api graphql -f query=\"$(< {})\"", allowed_file.display()),
            format!(
                r#"jq -Rs '{{query: "mutation($b:String!){{addComment(input:{{subjectId:\"PR_1\",body:$b}}){{clientMutationId}}}}", variables: {{b: .}}}}' < {} | gh api graphql --input -"#,
                comment_prose.display()
            ),
        ] {
            let (decision, reason) = run_guard_with_flags(&cmd, None, Some(tmp.path()));
            assert_eq!(decision, "approve", "expected approve for `{cmd}`, got {reason:?}");
        }

        // Inline written files followed by `--input`, `< file`, `cat file |`, and `$(cat file)`.
        for inline_write in [
            "cat <<'EOF' > /tmp/q.json\n{\"query\":\"mutation { deleteRepositoryRuleset(input: {}) { clientMutationId } }\"}\nEOF\ngh api graphql --input /tmp/q.json",
            "cat <<'EOF' > /tmp/q.json\n{\"query\":\"mutation { deleteRepositoryRuleset(input: {}) { clientMutationId } }\"}\nEOF\ngh api graphql --input - < /tmp/q.json",
            "cat <<'EOF' > /tmp/q.json\n{\"query\":\"mutation { deleteRepositoryRuleset(input: {}) { clientMutationId } }\"}\nEOF\ncat /tmp/q.json | gh api graphql --input -",
            "cat <<'EOF' > /tmp/q.graphql\nmutation { deleteRepositoryRuleset(input: {}) { clientMutationId } }\nEOF\ngh api graphql -f query=\"$(cat /tmp/q.graphql)\"",
        ] {
            let (decision, reason) = run_guard_with_flags(inline_write, None, Some(tmp.path()));
            assert_eq!(
                decision, "block",
                "expected block for inline written file `{inline_write}`, got {reason:?}"
            );
        }
    }

    #[test]
    fn kill_switch_flag_off_allows_everything_and_re_enabling_blocks_again() {
        let tmp = tempfile::tempdir().unwrap();
        let flags_path = tmp.path().join("feature-flags.toml");

        // Missing file -> default ON -> blocks.
        let (decision, _) = run_guard_with_flags(
            "gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true",
            Some(&flags_path),
            None,
        );
        assert_eq!(decision, "block");

        // Flag explicitly false -> allows every previously blocked form.
        let flag = boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG;
        std::fs::write(&flags_path, format!("{flag} = false\n")).unwrap();
        for (label, cmd) in blocked_cases() {
            let (decision, reason) = run_guard_with_flags(cmd, Some(&flags_path), None);
            assert_eq!(
                decision, "approve",
                "with flag off, case {label:?} (`{cmd}`) must pass, got: {reason:?}"
            );
        }

        // Flip back to true -> immediately blocks again.
        std::fs::write(&flags_path, format!("{flag} = true\n")).unwrap();
        let (decision, _) = run_guard_with_flags(
            "gh repo edit spinyfin/mono --allow-update-branch",
            Some(&flags_path),
            None,
        );
        assert_eq!(decision, "block");

        // Corrupt TOML fails closed (default ON).
        std::fs::write(&flags_path, "not = valid = toml").unwrap();
        let (decision, _) = run_guard_with_flags("gh repo delete spinyfin/mono --yes", Some(&flags_path), None);
        assert_eq!(decision, "block");
    }

    #[test]
    fn malformed_payload_fails_closed_and_non_bash_tool_approves() {
        let run_raw = |stdin: &str| -> String {
            let mut child = Command::new("python3")
                .args(["-c", script()])
                .env_remove(FEATURE_FLAGS_PATH_ENV)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(stdin.as_bytes()).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            parsed["decision"].as_str().unwrap().to_owned()
        };
        assert_eq!(run_raw("not json"), "block");
        assert_eq!(run_raw(r#"{"tool_name":"Bash","tool_input":{}}"#), "block");
        assert_eq!(
            run_raw(r#"{"tool_name":"Read","tool_input":{"file_path":"/tmp/x"}}"#),
            "approve"
        );
    }

    #[test]
    fn claude_driver_hook_wiring_honors_custom_feature_flags_path() {
        use crate::{AgentDriver, ClaudeDriver, ToolUseInterceptionConfig};
        let tmp = tempfile::TempDir::new().unwrap();
        let flags_path = tmp.path().join("custom flags.toml");
        let config = ToolUseInterceptionConfig {
            feature_flags_path: Some(flags_path.clone()),
            data_dir: Some(tmp.path().join("data")),
            path_guard_script: None,
            checkleft_guard_script: None,
            git_store_guard_script: None,
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            run_id: None,
            workspace_path: None,
        };
        let wiring = ClaudeDriver.tool_use_interception_wiring(&config);
        let hook_cmd = wiring
            .pre_tool_use_hooks
            .iter()
            .filter_map(|e| e["hooks"][0]["command"].as_str())
            .find(|c| c.contains(GUARD_MARKER))
            .expect("Claude PreToolUse must include github_repo_admin_guard")
            .to_owned();

        assert!(hook_cmd.contains(&format!(
            "{FEATURE_FLAGS_PATH_ENV}={}",
            shell_quote(&flags_path.display().to_string())
        )));

        let decide = |cmd: &str| -> (String, String) {
            let payload = serde_json::json!({
                "tool_name": "Bash",
                "tool_input": {"command": cmd},
            })
            .to_string();
            let mut child = Command::new("sh")
                .args(["-c", &hook_cmd])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "stderr={}", String::from_utf8_lossy(&out.stderr));
            let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            (
                parsed["decision"].as_str().unwrap().to_owned(),
                parsed["reason"].as_str().unwrap_or_default().to_owned(),
            )
        };

        let (decision, reason) = decide("gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true");
        assert_eq!(decision, "block", "{reason}");
        assert!(reason.contains("repo owner"), "{reason}");

        let (decision, reason) = decide("gh api repos/spinyfin/mono/branches/main/protection");
        assert_eq!(decision, "approve", "{reason}");

        std::fs::write(
            &flags_path,
            format!("{} = false\n", boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG),
        )
        .unwrap();
        let (decision, reason) = decide("gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true");
        assert_eq!(decision, "approve", "{reason}");
    }
    #[test]
    fn replica_path_replaces_the_events_socket_extension() {
        let socket = Path::new("/spoke/run/events.sock");
        assert_eq!(
            replica_path(socket),
            PathBuf::from("/spoke/run/events.feature-flags.toml")
        );
        let prefixed = with_remote_flags_path("python3 -c 'github_repo_admin_guard'", socket);
        assert!(prefixed.starts_with("BOSS_FEATURE_FLAGS_PATH="), "{prefixed}");
        assert!(prefixed.contains("/spoke/run/events.feature-flags.toml"), "{prefixed}");
        // The inline script names the env var; that must not look like an
        // already-prefixed assignment.
        let mentions_name = format!("python3 -c '{GUARD_MARKER}; {FEATURE_FLAGS_PATH_ENV}'");
        let prefixed_mention = with_remote_flags_path(&mentions_name, socket);
        assert!(
            prefixed_mention.starts_with("BOSS_FEATURE_FLAGS_PATH="),
            "{prefixed_mention}"
        );
        let already = format!("{FEATURE_FLAGS_PATH_ENV}=/already python3 -c '{GUARD_MARKER}'");
        assert_eq!(with_remote_flags_path(&already, socket), already);
        assert_eq!(
            with_remote_flags_path("python3 -c 'other_guard'", socket),
            "python3 -c 'other_guard'"
        );
    }

    #[test]
    fn write_replica_is_atomic_and_rejects_oversize() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.feature-flags.toml");
        write_replica(&path, b"github_repo_admin_guard = false\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "github_repo_admin_guard = false\n"
        );
        assert!(!path.with_extension("toml.tmp").exists());
        let err = write_replica(&path, &vec![b'x'; 64 * 1024 + 1]).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn apply_replica_if_fresh_ignores_older_generations() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("events.feature-flags.toml");
        let tracker = std::sync::atomic::AtomicU64::new(0);

        assert!(apply_replica_if_fresh(&path, b"github_repo_admin_guard = false\n", 2, Some(&tracker)).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "github_repo_admin_guard = false\n"
        );
        // Older snapshot (e.g. a Spawn composed before the toggle) must not revert it.
        assert!(!apply_replica_if_fresh(&path, b"", 1, Some(&tracker)).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "github_repo_admin_guard = false\n"
        );
        // Newer snapshot overwrites it.
        assert!(apply_replica_if_fresh(&path, b"github_repo_admin_guard = true\n", 3, Some(&tracker)).unwrap());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "github_repo_admin_guard = true\n"
        );
    }

    #[test]
    fn rendered_script_binds_flag_name_from_boss_feature_flags() {
        let rendered = script();
        assert!(
            !rendered.contains("__GITHUB_REPO_ADMIN_GUARD_FLAG__"),
            "rendered script must expand the flag-name placeholder"
        );
        assert!(
            rendered.contains(&format!(
                "FLAG_NAME = {:?}",
                boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG
            )),
            "rendered script must bind FLAG_NAME from boss_feature_flags::GITHUB_REPO_ADMIN_GUARD_FLAG"
        );
    }
}
