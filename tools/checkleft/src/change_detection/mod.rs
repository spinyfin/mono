pub mod base;
pub mod default_branch;
pub mod environment;
pub mod merge_queue;
pub mod scenario;
pub mod shallow;
pub mod trunk_branch;

use std::path::Path;
use std::process::Command;

use anyhow::Result;
use tracing::info;

use crate::vcs::{Vcs, VcsKind};

pub use self::base::ChangesetUndetermined;
use self::base::{BaseSelection, EmptyReason, GitHeadProber, HeadProber, JjHeadProber, select_base};
use self::default_branch::{RefProber, resolve_default_branch};
use self::environment::CiEnvironment;
use self::scenario::{Scenario, classify};
use self::shallow::ensure_history;

/// Explicit overrides from CLI flags; applied before scenario classification.
pub struct ChangeOverrides {
    /// `--all`: ignore scope, check every tracked file.
    pub all: bool,
    /// `--base-ref`: bypass classification, use explicit `merge-base(ref, HEAD)`.
    pub base_ref: Option<String>,
    /// `--default-branch`: override the detected default/integration branch.
    pub default_branch: Option<String>,
}

/// The resolved change plan returned by [`resolve_change_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangePlan {
    /// Check every tracked file (`--all`).
    All,
    /// Check only changes from `base_sha` to HEAD for the classified `scenario`.
    Scoped { base_sha: String, scenario: Scenario },
    /// Nothing to check — first commit, no merge-base, or detached HEAD with no parent.
    Empty { reason: EmptyReason },
}

/// Production [`RefProber`] that shells out to git.
pub(crate) struct GitRefProber<'a> {
    root: &'a Path,
}

impl<'a> GitRefProber<'a> {
    pub(crate) fn new(root: &'a Path) -> Self {
        Self { root }
    }
}

impl RefProber for GitRefProber<'_> {
    fn resolve_symbolic_ref(&self, refname: &str) -> Option<String> {
        let output = Command::new("git")
            .args(["symbolic-ref", "--quiet", refname])
            .current_dir(self.root)
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let s = String::from_utf8(output.stdout).ok()?;
        let s = s.trim();
        if s.is_empty() { None } else { Some(s.to_owned()) }
    }

    fn ref_exists(&self, refname: &str) -> bool {
        Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", refname])
            .current_dir(self.root)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

/// Compute what to check and from which base.
///
/// Override precedence (evaluated before environment classification):
/// 1. `overrides.all` → [`ChangePlan::All`] — no git calls made.
/// 2. `overrides.base_ref` (non-empty) → [`ChangePlan::Scoped`] with
///    `merge-base(ref, HEAD)` — back-compat escape hatch that preserves today's
///    exact idempotent semantics without touching classification.
/// 3. Classify env → resolve default branch → ensure history (deepen if shallow)
///    → select base per the scenario matrix → [`ChangePlan`].
pub fn resolve_change_plan(env: &CiEnvironment, vcs: &Vcs, overrides: &ChangeOverrides) -> Result<ChangePlan> {
    // ── 1. --all: skip all classification. ───────────────────────────────────
    if overrides.all {
        info!("--all override active: checking all tracked files");
        return Ok(ChangePlan::All);
    }

    // ── 2. --base-ref: bypass classification; keep merge-base semantics. ─────
    if let Some(base_ref) = overrides.base_ref.as_deref().filter(|s| !s.trim().is_empty()) {
        info!(base_ref, "--base-ref override: computing merge-base(ref, HEAD)");
        let prober = head_prober_for(vcs.kind(), vcs.root());
        let base_sha = match prober.merge_base(base_ref) {
            Some(sha) => sha,
            None => {
                return Err(ChangesetUndetermined {
                    reason: EmptyReason::NoMergeBase,
                    detail: Some(format!(
                        "--base-ref `{base_ref}` has no common ancestor with HEAD \
                         (typo in the ref, unrelated histories, or a root commit)."
                    )),
                }
                .into());
            }
        };
        info!(base_ref, base_sha, "--base-ref resolved to sha");
        return Ok(ChangePlan::Scoped {
            base_sha,
            scenario: Scenario::Local,
        });
    }

    // ── 3. Classify, resolve default branch, ensure history, select base. ────
    let root = vcs.root();
    let kind = vcs.kind();
    let ref_prober = GitRefProber::new(root);
    let default_branch = resolve_default_branch(env, &ref_prober, overrides.default_branch.as_deref());
    info!(default_branch, "resolved default branch");

    let scenario = classify(env, &default_branch);
    info!(?scenario, "classified CI scenario");

    // Native Buildkite groups can batch several PRs. Their immutable base
    // precedes the entire group, whereas HEAD^1 may include an earlier PR.
    if env.buildkite_github_event.as_deref() == Some("merge_group") {
        let base = env
            .buildkite_merge_queue_base_commit
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                merge_group_base_undetermined("native Buildkite merge_group requires BUILDKITE_MERGE_QUEUE_BASE_COMMIT")
            })?;
        if !matches!(base.len(), 40 | 64) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(
                merge_group_base_undetermined("BUILDKITE_MERGE_QUEUE_BASE_COMMIT must be a full commit SHA").into(),
            );
        }
        let prober = head_prober_for(kind, root);
        if prober.resolve(base).is_none() && !shallow::fetch_origin_commit(root, kind, base)? {
            return Err(merge_group_base_undetermined(format!(
                "cannot fetch BUILDKITE_MERGE_QUEUE_BASE_COMMIT {base}"
            ))
            .into());
        }
        // Native merge_group needs an arbitrary batch-base SHA that can sit
        // many commits behind HEAD. Scenario::MergeQueue only deepens by 1
        // for HEAD^1; Local uses the deepen-until-reachable ladder, which is
        // the right semantics for a named SHA.
        if !ensure_history(root, kind, base, &Scenario::Local)? {
            return Err(merge_group_base_undetermined(format!(
                "BUILDKITE_MERGE_QUEUE_BASE_COMMIT {base} is unreachable after deepening history"
            ))
            .into());
        }
        let base_sha = prober.resolve(base).ok_or_else(|| {
            merge_group_base_undetermined(format!("BUILDKITE_MERGE_QUEUE_BASE_COMMIT {base} is unreachable"))
        })?;
        return Ok(ChangePlan::Scoped { base_sha, scenario });
    }

    // The ref whose reachability we need to ensure before computing the base.
    // For PullRequest and PushToBranch we use origin/<branch> so that
    // shallow-clone deepening fetches from the remote and select_base gets a
    // fresh ref (matching what the legacy checks.sh did with
    // `git fetch origin main`).
    let needed_ref: String = match &scenario {
        Scenario::PullRequest { base_branch } => format!("origin/{base_branch}"),
        Scenario::PushToBranch { .. } => format!("origin/{default_branch}"),
        Scenario::Local => default_branch.clone(),
        Scenario::MergeQueue | Scenario::PushToDefault => "HEAD^1".to_owned(),
    };

    let base_reachable = ensure_history(root, kind, &needed_ref, &scenario)?;
    if !base_reachable {
        match &scenario {
            // For PR, push-to-branch, and local scenarios: bail with an actionable
            // error. checkleft must NEVER silently produce an empty changeset when the
            // base is unreachable — that would disable all checks in CI. A missing
            // base must be a red build, not a silent green pass.
            //
            // Note: for push-to-branch, ensure_history attempts to fetch origin/<branch>
            // explicitly before giving up, so reaching here means the branch genuinely
            // does not exist on the remote (wrong default-branch config, orphaned branch,
            // etc.).
            Scenario::PullRequest { .. } | Scenario::PushToBranch { .. } | Scenario::Local => {
                return Err(ChangesetUndetermined {
                    reason: EmptyReason::NoMergeBase,
                    detail: Some(format!(
                        "base ref `{needed_ref}` is unreachable even after attempting to fetch \
                         and unshallow the repository.\n\
                         Tried: explicit fetch, --deepen={}, --deepen={}, --deepen={}, --unshallow\n\
                         The base branch may not exist on the remote or may not have been fetched. Run:\n\
                         \n    git fetch origin {}\n\n\
                         then re-run checkleft.",
                        crate::change_detection::shallow::DEEPEN_LADDER[0],
                        crate::change_detection::shallow::DEEPEN_LADDER[1],
                        crate::change_detection::shallow::DEEPEN_LADDER[2],
                        needed_ref.strip_prefix("origin/").unwrap_or(&needed_ref),
                    )),
                }
                .into());
            }
            // MergeQueue and PushToDefault only need HEAD^1; deepen=1 always
            // succeeds for non-root commits, so base_reachable is always true here.
            Scenario::MergeQueue | Scenario::PushToDefault => {
                unreachable!("MergeQueue/PushToDefault deepen by 1 for HEAD^1, which is always reachable");
            }
        }
    }

    let head_prober = head_prober_for(kind, root);
    let base_selection = select_base(&scenario, env, head_prober.as_ref(), &default_branch);
    info!(?base_selection, "selected base revision");

    Ok(match base_selection {
        BaseSelection::Scoped { base_sha } | BaseSelection::WorkingTree { base_sha } => {
            info!(base_sha, "base sha resolved");
            ChangePlan::Scoped { base_sha, scenario }
        }
        BaseSelection::Empty(reason) => {
            info!(?reason, "no base available; change set will be empty");
            ChangePlan::Empty { reason }
        }
    })
}

fn merge_group_base_undetermined(detail: impl Into<String>) -> ChangesetUndetermined {
    ChangesetUndetermined {
        reason: EmptyReason::NoMergeBase,
        detail: Some(detail.into()),
    }
}

/// Construct the right [`HeadProber`] for the VCS: jj revsets for jj workspaces
/// (resolves a base in non-colocated shared-store workspaces, which have no
/// `.git` at the root), raw `git` otherwise.
fn head_prober_for(kind: VcsKind, root: &Path) -> Box<dyn HeadProber + '_> {
    match kind {
        VcsKind::Jujutsu => Box::new(JjHeadProber::new(root)),
        VcsKind::Git => Box::new(GitHeadProber::new(root)),
    }
}

/// Derive the base revision for source-tree reads from a resolved change plan.
///
/// Uses the same `base_sha` as the diff so the changed-file set and base-tree
/// reads are always consistent (no independent re-derivation).
pub fn base_revision_from_plan(vcs: &Vcs, plan: &ChangePlan) -> Option<crate::vcs::BaseRevision> {
    match plan {
        ChangePlan::All | ChangePlan::Empty { .. } => None,
        ChangePlan::Scoped { base_sha, .. } => Some(match vcs.kind() {
            VcsKind::Jujutsu => crate::vcs::BaseRevision::Jujutsu(base_sha.clone()),
            VcsKind::Git => crate::vcs::BaseRevision::Git(base_sha.clone()),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use tempfile::tempdir;

    use super::*;
    use crate::change_detection::environment::CiEnvironment;
    use crate::vcs::BaseRevision;

    fn git(root: &std::path::Path, args: &[&str]) {
        let out = Command::new("git").args(args).current_dir(root).output().expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn make_repo_one_commit() -> (tempfile::TempDir, Vcs) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        crate::test_git::init_repo_with_branch(root, "main");
        git(root, &["config", "user.email", "t@example.com"]);
        git(root, &["config", "user.name", "Test"]);
        fs::write(root.join("a.txt"), "a").unwrap();
        git(root, &["add", "a.txt"]);
        git(root, &["commit", "-m", "initial"]);
        let vcs = Vcs::detect(root).unwrap();
        (tmp, vcs)
    }

    fn make_repo_two_commits() -> (tempfile::TempDir, Vcs) {
        let (tmp, _) = make_repo_one_commit();
        let root = tmp.path().to_owned();
        fs::write(root.join("b.txt"), "b").unwrap();
        git(&root, &["add", "b.txt"]);
        git(&root, &["commit", "-m", "second"]);
        let vcs = Vcs::detect(&root).unwrap();
        (tmp, vcs)
    }

    // ── Override precedence ───────────────────────────────────────────────────

    fn auto_overrides() -> ChangeOverrides {
        ChangeOverrides {
            all: false,
            base_ref: None,
            default_branch: None,
        }
    }

    fn native_merge_group_env(base: Option<&str>) -> CiEnvironment {
        CiEnvironment {
            buildkite: true,
            buildkite_github_event: Some("merge_group".to_owned()),
            buildkite_merge_queue_base_commit: base.map(str::to_owned),
            ci: true,
            ..Default::default()
        }
    }

    fn assert_merge_group_undetermined(err: &anyhow::Error, needle: &str) {
        let undetermined = err
            .downcast_ref::<ChangesetUndetermined>()
            .unwrap_or_else(|| panic!("expected ChangesetUndetermined, got {err:#}"));
        assert_eq!(undetermined.reason, EmptyReason::NoMergeBase);
        let detail = undetermined.detail.as_deref().unwrap_or_default();
        assert!(detail.contains(needle), "detail must mention `{needle}`: {detail}");
    }

    #[test]
    fn native_merge_group_uses_local_base_commit() {
        let (_tmp, vcs) = make_repo_two_commits();
        let first = {
            let out = Command::new("git")
                .args(["rev-parse", "HEAD^1"])
                .current_dir(vcs.root())
                .output()
                .expect("git rev-parse");
            String::from_utf8(out.stdout).expect("utf-8").trim().to_owned()
        };
        let plan = resolve_change_plan(&native_merge_group_env(Some(&first)), &vcs, &auto_overrides()).unwrap();
        match plan {
            ChangePlan::Scoped { base_sha, scenario } => {
                assert_eq!(base_sha, first);
                assert_eq!(scenario, Scenario::MergeQueue);
            }
            other => panic!("expected Scoped, got {other:?}"),
        }
    }

    #[test]
    fn native_merge_group_malformed_sha_is_changeset_undetermined() {
        let (_tmp, vcs) = make_repo_two_commits();
        let err = resolve_change_plan(&native_merge_group_env(Some("not-a-sha")), &vcs, &auto_overrides())
            .expect_err("malformed SHA must not become a generic error");
        assert_merge_group_undetermined(&err, "full commit SHA");
    }

    #[test]
    fn native_merge_group_unfetchable_sha_is_changeset_undetermined() {
        let (_tmp, vcs) = make_repo_two_commits();
        let missing = "f".repeat(40);
        let err = resolve_change_plan(&native_merge_group_env(Some(&missing)), &vcs, &auto_overrides())
            .expect_err("unfetchable SHA must not become a generic error");
        assert_merge_group_undetermined(&err, "cannot fetch");
    }

    #[test]
    fn native_merge_group_missing_env_is_changeset_undetermined() {
        let (_tmp, vcs) = make_repo_two_commits();
        let err = resolve_change_plan(&native_merge_group_env(None), &vcs, &auto_overrides())
            .expect_err("missing merge-group base must not become a generic error");
        assert_merge_group_undetermined(&err, "BUILDKITE_MERGE_QUEUE_BASE_COMMIT");
    }

    #[test]
    fn override_all_returns_plan_all() {
        let (_tmp, vcs) = make_repo_one_commit();
        let plan = resolve_change_plan(
            &CiEnvironment::default(),
            &vcs,
            &ChangeOverrides {
                all: true,
                base_ref: None,
                default_branch: None,
            },
        )
        .unwrap();
        assert_eq!(plan, ChangePlan::All);
    }

    #[test]
    fn override_all_beats_base_ref() {
        let (_tmp, vcs) = make_repo_one_commit();
        let plan = resolve_change_plan(
            &CiEnvironment::default(),
            &vcs,
            &ChangeOverrides {
                all: true,
                base_ref: Some("main".to_owned()),
                default_branch: None,
            },
        )
        .unwrap();
        assert_eq!(plan, ChangePlan::All);
    }

    #[test]
    fn override_base_ref_returns_scoped_with_merge_base() {
        let (_tmp, vcs) = make_repo_two_commits();
        let plan = resolve_change_plan(
            &CiEnvironment::default(),
            &vcs,
            &ChangeOverrides {
                all: false,
                base_ref: Some("HEAD^1".to_owned()),
                default_branch: None,
            },
        )
        .unwrap();
        assert!(
            matches!(plan, ChangePlan::Scoped { .. }),
            "expected Scoped, got {plan:?}"
        );
        if let ChangePlan::Scoped { scenario, .. } = &plan {
            assert_eq!(*scenario, Scenario::Local, "back-compat base-ref uses Local scenario");
        }
    }

    #[test]
    fn empty_base_ref_string_bypasses_base_ref_override() {
        let (_tmp, vcs) = make_repo_one_commit();
        let plan = resolve_change_plan(
            &CiEnvironment::default(),
            &vcs,
            &ChangeOverrides {
                all: false,
                base_ref: Some("  ".to_owned()),
                default_branch: None,
            },
        )
        .unwrap();
        // Falls through to classification; must not be All.
        assert_ne!(plan, ChangePlan::All);
    }

    // ── base_revision_from_plan translation ───────────────────────────────────

    #[test]
    fn base_revision_from_plan_all_is_none() {
        let (_tmp, vcs) = make_repo_one_commit();
        assert_eq!(base_revision_from_plan(&vcs, &ChangePlan::All), None);
    }

    #[test]
    fn base_revision_from_plan_empty_is_none() {
        let (_tmp, vcs) = make_repo_one_commit();
        let plan = ChangePlan::Empty {
            reason: base::EmptyReason::NoMergeBase,
        };
        assert_eq!(base_revision_from_plan(&vcs, &plan), None);
    }

    #[test]
    fn base_revision_from_plan_scoped_returns_git_sha() {
        let (_tmp, vcs) = make_repo_one_commit();
        let sha = "abc123".to_owned();
        let plan = ChangePlan::Scoped {
            base_sha: sha.clone(),
            scenario: Scenario::Local,
        };
        assert_eq!(base_revision_from_plan(&vcs, &plan), Some(BaseRevision::Git(sha)));
    }
}
