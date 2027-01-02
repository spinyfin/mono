//! `cube pr create/update` — resolving the GitHub remote, pushing the
//! branch, and creating or advancing the pull request.

use std::path::{Path, PathBuf};

use git_utils::pr_bookmark;
use git_utils::repo_slug::parse_github_remote;
use serde_json::{Value, json};

use crate::cli::{PrCreateArgs, PrUpdateArgs};
use crate::command_runner::{CommandRunner, RealCommandRunner};

use crate::app::change::resolve_body_file;
use crate::app::checkleft_gate::run_checkleft_gate;
use crate::app::errors::{CubeError, Result, RunResult};
use crate::app::gh_pr;
use crate::app::jj::{run_jj_push, track_untracked_remote_bookmark};
use crate::app::pr_body::{SectionAction, apply_section};
use crate::app::pr_confirm::{ConfirmSettings, PrConfirmation, confirm_pr_state};
use crate::app::stage::run_stage;

/// Resolved context for a PR create/update operation: the workspace, the
/// github.com remote name + `owner/repo` slug, and the validated branch name.
pub(super) struct PrContext {
    pub(super) cwd: PathBuf,
    pub(super) github_remote: String,
    pub(super) owner_repo: String,
    pub(super) branch: String,
}

/// Resolve the cwd, github.com remote, and branch name shared by every
/// `cube pr create`/`update` path.
///
/// Resolves BOTH the remote *name* and the owner/repo slug. The name
/// matters: in a cube workspace `origin` is a local on-disk mirror and the
/// real GitHub upstream is a differently-named remote (commonly `github`).
/// `jj git push` without an explicit `--remote` would target jj's default
/// remote — which may be that local mirror — silently updating a ref that
/// never reaches GitHub. We push to the github.com remote by name to avoid
/// that trap.
fn resolve_pr_context(cwd: PathBuf, branch_arg: Option<String>, runner: &dyn CommandRunner) -> Result<PrContext> {
    let remote_output = runner
        .run(&RealCommandRunner::invocation(&cwd, "jj", &["git", "remote", "list"]))
        .map_err(|e| CubeError::InvalidArgument(format!("failed to list jj remotes (is this a jj workspace?): {e}")))?;
    let (github_remote, owner_repo) = parse_github_remote(&remote_output).ok_or_else(|| {
        CubeError::InvalidArgument(format!(
            "could not detect a github.com remote from `jj git remote list` output:\n{remote_output}"
        ))
    })?;

    let branch = match branch_arg {
        Some(b) => b,
        None => detect_jj_bookmark(runner, &cwd)?,
    };

    // Refuse to push a `pr/<n>` bookmark — those are local-only cube
    // bookkeeping and must never reach a remote.
    pr_bookmark::assert_not_pr_bookmark(&branch).map_err(CubeError::InvalidArgument)?;

    Ok(PrContext {
        cwd,
        github_remote,
        owner_repo,
        branch,
    })
}

/// Refuse to push when the workspace's working-copy commit doesn't match the
/// bookmark head being pushed.
///
/// A rebase/edit slip (e.g. `jj rebase -d main -b <bookmark>` without a
/// following `jj edit <bookmark>`) leaves the bookmark on the rebased commit
/// while `@` stays on the old tree. Any local build/test gate then runs
/// against the wrong tree, and a push ships a commit that was never actually
/// verified locally (see spinyfin/mono#2023). Accepts the two
/// shapes a clean workflow leaves `@` in: `@` IS the bookmark head, or `@` is
/// an empty working-copy child of it.
fn assert_working_copy_matches_branch(ctx: &PrContext, runner: &dyn CommandRunner) -> Result<()> {
    let branch_commit = jj_commit_id(runner, &ctx.cwd, &ctx.branch)?;
    let at_commit = jj_commit_id(runner, &ctx.cwd, "@")?;

    if at_commit == branch_commit {
        return Ok(());
    }

    let at_parent_commit = jj_commit_id(runner, &ctx.cwd, "@-")?;
    if at_parent_commit == branch_commit && jj_is_empty(runner, &ctx.cwd, "@")? {
        return Ok(());
    }

    Err(CubeError::InvalidArgument(format!(
        "refusing to push: working copy does not match branch `{branch}`. `{branch}` is at \
         {branch_commit}, but `@` is at {at_commit} (parent {at_parent_commit}). A local \
         build/test gate run against `@` would have validated the wrong tree. Run `jj edit \
         {branch}`, re-run your gate, then retry the push. Pass --allow-detached-push to bypass \
         this check for a legitimate push-without-checkout flow.",
        branch = ctx.branch,
    )))
}

/// Resolve a jj revision expression to its commit id.
pub(super) fn jj_commit_id(runner: &dyn CommandRunner, cwd: &Path, revision: &str) -> Result<String> {
    let out = runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "jj",
            &["log", "-r", revision, "--no-graph", "-T", "commit_id"],
        ))
        .map_err(|e| CubeError::InvalidArgument(format!("failed to resolve `{revision}`: {e}")))?;
    Ok(out.trim().to_string())
}

/// Check whether a jj revision is an empty commit.
fn jj_is_empty(runner: &dyn CommandRunner, cwd: &Path, revision: &str) -> Result<bool> {
    let out = runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "jj",
            &[
                "log",
                "-r",
                revision,
                "--no-graph",
                "-T",
                "if(empty, \"true\", \"false\")",
            ],
        ))
        .map_err(|e| CubeError::InvalidArgument(format!("failed to check emptiness of `{revision}`: {e}")))?;
    Ok(out.trim() == "true")
}

/// Push the branch to the github.com remote and verify the push reached
/// GitHub (not just a local mirror).
///
/// `pr_description` is the PR body text about to be submitted (from
/// `--body`/`--body-file`), when the caller has one to check — see
/// [`run_checkleft_gate`] for why this must be resolved and passed in
/// *before* the push, not looked up afterward.
fn push_branch_to_github(
    ctx: &PrContext,
    runner: &dyn CommandRunner,
    pr_description: Option<&str>,
    rewrite_reason: Option<&str>,
) -> Result<String> {
    push_branch_to_github_with(ctx, runner, pr_description, pr_description, rewrite_reason, || Ok(()))
}

fn push_branch_to_github_with(
    ctx: &PrContext,
    runner: &dyn CommandRunner,
    pr_description: Option<&str>,
    effective_body: Option<&str>,
    rewrite_reason: Option<&str>,
    before_rewrite_push: impl FnOnce() -> Result<()>,
) -> Result<String> {
    // Run checkleft against the outgoing changes before pushing. Refuses
    // (with the findings) if checkleft reports errors — no PR push reaches
    // GitHub with a known convention violation.
    run_checkleft_gate(&ctx.cwd, pr_description)?;
    if super::fix_history::append_only(runner, &ctx.cwd)? {
        match super::fix_history::publish_protected(runner, ctx, effective_body, rewrite_reason)? {
            super::fix_history::ProtectedPublish::Appended => {
                return verify_push_reached_github(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch);
            }
            super::fix_history::ProtectedPublish::RewriteAuthorized { before, head } => {
                before_rewrite_push()?;
                if let Some(receipt) =
                    super::fix_history::push_rewrite(runner, &ctx.cwd, &ctx.github_remote, &ctx.branch, &before, &head)?
                {
                    eprintln!("{receipt}");
                }
                return verify_push_reached_github(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch);
            }
        }
    }

    // --allow-new is idempotent: fine when the remote bookmark already exists.
    // --ignore-working-copy: we push the named `ctx.branch` bookmark, an
    // already-committed ref — not `@` — so jj's default eager working-copy
    // snapshot buys nothing here. Skipping it avoids taking the shared
    // store's snapshot lock for a workspace-local change that has no
    // bearing on this push, shrinking one contributor to the store-wide
    // lock contention under concurrent workers (see [`run_jj_push`]).
    run_stage(&format!("pushing branch `{}`", ctx.branch), || {
        track_untracked_remote_bookmark(runner, &ctx.cwd, &ctx.branch, &ctx.github_remote)?;
        run_jj_push(
            runner,
            &RealCommandRunner::invocation(
                &ctx.cwd,
                "jj",
                &[
                    "git",
                    "push",
                    "-b",
                    &ctx.branch,
                    "--remote",
                    &ctx.github_remote,
                    "--allow-new",
                    "--ignore-working-copy",
                ],
            ),
        )
        .map_err(|e| CubeError::InvalidArgument(format!("failed to push branch `{}`: {e}", ctx.branch)))
    })?;

    // Verify the push actually reached GitHub. Confirming against the same
    // remote we pushed to (e.g. `git ls-remote origin`) is circular — if
    // that remote is a local mirror it reports success while GitHub stays
    // stale. Instead we read GitHub's own truth (the branch head sha) and
    // assert it matches the local commit, failing loudly on mismatch.
    verify_push_reached_github(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)
}

/// Return the single open PR for `ctx.branch` as GitHub's REST JSON, or
/// `None` when there is no open PR. Errors when more than one open PR matches.
fn find_open_pr(runner: &dyn CommandRunner, cwd: &Path, owner_repo: &str, branch: &str) -> Result<Option<Value>> {
    let prs = gh_pr::list_open_prs_for_branch(runner, cwd, owner_repo, branch)
        .map_err(|e| CubeError::InvalidArgument(format!("failed to check for existing PR: {e}")))?;

    if prs.len() > 1 {
        return Err(CubeError::InvalidArgument(format!(
            "found {} open PRs for branch `{}` — expected at most 1. \
             Close duplicate PRs before retrying.",
            prs.len(),
            branch
        )));
    }

    Ok(prs.into_iter().next())
}

/// Return the URL of the single open PR for `ctx.branch`, or `None` when
/// there is no open PR. Errors when more than one open PR matches.
fn list_open_pr(runner: &dyn CommandRunner, cwd: &Path, owner_repo: &str, branch: &str) -> Result<Option<String>> {
    Ok(find_open_pr(runner, cwd, owner_repo, branch)?
        .as_ref()
        .and_then(|pr| pr.get("html_url"))
        .and_then(|v| v.as_str())
        .map(str::to_string))
}

/// The PR body cube is about to submit, resolved once up front from
/// whichever of `--body`/`--body-file` was supplied (or neither).
///
/// Resolving this once — rather than letting [`gh_create_pr`] re-derive it
/// from `args` — matters for two reasons: (1) `--body-file` pointing at
/// stdin/a pipe can only be read once, and (2) the checkleft push-gate needs
/// the same text the PR is about to be created with, checked *before* the
/// push, not re-read afterward.
pub(super) struct ResolvedPrBody {
    /// Full body text, for the checkleft gate. `None` when neither --body
    /// nor --body-file was supplied.
    pub(super) text: Option<String>,
    /// Concrete file path to pass to `gh pr create --body-file`, when the
    /// body came from --body-file (already materialised if it was a
    /// stdin/pipe source — see [`resolve_body_file`]).
    pub(super) file_path: Option<String>,
    /// Temp file created to materialise a piped body source, if any. Cleaned
    /// up by `Drop` — see below — so it is removed on every exit path,
    /// including a checkleft-gate refusal, not just the happy-path success
    /// in `gh_create_pr`.
    tmp_path: Option<PathBuf>,
}

impl Drop for ResolvedPrBody {
    fn drop(&mut self) {
        if let Some(p) = &self.tmp_path {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Resolve the PR body cube is about to submit from `--body`/`--body-file`.
pub(super) fn resolve_pr_body(args: &PrCreateArgs) -> Result<ResolvedPrBody> {
    if let Some(f) = &args.body_file {
        let (resolved, tmp) = resolve_body_file(f)?;
        let text = std::fs::read_to_string(&resolved).map_err(CubeError::Io)?;
        return Ok(ResolvedPrBody {
            text: Some(text),
            file_path: Some(resolved),
            tmp_path: tmp,
        });
    }
    Ok(ResolvedPrBody {
        text: args.body.clone(),
        file_path: None,
        tmp_path: None,
    })
}

/// Open a new PR for `ctx.branch` via `gh pr create -R <owner/repo>` and
/// return its URL and whether it opened as a draft. `policy_draft` is the
/// engine's creation policy, which gives way for a repository that does not
/// support drafts. `body` is the already-resolved PR body from
/// [`resolve_pr_body`] — this must not re-read `args.body_file` itself,
/// since a stdin/pipe source can only be consumed once.
fn gh_create_pr(
    args: &PrCreateArgs,
    ctx: &PrContext,
    runner: &dyn CommandRunner,
    body: &ResolvedPrBody,
    policy_draft: bool,
) -> Result<(String, bool)> {
    let default_branch = runner
        .run(&RealCommandRunner::invocation(
            &ctx.cwd,
            "gh",
            &["api", &format!("repos/{}", ctx.owner_repo), "--jq", ".default_branch"],
        ))
        .map_err(|e| CubeError::InvalidArgument(format!("cannot resolve repository default branch: {e}")))?;
    let default_branch = default_branch.trim();
    if default_branch.is_empty() {
        return Err(CubeError::InvalidArgument(format!(
            "GitHub returned an empty default branch for {}; cannot choose the PR base",
            ctx.owner_repo
        )));
    }
    let mut create_args: Vec<&str> = vec![
        "pr",
        "create",
        "-R",
        &ctx.owner_repo,
        "--head",
        &ctx.branch,
        "--base",
        default_branch,
    ];
    let title_ref;
    if let Some(ref t) = args.title {
        title_ref = t.as_str();
        create_args.push("--title");
        create_args.push(title_ref);
    }
    if let Some(ref f) = body.file_path {
        create_args.push("--body-file");
        create_args.push(f);
    } else if let Some(ref t) = body.text {
        create_args.push("--body");
        create_args.push(t.as_str());
    }
    let mut draft = args.draft || policy_draft;
    if draft {
        create_args.push("--draft");
    }

    let create = |create_args: &[&str]| {
        run_stage("creating PR", || {
            runner
                .run(&RealCommandRunner::invocation(&ctx.cwd, "gh", create_args))
                .map_err(|e| CubeError::InvalidArgument(format!("failed to create PR: {e}")))
        })
    };
    let create_output = match create(&create_args) {
        Err(err) if !args.draft && draft && err.to_string().contains(DRAFTS_UNSUPPORTED) => {
            eprintln!(
                "cube: {} does not support draft pull requests — opening a normal PR",
                ctx.owner_repo
            );
            draft = false;
            create_args.retain(|arg| *arg != "--draft");
            create(&create_args)
        }
        other => other,
    }?;

    let url = create_output.trim().to_string();
    if url.is_empty() {
        return Err(CubeError::InvalidArgument(
            "gh pr create produced no output — PR may not have been created".to_string(),
        ));
    }
    Ok((url, draft))
}

/// GitHub's refusal when a repository's plan has no draft pull requests.
const DRAFTS_UNSUPPORTED: &str = "Draft pull requests are not supported";

/// Create the PR for an already-pushed branch and report it. A draft the
/// engine asked for is marked `draft true`, which is how the engine learns it
/// owns publishing it.
fn create_and_report(
    args: &PrCreateArgs,
    ctx: &PrContext,
    runner: &dyn CommandRunner,
    body: &ResolvedPrBody,
    head: String,
) -> Result<RunResult> {
    let policy_draft = super::fix_history::create_draft(runner, &ctx.cwd)?;
    let (url, draft) = gh_create_pr(args, ctx, runner, body, policy_draft)?;
    let number = pr_number_from_url(&url);
    let owned = policy_draft && draft;
    let mut payload = publication_payload("created", &url, number, head);
    if owned {
        payload["draft"] = json!(true);
    }
    let mut result = publication_result(url, payload)?;
    if owned {
        result.message.push_str("\ndraft true");
    }
    Ok(result)
}

/// Open a new GitHub PR for the current jj bookmark.
///
/// Idempotent across caller-side retries: if an open PR already exists for
/// the branch, returns it with success semantics (`action: "already_exists"`)
/// instead of erroring. This matters because a caller can be killed by its
/// own timeout (e.g. a tool's output-silence timeout) after the underlying
/// `jj git push` actually landed and the PR was created — a bare retry must
/// not be punished with a hard failure. Checks for the existing PR *before*
/// pushing so this never re-pushes on the idempotent path, and a genuine
/// misfire (calling `create` on a branch it didn't just push) still fails
/// fast with no push side effect. Pushes the branch via `jj git push` and
/// then uses `gh pr create -R <owner/repo>` — no `GIT_DIR` guess needed, works
/// from both primary and secondary cube workspaces.
pub(super) fn pr_create(args: PrCreateArgs, runner: &dyn CommandRunner) -> Result<RunResult> {
    let cwd = std::env::current_dir().map_err(CubeError::Io)?;
    let ctx = resolve_pr_context(cwd, args.branch.clone(), runner)?;

    // Already created by a prior invocation of this same command — treat as
    // success rather than a hard error so retries after a caller-side
    // timeout are safe. A caller with genuinely new commits to add should
    // use `cube pr update` instead; this path never pushes.
    if let Some(url) = list_open_pr(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)? {
        eprintln!(
            "cube: an open PR already exists for branch `{branch}` — treating this `pr create` call \
             as already satisfied. If you have new commits to push, use \
             `cube pr update --branch {branch}` instead.",
            branch = ctx.branch
        );
        let number = pr_number_from_url(&url);
        let local = jj_commit_id(runner, &ctx.cwd, &ctx.branch)?;
        let published = fetch_github_sha(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)?;
        let published = published.trim();
        if local.trim() != published {
            return Err(CubeError::InvalidArgument(format!(
                "local `{branch}` differs from GitHub's existing PR head; use `cube pr update --branch {branch}` to publish local commits",
                branch = ctx.branch
            )));
        }
        return publication_result(
            url.clone(),
            publication_payload("already_exists", &url, number, published),
        );
    }

    let body = resolve_pr_body(&args)?;
    let head = push_branch_to_github(&ctx, runner, body.text.as_deref(), None)?;
    create_and_report(&args, &ctx, runner, &body, head)
}

/// A PR body change requested on `cube pr update`.
enum BodyEdit {
    /// `--body-file`: the whole new body.
    Replace(String),
    /// `--body-section` + `--section-file`: one section's new content.
    Section { heading: String, content: String },
}

impl BodyEdit {
    fn from_args(args: &PrUpdateArgs) -> Result<Option<Self>> {
        if let Some(path) = &args.body_file {
            let text = read_text_arg(path, "--body-file")?;
            if text.trim().is_empty() {
                return Err(CubeError::InvalidArgument(format!(
                    "--body-file `{path}` is empty; refusing to blank the PR description"
                )));
            }
            return Ok(Some(Self::Replace(text)));
        }
        match (&args.body_section, &args.section_file) {
            (Some(heading), Some(path)) => Ok(Some(Self::Section {
                heading: heading.clone(),
                content: read_text_arg(path, "--section-file")?,
            })),
            (None, None) => Ok(None),
            _ => Err(CubeError::InvalidArgument(
                "--body-section and --section-file must be given together".to_string(),
            )),
        }
    }

    /// The full body this edit produces from the PR's `current` body, and
    /// what happened to the section, if this is a section edit.
    fn apply(&self, current: &str) -> Result<(String, Option<(String, SectionAction)>)> {
        match self {
            Self::Replace(text) => Ok((text.clone(), None)),
            Self::Section { heading, content } => {
                let edit = apply_section(current, heading, content)?;
                Ok((edit.body, Some((edit.heading, edit.action))))
            }
        }
    }
}

/// Read a `--body-file`/`--section-file` argument (a path, or `-` for stdin).
fn read_text_arg(path: &str, flag: &str) -> Result<String> {
    let (resolved, tmp) = resolve_body_file(path)?;
    let text = std::fs::read_to_string(&resolved)
        .map_err(|e| CubeError::InvalidArgument(format!("cannot read {flag} `{path}`: {e}")));
    if let Some(tmp) = tmp {
        let _ = std::fs::remove_file(tmp);
    }
    text
}

/// Set the PR body over REST (`gh pr edit` is GraphQL; see [`gh_pr`]). The
/// text travels as a `gh api` raw field in argv, never through a shell.
fn patch_pr_body(runner: &dyn CommandRunner, ctx: &PrContext, number: u64, body: &str) -> Result<()> {
    let api_path = format!("repos/{}/pulls/{number}", ctx.owner_repo);
    let field = format!("body={body}");
    runner
        .run(&RealCommandRunner::invocation(
            &ctx.cwd,
            "gh",
            &["api", "--method", "PATCH", &api_path, "-f", &field],
        ))
        .map(|_| ())
        .map_err(|e| CubeError::InvalidArgument(format!("failed to update the PR body: {e}")))
}

/// Push new commits to the existing GitHub PR for the current jj bookmark.
///
/// Errors if no open PR exists for the branch — opening one is the job of
/// `cube pr create`. Never creates a PR.
///
/// This is the whole publish step. The checkleft gate runs before the push
/// (no separate `checkleft run` is needed); `--body-file` or
/// `--body-section`/`--section-file` change the PR body in the same call,
/// and the gate sees that new body; afterwards cube waits a bounded time for
/// GitHub to report the pushed head and the PR's mergeable state (see
/// [`crate::app::pr_confirm`]; `CUBE_PR_CONFIRM=0` skips it). Without a body
/// option the gate is called with `pr_description: None`: the PR already
/// exists, so checkleft's own Level-3 branch→PR lookup resolves the real,
/// already-published description via the GitHub API.
pub(super) fn pr_update(args: PrUpdateArgs, runner: &dyn CommandRunner) -> Result<RunResult> {
    pr_update_with(args, runner, ConfirmSettings::from_env())
}

pub(super) fn pr_update_with(
    args: PrUpdateArgs,
    runner: &dyn CommandRunner,
    confirm: ConfirmSettings,
) -> Result<RunResult> {
    let cwd = std::env::current_dir().map_err(CubeError::Io)?;
    pr_update_in(cwd, args, runner, confirm)
}

/// [`pr_update_with`] against the workspace at `cwd`.
pub(super) fn pr_update_in(
    cwd: PathBuf,
    args: PrUpdateArgs,
    runner: &dyn CommandRunner,
    confirm: ConfirmSettings,
) -> Result<RunResult> {
    // Read the body inputs first: stdin can only be consumed once, and a bad
    // flag should fail before any network or push side effect.
    let body_edit = BodyEdit::from_args(&args)?;
    let ctx = resolve_pr_context(cwd, args.branch, runner)?;

    if !args.allow_detached_push {
        assert_working_copy_matches_branch(&ctx, runner)?;
    }

    let Some(pr) = find_open_pr(runner, &ctx.cwd, &ctx.owner_repo, &ctx.branch)? else {
        return Err(CubeError::InvalidArgument(format!(
            "no open PR exists for branch `{branch}`. Open one with `cube pr create --branch {branch}` \
             — `cube pr update` only pushes commits to an existing PR and never creates one.",
            branch = ctx.branch
        )));
    };
    let url = pr
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();

    // Resolve the new body before pushing so the gate checks what the PR
    // description will actually say.
    let current_body = pr.get("body").and_then(|v| v.as_str()).unwrap_or_default();
    let new_body = body_edit.as_ref().map(|edit| edit.apply(current_body)).transpose()?;
    let pending_body = new_body.as_ref().filter(|(body, _)| body != current_body);
    let effective_body = new_body
        .as_ref()
        .map(|(body, _)| body.as_str())
        .or_else(|| pr.get("body").and_then(|v| v.as_str()));
    let number = pr_number_from_url(&url);

    let mut body_patched = false;
    let mut apply_pending_body = |after_push_head: Option<&str>| -> Result<()> {
        if body_patched {
            return Ok(());
        }
        let Some((body, _)) = pending_body else {
            return Ok(());
        };
        let Some(number) = number else {
            return Ok(());
        };
        let update_body = || -> Result<()> {
            if matches!(body_edit, Some(BodyEdit::Section { .. })) {
                let latest = gh_pr::fetch_pr_json(runner, &ctx.cwd, &ctx.owner_repo, number)?;
                // Missing/unexpected data must never authorize a stale write.
                let latest_body = match latest.get("body") {
                    Some(Value::String(body)) => body.as_str(),
                    Some(Value::Null) => "",
                    _ => {
                        return Err(CubeError::InvalidArgument(
                            "the latest PR response has no body field".to_string(),
                        ));
                    }
                };
                if latest_body != current_body {
                    return Err(CubeError::InvalidArgument(
                        "the PR body changed during publication; refusing to overwrite concurrent edits".to_string(),
                    ));
                }
            }
            patch_pr_body(runner, &ctx, number, body)
        };
        update_body().map_err(|e| match after_push_head {
            Some(head) => CubeError::InvalidArgument(format!(
                "the push of `{}` landed at {head}, but the PR body was not updated: {e}. Re-run the same \
                 `cube pr update` command to retry the body edit.",
                ctx.branch
            )),
            None => CubeError::InvalidArgument(format!(
                "refusing to push rewrite of `{}` because the PR body could not be updated first: {e}",
                ctx.branch
            )),
        })?;
        body_patched = true;
        Ok(())
    };

    let head = push_branch_to_github_with(
        &ctx,
        runner,
        new_body.as_ref().map(|(body, _)| body.as_str()),
        effective_body,
        args.rewrite_reason.as_deref(),
        || apply_pending_body(None),
    )?;

    apply_pending_body(Some(&head))?;

    let confirmation = match number {
        Some(number) => confirm_pr_state(runner, &ctx.cwd, &ctx.owner_repo, number, &head, confirm),
        None => PrConfirmation::disabled(),
    };

    let mut payload = publication_payload("updated", &url, number, &head);
    merge_payload(&mut payload, confirmation.payload_fields());
    if let Some((_, section)) = &new_body {
        merge_payload(
            &mut payload,
            json!({
                "body_updated": pending_body.is_some(),
                "body_section": section.as_ref().map(|(heading, _)| heading),
                "body_section_action": section.as_ref().map(|(_, action)| action.as_str()),
            }),
        );
    }
    let mut result = publication_result(url, payload)?;
    if let Some(line) = confirmation.summary_line() {
        result.message.push('\n');
        result.message.push_str(&line);
    }
    Ok(result)
}

fn merge_payload(payload: &mut Value, extra: Value) {
    if let (Some(payload), Value::Object(extra)) = (payload.as_object_mut(), extra) {
        payload.extend(extra);
    }
}

/// Verify that a just-pushed branch actually reached GitHub.
///
/// Reads the branch head sha from GitHub's API (the authoritative source)
/// and compares it to the local commit the bookmark points at. This closes
/// the "false confirmation" hole where a push lands on a local mirror
/// remote and a same-remote check (`git ls-remote <that remote>`) reports
/// success even though GitHub — and therefore any open PR — never advanced.
pub(super) fn verify_push_reached_github(
    runner: &dyn CommandRunner,
    cwd: &Path,
    owner_repo: &str,
    branch: &str,
) -> Result<String> {
    let local_sha = runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "jj",
            &["log", "-r", branch, "--no-graph", "-T", "commit_id"],
        ))
        .map_err(|e| {
            CubeError::InvalidArgument(format!(
                "could not resolve local commit for `{branch}` to verify the push: {e}"
            ))
        })?;
    let local_sha = local_sha.trim();

    let api_path = format!("repos/{owner_repo}/branches/{branch}");
    let remote_sha = runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "gh",
            &["api", &api_path, "--jq", ".commit.sha"],
        ))
        .map_err(|e| {
            CubeError::InvalidArgument(format!(
                "push verification failed: could not read branch `{branch}` from GitHub \
                 ({owner_repo}). The push may have gone to a local mirror remote instead of \
                 GitHub — in cube workspaces the real upstream is the github.com remote, not \
                 necessarily `origin`. Underlying error: {e}"
            ))
        })?;
    let remote_sha = remote_sha.trim();

    if local_sha != remote_sha {
        return Err(CubeError::InvalidArgument(format!(
            "push verification failed: local `{branch}` is at {local_sha} but GitHub \
             ({owner_repo}) has it at {remote_sha}. The push did not reach GitHub — it likely \
             landed on a local mirror remote. Re-push to the github.com remote, then re-verify \
             against `gh api repos/{owner_repo}/branches/{branch} --jq .commit.sha`."
        )));
    }
    Ok(local_sha.to_owned())
}

/// Extract the PR number from a GitHub pull request URL.
///
/// Returns `None` if the URL does not end with a numeric segment.
pub(super) fn pr_number_from_url(url: &str) -> Option<u64> {
    url.trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(|s| s.parse().ok())
}

/// Detect the first bookmark name on the current jj commit (`@`).
fn detect_jj_bookmark(runner: &dyn CommandRunner, cwd: &Path) -> Result<String> {
    let output = runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "jj",
            &[
                "log",
                "-r",
                "@",
                "--no-graph",
                "-T",
                r#"bookmarks.map(|b| b.name()).join("\n")"#,
            ],
        ))
        .map_err(|e| CubeError::InvalidArgument(format!("failed to detect current jj bookmark: {e}")))?;

    output
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .ok_or_else(|| {
            CubeError::InvalidArgument(
                "no bookmark on current jj commit — run `jj bookmark create <name> -r @` first".to_string(),
            )
        })
        .map(str::to_string)
}

/// JSON payload printed by `cube pr create|update`. `head` is
/// GitHub's verified branch SHA so a following `boss pr checks` can
/// announce the pushed tip without treating an older stored observation
/// as the latest head.
fn publication_payload(action: &str, url: &str, number: Option<u64>, head: impl AsRef<str>) -> serde_json::Value {
    json!({
        "action": action,
        "url": url,
        "number": number,
        "head": head.as_ref(),
    })
}

/// Default (non-`--json`) publication output: the PR URL on the first line
/// and a `head <sha>` line so PostToolUse capture can announce the push
/// without an optional flag. A command that pushed nothing says so, so that
/// its time is not taken for when the head was published.
fn publication_result(url: String, payload: serde_json::Value) -> Result<RunResult> {
    let mut message = match payload
        .get("head")
        .and_then(|head| head.as_str())
        .map(str::trim)
        .filter(|head| !head.is_empty())
    {
        Some(head) => format!("{url}\nhead {head}"),
        None => url,
    };
    let action = payload.get("action").and_then(|action| action.as_str());
    if matches!(action, Some("already_exists" | "noop")) {
        message.push_str("\nnothing pushed");
    }
    RunResult::new(message, payload)
}

/// Fetch the current head SHA of `branch` from GitHub (authoritative source).
pub(super) fn fetch_github_sha(
    runner: &dyn CommandRunner,
    cwd: &Path,
    owner_repo: &str,
    branch: &str,
) -> Result<String> {
    let api_path = format!("repos/{owner_repo}/branches/{branch}");
    runner
        .run(&RealCommandRunner::invocation(
            cwd,
            "gh",
            &["api", &api_path, "--jq", ".commit.sha"],
        ))
        .map_err(|e| CubeError::InvalidArgument(format!("failed to fetch GitHub head sha for `{branch}`: {e}")))
}
