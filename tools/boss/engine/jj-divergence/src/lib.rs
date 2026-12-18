//! Repair jj changes that have more than one visible commit.
//!
//! A change is *divergent* when two visible commits carry its change id. Every
//! Boss tool that follows a commit across rewrites by change id (the rebase
//! conflict resolver, cube's local rebase, run recovery) then has to refuse,
//! because the id no longer names one commit.
//!
//! Two entry points, one per way the state arises:
//!
//! - [`repair_divergence`] repairs a branch that is already divergent. A copy
//!   whose patch is identical and whose tree equals its parent is abandoned;
//!   any other copy gets a fresh change id, so both patches are kept.
//! - [`split_from_published`] stops run recovery from creating the state. A
//!   preserved commit that amends a commit already pushed is restaged as a new
//!   change on top of the pushed one, so its patch is exactly the amendment.
//!   A pushed stack whose lower commit was amended is followed up the stack,
//!   so the commits above keep only what was changed in them.
//!
//! A fresh change id comes from `jj metaedit --update-change-id` on jj 0.33 and
//! later. jj 0.26 has no such command, so the commit is recreated: a new commit
//! on the same parents receives its tree and description, its children and
//! local bookmarks move over, and the original is abandoned. Nothing here uses
//! `jj op restore`/`jj undo`: cube workspaces share one operation log.
//!
//! Commands are written for jj 0.26; the [`Runner`] respells them for the jj
//! it runs (see `git_utils::jj_compat`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use git_utils::jj_compat::{self, Version};
use git_utils::jj_provenance::candidate_revset;
use serde::Serialize;

/// The first jj release with `jj metaedit --update-change-id`.
pub const METAEDIT_MINOR: u32 = 33;

/// Runs jj in the workspace being repaired.
#[async_trait]
pub trait Runner: Send + Sync {
    /// Run jj with `args` (jj 0.26 spelling, no global repository flag) and
    /// return its standard output, or a description of the failure.
    async fn run(&self, args: &[&str]) -> Result<String, String>;
}

/// One commit that stopped sharing its change id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Repair {
    /// The change that was divergent.
    pub change_id: String,
    /// The commit that keeps the change id, as it was when the repair ran.
    pub kept_commit: String,
    #[serde(flatten)]
    pub action: Action,
}

/// What happened to the other commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Its patch was identical to the kept commit's, so it was abandoned.
    AbandonedIdentical {
        commit: String,
        /// First line of its description, when that differed from the kept
        /// commit's. A description is not part of the patch, so the rewrite
        /// is dropped with the commit and this is its only record.
        #[serde(skip_serializing_if = "Option::is_none")]
        discarded_description: Option<String>,
    },
    /// It keeps its parents, tree and description under a fresh change id.
    Reidentified {
        commit: String,
        new_commit: String,
        new_change_id: String,
        method: Method,
    },
    /// It amended the kept commit with the same parents. It now sits on top
    /// of the kept commit under a fresh change id, and its patch is the
    /// amendment.
    Successor {
        commit: String,
        new_commit: String,
        new_change_id: String,
    },
}

/// How a fresh change id was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    /// `jj metaedit --update-change-id` (jj 0.33 and later).
    Metaedit,
    /// A new commit with the same parents, tree and description (jj 0.26).
    Recreate,
}

impl std::fmt::Display for Repair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let change = short(&self.change_id);
        let kept = short(&self.kept_commit);
        match &self.action {
            Action::AbandonedIdentical {
                commit,
                discarded_description,
            } => {
                write!(
                    f,
                    "change {change}: abandoned {} (identical to {kept}, which keeps the change id)",
                    short(commit)
                )?;
                match discarded_description {
                    Some(description) => write!(f, "; its description differed and was discarded: {description:?}"),
                    None => Ok(()),
                }
            }
            Action::Reidentified {
                commit,
                new_commit,
                new_change_id,
                method,
            } => {
                let how = match method {
                    Method::Metaedit => "jj metaedit --update-change-id",
                    Method::Recreate => "recreated",
                };
                write!(
                    f,
                    "change {change}: {} differs from {kept}; kept both, {} is now change {} ({how})",
                    short(commit),
                    short(new_commit),
                    short(new_change_id)
                )
            }
            Action::Successor {
                commit,
                new_commit,
                new_change_id,
            } => write!(
                f,
                "change {change}: unpublished amendment {} of pushed {kept} restaged on top of it as {} (change {})",
                short(commit),
                short(new_commit),
                short(new_change_id)
            ),
        }
    }
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

/// A [`repair_divergence`] that failed, with what it had already rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairFailure {
    /// Repairs that finished before the failure; they are not undone.
    pub completed: Vec<Repair>,
    /// The (change id, commit) whose repair started rewriting and did not
    /// finish.
    pub in_progress: Option<(String, String)>,
    pub error: String,
}

impl RepairFailure {
    /// Whether the repository was rewritten at all.
    pub fn changed_repository(&self) -> bool {
        !self.completed.is_empty() || self.in_progress.is_some()
    }
}

impl std::fmt::Display for RepairFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)?;
        for repair in &self.completed {
            write!(f, "\n(completed before the failure: {repair})")?;
        }
        if let Some((change, commit)) = &self.in_progress {
            write!(
                f,
                "\n(stopped partway through change {} at commit {}; a `boss-divergence-…` commit or bookmark may \
                 remain, and local bookmarks or the working copy may have moved)",
                short(change),
                short(commit)
            )?;
        }
        Ok(())
    }
}

/// Make every change that has a commit in `stack` have exactly one commit in
/// `ancestry` (which must contain `stack`), rewriting only commits in `stack`.
///
/// The commit that keeps the id is the first, parents before children, that
/// is in `prefer` (typically published history), else the first in
/// `ancestry`. Each other commit in `stack` is abandoned when the kept commit
/// is already below it, its patch is identical (an empty `jj interdiff`),
/// and its tree equals its single parent. An intervening revert can make an
/// identical patch necessary again. Its children move to its parent only
/// when that preserves the tree.
/// Any other copy is given a fresh change id, so no patch is lost.
/// Commits outside `ancestry` (an unrelated branch, say) are left alone.
pub async fn repair_divergence(
    runner: &dyn Runner,
    stack: &str,
    ancestry: &str,
    prefer: &str,
) -> Result<Vec<Repair>, RepairFailure> {
    let mut completed = Vec::new();
    let mut in_progress = None;
    match repair_into(runner, stack, ancestry, prefer, &mut completed, &mut in_progress).await {
        Ok(()) => Ok(completed),
        Err(error) => Err(RepairFailure {
            completed,
            in_progress,
            error,
        }),
    }
}

async fn repair_into(
    runner: &dyn Runner,
    stack: &str,
    ancestry: &str,
    prefer: &str,
    repairs: &mut Vec<Repair>,
    in_progress: &mut Option<(String, String)>,
) -> Result<(), String> {
    let version = version(runner).await?;
    let mut changes = Vec::new();
    for line in log(runner, stack, "change_id ++ \" \" ++ divergent").await? {
        if let Some(change) = line.strip_suffix(" true")
            && !changes.iter().any(|seen| seen == change)
        {
            changes.push(change.to_owned());
        }
    }
    for change in changes {
        let scope = candidate_revset(&change, ancestry);
        let initial = log(runner, &scope, "commit_id").await?.len();
        // Each pass removes one commit from the change, so this bounds the loop.
        for _ in 1..initial {
            let commits = log(runner, &scope, "commit_id").await?;
            if commits.len() < 2 {
                break;
            }
            let union = commits.join(" | ");
            let kept = log(runner, &format!("({union}) & ({prefer})"), "commit_id")
                .await?
                .into_iter()
                .next()
                .unwrap_or_else(|| commits[0].clone());
            let Some(other) = log(runner, &format!("({union}) & ({stack}) ~ {kept}"), "commit_id")
                .await?
                .into_iter()
                .next()
            else {
                break;
            };
            let parent = single_parent(runner, &other).await?;
            let applied_below = is_ancestor(runner, &kept, &other).await?;
            let action = if let Some(parent) = parent.filter(|_| applied_below)
                && same_patch(runner, version, &kept, &other).await?
                && runner
                    .run(&["diff", "--from", &parent, "--to", &other, "--summary"])
                    .await?
                    .trim()
                    .is_empty()
            {
                let discarded_description = discarded_description(runner, &kept, &other).await?;
                *in_progress = Some((change.clone(), other.clone()));
                replace(runner, &other, &parent, AtWorkingCopy::New).await?;
                runner.run(&["abandon", &other]).await?;
                Action::AbandonedIdentical {
                    commit: other,
                    discarded_description,
                }
            } else {
                *in_progress = Some((change.clone(), other.clone()));
                let (new_commit, new_change_id, method) = reidentify(runner, version, &other).await?;
                Action::Reidentified {
                    commit: other,
                    new_commit,
                    new_change_id,
                    method,
                }
            };
            repairs.push(Repair {
                change_id: change.clone(),
                kept_commit: kept,
                action,
            });
            *in_progress = None;
        }
    }
    Ok(())
}

/// Stop restaging from creating a second commit for a change that is already
/// pushed.
///
/// `sources` maps the current tip (a revision) to the revset of commits about
/// to be restaged, and `destination` is the revset they will be restaged onto.
/// For each such commit, parents before children, whose change also has a
/// commit in `published` (the one in `destination` is preferred):
///
/// - the pushed commit is not in `destination`: restaging will not bring its
///   patch along, so the commit keeps its parents and whole diff under a fresh
///   change id;
/// - same parents and the same tree: it is a copy; it is abandoned and its
///   children, bookmarks and the tip move to the pushed commit;
/// - same parents, different tree: it amended the pushed commit; it is
///   restaged on top of the pushed commit under a fresh change id, with its
///   own tree and description, so its patch is the amendment;
/// - its parent is such a restaged successor of the pushed commit's parent
///   (the lower part of a pushed stack was amended): it is abandoned when its
///   patch is the pushed one, and otherwise the successors move on top of the
///   pushed commit and it keeps only what differs, under a fresh change id;
/// - different parents: it keeps its parents and tree under a fresh change id.
///
/// Returns the repairs and the tip after them. A failure can leave the
/// repository partly rewritten.
pub async fn split_from_published(
    runner: &dyn Runner,
    tip: &str,
    sources: &(dyn Fn(&str) -> String + Sync),
    published: &str,
    destination: &str,
) -> Result<(Vec<Repair>, String), String> {
    // Read-only until there is something to repair: restaging is common and
    // this is rare.
    if next_published_twin(runner, &sources(tip), published, destination, &BTreeSet::new())
        .await?
        .is_none()
    {
        return Ok((Vec::new(), tip.to_owned()));
    }
    let version = version(runner).await?;
    let follow = TempBookmark::set(runner, "tip", tip).await?;
    let result = async {
        let mut repairs = Vec::new();
        let mut handled = BTreeSet::new();
        // Pushed commit -> change id of what now stands for it below the
        // commits still to be restaged.
        let mut successors = BTreeMap::new();
        while let Some(twin) =
            next_published_twin(runner, &sources(&follow.name), published, destination, &handled).await?
        {
            handled.insert(twin.change.clone());
            let action = split_one(runner, version, &twin, &mut successors).await?;
            repairs.push(Repair {
                change_id: twin.change,
                kept_commit: twin.pushed,
                action,
            });
        }
        let tip = current_commit(runner, &follow.name).await?;
        Ok::<_, String>((repairs, tip))
    }
    .await;
    let cleanup = follow.delete(runner).await;
    let (repairs, tip) = result?;
    cleanup?;
    Ok((repairs, tip))
}

/// A commit about to be restaged whose change is also pushed.
struct Twin {
    commit: String,
    change: String,
    pushed: String,
    /// Whether restaging lands on top of `pushed`.
    in_destination: bool,
}

async fn split_one(
    runner: &dyn Runner,
    version: Version,
    twin: &Twin,
    successors: &mut BTreeMap<String, String>,
) -> Result<Action, String> {
    let Twin { commit, pushed, .. } = twin;
    let own = parents(runner, commit).await?;
    let theirs = parents(runner, pushed).await?;
    let mut mapped = BTreeSet::new();
    for parent in &theirs {
        mapped.insert(match successors.get(parent) {
            Some(successor) => current_commit(runner, successor).await?,
            None => parent.clone(),
        });
    }
    if twin.in_destination && own == theirs {
        let same_tree = runner
            .run(&["diff", "--from", pushed, "--to", commit, "--summary"])
            .await?
            .trim()
            .is_empty();
        if same_tree {
            let discarded_description = discarded_description(runner, pushed, commit).await?;
            replace(runner, commit, pushed, AtWorkingCopy::New).await?;
            runner.run(&["abandon", commit]).await?;
            return Ok(Action::AbandonedIdentical {
                commit: commit.clone(),
                discarded_description,
            });
        }
        let new_change_id = copy_onto(runner, commit, &[pushed.as_str()]).await?;
        replace(runner, commit, &new_change_id, AtWorkingCopy::Edit).await?;
        runner.run(&["abandon", commit]).await?;
        successors.insert(pushed.clone(), new_change_id.clone());
        return Ok(Action::Successor {
            commit: commit.clone(),
            new_commit: current_commit(runner, &new_change_id).await?,
            new_change_id,
        });
    }
    if twin.in_destination && own == mapped && own.len() == 1 && theirs.len() == 1 {
        let below = theirs.first().and_then(|parent| successors.get(parent)).cloned();
        let parent = own.first().cloned();
        if let (Some(below), Some(parent)) = (below, parent) {
            if same_patch(runner, version, pushed, commit).await? {
                let discarded_description = discarded_description(runner, pushed, commit).await?;
                replace(runner, commit, &parent, AtWorkingCopy::Edit).await?;
                runner.run(&["abandon", commit]).await?;
                successors.insert(pushed.clone(), below);
                return Ok(Action::AbandonedIdentical {
                    commit: commit.clone(),
                    discarded_description,
                });
            }
            let (new_commit, new_change_id) = restack(runner, version, commit, pushed, successors).await?;
            successors.insert(pushed.clone(), new_change_id.clone());
            return Ok(Action::Successor {
                commit: commit.clone(),
                new_commit,
                new_change_id,
            });
        }
    }
    let (new_commit, new_change_id, method) = reidentify(runner, version, commit).await?;
    Ok(Action::Reidentified {
        commit: commit.clone(),
        new_commit,
        new_change_id,
        method,
    })
}

/// `commit` changed `pushed` and sits on restaged successors of the commits
/// below `pushed`. Move those successors on top of `pushed`, so that they and
/// `commit` hold only amendments, and give `commit` a fresh change id. Returns
/// its new commit and change ids.
async fn restack(
    runner: &dyn Runner,
    version: Version,
    commit: &str,
    pushed: &str,
    successors: &BTreeMap<String, String>,
) -> Result<(String, String), String> {
    let restaged = successors.values().cloned().collect::<Vec<_>>().join(" | ");
    let roots = log(runner, &format!("roots(({restaged}) & ::{commit})"), "commit_id").await?;
    let follow = TempBookmark::set(runner, "restack", commit).await?;
    let moved = async {
        for root in &roots {
            runner.run(&["rebase", "-s", root, "-d", pushed]).await?;
        }
        // The rebase replayed the pushed patch a second time; the tree the
        // run left is the one that is wanted.
        let moved = current_commit(runner, &follow.name).await?;
        runner.run(&["restore", "--from", commit, "--to", &moved]).await?;
        current_commit(runner, &follow.name).await
    }
    .await;
    let cleanup = follow.delete(runner).await;
    let moved = moved?;
    cleanup?;
    let (new_commit, new_change_id, _) = reidentify(runner, version, &moved).await?;
    Ok((new_commit, new_change_id))
}

/// The first commit in `revset` whose change, not yet `handled`, also has a
/// commit in `published`, preferring one that is also in `destination`.
async fn next_published_twin(
    runner: &dyn Runner,
    revset: &str,
    published: &str,
    destination: &str,
    handled: &BTreeSet<String>,
) -> Result<Option<Twin>, String> {
    for line in log(runner, revset, "commit_id ++ \" \" ++ change_id").await? {
        let Some((commit, change)) = line.split_once(' ') else {
            return Err(format!("unrecognized jj log line: {line:?}"));
        };
        if handled.contains(change) {
            continue;
        }
        let twins = format!("{} ~ {commit}", candidate_revset(change, published));
        let Some(first) = log(runner, &twins, "commit_id").await?.into_iter().next() else {
            continue;
        };
        let landed = log(runner, &format!("({twins}) & ({destination})"), "commit_id")
            .await?
            .into_iter()
            .next();
        return Ok(Some(Twin {
            commit: commit.to_owned(),
            change: change.to_owned(),
            in_destination: landed.is_some(),
            pushed: landed.unwrap_or(first),
        }));
    }
    Ok(None)
}

/// The first line of `dropped`'s description, when the description differs
/// from `kept`'s.
async fn discarded_description(runner: &dyn Runner, kept: &str, dropped: &str) -> Result<Option<String>, String> {
    let kept = description(runner, kept).await?;
    let dropped = description(runner, dropped).await?;
    Ok((kept.trim_end() != dropped.trim_end()).then(|| dropped.lines().next().unwrap_or_default().to_owned()))
}

async fn description(runner: &dyn Runner, commit: &str) -> Result<String, String> {
    runner
        .run(&["log", "-r", commit, "--no-graph", "-T", "description"])
        .await
}

async fn version(runner: &dyn Runner) -> Result<Version, String> {
    Version::parse(&runner.run(&["--version"]).await?)
}

/// One template value per commit in `revset`, parents before children.
async fn log(runner: &dyn Runner, revset: &str, template: &str) -> Result<Vec<String>, String> {
    Ok(runner
        .run(&[
            "log",
            "-r",
            revset,
            "--reversed",
            "--no-graph",
            "-T",
            &format!("{template} ++ \"\\n\""),
        ])
        .await?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

async fn current_commit(runner: &dyn Runner, revision: &str) -> Result<String, String> {
    match log(runner, revision, "commit_id").await?.as_slice() {
        [commit] => Ok(commit.clone()),
        other => Err(format!("{revision} names {} commits, expected one", other.len())),
    }
}

async fn parents(runner: &dyn Runner, commit: &str) -> Result<BTreeSet<String>, String> {
    Ok(log(runner, &format!("{commit}-"), "commit_id")
        .await?
        .into_iter()
        .collect())
}

async fn single_parent(runner: &dyn Runner, commit: &str) -> Result<Option<String>, String> {
    let parents = parents(runner, commit).await?;
    Ok((parents.len() == 1).then(|| parents.into_iter().next()).flatten())
}

async fn is_ancestor(runner: &dyn Runner, ancestor: &str, of: &str) -> Result<bool, String> {
    Ok(!log(runner, &format!("{ancestor} & ::{of}"), "commit_id")
        .await?
        .is_empty())
}

/// Whether `other` makes exactly the changes `kept` makes: `jj interdiff`
/// rebases `kept` onto `other`'s parents and compares the trees.
async fn same_patch(runner: &dyn Runner, version: Version, kept: &str, other: &str) -> Result<bool, String> {
    let output = runner
        .run(&["interdiff", "--from", kept, "--to", other, "--git"])
        .await?;
    Ok(jj_compat::interdiff_files(version, &output).trim().is_empty())
}

/// How `replace` treats a working copy that sits on the replaced commit.
enum AtWorkingCopy {
    /// Edit the replacement (it is ours to change).
    Edit,
    /// Start a new working-copy commit on it (it may be pushed history).
    New,
}

/// Move everything that points at `old` to `new`: its children, its local
/// bookmarks and the working copy. `old` itself is left for the caller.
async fn replace(runner: &dyn Runner, old: &str, new: &str, at_working_copy: AtWorkingCopy) -> Result<(), String> {
    let new = current_commit(runner, new).await?;
    for child in log(runner, &format!("children({old})"), "commit_id").await? {
        let mut args = vec!["rebase".to_owned(), "-s".to_owned(), child.clone()];
        for parent in parents(runner, &child).await? {
            args.push("-d".to_owned());
            args.push(if parent == old { new.clone() } else { parent });
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        runner.run(&args).await?;
    }
    let bookmarks = log(runner, old, "local_bookmarks.map(|b| b.name()).join(\"\\n\")").await?;
    for bookmark in &bookmarks {
        runner
            .run(&["bookmark", "set", bookmark, "-r", &new, "--allow-backwards"])
            .await?;
    }
    if log(runner, "@", "commit_id").await?.first().map(String::as_str) == Some(old) {
        let verb = match at_working_copy {
            AtWorkingCopy::Edit => "edit",
            AtWorkingCopy::New => "new",
        };
        runner.run(&[verb, &new]).await?;
    }
    Ok(())
}

/// Give `commit` a fresh change id with the same parents, tree and description.
/// Returns the new commit id, the new change id and how it was done.
async fn reidentify(runner: &dyn Runner, version: Version, commit: &str) -> Result<(String, String, Method), String> {
    if version.0 >= METAEDIT_MINOR {
        let follow = TempBookmark::set(runner, "metaedit", commit).await?;
        let edited = runner.run(&["metaedit", "--update-change-id", commit]).await;
        let rewritten = log(runner, &follow.name, "commit_id ++ \" \" ++ change_id").await;
        let cleanup = follow.delete(runner).await;
        edited?;
        let rewritten = rewritten?;
        cleanup?;
        let (new_commit, new_change) = rewritten
            .first()
            .and_then(|line| line.split_once(' '))
            .ok_or_else(|| format!("jj metaedit left no commit for {commit}"))?;
        return Ok((new_commit.to_owned(), new_change.to_owned(), Method::Metaedit));
    }
    let parents: Vec<String> = parents(runner, commit).await?.into_iter().collect();
    let parents: Vec<&str> = parents.iter().map(String::as_str).collect();
    let new_change = copy_onto(runner, commit, &parents).await?;
    replace(runner, commit, &new_change, AtWorkingCopy::Edit).await?;
    runner.run(&["abandon", commit]).await?;
    let new_commit = current_commit(runner, &new_change).await?;
    Ok((new_commit, new_change, Method::Recreate))
}

/// A new commit on `parents` with `commit`'s tree and description and a fresh
/// change id. Returns its change id; `commit` is untouched.
async fn copy_onto(runner: &dyn Runner, commit: &str, parents: &[&str]) -> Result<String, String> {
    let description = description(runner, commit).await?;
    let marker = unique_name("copy");
    let mut args = vec!["new", "--no-edit", "-m", &marker];
    args.extend(parents);
    runner.run(&args).await?;
    let change = match log(runner, &format!("description(substring:{marker:?})"), "change_id")
        .await?
        .as_slice()
    {
        [change] => change.clone(),
        other => return Err(format!("expected one new commit for {commit}, found {}", other.len())),
    };
    runner.run(&["restore", "--from", commit, "--to", &change]).await?;
    runner
        .run(&["describe", "-r", &change, "-m", description.trim_end_matches('\n')])
        .await?;
    Ok(change)
}

/// A process-unique name, so concurrent runs in a shared store never collide.
fn unique_name(purpose: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    format!(
        "boss-divergence-{purpose}-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// A local bookmark that follows a commit across rewrites.
struct TempBookmark {
    name: String,
}

impl TempBookmark {
    async fn set(runner: &dyn Runner, purpose: &str, commit: &str) -> Result<Self, String> {
        let name = unique_name(purpose);
        runner.run(&["bookmark", "set", &name, "-r", commit]).await?;
        Ok(Self { name })
    }

    async fn delete(self, runner: &dyn Runner) -> Result<(), String> {
        runner.run(&["bookmark", "delete", &self.name]).await.map(drop)
    }
}

#[cfg(test)]
mod tests;
