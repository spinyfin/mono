//! Stateful command orchestration for the release CLI.
//!
//! The resolver and decision modules deliberately remain deterministic. This
//! module is their narrow boundary to the checkout, GitHub CLI, and Buildkite
//! metadata service.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use git_changelog::{
    ChangelogRenderer, ExtractionConfig, GithubMarkdownRenderer, derive_paths_from_project, extract_changelog,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir, tempdir};

use crate::draft_claim::{DraftClaim, strip_claim};
use crate::draft_recovery::{
    DraftTagChanged, HeadDraftOutcome, RecoveryContext, abandon_stale_drafts, fresh_claim, handle_head_draft,
    refresh_claim, resolve_family_drafts,
};
pub(crate) use crate::release_api::view_release;
use crate::release_api::{
    API_TIMEOUT, DEFAULT_BACKOFF, NETWORK_ATTEMPTS, ReleaseView, ReleaseViewAsset, edit_draft, upload_asset,
    view_release_by_id,
};
use crate::version::matching_tag_counter;
use crate::{
    Command, CommandOutput, CommandRunner, DownloadConfig, DownloadRequest, GitHubRelease, NotesSource, ReleaseConfig,
    SkipDecision, Trigger, assert_allowed_trigger, compute_next_version, query_release_state, retry_command,
    should_skip,
};

/// Buildkite's per-build key that passes a release tag from `prepare` to the
/// build and publish phases. Pipelines are isolated, so one fixed key is safe.
pub const BUILDKITE_TAG_KEY: &str = "release-tag";

const GIT_FETCH_TIMEOUT: Duration = Duration::from_secs(120);
const GIT_UNSHALLOW_TIMEOUT: Duration = Duration::from_secs(180);
const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(60);
const BUILDKITE_TIMEOUT: Duration = Duration::from_secs(30);
const BUILDKITE_BACKOFF: Duration = Duration::from_secs(2);
const VERSION_PLACEHOLDER: &str = "{version}";

/// The visible result of a prepare invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareOutcome {
    Created {
        tag: String,
    },
    Resumed {
        tag: String,
    },
    /// An unpublished draft for this commit exists, and the run that claimed
    /// it may still be building it. This run did nothing to it.
    InProgress {
        tag: String,
    },
    Skipped,
}

/// What `prepare` is told about the run that invoked it.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrepareRequest<'a> {
    /// Buildkite's source for the build: `schedule`, `ui` or `api`.
    pub trigger_source: &'a str,
    pub buildkite_job_id: Option<&'a str>,
    /// A link to the CI build. It is recorded on the draft so that a later run
    /// can say which run left the draft behind.
    pub build_url: Option<&'a str>,
    /// Set from `RELEASE_RESUME_DRAFT=1`: resume a draft for this commit from a
    /// scheduled build, whatever its claim and however many scheduled attempts
    /// it has used.
    pub resume_draft: bool,
}

/// A release asset supplied by a product-specific build phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub source: PathBuf,
}

impl Asset {
    /// Parses the CLI's `<release-name>=<local-path>` syntax.
    pub fn parse(value: &str) -> Result<Self> {
        let (name, source) = value
            .split_once('=')
            .ok_or_else(|| anyhow!("asset {value:?} must use <name>=<path>"))?;
        validate_asset_name(name)?;
        if source.is_empty() {
            bail!("asset {name:?} has an empty source path");
        }
        Ok(Self {
            name: name.to_owned(),
            source: PathBuf::from(source),
        })
    }
}

/// Loads and validates the release manifest passed to every subcommand.
pub fn load_config(path: &Path) -> Result<ReleaseConfig> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("could not read release config {}", path.display()))?;
    ReleaseConfig::parse(&contents).with_context(|| format!("invalid release config {}", path.display()))
}

/// Resolves a relative config from Bazel's workspace when the CLI is launched
/// through `bazel run`; direct `bin/release` invocations retain their current
/// working-directory behavior.
pub fn resolve_config_path(path: &Path, bazel_workspace: Option<&Path>) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    bazel_workspace.map_or_else(|| path.to_path_buf(), |workspace| workspace.join(path))
}

/// Performs the prepare phase: resolve state, optionally create the tag and
/// draft, then hand the tag to later Buildkite phases.
///
/// An unpublished draft for this commit is resumed, waited on, or replaced
/// after its scheduled resume attempts are exhausted. Superseded drafts are
/// deleted once this run has a release of its own, so a run that skips leaves
/// them for the next run that releases. `draft_recovery` holds the rules.
pub fn prepare(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    request: PrepareRequest<'_>,
) -> Result<PrepareOutcome> {
    let trigger = assert_allowed_trigger(request.trigger_source)?;
    let buildkite_job_id = request.buildkite_job_id;
    fetch_tags(runner)?;

    let repo_root = resolve_repo_root(runner)?;
    let manifest_contents = read_manifest(config, &repo_root)?;
    let state = query_release_state(runner, config, manifest_contents.as_deref())?;
    let head_sha = head_sha(runner)?;
    let last_published_sha = resolve_tag_sha(runner, config, state.last.published.as_ref())?;
    let drafts = resolve_family_drafts(runner, config, manifest_contents.as_deref(), &state.releases)?;
    let recovery = RecoveryContext {
        runner,
        config,
        buildkite_job_id,
        build_url: request.build_url,
        head_sha: &head_sha,
        now: unix_now(runner),
    };

    // Drafts are ordered from the highest counter down, so this finds the
    // newest draft for the commit being released.
    let mut replace_head_draft = false;
    if let Some(draft) = drafts
        .iter()
        .find(|draft| draft.commit.as_deref() == Some(head_sha.as_str()))
    {
        let tag = draft.release.tag_name.clone();
        match handle_head_draft(&recovery, draft, trigger, request.resume_draft)? {
            HeadDraftOutcome::LeftInProgress => return Ok(PrepareOutcome::InProgress { tag }),
            HeadDraftOutcome::Resumed => {
                record_tag(runner, buildkite_job_id, &tag)?;
                abandon_stale_drafts(&recovery, &drafts, &state.releases, draft.counter, &tag);
                return Ok(PrepareOutcome::Resumed { tag });
            }
            HeadDraftOutcome::Replace => replace_head_draft = true,
        }
    }

    let changed_paths =
        if trigger == Trigger::Schedule && state.last.published.is_some() && last_published_sha.is_some() {
            changed_paths(runner, last_published_sha.as_deref().expect("checked above"), &head_sha)?
        } else {
            Vec::new()
        };
    if let SkipDecision::Skip(reason) = should_skip(crate::SkipInput {
        trigger,
        head_sha: &head_sha,
        last_published: state.last.published.as_ref(),
        last_published_sha: last_published_sha.as_deref(),
        change_paths: &config.change_paths,
        changed_paths: &changed_paths,
    }) {
        if replace_head_draft {
            eprintln!("the exhausted draft for this commit is left in place: a replacement would not be released");
        }
        eprintln!("{}", crate::skip_log_line(&reason));
        return Ok(PrepareOutcome::Skipped);
    }

    let next = compute_next_version(
        &config.version,
        &config.tag_prefix,
        manifest_contents.as_deref(),
        &state.remote_tags,
    )?;
    create_draft(
        runner,
        DraftRequest {
            config,
            repo_root: &repo_root,
            notes_start_tag: state.last.published.as_ref().map(|release| release.tag_name.as_str()),
            head_sha: &head_sha,
            tag: &next.tag,
            version: &next.version,
            buildkite_job_id,
            claim: &fresh_claim(&recovery, &next.tag),
        },
    )?;

    // Only now that the new tag is on the remote is it safe to delete older
    // ones: the next version is always computed from the highest remote tag.
    if let Some(counter) = matching_tag_counter(
        &config.version,
        &config.tag_prefix,
        manifest_contents.as_deref(),
        &next.tag,
    )? {
        abandon_stale_drafts(&recovery, &drafts, &state.releases, counter, &next.tag);
    }

    Ok(PrepareOutcome::Created { tag: next.tag })
}

/// Reports on the build page that `phase` failed for `tag`, whether the
/// release is still an unpublished draft, and what will happen to it next.
/// Does nothing outside Buildkite, where the error on stderr is the whole
/// report.
pub fn report_unpublished(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    buildkite_job_id: Option<&str>,
    tag: &str,
    phase: &str,
    error: &anyhow::Error,
) {
    crate::draft_recovery::report_unpublished(runner, config, buildkite_job_id, tag, phase, error);
}

/// Reads a tag written by `prepare`.
///
/// Returns `Ok(None)` when prepare recorded nothing (it skipped or did not
/// run) — that is a normal scheduled-run outcome, not an error. A missing
/// Buildkite job remains a hard failure: without a job id there is no
/// meta-data key to read.
pub fn read_tag(runner: &impl CommandRunner, buildkite_job_id: Option<&str>) -> Result<Option<String>> {
    let Some(job_id) = nonempty(buildkite_job_id) else {
        bail!("no release tag is available outside a Buildkite job");
    };
    let command = Command::new(
        "buildkite-agent",
        [
            "meta-data".to_owned(),
            "get".to_owned(),
            BUILDKITE_TAG_KEY.to_owned(),
            "--default".to_owned(),
            String::new(),
        ],
    );
    let output = retry_command(
        runner,
        "buildkite-agent meta-data get",
        &command,
        BUILDKITE_TIMEOUT,
        NETWORK_ATTEMPTS,
        BUILDKITE_BACKOFF,
    )
    .map_err(|error| anyhow!("{error}"))
    .with_context(|| format!("could not read {BUILDKITE_TAG_KEY} for Buildkite job {job_id}"))?;
    let tag = output.stdout.trim();
    if tag.is_empty() {
        return Ok(None);
    }
    Ok(Some(tag.to_owned()))
}

/// Stages and uploads built assets and checksum sidecars for one draft release.
pub fn upload(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str, assets: &[Asset]) -> Result<()> {
    if tag.is_empty() {
        bail!("release tag must not be empty");
    }
    if assets.is_empty() {
        bail!("at least one --asset is required");
    }
    let assets = expand_upload_assets(config, tag, assets)?;
    validate_upload_assets(config, tag, &assets)?;

    // Replacing an asset deletes the earlier upload by id first. On a
    // published release that would take a verified asset away from users, so
    // uploads only ever go to a draft. A published release here means another
    // run finished this version while this one was still building.
    let view = view_release(runner, config, tag)
        .with_context(|| format!("could not read release {tag} before uploading to it"))?;
    if !view.is_draft {
        bail!("release {tag} is already published; not replacing the assets of a published release");
    }
    keep_claim_fresh(runner, config, tag, &view)?;

    // The draft is addressed by its id from here on: GitHub does not always
    // report a draft under its tag, and a lookup by tag would then not find it.
    let stage = stage_assets(&assets)?;
    for asset in assets {
        for name in [asset.name.clone(), format!("{}.sha256", asset.name)] {
            upload_asset(runner, config, tag, view.id, &name, &stage.path().join(&name))
                .with_context(|| format!("could not upload {name} to release {tag}"))?;
        }
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
struct ReleaseDraftStatus {
    #[serde(rename = "isDraft")]
    is_draft: bool,
}

/// Verifies the remote assets of a draft release, then publishes it.
pub fn publish(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str) -> Result<()> {
    publish_phase(&format!("publish {tag}"), || publish_inner(runner, config, tag))
}

fn publish_phase<T>(label: &str, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let started = Instant::now();
    eprintln!("[release publish] {label}: started");
    let result = operation();
    eprintln!(
        "[release publish] {label}: {} after {:.3}s",
        if result.is_ok() { "completed" } else { "failed" },
        started.elapsed().as_secs_f64(),
    );
    result
}

fn publish_inner(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str) -> Result<()> {
    if tag.is_empty() {
        bail!("release tag must not be empty");
    }
    let mut view = publish_phase("resolve release and list assets", || view_release(runner, config, tag))
        .with_context(|| format!("could not list assets for {tag}; leaving the release draft"))?;
    if view.is_draft {
        publish_phase("refresh draft claim", || keep_claim_fresh(runner, config, tag, &view))?;
        // The claim edit may change draft metadata. Start verification from
        // a snapshot taken after our own write, not the one that preceded it.
        view = publish_phase("read assets after claim refresh", || {
            view_release_by_id(runner, config, tag, view.id)
        })
        .with_context(|| {
            format!("could not list assets for {tag} after refreshing its claim; leaving the release draft")
        })?;
    }
    let remote_assets: HashMap<&str, &ReleaseViewAsset> = view
        .assets
        .iter()
        .filter(|asset| !asset.name.trim().is_empty())
        .map(|asset| (asset.name.as_str(), asset))
        .collect();

    let required_assets = expand_asset_list(&config.required_assets, tag, &config.tag_prefix)?;
    let optional_assets = expand_asset_list(&config.optional_assets, tag, &config.tag_prefix)?;

    let mut missing = Vec::new();
    for asset in &required_assets {
        for required_name in [asset.as_str(), &format!("{asset}.sha256")] {
            if !remote_assets.contains_key(required_name) {
                missing.push(required_name.to_owned());
            }
        }
    }
    if !missing.is_empty() {
        bail!(
            "release {tag} is missing required assets: {}; leaving the release draft",
            missing.join(", ")
        );
    }

    let mut to_verify = required_assets.clone();
    for asset in &optional_assets {
        if remote_assets.contains_key(asset.as_str()) {
            let checksum = format!("{asset}.sha256");
            if !remote_assets.contains_key(checksum.as_str()) {
                bail!("optional asset {asset} is present without {checksum}; leaving the release draft");
            }
            to_verify.push(asset.clone());
        }
    }

    let auth_token = publish_phase("resolve download credentials", || Ok(resolve_github_token(runner)))?;
    let stage = tempdir().context("could not create asset verification directory")?;
    for asset in &to_verify {
        let sidecar_name = format!("{asset}.sha256");
        let remote_asset = remote_assets
            .get(asset.as_str())
            .filter(|entry| !entry.download_url().is_empty())
            .ok_or_else(|| anyhow!("asset {asset} has no download URL on {tag}; leaving the release draft"))?;
        let sidecar_url = remote_assets
            .get(sidecar_name.as_str())
            .map(|entry| entry.download_url())
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow!("asset {sidecar_name} has no download URL on {tag}; leaving the release draft"))?;
        verify_remote_asset(
            runner,
            tag,
            stage.path(),
            asset,
            remote_asset,
            sidecar_url,
            auth_token.as_deref(),
        )?;
    }

    // Verification can take minutes. Read the release again, so that what is
    // published is what was verified and the notes written back are the ones
    // the release holds now. Another run that resumed this draft would have
    // replaced an asset in the meantime, which gives it a new identity.
    let latest = publish_phase("recheck release after verification", || {
        view_release_by_id(runner, config, tag, view.id)
    })
    .with_context(|| {
        format!("verification passed, but {tag} could not be read again before publishing; leaving the release draft")
    })?;
    // Every configured asset, required or optional, including those that were
    // absent when verification started. An optional file uploaded during the
    // download would otherwise be published without a checksum check.
    for asset in required_assets.iter().chain(optional_assets.iter()) {
        for name in [asset.clone(), format!("{asset}.sha256")] {
            let verified = remote_assets.get(name.as_str()).copied();
            let current = latest.assets.iter().find(|asset| asset.name == name);
            let unchanged = match (verified, current) {
                (Some(verified), Some(current)) => verified.same_upload(current),
                (None, None) => true,
                _ => false,
            };
            if !unchanged {
                bail!(
                    "{name} on {tag} changed while it was being verified, so another run is uploading to this release; leaving the release draft"
                );
            }
        }
    }

    if !latest.is_draft {
        return Ok(());
    }

    // The edit names the tag and its target, as every edit of a draft does, so
    // it cannot detach the draft from its tag. The claim in a draft's notes is
    // bookkeeping for release runs: it is removed in the same edit that
    // publishes, so it never becomes public and a failed edit leaves the
    // draft exactly as it was.
    let mut fields = serde_json::json!({ "draft": false });
    if let Some(notes) = latest.body.as_deref().and_then(strip_claim) {
        fields["body"] = serde_json::Value::from(notes);
    }
    let published = publish_phase("publish and confirm release", || edit_draft(runner, &config.repo, view.id, tag, fields))
        .with_context(|| format!("verification passed, but the publish operation for {tag} could not be confirmed; check the release before using it"))?;
    if published.is_draft {
        bail!(
            "requested publication of {tag}, but GitHub still reports it as a draft; check the release before using it"
        );
    }
    Ok(())
}

/// Dates the claim on a draft to now, so other runs can see that this one is
/// working on it and neither resume nor abandon it meanwhile.
///
/// Ordinary bookkeeping failures warn and let the phase continue. A changed
/// draft tag fails the phase because subsequent work must use the expected tag.
fn keep_claim_fresh(runner: &impl CommandRunner, config: &ReleaseConfig, tag: &str, view: &ReleaseView) -> Result<()> {
    if let Err(error) = refresh_claim(
        runner,
        &config.repo,
        view.id,
        tag,
        view.body.as_deref().unwrap_or_default(),
        unix_now(runner),
    ) {
        // A draft that GitHub detached from its tag is not a bookkeeping
        // problem: something about the edit is wrong, and it is said loudly.
        if error.downcast_ref::<DraftTagChanged>().is_some() {
            return Err(error);
        }
        eprintln!(
            "warning: could not record that release {tag} is being worked on; another run may take it for abandoned: {error:#}"
        );
    }
    Ok(())
}

fn unix_now(runner: &impl CommandRunner) -> u64 {
    runner
        .now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn fetch_tags(runner: &impl CommandRunner) -> Result<()> {
    retry_command(
        runner,
        "git fetch --tags",
        &Command::new("git", ["fetch", "--tags", "--prune", "--prune-tags", "origin"]),
        GIT_FETCH_TIMEOUT,
        NETWORK_ATTEMPTS,
        DEFAULT_BACKOFF,
    )
    .map_err(|error| anyhow!("{error}"))
    .context("git fetch --tags failed; refusing to resolve a release from stale tags")?;
    Ok(())
}

/// Resolves the git work-tree root so manifest and changelog paths are stable
/// regardless of the process working directory.
fn resolve_repo_root(runner: &impl CommandRunner) -> Result<PathBuf> {
    let output = run_checked(runner, Command::new("git", ["rev-parse", "--show-toplevel"]))
        .context("could not resolve repository root via git rev-parse --show-toplevel")?;
    let root = PathBuf::from(output.stdout.trim());
    if root.as_os_str().is_empty() {
        bail!("git rev-parse --show-toplevel returned an empty path");
    }
    root.canonicalize()
        .with_context(|| format!("could not resolve repository root {}", root.display()))
}

fn read_manifest(config: &ReleaseConfig, repo_root: &Path) -> Result<Option<String>> {
    config
        .version
        .manifest
        .as_ref()
        .map(|path| {
            let path = repo_root.join(path);
            fs::read_to_string(&path).with_context(|| format!("could not read version manifest {}", path.display()))
        })
        .transpose()
}

fn head_sha(runner: &impl CommandRunner) -> Result<String> {
    let output = run_checked(runner, Command::new("git", ["rev-parse", "HEAD"]))?;
    let sha = output.stdout.trim();
    if sha.is_empty() {
        bail!("git rev-parse HEAD returned an empty commit SHA");
    }
    Ok(sha.to_owned())
}

fn is_commit_not_found(stderr: &str) -> bool {
    git_utils::gh_cli::classify_failure(stderr) == git_utils::gh_cli::GhFailure::NotFound
        || stderr.to_lowercase().contains("no commit found")
}

pub(crate) fn resolve_tag_sha(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    release: Option<&GitHubRelease>,
) -> Result<Option<String>> {
    let Some(release) = release else {
        return Ok(None);
    };
    let local = Command::new("git", ["rev-list", "-n", "1", release.tag_name.as_str()]);
    if let Ok(output) = runner.run(&local)
        && output.success
        && !output.stdout.trim().is_empty()
    {
        return Ok(Some(output.stdout.trim().to_owned()));
    }

    let remote = Command::new(
        "gh",
        [
            "api".to_owned(),
            format!("repos/{}/commits/{}", config.repo, release.tag_name),
            "--jq".to_owned(),
            ".sha".to_owned(),
        ],
    );
    let mut last_error = String::new();
    for attempt in 1..=NETWORK_ATTEMPTS {
        match runner.run_with_timeout(&remote, API_TIMEOUT) {
            Ok(output) if output.success => {
                let sha = output.stdout.trim();
                return Ok((!sha.is_empty()).then(|| sha.to_owned()));
            }
            Ok(output) => {
                if is_commit_not_found(&output.stderr) {
                    return Ok(None);
                }
                last_error = command_failure(&remote, &output);
            }
            Err(error) => last_error = error.to_string(),
        }
        if attempt < NETWORK_ATTEMPTS {
            let delay = DEFAULT_BACKOFF.saturating_mul(attempt as u32);
            eprintln!(
                "gh api commit lookup attempt {attempt}/{NETWORK_ATTEMPTS} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    bail!(
        "could not resolve SHA for {} after {NETWORK_ATTEMPTS} attempts: {last_error}",
        release.tag_name
    )
}

fn ensure_unshallowed(runner: &impl CommandRunner, context_message: &str) -> Result<()> {
    let shallow_cmd = Command::new("git", ["rev-parse", "--is-shallow-repository"]);
    let unshallow_cmd = Command::new("git", ["fetch", "--unshallow", "origin"]);
    let mut last_error = String::new();
    for attempt in 1..=NETWORK_ATTEMPTS {
        let shallow = run_checked(runner, shallow_cmd.clone())?;
        if shallow.stdout.trim() != "true" {
            return Ok(());
        }
        match runner.run_with_timeout(&unshallow_cmd, GIT_UNSHALLOW_TIMEOUT) {
            Ok(output) if output.success => return Ok(()),
            Ok(output) => last_error = command_failure(&unshallow_cmd, &output),
            Err(error) => last_error = error.to_string(),
        }
        if attempt < NETWORK_ATTEMPTS {
            let delay = DEFAULT_BACKOFF.saturating_mul(attempt as u32);
            eprintln!(
                "git fetch --unshallow attempt {attempt}/{NETWORK_ATTEMPTS} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    bail!("{context_message} after {NETWORK_ATTEMPTS} attempts: {last_error}")
}

/// Fetches the rest of the history when the checkout is shallow, so that
/// comparisons between commits see every commit between them.
pub(crate) fn ensure_full_history(runner: &impl CommandRunner, purpose: &str) -> Result<()> {
    ensure_unshallowed(runner, &format!("could not unshallow checkout before {purpose}"))
}

fn changed_paths(runner: &impl CommandRunner, from: &str, head: &str) -> Result<Vec<String>> {
    ensure_unshallowed(runner, "could not unshallow checkout before release change detection")?;
    let output = run_checked(
        runner,
        Command::new("git", ["diff", "--name-only", &format!("{from}..{head}")]),
    )?;
    Ok(output
        .stdout
        .lines()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect())
}

struct DraftRequest<'a> {
    config: &'a ReleaseConfig,
    repo_root: &'a Path,
    notes_start_tag: Option<&'a str>,
    head_sha: &'a str,
    tag: &'a str,
    version: &'a str,
    buildkite_job_id: Option<&'a str>,
    /// This run's claim on the draft, stored in its notes from the start.
    claim: &'a DraftClaim,
}

fn create_draft(runner: &impl CommandRunner, request: DraftRequest<'_>) -> Result<()> {
    fetch_tags(runner)?;
    let collision = runner
        .run(&Command::new(
            "git",
            ["rev-parse", "--verify", &format!("refs/tags/{}", request.tag)],
        ))
        .context("could not check for a release-tag collision")?;
    if collision.success {
        bail!(
            "computed tag {} already exists after re-fetching tags; refusing to overwrite it",
            request.tag
        );
    }

    let mut local_tag_created = false;
    let mut tag_pushed = false;
    let result = (|| {
        run_checked(runner, Command::new("git", ["tag", request.tag, request.head_sha]))?;
        local_tag_created = true;
        retry_command(
            runner,
            "git push tag",
            &Command::new("git", ["push", "origin", &format!("refs/tags/{}", request.tag)]),
            GIT_PUSH_TIMEOUT,
            NETWORK_ATTEMPTS,
            DEFAULT_BACKOFF,
        )
        .map_err(|error| anyhow!("{error}"))?;
        tag_pushed = true;

        create_release(
            runner,
            request.config,
            request.repo_root,
            request.notes_start_tag,
            request.tag,
            request.version,
            request.claim,
        )?;
        tag_pushed = false;
        record_tag(runner, request.buildkite_job_id, request.tag)?;
        Ok(())
    })();
    if result.is_err() {
        cleanup_tag(runner, request.tag, local_tag_created, tag_pushed);
    }
    result
}

fn create_release(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    repo_root: &Path,
    notes_start_tag: Option<&str>,
    tag: &str,
    version: &str,
    claim: &DraftClaim,
) -> Result<()> {
    let mut args = vec![
        "release".to_owned(),
        "create".to_owned(),
        tag.to_owned(),
        "--repo".to_owned(),
        config.repo.clone(),
        "--draft".to_owned(),
        "--title".to_owned(),
        format!("{} {version}", config.title_prefix),
    ];
    let mut notes_file = None;
    match config.notes.source {
        NotesSource::Changelog => {
            let notes = claim.write_into(&changelog_notes(runner, config, repo_root, notes_start_tag, tag)?);
            let mut file = NamedTempFile::new().context("could not create release-notes file")?;
            file.write_all(notes.as_bytes())
                .context("could not write release notes")?;
            args.extend(["--notes-file".to_owned(), file.path().display().to_string()]);
            notes_file = Some(file);
        }
        NotesSource::GithubGenerated => {
            args.extend(github_generated_notes_args(
                &config.title_prefix,
                notes_start_tag,
                claim,
            ));
        }
    }
    let create_cmd = Command::new("gh", args);
    let result = retry_create_release(runner, &config.repo, tag, &create_cmd);
    drop(notes_file);
    result.context("could not create draft GitHub release")?;
    Ok(())
}

fn retry_create_release(runner: &impl CommandRunner, repo: &str, tag: &str, create_cmd: &Command) -> Result<()> {
    let view_cmd = Command::new(
        "gh",
        [
            "release".to_owned(),
            "view".to_owned(),
            tag.to_owned(),
            "--repo".to_owned(),
            repo.to_owned(),
            "--json".to_owned(),
            "isDraft".to_owned(),
        ],
    );
    let mut last_error = String::new();
    for attempt in 1..=NETWORK_ATTEMPTS {
        if attempt > 1
            && let Ok(view) = runner.run_with_timeout(&view_cmd, API_TIMEOUT)
            && view.success
            && let Ok(status) = serde_json::from_str::<ReleaseDraftStatus>(&view.stdout)
        {
            if status.is_draft {
                return Ok(());
            }
            bail!("release {tag} already exists and is not a draft");
        }
        match runner.run_with_timeout(create_cmd, API_TIMEOUT) {
            Ok(output) if output.success => return Ok(()),
            Ok(output) => last_error = command_failure(create_cmd, &output),
            Err(error) => last_error = error.to_string(),
        }
        if attempt < NETWORK_ATTEMPTS {
            let delay = DEFAULT_BACKOFF.saturating_mul(attempt as u32);
            eprintln!(
                "gh release create attempt {attempt}/{NETWORK_ATTEMPTS} failed: {last_error}; retrying in {} seconds",
                delay.as_secs()
            );
            runner.sleep(delay);
        }
    }
    bail!("gh release create failed after {NETWORK_ATTEMPTS} attempts: {last_error}")
}

/// CLI args that bound GitHub-generated notes to this tool's own previous tag.
///
/// `--generate-notes` without `--notes-start-tag` lets GitHub pick the newest
/// release in the repository. A first release for the prefix cannot use that
/// API without inventing a cross-tool range, so it gets a short initial note.
///
/// The run's claim travels in `--notes` either way. Beside `--generate-notes`
/// GitHub places those notes ahead of the ones it generates.
fn github_generated_notes_args(title_prefix: &str, start_tag: Option<&str>, claim: &DraftClaim) -> Vec<String> {
    match start_tag {
        Some(tag) => vec![
            "--generate-notes".to_owned(),
            "--notes-start-tag".to_owned(),
            tag.to_owned(),
            "--notes".to_owned(),
            claim.write_into(""),
        ],
        None => vec![
            "--notes".to_owned(),
            claim.write_into(&initial_release_notes(title_prefix)),
        ],
    }
}

fn initial_release_notes(title_prefix: &str) -> String {
    format!("Initial {title_prefix} release.\n")
}

fn changelog_notes(
    runner: &impl CommandRunner,
    config: &ReleaseConfig,
    repo_root: &Path,
    notes_start_tag: Option<&str>,
    tag: &str,
) -> Result<String> {
    let Some(from_tag) = notes_start_tag else {
        return Ok(initial_release_notes(&config.title_prefix));
    };
    ensure_unshallowed(runner, "could not unshallow checkout before generating release notes")?;
    let project = config.notes.project.as_ref().expect("validated changelog project");
    let project = repo_root.join(project);
    let paths = derive_paths_from_project(&project, repo_root)
        .with_context(|| format!("could not derive changelog paths from {}", project.display()))?;
    let range = extract_changelog(&ExtractionConfig {
        repo_path: repo_root.to_owned(),
        from_tag: from_tag.to_owned(),
        to_tag: tag.to_owned(),
        path_globs: paths,
        repo_slug: config.repo.clone(),
        enrich: true,
    })
    .context("could not generate changelog release notes")?;
    Ok(GithubMarkdownRenderer.render(&range))
}

fn record_tag(runner: &impl CommandRunner, buildkite_job_id: Option<&str>, tag: &str) -> Result<()> {
    if nonempty(buildkite_job_id).is_none() {
        return Ok(());
    }
    retry_command(
        runner,
        "buildkite-agent meta-data set",
        &Command::new("buildkite-agent", ["meta-data", "set", BUILDKITE_TAG_KEY, tag]),
        BUILDKITE_TIMEOUT,
        NETWORK_ATTEMPTS,
        BUILDKITE_BACKOFF,
    )
    .map_err(|error| anyhow!("{error}"))
    .context("could not record release tag in Buildkite metadata")?;
    Ok(())
}

pub(crate) fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

fn cleanup_tag(runner: &impl CommandRunner, tag: &str, local_tag_created: bool, tag_pushed: bool) {
    if tag_pushed {
        let _ = runner.run_with_timeout(
            &Command::new("git", ["push", "origin", &format!(":refs/tags/{tag}")]),
            API_TIMEOUT,
        );
    }
    if local_tag_created {
        let _ = runner.run(&Command::new("git", ["tag", "-d", tag]));
    }
}

fn expand_upload_assets(config: &ReleaseConfig, tag: &str, assets: &[Asset]) -> Result<Vec<Asset>> {
    assets
        .iter()
        .map(|asset| {
            Ok(Asset {
                name: expand_asset_name(&asset.name, tag, &config.tag_prefix)?,
                source: asset.source.clone(),
            })
        })
        .collect()
}

fn expand_asset_list(names: &[String], tag: &str, tag_prefix: &str) -> Result<Vec<String>> {
    names
        .iter()
        .map(|name| expand_asset_name(name, tag, tag_prefix))
        .collect()
}

/// Substitutes `{version}` with the version encoded in `tag` (the tag with
/// `tag_prefix` stripped). Names without the placeholder are unchanged.
fn expand_asset_name(name: &str, tag: &str, tag_prefix: &str) -> Result<String> {
    let expanded = if name.contains(VERSION_PLACEHOLDER) {
        let version = version_from_tag(tag, tag_prefix)?;
        name.replace(VERSION_PLACEHOLDER, version)
    } else {
        name.to_owned()
    };
    validate_asset_name(&expanded)?;
    Ok(expanded)
}

fn version_from_tag<'a>(tag: &'a str, tag_prefix: &str) -> Result<&'a str> {
    let version = tag
        .strip_prefix(tag_prefix)
        .ok_or_else(|| anyhow!("release tag {tag} does not start with configured tag_prefix {tag_prefix}"))?;
    if version.is_empty() {
        bail!("release tag {tag} has an empty version after stripping prefix {tag_prefix}");
    }
    Ok(version)
}

fn validate_upload_assets(config: &ReleaseConfig, tag: &str, assets: &[Asset]) -> Result<()> {
    let known_assets = expand_asset_list(&config.required_assets, tag, &config.tag_prefix)?
        .into_iter()
        .chain(expand_asset_list(&config.optional_assets, tag, &config.tag_prefix)?)
        .collect::<HashSet<_>>();
    let mut seen = HashSet::new();
    for asset in assets {
        if !known_assets.contains(asset.name.as_str()) {
            bail!("asset {} is not declared in the release config", asset.name);
        }
        if !seen.insert(asset.name.as_str()) {
            bail!("asset {} was specified more than once", asset.name);
        }
        let metadata = fs::metadata(&asset.source)
            .with_context(|| format!("could not read asset source {}", asset.source.display()))?;
        if !metadata.is_file() {
            bail!("asset source {} is not a regular file", asset.source.display());
        }
    }
    Ok(())
}

fn stage_assets(assets: &[Asset]) -> Result<TempDir> {
    let stage = tempdir().context("could not create release asset staging directory")?;
    for asset in assets {
        let staged = stage.path().join(&asset.name);
        fs::copy(&asset.source, &staged).with_context(|| {
            format!(
                "could not stage asset {} as {}",
                asset.source.display(),
                staged.display()
            )
        })?;
        let checksum = sha256_file(&staged)?;
        fs::write(
            stage.path().join(format!("{}.sha256", asset.name)),
            format!("{checksum}  {}\n", asset.name),
        )
        .with_context(|| format!("could not write checksum sidecar for {}", asset.name))?;
    }
    Ok(stage)
}

fn resolve_github_token(runner: &impl CommandRunner) -> Option<String> {
    for var in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(token) = std::env::var(var) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    let output = runner
        .run_with_timeout(&Command::new("gh", ["auth", "token"]), Duration::from_secs(15))
        .ok()?;
    if output.success {
        let trimmed = output.stdout.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn verify_remote_asset(
    runner: &impl CommandRunner,
    tag: &str,
    stage: &Path,
    asset: &str,
    remote_asset: &ReleaseViewAsset,
    sidecar_url: &str,
    auth_token: Option<&str>,
) -> Result<()> {
    let asset_path = stage.join(asset);
    let sidecar_path = stage.join(format!("{asset}.sha256"));
    // Two minutes of setup plus transfer time at one megabit per second.
    let config = DownloadConfig {
        overall_timeout: Duration::from_secs(120 + remote_asset.size.div_ceil(125_000)),
        ..DownloadConfig::default()
    };

    eprintln!(
        "[release publish] verify {asset}: expected size={} bytes",
        remote_asset.size
    );
    publish_phase(&format!("download {asset}"), || {
        runner
            .download_file(&DownloadRequest {
                url: remote_asset.download_url().to_owned(),
                destination: asset_path.clone(),
                auth_token: auth_token.map(str::to_owned),
                accept: Some("application/octet-stream".to_owned()),
                config,
            })
            .map_err(|error| anyhow!("{error}"))
    })
    .with_context(|| format!("failed to download {asset} from {tag}; leaving the release draft"))?;

    publish_phase(&format!("download {asset}.sha256"), || {
        runner
            .download_file(&DownloadRequest {
                url: sidecar_url.to_owned(),
                destination: sidecar_path.clone(),
                auth_token: auth_token.map(str::to_owned),
                accept: Some("application/octet-stream".to_owned()),
                config: DownloadConfig::default(),
            })
            .map_err(|error| anyhow!("{error}"))
    })
    .with_context(|| format!("failed to download {asset}.sha256 from {tag}; leaving the release draft"))?;
    if !asset_path.is_file() || !sidecar_path.is_file() {
        bail!("{asset} or its checksum sidecar did not download from {tag}; leaving the release draft");
    }
    publish_phase(&format!("verify checksum for {asset}"), || {
        let expected = checksum_from_sidecar(&sidecar_path, asset)?;
        let actual = sha256_file(&asset_path)?;
        if expected != actual {
            bail!(
                "checksum mismatch for {asset} on {tag}: sidecar says {expected}, downloaded asset hashes to {actual}; leaving the release draft"
            );
        }
        Ok(())
    })
}

fn checksum_from_sidecar(path: &Path, asset: &str) -> Result<String> {
    let contents =
        fs::read_to_string(path).with_context(|| format!("could not read checksum sidecar {}", path.display()))?;
    let mut lines = contents.lines();
    let line = lines
        .next()
        .ok_or_else(|| anyhow!("checksum sidecar {} is empty", path.display()))?;
    if lines.any(|line| !line.is_empty()) {
        bail!("checksum sidecar {} must contain one checksum", path.display());
    }
    let (checksum, recorded_name) = line
        .split_once("  ")
        .ok_or_else(|| anyhow!("checksum sidecar {} is not in sha256sum -c format", path.display()))?;
    if recorded_name != asset {
        bail!(
            "checksum sidecar {} names {recorded_name:?}, expected {asset:?}",
            path.display()
        );
    }
    if checksum.len() != 64 || !checksum.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("checksum sidecar {} has an invalid SHA-256 digest", path.display());
    }
    Ok(checksum.to_ascii_lowercase())
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("could not open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .with_context(|| format!("could not read {} for hashing", path.display()))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn validate_asset_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        bail!("asset name {name:?} must be a non-empty file name");
    }
    Ok(())
}

pub(crate) fn run_checked(runner: &impl CommandRunner, command: Command) -> Result<CommandOutput> {
    let output = runner
        .run(&command)
        .map_err(|error| anyhow!("could not run {}: {error}", display_command(&command)))?;
    if !output.success {
        bail!(command_failure(&command, &output));
    }
    Ok(output)
}

fn command_failure(command: &Command, output: &CommandOutput) -> String {
    let detail = output.stderr.trim();
    if detail.is_empty() {
        format!("{} exited unsuccessfully", display_command(command))
    } else {
        format!("{} failed: {detail}", display_command(command))
    }
}

fn display_command(command: &Command) -> String {
    std::iter::once(command.program.as_str())
        .chain(command.args.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;
    use crate::fake_github::{FakeGitHub, NOW};
    use crate::{CommandOutput, RunnerError};

    const CONFIG: &str = r#"
repo = "example/project"
tag_prefix = "demo-v"
title_prefix = "Demo"
change_paths = ["tool/"]
required_assets = ["demo-linux"]
optional_assets = ["demo-darwin"]

[version]
scheme = "patch-counter"
major_minor = "1.0"

[notes]
source = "github-generated"
"#;

    /// The claim a fixture run records: made at `NOW`, by no known build.
    const FIXTURE_CLAIM: &str = "<!-- release-tool: claimed-at=1800000000 scheduled-resumes=0 tag=demo-v1.0.0 -->";

    fn request<'a>(trigger_source: &'a str, buildkite_job_id: Option<&'a str>) -> PrepareRequest<'a> {
        PrepareRequest {
            trigger_source,
            buildkite_job_id,
            ..PrepareRequest::default()
        }
    }

    const CHANGELOG_CONFIG: &str = r#"
repo = "example/project"
tag_prefix = "demo-v"
title_prefix = "Demo"
change_paths = ["tool/"]
required_assets = ["demo-linux"]
optional_assets = ["demo-darwin"]

[version]
scheme = "patch-counter"
major_minor = "1.0"

[notes]
source = "changelog"
project = "tool/PROJECT.yaml"
"#;

    type FixtureResponse = std::result::Result<CommandOutput, RunnerError>;

    /// How `FixtureRunner` materializes `gh release download` into the stage dir.
    #[derive(Clone, Copy)]
    enum DownloadMaterialize {
        /// Leave downloads to the response queue (or fail if none is queued).
        None,
        /// Write the asset and a matching sidecar digest.
        Matching,
    }

    struct FixtureRunner {
        responses: RefCell<VecDeque<FixtureResponse>>,
        calls: RefCell<Vec<Command>>,
        sleeps: RefCell<Vec<Duration>>,
        notes_file: RefCell<Option<String>>,
        downloads: RefCell<Vec<DownloadRequest>>,
        download: DownloadMaterialize,
    }

    impl FixtureRunner {
        fn new(responses: impl IntoIterator<Item = FixtureResponse>) -> Self {
            Self {
                responses: RefCell::new(responses.into_iter().collect()),
                calls: RefCell::new(Vec::new()),
                sleeps: RefCell::new(Vec::new()),
                notes_file: RefCell::new(None),
                downloads: RefCell::new(Vec::new()),
                download: DownloadMaterialize::None,
            }
        }

        fn with_matching_download(mut self) -> Self {
            self.download = DownloadMaterialize::Matching;
            self
        }
    }

    impl CommandRunner for FixtureRunner {
        fn run(&self, command: &Command) -> std::result::Result<CommandOutput, RunnerError> {
            self.calls.borrow_mut().push(command.clone());
            if let Some(path) = command
                .args
                .windows(2)
                .find(|args| args[0] == "--notes-file")
                .map(|args| &args[1])
            {
                *self.notes_file.borrow_mut() = Some(fs::read_to_string(path).expect("read notes file"));
            }
            if command.program == "gh" && command.args == ["auth", "token"] {
                return success("fixture-token");
            }
            self.responses
                .borrow_mut()
                .pop_front()
                .expect("fixture response for command")
        }

        fn download_file(&self, request: &DownloadRequest) -> std::result::Result<(), RunnerError> {
            self.downloads.borrow_mut().push(request.clone());
            match self.download {
                DownloadMaterialize::None => {
                    panic!(
                        "unexpected download of {}; tests must call with_matching_download()",
                        request.url
                    );
                }
                DownloadMaterialize::Matching => {
                    materialize_download(&request.destination);
                    Ok(())
                }
            }
        }

        fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration);
        }

        fn now(&self) -> std::time::SystemTime {
            UNIX_EPOCH + Duration::from_secs(NOW)
        }
    }

    fn materialize_download(destination: &Path) {
        use sha2::{Digest, Sha256};

        let name = destination
            .file_name()
            .and_then(|name| name.to_str())
            .expect("destination file name");
        let bytes = b"downloaded release asset";
        if let Some(asset) = name.strip_suffix(".sha256") {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            let checksum = format!("{:x}", hasher.finalize());
            fs::write(destination, format!("{checksum}  {asset}\n")).expect("write downloaded sidecar");
        } else {
            fs::write(destination, bytes).expect("write downloaded asset");
        }
    }

    fn success(stdout: &str) -> FixtureResponse {
        Ok(CommandOutput {
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        })
    }

    fn failure(stderr: &str) -> FixtureResponse {
        Ok(CommandOutput {
            success: false,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        })
    }

    fn repo_root_response(root: &Path) -> FixtureResponse {
        success(&format!("{}\n", root.display()))
    }

    #[test]
    fn parses_asset_assignment() {
        assert_eq!(
            Asset::parse("demo-linux=/tmp/demo").expect("valid asset"),
            Asset {
                name: "demo-linux".to_owned(),
                source: PathBuf::from("/tmp/demo"),
            }
        );
        assert!(Asset::parse("demo-linux").is_err());
        assert!(Asset::parse("../demo=/tmp/demo").is_err());
    }

    #[test]
    fn resolves_relative_config_from_a_bazel_workspace() {
        assert_eq!(
            resolve_config_path(Path::new("release.toml"), Some(Path::new("/repo"))),
            PathBuf::from("/repo/release.toml")
        );
        assert_eq!(
            resolve_config_path(Path::new("release.toml"), None),
            PathBuf::from("release.toml")
        );
        assert_eq!(
            resolve_config_path(Path::new("/tmp/release.toml"), Some(Path::new("/repo"))),
            PathBuf::from("/tmp/release.toml")
        );
    }

    #[test]
    #[should_panic(expected = "unexpected download")]
    fn fixture_runner_panics_on_unexpected_download() {
        let runner = FixtureRunner::new([]);
        let _ = runner.download_file(&crate::DownloadRequest {
            url: "https://example.invalid/asset".to_owned(),
            destination: PathBuf::from("/tmp/unexpected-download"),
            auth_token: None,
            accept: None,
            config: crate::DownloadConfig::default(),
        });
    }

    #[test]
    fn prepare_aborts_when_tag_sha_lookup_exhausts_before_tag_creation() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success(r#"[{"tag_name":"demo-v1.0.0","draft":false}]"#),
            success("sha\trefs/tags/demo-v1.0.0\n"),
            success("head\n"),
            failure("unknown revision"),
            Err(RunnerError::new("connection reset by peer")),
            Err(RunnerError::new("connection reset by peer")),
            Err(RunnerError::new("connection reset by peer")),
        ]);

        let error =
            prepare(&runner, &config, request("ui", Some("job-1"))).expect_err("exhausted SHA lookup must abort");
        assert!(error.to_string().contains("could not resolve SHA"), "{error:#}");
        assert!(
            runner
                .calls
                .borrow()
                .iter()
                .all(|call| call.args.first().is_none_or(|arg| arg != "tag")),
            "must not create a tag after lookup failure: {:?}",
            runner.calls.borrow()
        );
    }

    #[test]
    fn resolve_tag_sha_treats_github_422_no_commit_found_as_missing_without_retrying() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let release = GitHubRelease {
            id: 1,
            tag_name: "demo-v1.0.0".to_owned(),
            draft: true,
            body: None,
            ..GitHubRelease::default()
        };
        let runner = FixtureRunner::new([
            failure("fatal: ambiguous argument 'demo-v1.0.0': unknown revision"),
            failure("gh: No commit found for SHA: demo-v1.0.0 (HTTP 422)"),
        ]);

        let sha = resolve_tag_sha(&runner, &config, Some(&release)).expect("422 missing commit should return Ok(None)");
        assert_eq!(sha, None);
        assert_eq!(
            runner.calls.borrow().len(),
            2,
            "should only call local git rev-list and a single gh api attempt: {:?}",
            runner.calls.borrow()
        );
        assert!(
            runner.sleeps.borrow().is_empty(),
            "confirmed-missing 422 must not retry or sleep: {:?}",
            runner.sleeps.borrow()
        );
    }

    #[test]
    fn resolve_tag_sha_treats_http_404_as_missing_without_retrying() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let release = GitHubRelease {
            id: 1,
            tag_name: "demo-v1.0.0".to_owned(),
            draft: false,
            body: None,
            ..GitHubRelease::default()
        };
        let runner = FixtureRunner::new([
            failure("fatal: ambiguous argument 'demo-v1.0.0': unknown revision"),
            failure("gh: Not Found (HTTP 404)"),
        ]);

        let sha = resolve_tag_sha(&runner, &config, Some(&release)).expect("404 missing commit should return Ok(None)");
        assert_eq!(sha, None);
        assert_eq!(runner.calls.borrow().len(), 2);
        assert!(runner.sleeps.borrow().is_empty());
    }

    #[test]
    fn prepare_aborts_when_release_list_lookup_exhausts() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            Err(RunnerError::new("connection reset by peer")),
            Err(RunnerError::new("connection reset by peer")),
            Err(RunnerError::new("connection reset by peer")),
        ]);

        let error =
            prepare(&runner, &config, request("ui", Some("job-1"))).expect_err("exhausted release list must abort");
        assert!(error.to_string().contains("failed to list releases"), "{error:#}");
        assert!(
            runner
                .calls
                .borrow()
                .iter()
                .all(|call| call.args.first().is_none_or(|arg| arg != "tag")),
            "must not create a tag after list failure: {:?}",
            runner.calls.borrow()
        );
    }

    const BOSS_CONFIG: &str = r#"
repo = "example/project"
tag_prefix = "boss-v"
title_prefix = "Boss"
change_paths = ["tools/boss/"]
required_assets = ["Boss-{version}.zip"]
optional_assets = []

[version]
scheme = "patch-counter"
major_minor = "1.0"

[notes]
source = "github-generated"
"#;

    #[test]
    fn expands_version_placeholder_from_the_release_tag() {
        assert_eq!(
            expand_asset_name("Boss-{version}.zip", "boss-v1.0.10", "boss-v").expect("expand"),
            "Boss-1.0.10.zip"
        );
        assert_eq!(
            expand_asset_name("demo-linux", "demo-v1.0.0", "demo-v").expect("unchanged"),
            "demo-linux"
        );
        let error =
            expand_asset_name("Boss-{version}.zip", "checkleft-v1.0.0", "boss-v").expect_err("tag must match prefix");
        assert!(error.to_string().contains("does not start with"), "{error:#}");
    }

    #[test]
    fn prepare_creates_a_draft_and_records_the_tag_only_in_buildkite() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success(r#"[{"tag_name":"boss-v1.0.608","draft":false}]"#),
            success(""),
            success("head\n"),
            success(""),
            failure("not found"),
            success(""),
            success(""),
            success(""),
            success(""),
        ]);

        let outcome = prepare(&runner, &config, request("ui", Some("job-1"))).expect("prepare");

        assert_eq!(
            outcome,
            PrepareOutcome::Created {
                tag: "demo-v1.0.0".to_owned()
            }
        );
        let calls = runner.calls.into_inner();
        let create = release_create_args(&calls);
        assert!(
            create.contains(&"--notes".to_owned()),
            "first release must not let GitHub infer a previous tag: {create:?}"
        );
        let notes = &create[create.iter().position(|arg| arg == "--notes").expect("notes flag") + 1];
        assert_eq!(
            notes,
            &format!("Initial Demo release.\n\n{FIXTURE_CLAIM}\n"),
            "a new draft carries its run's claim from the moment it exists"
        );
        assert_eq!(strip_claim(notes).as_deref(), Some("Initial Demo release.\n"));
        assert!(
            !create
                .iter()
                .any(|arg| arg == "--generate-notes" || arg == "--notes-start-tag"),
            "first release must not generate a changelog range: {create:?}"
        );
        assert!(calls.iter().any(|call| {
            call.program == "buildkite-agent"
                && call.args == ["meta-data", "set", BUILDKITE_TAG_KEY, "demo-v1.0.0"].map(str::to_owned)
        }));
        assert!(
            calls.iter().any(|call| {
                call.program == "git" && call.args == ["rev-parse", "--show-toplevel"].map(str::to_owned)
            })
        );
    }

    #[test]
    fn github_generated_notes_use_an_explicit_prefix_start_tag() {
        let claim = DraftClaim {
            claimed_at: NOW,
            scheduled_resumes: 0,
            tag: Some("demo-v1.0.0".to_owned()),
            build_url: None,
        };

        assert_eq!(
            github_generated_notes_args("checkleft", Some("checkleft-v0.1.0-alpha.122"), &claim),
            [
                "--generate-notes",
                "--notes-start-tag",
                "checkleft-v0.1.0-alpha.122",
                "--notes",
                &format!("{FIXTURE_CLAIM}\n"),
            ]
            .map(str::to_owned)
        );
        assert_eq!(
            github_generated_notes_args("release", None, &claim),
            ["--notes", &format!("Initial release release.\n\n{FIXTURE_CLAIM}\n")].map(str::to_owned)
        );
    }

    #[test]
    fn prepare_bounds_generated_notes_to_the_previous_prefix_tag() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success(
                r#"[{"tag_name":"boss-v1.0.608","draft":false},{"tag_name":"demo-v1.0.5","draft":false},{"tag_name":"demo-v1.0.4","draft":false}]"#,
            ),
            success("sha\trefs/tags/demo-v1.0.5\nsha\trefs/tags/demo-v1.0.4\n"),
            success("head\n"),
            success("oldsha\n"),
            success(""),
            failure("not found"),
            success(""),
            success(""),
            success(""),
            success(""),
        ]);

        let outcome = prepare(&runner, &config, request("ui", Some("job-1"))).expect("prepare");

        assert_eq!(
            outcome,
            PrepareOutcome::Created {
                tag: "demo-v1.0.6".to_owned()
            }
        );
        let calls = runner.calls.into_inner();
        let create = release_create_args(&calls);
        assert!(
            create
                .windows(2)
                .any(|window| window == ["--notes-start-tag", "demo-v1.0.5"]),
            "notes must start at the previous demo-v tag, not boss-v1.0.608: {create:?}"
        );
        assert!(
            create.contains(&"--generate-notes".to_owned()),
            "subsequent github-generated notes still use GitHub's generator: {create:?}"
        );
    }

    #[test]
    fn prepare_changelog_notes_emit_initial_text_when_the_prefix_has_no_prior_tag() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CHANGELOG_CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success(r#"[{"tag_name":"boss-v1.0.608","draft":false}]"#),
            success(""),
            success("head\n"),
            success(""),
            failure("not found"),
            success(""),
            success(""),
            success(""),
            success(""),
        ]);

        let outcome = prepare(&runner, &config, request("ui", Some("job-1"))).expect("prepare");

        assert_eq!(
            outcome,
            PrepareOutcome::Created {
                tag: "demo-v1.0.0".to_owned()
            }
        );
        let calls = runner.calls.into_inner();
        let create = release_create_args(&calls);
        assert!(
            create.contains(&"--notes-file".to_owned()),
            "changelog notes are passed as a file: {create:?}"
        );
        let notes = runner.notes_file.into_inner().expect("captured notes");
        assert_eq!(
            strip_claim(&notes).as_deref(),
            Some("Initial Demo release.\n"),
            "a prefix with no prior published tag must not invent a changelog range"
        );
        assert!(notes.ends_with(&format!("{FIXTURE_CLAIM}\n")), "{notes}");
    }

    #[test]
    fn prepare_changelog_notes_start_at_this_prefix_previous_tag() {
        let root = changelog_git_repo(["demo-v1.0.5", "demo-v1.0.6"]);
        let config = ReleaseConfig::parse(CHANGELOG_CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success(
                r#"[{"tag_name":"boss-v1.0.608","draft":false},{"tag_name":"demo-v1.0.5","draft":false},{"tag_name":"demo-v1.0.4","draft":false}]"#,
            ),
            success("sha\trefs/tags/demo-v1.0.5\nsha\trefs/tags/demo-v1.0.4\n"),
            success("head\n"),
            success("oldsha\n"),
            success(""),
            failure("not found"),
            success(""),
            success(""),
            success("false\n"),
            success(""),
            success(""),
        ]);

        let outcome = prepare(&runner, &config, request("ui", Some("job-1"))).expect("prepare");

        assert_eq!(
            outcome,
            PrepareOutcome::Created {
                tag: "demo-v1.0.6".to_owned()
            }
        );
        let calls = runner.calls.into_inner();
        let create = release_create_args(&calls);
        assert!(
            create.contains(&"--notes-file".to_owned()),
            "changelog notes are passed as a file: {create:?}"
        );
        let notes = runner.notes_file.into_inner().expect("captured changelog notes");
        assert!(
            notes.contains("https://github.com/example/project/compare/demo-v1.0.5...demo-v1.0.6"),
            "changelog range must start at this prefix's previous tag, not boss-v1.0.608: {notes}"
        );
        assert!(
            !notes.contains("boss-v1.0.608"),
            "newest repo release from another prefix must not bound notes: {notes}"
        );
    }

    #[test]
    fn draft_creation_failure_deletes_the_pushed_and_local_tag() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success("[]"),
            success(""),
            success("head\n"),
            success(""),
            failure("not found"),
            success(""),
            success(""),
            failure("GitHub unavailable"),
            failure("not found"),
            failure("GitHub unavailable"),
            failure("not found"),
            failure("GitHub unavailable"),
            success(""),
            success(""),
        ]);

        let err = prepare(&runner, &config, request("ui", None)).expect_err("release create fails");
        assert!(
            err.to_string().contains("could not create draft GitHub release"),
            "{err:#}"
        );

        let calls = runner.calls.into_inner();
        assert!(
            calls
                .iter()
                .any(|call| call.args == ["push", "origin", ":refs/tags/demo-v1.0.0"].map(str::to_owned))
        );
        assert!(
            calls
                .iter()
                .any(|call| call.args == ["tag", "-d", "demo-v1.0.0"].map(str::to_owned))
        );
    }

    #[test]
    fn draft_creation_retry_succeeds_idempotently_if_draft_already_exists() {
        let root = tempdir().expect("repo root");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success("[]"),
            success(""),
            success("head\n"),
            success(""),
            failure("not found"),
            success(""),
            success(""),
            Err(RunnerError::new("gh timed out after 30s")),
            success(r#"{"isDraft":true}"#),
            success(""),
        ]);

        let outcome = prepare(&runner, &config, request("ui", Some("job-1")))
            .expect("retry should see existing draft and succeed");
        assert_eq!(
            outcome,
            PrepareOutcome::Created {
                tag: "demo-v1.0.0".to_owned()
            }
        );
    }

    #[test]
    fn manual_prepare_resumes_a_draft_for_head_and_claims_it() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let root = tempdir().expect("repo root");
        let runner = FixtureRunner::new([
            success(""),
            repo_root_response(root.path()),
            success(r#"[{"id":7,"tag_name":"demo-v1.0.0","draft":true,"body":"notes\n","target_commitish":"main"}]"#),
            success("head refs/tags/demo-v1.0.0\n"),
            success("head\n"),
            success("head\n"),
            // The draft is read again before its claim is recorded, and again
            // when its notes are edited, and a third time to check its tag.
            success(r#"{"id":7,"tag_name":"demo-v1.0.0","draft":true,"body":"notes\n","target_commitish":"main"}"#),
            success(r#"{"id":7,"tag_name":"demo-v1.0.0","draft":true,"body":"notes\n","target_commitish":"main"}"#),
            success(""),
            success(r#"{"id":7,"tag_name":"demo-v1.0.0","draft":true,"body":"notes\n","target_commitish":"main"}"#),
            success(""),
        ]);

        let outcome = prepare(&runner, &config, request("ui", Some("job-1"))).expect("manual resume");

        assert_eq!(
            outcome,
            PrepareOutcome::Resumed {
                tag: "demo-v1.0.0".to_owned()
            }
        );
        let calls = runner.calls.into_inner();
        assert!(
            calls.iter().any(|call| call
                .args
                .starts_with(&["api", "-X", "PATCH", "repos/example/project/releases/7"].map(str::to_owned))),
            "the resuming run records its claim on the draft: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|call| { call.args == ["meta-data", "set", BUILDKITE_TAG_KEY, "demo-v1.0.0"].map(str::to_owned) })
        );
        assert!(
            !calls
                .iter()
                .any(|call| call.args.first().is_some_and(|arg| arg == "annotate")),
            "a resume a person asked for needs no warning on the build page: {calls:?}"
        );
    }

    #[test]
    fn read_tag_returns_none_when_prepare_recorded_nothing() {
        let runner = FixtureRunner::new([success("")]);

        let tag = read_tag(&runner, Some("job-1")).expect("empty meta-data is success");

        assert_eq!(tag, None);
    }

    #[test]
    fn read_tag_returns_the_recorded_tag() {
        let runner = FixtureRunner::new([success("demo-v1.0.0\n")]);

        let tag = read_tag(&runner, Some("job-1")).expect("recorded tag");

        assert_eq!(tag.as_deref(), Some("demo-v1.0.0"));
    }

    #[test]
    fn read_tag_requires_a_buildkite_job() {
        let runner = FixtureRunner::new([]);

        let error = read_tag(&runner, None).expect_err("missing job is a hard error");

        assert!(error.to_string().contains("outside a Buildkite job"), "{error:#}");
        assert!(runner.calls.borrow().is_empty());
    }

    /// The id the fake GitHub gives the release the upload and publish tests use.
    const RELEASE_ID: u64 = 7;

    /// A draft of `tag`, as `prepare` leaves it: the notes carry a claim.
    fn github_with_draft(tag: &str, title: &str) -> FakeGitHub {
        let github = FakeGitHub::new("example/project");
        let version = tag.rsplit_once('v').map_or(tag, |(_, version)| version);
        github.add_release(FakeGitHub::release(
            RELEASE_ID,
            tag,
            &format!("{title} {version}"),
            true,
            &format!("notes\n\n{FIXTURE_CLAIM}\n"),
        ));
        github
    }

    fn demo_asset(dir: &Path) -> Asset {
        let source = dir.join("binary");
        fs::write(&source, b"release bytes").expect("write source");
        Asset {
            name: "demo-linux".to_owned(),
            source,
        }
    }

    #[test]
    fn upload_stages_a_sha256sum_sidecar() {
        let source_dir = tempdir().expect("source dir");
        let asset = demo_asset(source_dir.path());
        let stage = stage_assets(std::slice::from_ref(&asset)).expect("stage assets");
        let sidecar = fs::read_to_string(stage.path().join("demo-linux.sha256")).expect("read sidecar");
        assert_eq!(
            sidecar,
            "ff7a5e6429d2c8511521e4abf41cd54a3e525ef4a1f24f8d1c67ede9d17874dd  demo-linux\n"
        );
    }

    #[test]
    fn upload_addresses_the_draft_by_id_and_replaces_assets_of_the_same_name() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.add_asset(RELEASE_ID, "demo-linux", b"left by an earlier attempt");

        upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())]).expect("upload");

        let release = github.release_by_id(RELEASE_ID).expect("release");
        let bytes = |name: &str| {
            release
                .assets
                .iter()
                .find(|asset| asset.name == name)
                .map(|asset| asset.bytes.clone())
        };
        assert_eq!(bytes("demo-linux").as_deref(), Some(b"release bytes".as_slice()));
        assert!(
            String::from_utf8(bytes("demo-linux.sha256").expect("sidecar"))
                .expect("utf8")
                .ends_with("  demo-linux\n")
        );
        assert_eq!(
            release.assets.len(),
            2,
            "the earlier upload was replaced, not kept beside it"
        );
        assert!(
            !github.ran("gh release"),
            "no step looks the draft up by its tag: {:?}",
            github.calls()
        );
        assert!(github.ran(&format!(
            "gh api -X POST https://uploads.github.com/repos/example/project/releases/{RELEASE_ID}/assets?name=demo-linux "
        )));
        let edits = github.edits_of(RELEASE_ID);
        assert_eq!(edits.len(), 1, "the claim is dated before the upload starts");
        assert_eq!(edits[0]["tag_name"], "demo-v1.0.0");
    }

    #[test]
    fn upload_reaches_a_draft_github_reports_as_untagged() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = FakeGitHub::new("example/project");
        // An untagged draft with a legacy claim is identified by its title.
        github.add_release(FakeGitHub::release(
            RELEASE_ID,
            "untagged-0123456789ab",
            "Demo 1.0.0",
            true,
            &format!("notes\n\n{FIXTURE_CLAIM}\n"),
        ));

        upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())]).expect("upload");

        let release = github.release_by_id(RELEASE_ID).expect("release");
        assert_eq!(release.assets.len(), 2);
        assert_eq!(
            release.tag_name, "demo-v1.0.0",
            "the claim write that comes with the upload attaches the draft to its tag again"
        );
    }

    #[test]
    fn upload_does_not_replace_the_assets_of_a_published_release() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = FakeGitHub::new("example/project");
        github.add_release(FakeGitHub::release(
            RELEASE_ID,
            "demo-v1.0.0",
            "Demo 1.0.0",
            false,
            "notes\n",
        ));
        github.add_verified_asset(RELEASE_ID, "demo-linux", b"verified bytes");

        let error = upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())])
            .expect_err("a published release keeps its verified assets");

        assert!(error.to_string().contains("already published"), "{error:#}");
        assert!(github.edits_of(RELEASE_ID).is_empty());
        assert_eq!(github.release_by_id(RELEASE_ID).expect("release").assets.len(), 2);
        assert!(!github.ran("gh api -X POST"));
    }

    #[test]
    fn upload_goes_ahead_when_the_claim_cannot_be_dated() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.fail("gh api -X PATCH", 1);

        upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())])
            .expect("bookkeeping does not fail an upload");

        assert_eq!(github.release_by_id(RELEASE_ID).expect("release").assets.len(), 2);
    }

    #[test]
    fn upload_stops_when_the_claim_write_detaches_the_draft_from_its_tag() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.detach_every_edit();

        let error = upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())])
            .expect_err("a draft that lost its tag is not bookkeeping");

        assert!(format!("{error:#}").contains("changed its tag"), "{error:#}");
        assert!(!github.ran("gh api -X POST"), "nothing is uploaded after the failure");
    }

    #[test]
    fn upload_retries_with_the_script_backoff_schedule() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.fail("gh api -X POST", 3);

        let error =
            upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())]).expect_err("all retries fail");

        assert!(error.to_string().contains("could not upload demo-linux"), "{error:#}");
        assert!(format!("{error:#}").contains("after 3 attempts"), "{error:#}");
        assert_eq!(github.count("gh api -X POST"), 3);
        assert_eq!(github.sleeps(), vec![Duration::from_secs(15), Duration::from_secs(30)]);
    }

    #[test]
    fn upload_retries_a_failed_release_view() {
        let source_dir = tempdir().expect("source dir");
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.fail(&format!("gh api repos/example/project/releases/{RELEASE_ID}"), 1);

        upload(&github, &config, "demo-v1.0.0", &[demo_asset(source_dir.path())]).expect("the second view succeeds");

        assert_eq!(github.sleeps(), vec![Duration::from_secs(5)]);
        assert_eq!(github.release_by_id(RELEASE_ID).expect("release").assets.len(), 2);
    }

    #[test]
    fn upload_expands_versioned_asset_names_from_config_and_cli() {
        let source_dir = tempdir().expect("source dir");
        let source = source_dir.path().join("binary");
        fs::write(&source, b"release bytes").expect("write source");
        let config = ReleaseConfig::parse(BOSS_CONFIG).expect("config");
        for cli_name in ["Boss-{version}.zip", "Boss-1.0.10.zip"] {
            let github = github_with_draft("boss-v1.0.10", "Boss");

            upload(
                &github,
                &config,
                "boss-v1.0.10",
                &[Asset {
                    name: cli_name.to_owned(),
                    source: source.clone(),
                }],
            )
            .expect("upload");

            let names = github
                .release_by_id(RELEASE_ID)
                .expect("release")
                .assets
                .into_iter()
                .map(|asset| asset.name)
                .collect::<Vec<_>>();
            assert_eq!(names, ["Boss-1.0.10.zip", "Boss-1.0.10.zip.sha256"], "{cli_name}");
        }
    }

    fn github_with_verified_draft() -> FakeGitHub {
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.add_verified_asset(RELEASE_ID, "demo-linux", b"release bytes");
        github
    }

    #[test]
    fn publish_verifies_the_downloaded_required_asset_before_publishing_by_id() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();

        publish(&github, &config, "demo-v1.0.0").expect("publish verified release");

        assert!(github.is_published(RELEASE_ID));
        assert_eq!(github.downloads().len(), 2);
        assert!(!github.ran("gh release"), "no step looks the draft up by its tag");
        let edits = github.edits_of(RELEASE_ID);
        assert_eq!(edits.len(), 2, "one claim write, then the edit that publishes");
        assert!(
            edits[0]["body"].is_string(),
            "the claim is dated before verification starts"
        );
        assert_eq!(edits[1]["draft"], false);
        assert_eq!(
            edits[1]["tag_name"], "demo-v1.0.0",
            "the edit that publishes names the tag"
        );
        assert_eq!(edits[1]["target_commitish"], "main");
    }

    #[test]
    fn publish_verifies_the_expanded_versioned_asset_name() {
        let config = ReleaseConfig::parse(BOSS_CONFIG).expect("config");
        let github = github_with_draft("boss-v1.0.10", "Boss");
        github.add_verified_asset(RELEASE_ID, "Boss-1.0.10.zip", b"zip bytes");

        publish(&github, &config, "boss-v1.0.10").expect("publish versioned zip");

        let downloads = github.downloads();
        assert_eq!(downloads.len(), 2);
        assert!(downloads[0].url.contains("/repos/example/project/releases/assets/"));
        assert!(downloads[0].destination.ends_with("Boss-1.0.10.zip"));
        assert!(downloads[1].destination.ends_with("Boss-1.0.10.zip.sha256"));
    }

    #[test]
    fn publish_accepts_its_own_completed_zip_and_sidecar_upload() {
        verify_boss_upload_then_publish(false);
    }

    #[test]
    fn publish_rejects_a_foreign_reupload_of_the_same_zip_and_sidecar_bytes() {
        verify_boss_upload_then_publish(true);
    }

    fn verify_boss_upload_then_publish(foreign_reupload: bool) {
        let config = ReleaseConfig::parse(BOSS_CONFIG).expect("config");
        let tag = "boss-v1.0.1343";
        let name = "Boss-1.0.1343.zip";
        let dir = tempdir().expect("tempdir");
        let source = dir.path().join(name);
        fs::write(&source, b"zip bytes").expect("zip");
        let assets = [Asset {
            name: name.into(),
            source,
        }];
        let github = github_with_draft(tag, "Boss");
        upload(&github, &config, tag, &assets).expect("zip then checksum upload");
        let before = view_release(&github, &config, tag).expect("uploaded release");
        let uploaded = github.release_by_id(RELEASE_ID).expect("release");
        assert_eq!(uploaded.assets.len(), 2);
        assert_eq!(uploaded.assets[0].name, name);
        assert!(uploaded.assets[0].created_at < uploaded.assets[0].updated_at);
        assert_eq!(uploaded.assets[1].name, format!("{name}.sha256"));
        assert!(uploaded.assets[0].updated_at < uploaded.assets[1].created_at);

        let github = github.during_first_download(move |github| {
            if foreign_reupload {
                // The same bytes and size still belong to a different upload.
                upload(github, &config, tag, &assets).expect("foreign upload");
            }
        });
        let config = ReleaseConfig::parse(BOSS_CONFIG).expect("config");
        let result = publish(&github, &config, tag);
        let after = view_release(&github, &config, tag).expect("release after verification");
        assert_ne!(
            before.assets[0].browser_download_url,
            after.assets[0].browser_download_url
        );
        if foreign_reupload {
            let error = result.expect_err("foreign reupload leaves the release draft");
            assert!(
                error.to_string().contains("changed while it was being verified"),
                "{error:#}"
            );
            assert_ne!(before.assets[0].id, after.assets[0].id);
            assert!(after.is_draft);
        } else {
            result.expect("own upload publishes despite timestamp and browser URL metadata");
            assert_eq!(before.assets[0].id, after.assets[0].id);
            assert!(!after.is_draft);
            assert_eq!(github.downloads().len(), 2);
        }
    }

    #[test]
    fn verification_download_deadline_scales_with_asset_size() {
        let runner = FixtureRunner::new([]).with_matching_download();
        let stage = tempdir().expect("stage");
        for (size, seconds) in [(0, 120), (125_001, 122), (64_600_000, 637)] {
            let asset = ReleaseViewAsset {
                id: 0,
                name: "demo-linux".to_owned(),
                url: String::new(),
                browser_download_url: String::new(),
                size,
                digest: None,
                state: "uploaded".to_owned(),
            };
            verify_remote_asset(
                &runner,
                "demo-v1.0.0",
                stage.path(),
                &asset.name,
                &asset,
                "https://example.test/checksum",
                None,
            )
            .expect("verified download");
            let downloads = runner.downloads.borrow();
            let asset_config = &downloads[downloads.len() - 2].config;
            assert_eq!(asset_config.overall_timeout, Duration::from_secs(seconds));
            assert_eq!(asset_config.connect_timeout, Duration::from_secs(30));
            assert_eq!(asset_config.stall_timeout, Duration::from_secs(30));
            assert_eq!(
                downloads.last().expect("sidecar").config.overall_timeout,
                Duration::from_secs(300)
            );
        }
    }

    #[test]
    fn publish_leaves_the_release_draft_when_a_required_asset_is_missing() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.add_asset(RELEASE_ID, "demo-linux", b"release bytes");

        let error = publish(&github, &config, "demo-v1.0.0").expect_err("missing sidecar blocks publish");

        assert!(error.to_string().contains("demo-linux.sha256"), "{error:#}");
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_leaves_the_release_draft_on_checksum_mismatch() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_draft("demo-v1.0.0", "Demo");
        github.add_asset(RELEASE_ID, "demo-linux", b"release bytes");
        github.add_asset(
            RELEASE_ID,
            "demo-linux.sha256",
            format!("{}  demo-linux\n", "0".repeat(64)).as_bytes(),
        );

        let error = publish(&github, &config, "demo-v1.0.0").expect_err("checksum mismatch blocks publish");

        assert!(error.to_string().contains("checksum mismatch"), "{error:#}");
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_leaves_the_release_draft_when_optional_asset_lacks_sidecar() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();
        github.add_asset(RELEASE_ID, "demo-darwin", b"mac bytes");

        let error =
            publish(&github, &config, "demo-v1.0.0").expect_err("optional asset without sidecar blocks publish");

        assert!(error.to_string().contains("without demo-darwin.sha256"), "{error:#}");
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_leaves_the_release_draft_when_every_verification_download_fails() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();
        github.fail_downloads(1);

        let error = publish(&github, &config, "demo-v1.0.0").expect_err("an unverified release must stay a draft");

        let rendered = format!("{error:#}");
        assert!(rendered.contains("PROTOCOL_ERROR"), "{rendered}");
        assert!(rendered.contains("leaving the release draft"), "{rendered}");
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_removes_the_claim_from_the_notes_in_the_edit_that_publishes() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        // Notes edited while the assets were being verified must survive: the
        // edit that publishes starts from the notes as read just before it.
        let edited = format!("## Changes\n\n* one\n* two\n\n{FIXTURE_CLAIM}\n");
        let github =
            github_with_verified_draft().during_first_download(move |github| github.set_body(RELEASE_ID, &edited));

        publish(&github, &config, "demo-v1.0.0").expect("publish");

        let release = github.release_by_id(RELEASE_ID).expect("release");
        assert_eq!(
            release.body, "## Changes\n\n* one\n* two\n",
            "the published notes are the latest notes without the claim"
        );
        assert!(!release.draft);
        assert_eq!(release.tag_name, "demo-v1.0.0");
    }

    #[test]
    fn publish_reports_an_unreadable_asset_list_instead_of_publishing() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();
        github.fail("gh api repos/example/project/releases -X GET", 100);

        let error = publish(&github, &config, "demo-v1.0.0").expect_err("a list that cannot be read blocks publish");

        assert!(
            format!("{error:#}").contains("could not list assets for demo-v1.0.0"),
            "{error:#}"
        );
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_reports_a_release_that_does_not_exist() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = FakeGitHub::new("example/project");

        let error = publish(&github, &config, "demo-v1.0.0").expect_err("nothing to publish");

        assert!(format!("{error:#}").contains("was not found"), "{error:#}");
    }

    #[test]
    fn publish_stops_when_an_asset_is_replaced_while_it_is_being_verified() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft()
            .during_first_download(|github| github.add_verified_asset(RELEASE_ID, "demo-linux", b"release bytes"));

        let error = publish(&github, &config, "demo-v1.0.0")
            .expect_err("bytes that were not the ones verified must not be published");

        assert!(
            error.to_string().contains("changed while it was being verified"),
            "{error:#}"
        );
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_leaves_the_release_draft_when_an_optional_asset_appears_during_verification() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft()
            .during_first_download(|github| github.add_verified_asset(RELEASE_ID, "demo-darwin", b"mac bytes"));

        let error = publish(&github, &config, "demo-v1.0.0")
            .expect_err("an optional asset that was not verified must not be published");

        assert!(
            error
                .to_string()
                .contains("demo-darwin on demo-v1.0.0 changed while it was being verified"),
            "{error:#}"
        );
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_leaves_the_release_draft_when_an_optional_asset_appears_without_its_sidecar() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft()
            .during_first_download(|github| github.add_asset(RELEASE_ID, "demo-darwin", b"mac bytes"));

        let error = publish(&github, &config, "demo-v1.0.0")
            .expect_err("an optional asset without a sidecar must not be published");

        assert!(
            error
                .to_string()
                .contains("demo-darwin on demo-v1.0.0 changed while it was being verified"),
            "{error:#}"
        );
        assert!(!github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_retries_a_failed_release_view() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();
        github.fail(&format!("gh api repos/example/project/releases/{RELEASE_ID}"), 1);

        publish(&github, &config, "demo-v1.0.0").expect("the second view succeeds");

        assert_eq!(github.sleeps(), vec![Duration::from_secs(5)]);
        assert!(github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_stops_when_the_claim_write_detaches_the_draft() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();
        github.detach_every_edit();

        let error = publish(&github, &config, "demo-v1.0.0").expect_err("a detached release is reported");

        assert!(format!("{error:#}").contains("changed its tag"), "{error:#}");
    }

    #[test]
    fn publish_notices_when_the_publishing_edit_detaches_the_release() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = github_with_verified_draft();
        github.detach_publish_edit();
        let error = publish(&github, &config, "demo-v1.0.0").expect_err("detached publish");
        assert!(format!("{error:#}").contains("GitHub now reports it as"), "{error:#}");
        assert!(github.edits_of(RELEASE_ID).iter().any(|edit| edit["draft"] == false));
        assert!(error.to_string().contains("could not be confirmed"), "{error:#}");
        assert!(
            !format!("{error:#}").contains("publishing demo-v1.0.0 failed"),
            "{error:#}"
        );
        assert!(github.is_published(RELEASE_ID));
    }

    #[test]
    fn publish_of_a_published_release_writes_no_claim() {
        let config = ReleaseConfig::parse(CONFIG).expect("config");
        let github = FakeGitHub::new("example/project");
        github.add_release(FakeGitHub::release(
            RELEASE_ID,
            "demo-v1.0.0",
            "Demo 1.0.0",
            false,
            "notes\n",
        ));
        github.add_verified_asset(RELEASE_ID, "demo-linux", b"release bytes");

        publish(&github, &config, "demo-v1.0.0").expect("a second publish verifies and changes nothing");

        let edits = github.edits_of(RELEASE_ID);
        assert!(edits.is_empty(), "a published release is verified without edits");
    }

    fn release_create_args(calls: &[Command]) -> &[String] {
        calls
            .iter()
            .find(|call| call.program == "gh" && call.args.starts_with(&["release".to_owned(), "create".to_owned()]))
            .map(|call| call.args.as_slice())
            .expect("gh release create")
    }

    fn changelog_git_repo(tags: [&str; 2]) -> TempDir {
        let root = tempdir().expect("changelog repo");
        let tool = root.path().join("tool");
        fs::create_dir_all(&tool).expect("tool dir");
        fs::write(tool.join("PROJECT.yaml"), "name: demo\npaths:\n  - tool/\n").expect("project yaml");
        git_in(root.path(), &["init"]);
        git_in(root.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
        git_in(root.path(), &["config", "user.email", "release@example.test"]);
        git_in(root.path(), &["config", "user.name", "Release Fixture"]);
        git_in(root.path(), &["config", "commit.gpgsign", "false"]);
        git_in(root.path(), &["add", "tool/PROJECT.yaml"]);
        git_in(root.path(), &["commit", "-m", "seed"]);
        git_in(root.path(), &["tag", tags[0]]);
        fs::write(tool.join("note.txt"), "scoped change").expect("tool change");
        git_in(root.path(), &["add", "tool/note.txt"]);
        git_in(root.path(), &["commit", "-m", "Scoped tool change"]);
        git_in(root.path(), &["tag", tags[1]]);
        root
    }

    fn git_in(root: &Path, args: &[&str]) {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
