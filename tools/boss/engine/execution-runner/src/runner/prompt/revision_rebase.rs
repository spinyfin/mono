//! Shared revision rebase and publication contract.

pub(crate) fn revision_conflict_notice(
    db: &crate::work::WorkDb,
    execution: &crate::work::WorkExecution,
) -> anyhow::Result<String> {
    let mut notice = String::new();
    let root = db
        .get_revision_chain_root_task_id(&execution.work_item_id)
        .unwrap_or_else(|| execution.work_item_id.clone());
    if let Some(wait) = db.resolved_main_red_wait_for_resume_execution(&execution.id)?
        && let Some(green_sha) = wait.resolved_main_sha.as_deref()
    {
        let short_fail = wait.failing_main_sha.get(..12).unwrap_or(&wait.failing_main_sha);
        let short_green = green_sha.get(..12).unwrap_or(green_sha);
        let build_ref = wait
            .resolved_main_build_url
            .as_deref()
            .map(|url| format!(" ({url})"))
            .unwrap_or_default();
        notice.push_str(&format!(
            "**Resumed after `main` went green:** this revision waited for `main` to pass `{}` \
             (previously failing on `{short_fail}`). `main` passed `{}` at `{short_green}`{build_ref}. \
             Rebase this PR onto the new `main` with `\"$CUBE_BIN\" workspace local-rebase --pr <bound-pr-number> --json` \
             before pushing or verifying CI.\n\n",
            wait.check_name, wait.check_name
        ));
    }
    let Some(snapshot) = db.get_pr_status_snapshot(&root)? else {
        return Ok(notice);
    };
    if snapshot.mergeable.as_deref() != Some("CONFLICTING") && snapshot.merge_state_status.as_deref() != Some("DIRTY") {
        return Ok(notice);
    }
    let files = db.revision_conflicting_files(&execution.work_item_id)?;
    let files = if files.is_empty() {
        "The engine has no conflicting-file list; obtain it from the mandatory rebase.".to_owned()
    } else {
        format!("Previously diagnosed conflicting files: {}.", files.join(", "))
    };
    notice.push_str(&format!(
        "**Conflict known at dispatch:** the engine's last observation of this PR reports a conflict with its base branch. {files} Rebase first, preserve both sides, and verify the pushed PR is mergeable before declaring delivery.\n\n"
    ));
    Ok(notice)
}

pub(super) const REBASE_FIRST: &str = r#"
**Start every revision by rebasing, including clean PRs and recovered runs.** Inspect the preserved work first and record the full working-copy commit id. Before editing the requested change, run:

```
"$CUBE_BIN" workspace local-rebase --pr <bound-pr-number> --json
```

This resolves the actual GitHub remote and the PR's actual base branch. Only the repository default branch is allowed; refuse any other base, including a parent PR branch for stacked PRs. The command fetches that remote and rebases the preserved working-copy history onto the freshly fetched tracking ref. Bookmarks follow rewritten commits under normal jj semantics. It never publishes, repositions the working copy, or collapses commits. Do not use plain `"$CUBE_BIN" workspace rebase`: it can push immediately or collapse intermediate commits.

When the rebase leaves conflicts, the command first resolves the mechanical ones with the engine's deterministic resolvers: lockfiles are regenerated with their own tool, and insertions both sides made at the same spot are both kept. The `mechanical_resolution` field of its output lists what was `resolved` and what is `remaining` for you. Never hand-edit or hand-merge `MODULE.bazel.lock` or `Cargo.lock`: if one is still conflicted, resolve the manifest beside it (`MODULE.bazel`, `Cargo.toml`) and run the command again. If the command fails because a resolver failed, it changed nothing: fix the cause it names and run it again.

Resolve every conflicted commit it leaves from the base upward, integrating the PR's intent and the base branch's changes. Never take either side wholesale, drop commits, squash, or reword existing descriptions. Use full commit ids to identify conflicted ancestors without divergent change-id ambiguity. Keep a local bookmark on the rebased working-copy tip before editing any ancestor, and return via that bookmark after resolving: descendants get new commit ids, while the bookmark follows those rewrites. Never return to a pre-resolution commit id. Check every commit:

```
jj log -r '<destination>..@' -T 'commit_id ++ " conflicts=" ++ conflict ++ "\n"'
```

Substitute the exact `destination` from the local-rebase command's JSON output; it uses the freshly fetched PR base and GitHub remote, not a local mirror. If resolution requires an unavailable decision, report a blocker naming the conflicting files. Then do the revision work and run the existing pre-push build gate on the rebased result, even when the rebase looked clean.

"#;

pub(super) const VERIFY_MERGEABLE: &str = "7. **Completion requires a mergeable pushed PR.** Publish with a single `\"$CUBE_BIN\" pr update` call: after pushing it waits for GitHub and prints the GitHub-confirmed head (`head_confirmed`, `github_head`) and the `mergeable` / `merge_state` fields (add `--json` for structured output). Verify the confirmed head matches the commit you published. Only `mergeable` permits delivery; `unknown` (reported when GitHub had not settled by the wait bound), `error` or `timed_out` is not success — re-run `\"$CUBE_BIN\" pr update` once to re-read it, and do not guess. If `conflicting`, rebase onto the fresh PR base again, resolve, validate and push before completing. If it cannot be resolved, report a blocker naming the conflicting files. The engine independently verifies live mergeability with bounded retries and rejects delivery while it remains conflicting or unknown.\n";
