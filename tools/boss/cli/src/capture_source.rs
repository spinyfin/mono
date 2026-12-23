//! What `boss capture` asks the service to build: one pushed commit, or a
//! snapshot of the working copy laid over a fetchable base.
//!
//! The snapshot is read from a single frozen jj commit and follows the same
//! rules the engine re-checks against that workspace before accepting it.
//! Nothing here pushes, fetches or moves a bookmark.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use boss_protocol::CaptureSourceKind;
use capture_protocol::source::{
    MAX_OVERLAY_BYTES, content_digest, encode_manifest, jj_changed_paths, jj_symlink_target, validate_entries,
};
use capture_protocol::v1::{PinnedSource, RegularFile, SourceEntry, SourceManifest, source_entry::Change};

use crate::CliError;
use crate::capture::{EXIT_INVALID, EXIT_SOURCE, fail};

/// Largest encoded manifest the engine accepts.
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

pub(crate) struct Workspace {
    jj: OsString,
    pub(crate) root: PathBuf,
}

/// The source the caller asked for.
pub(crate) struct SourceRequest<'a> {
    pub(crate) repo: Option<&'a str>,
    pub(crate) branch: Option<&'a str>,
    pub(crate) commit: Option<&'a str>,
    pub(crate) source: CaptureSourceKind,
    pub(crate) run_id: &'a str,
}

pub(crate) struct Resolved {
    /// Lowercase `owner/repo`.
    pub(crate) repository: String,
    pub(crate) commit_sha: String,
    pub(crate) overlay: Option<Overlay>,
}

pub(crate) struct Overlay {
    pub(crate) digest: String,
    pub(crate) manifest_json: String,
    /// Regular-file contents, concatenated in manifest entry order.
    pub(crate) bytes: Vec<u8>,
}

fn source_error(message: impl Into<String>) -> CliError {
    fail(EXIT_SOURCE, message)
}

impl Workspace {
    pub(crate) fn discover(cwd: &Path) -> Result<Self, CliError> {
        let jj = std::env::var_os("BOSS_JJ_BIN")
            .map(PathBuf::from)
            .map(|path| std::fs::canonicalize(&path).unwrap_or(path))
            .map_or_else(|| OsString::from("jj"), PathBuf::into_os_string);
        let mut workspace = Self {
            jj,
            root: cwd.to_path_buf(),
        };
        let root = workspace.text(&["--ignore-working-copy", "workspace", "root"])?;
        workspace.root = std::fs::canonicalize(root.trim_end_matches('\n'))
            .map_err(|error| source_error(format!("cannot open the jj workspace root: {error}")))?;
        Ok(workspace)
    }

    fn output(&self, args: &[&str]) -> Result<Vec<u8>, CliError> {
        let output = Command::new(&self.jj)
            .current_dir(&self.root)
            .args(["--no-pager", "--color=never"])
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| source_error(format!("cannot run jj: {error}")))?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !output.status.success() {
            return Err(source_error(format!("jj failed: {}", stderr.trim())));
        }
        // jj leaves over-sized new files out of the snapshot and only warns, so
        // the captured tree would silently differ from the working copy.
        if stderr.contains("Refused to snapshot") {
            return Err(source_error(format!(
                "jj left files out of the working-copy snapshot: {}",
                stderr.trim()
            )));
        }
        Ok(output.stdout)
    }

    fn text(&self, args: &[&str]) -> Result<String, CliError> {
        String::from_utf8(self.output(args)?).map_err(|_| source_error("jj printed text that is not UTF-8"))
    }

    fn lines(&self, args: &[&str]) -> Result<Vec<String>, CliError> {
        Ok(self
            .text(args)?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// The GitHub remote as `(name, lowercase owner/repo)`.
    fn github_remote(&self) -> Result<Option<(String, String)>, CliError> {
        let remotes = self.text(&["git", "remote", "list"])?;
        Ok(git_utils::repo_slug::parse_github_remote(&remotes).map(|(name, slug)| (name, slug.to_ascii_lowercase())))
    }

    /// Pin the requested source to one full commit SHA, plus the overlay when
    /// the working copy is what should be captured.
    pub(crate) fn resolve(&self, request: &SourceRequest<'_>) -> Result<Resolved, CliError> {
        if let Some(commit) = request.commit
            && (commit.len() < 4 || commit.len() > 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(fail(EXIT_INVALID, "--commit takes a hexadecimal commit SHA"));
        }
        let requested = request
            .repo
            .map(|repo| {
                repository_slug(repo).ok_or_else(|| fail(EXIT_INVALID, format!("`{repo}` is not a GitHub repository")))
            })
            .transpose()?;
        let remote = self.github_remote()?;
        let (remote, repository) = match (remote, requested) {
            (Some((name, slug)), requested) if requested.as_ref().is_none_or(|r| *r == slug) => (name, slug),
            // Another repository's history is not in this workspace, so only a
            // full SHA can name its source.
            (_, Some(repository)) => {
                return match request.commit {
                    Some(commit) if commit.len() == 40 && request.source == CaptureSourceKind::Remote => Ok(Resolved {
                        repository,
                        commit_sha: commit.to_ascii_lowercase(),
                        overlay: None,
                    }),
                    _ => Err(fail(
                        EXIT_INVALID,
                        "a repository other than this workspace's needs `--commit <full-sha>` and the remote source",
                    )),
                };
            }
            (_, None) => {
                return Err(fail(
                    EXIT_INVALID,
                    "this workspace has no GitHub remote; pass `--repo` and `--commit <full-sha>`",
                ));
            }
        };

        let explicit = match (request.commit, request.branch) {
            (Some(commit), _) => Some(self.commit_sha(commit)?),
            (None, Some(branch)) => Some(self.branch_sha(&remote, branch)?),
            (None, None) => None,
        };
        match request.source {
            CaptureSourceKind::Remote => {
                let commit_sha = match explicit {
                    Some(sha) => sha,
                    None => {
                        let sha = self.pushed_sha(&remote, request.run_id)?;
                        let local = self.text(&["diff", "--from", &sha, "--to", "@", "--summary"])?;
                        if !local.trim().is_empty() {
                            return Err(source_error(format!(
                                "LOCAL_CHANGES_NOT_INCLUDED: the pushed commit is {sha}, and the working copy differs \
                                 from it. Use `--source workspace` to capture the working copy, or `--commit {sha}` \
                                 to capture the pushed commit."
                            )));
                        }
                        sha
                    }
                };
                Ok(Resolved {
                    repository,
                    commit_sha,
                    overlay: None,
                })
            }
            CaptureSourceKind::Workspace => {
                let base = match explicit {
                    Some(sha) => sha,
                    None => self.fetched_base(&remote)?,
                };
                let overlay = self.snapshot(&repository, &base)?;
                Ok(Resolved {
                    repository,
                    commit_sha: base,
                    overlay,
                })
            }
        }
    }

    fn commit_sha(&self, commit: &str) -> Result<String, CliError> {
        if commit.len() == 40 {
            return Ok(commit.to_ascii_lowercase());
        }
        let revset = format!("commit_id({})", commit.to_ascii_lowercase());
        let found = self.lines(&["log", "-r", &revset, "--no-graph", "-T", "commit_id ++ \"\\n\""])?;
        match found.as_slice() {
            [sha] => Ok(sha.clone()),
            _ => Err(source_error(format!(
                "`{commit}` does not name exactly one commit in this workspace; pass the full SHA"
            ))),
        }
    }

    fn branch_sha(&self, remote: &str, branch: &str) -> Result<String, CliError> {
        if branch.is_empty() || branch.contains(['"', '\\']) || remote.contains(['"', '\\']) {
            return Err(fail(EXIT_INVALID, format!("`{branch}` is not a usable branch name")));
        }
        let found = self.remote_branch(remote, branch)?;
        match found.as_slice() {
            [sha] => Ok(sha.clone()),
            [] => Err(source_error(format!(
                "branch `{branch}` has not been fetched from `{remote}`; push it or run `jj git fetch`"
            ))),
            _ => Err(source_error(format!(
                "branch `{branch}` is conflicted on `{remote}`; run `jj git fetch` or pass `--commit`"
            ))),
        }
    }

    fn remote_branch(&self, remote: &str, branch: &str) -> Result<Vec<String>, CliError> {
        let revset = format!("remote_bookmarks(exact:\"{branch}\", remote=exact:\"{remote}\")");
        self.lines(&["log", "-r", &revset, "--no-graph", "-T", "commit_id ++ \"\\n\""])
    }

    /// The run's own pushed branch, else the only tracked branch with commits of
    /// its own behind the working copy. Never the default branch.
    fn pushed_sha(&self, remote: &str, run_id: &str) -> Result<String, CliError> {
        const ADVICE: &str = "pass `--commit <sha>` or `--branch <name>`, or use `--source workspace`";
        if remote.contains(['"', '\\']) {
            return Err(source_error(format!("unusable remote name; {ADVICE}")));
        }
        if !run_id.contains(['"', '\\'])
            && let [sha] = self.remote_branch(remote, &format!("boss/{run_id}"))?.as_slice()
        {
            return Ok(sha.clone());
        }
        let published = ["main", "master"]
            .map(|name| format!("remote_bookmarks(exact:\"{name}\", remote=exact:\"{remote}\")"))
            .join(" | ");
        let revset = format!("tracked_remote_bookmarks(remote=exact:\"{remote}\") & (::@ ~ ::(trunk() | {published}))");
        let commits = self.lines(&[
            "log",
            "-r",
            &revset,
            "--no-graph",
            "-T",
            "commit_id ++ \" \" ++ remote_bookmarks.map(|b| b.name() ++ \"@\" ++ b.remote()).join(\" \") ++ \"\\n\"",
        ])?;
        let suffix = format!("@{remote}");
        let candidates: Vec<(&str, &str)> = commits
            .iter()
            .filter_map(|line| {
                let mut fields = line.split(' ');
                let sha = fields.next()?;
                let branch = fields
                    .filter_map(|field| field.strip_suffix(&suffix))
                    .find(|name| !matches!(*name, "main" | "master"))?;
                Some((branch, sha))
            })
            .collect();
        match candidates.as_slice() {
            [(_, sha)] => Ok((*sha).to_owned()),
            [] => Err(fail(EXIT_INVALID, format!("no pushed branch to capture; {ADVICE}"))),
            many => Err(fail(
                EXIT_INVALID,
                format!(
                    "several pushed branches could be captured ({}); {ADVICE}",
                    many.iter().map(|(branch, _)| *branch).collect::<Vec<_>>().join(", ")
                ),
            )),
        }
    }

    /// The newest ancestor of the working copy that the remote is known to have.
    fn fetched_base(&self, remote: &str) -> Result<String, CliError> {
        if remote.contains(['"', '\\']) {
            return Err(source_error("unusable remote name"));
        }
        let revset = format!("heads(::@ & ::remote_bookmarks(remote=exact:\"{remote}\"))");
        let found = self.lines(&["log", "-r", &revset, "--no-graph", "-T", "commit_id ++ \"\\n\""])?;
        match found.as_slice() {
            [sha] => Ok(sha.clone()),
            [] => Err(source_error(format!(
                "no ancestor of the working copy is on `{remote}`; run `jj git fetch`"
            ))),
            _ => Err(source_error(format!(
                "the working copy has several fetched bases ({}); pass `--commit`",
                found.join(", ")
            ))),
        }
    }

    /// Encode every difference between `base` and one frozen working-copy
    /// commit. `None` when there is no difference.
    fn snapshot(&self, repository: &str, base: &str) -> Result<Option<Overlay>, CliError> {
        let frozen = self.text(&["log", "-r", "@", "--no-graph", "-T", "commit_id"])?;
        let frozen = frozen.trim();
        let listed = self.text(&[
            "--ignore-working-copy",
            "file",
            "list",
            "-r",
            frozen,
            "-T",
            "path ++ \"\\0\" ++ file_type ++ \"\\0\" ++ executable ++ \"\\0\"",
        ])?;
        let fields: Vec<&str> = listed.split_terminator('\0').collect();
        let (triples, remainder) = fields.as_chunks::<3>();
        if !remainder.is_empty() {
            return Err(source_error("jj printed a malformed file list"));
        }
        let mut tree = BTreeMap::new();
        for [path, kind, executable] in triples {
            if !matches!(*kind, "file" | "symlink") {
                return Err(source_error(format!(
                    "cannot capture `{path}`: it is a {kind} (conflicts and submodules are not supported)"
                )));
            }
            tree.insert(*path, (*kind, *executable == "true"));
        }
        let diff = self.text(&[
            "--ignore-working-copy",
            "diff",
            "--from",
            base,
            "--to",
            frozen,
            "--types",
        ])?;
        let changed =
            jj_changed_paths(&diff, |path| tree.contains_key(path)).map_err(|error| source_error(error.to_string()))?;
        if changed.is_empty() {
            return Ok(None);
        }

        let mut entries = Vec::with_capacity(changed.len());
        let mut bytes = Vec::new();
        for (path, types) in &changed {
            if types.contains(['C', 'G']) {
                return Err(source_error(format!(
                    "cannot capture `{path}`: conflicts and submodules are not supported"
                )));
            }
            // A fileset literal rooted at the workspace; JSON quoting matches
            // jj's string syntax for the characters a path can hold.
            let fileset = format!("root:{}", serde_json::to_string(path).map_err(CliError::internal)?);
            let change = match tree.get(path.as_str()) {
                None => Change::Deleted(true),
                Some(("symlink", _)) => {
                    let patch = self.text(&[
                        "--ignore-working-copy",
                        "diff",
                        "--from",
                        "root()",
                        "--to",
                        frozen,
                        "--git",
                        "--",
                        &fileset,
                    ])?;
                    Change::SymlinkTarget(
                        jj_symlink_target(&patch).map_err(|error| source_error(format!("{path}: {error}")))?,
                    )
                }
                Some((_, executable)) => {
                    let content =
                        self.output(&["--ignore-working-copy", "file", "show", "-r", frozen, "--", &fileset])?;
                    if (bytes.len() + content.len()) as u64 > MAX_OVERLAY_BYTES {
                        return Err(source_error(format!(
                            "the working-copy changes exceed {MAX_OVERLAY_BYTES} bytes; push them and capture the commit"
                        )));
                    }
                    let file = RegularFile {
                        size: content.len() as u64,
                        sha256: capture_protocol::sha256_hex(&content),
                        executable: *executable,
                    };
                    bytes.extend_from_slice(&content);
                    Change::File(file)
                }
            };
            entries.push(SourceEntry {
                path: path.clone(),
                change: Some(change),
            });
        }
        validate_entries(&entries).map_err(|error| source_error(error.to_string()))?;
        let base = PinnedSource {
            repository: repository.to_owned(),
            commit_sha: base.to_owned(),
            ..Default::default()
        };
        let digest = content_digest(&base, &entries);
        let manifest_json = encode_manifest(&SourceManifest {
            base: Some(base),
            entries,
            content_digest: digest.clone(),
        })
        .map_err(|error| source_error(error.to_string()))?;
        if manifest_json.len() > MAX_MANIFEST_BYTES {
            return Err(source_error(
                "too many changed files to describe; push them and capture the commit",
            ));
        }
        Ok(Some(Overlay {
            digest,
            manifest_json,
            bytes,
        }))
    }
}

/// Lowercase `owner/repo` from a slug or a GitHub remote URL.
fn repository_slug(value: &str) -> Option<String> {
    if let Some(slug) = git_utils::repo_slug::parse_github_slug(value) {
        return Some(slug.to_ascii_lowercase());
    }
    let (owner, repo) = value.trim().trim_end_matches(".git").split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.starts_with('-')
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    (valid(owner) && valid(repo)).then(|| format!("{owner}/{repo}").to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::repository_slug;

    #[test]
    fn repository_accepts_slugs_and_github_urls_only() {
        for value in [
            "Acme/Widgets",
            "git@github.com:acme/widgets.git",
            "https://github.com/acme/widgets",
        ] {
            assert_eq!(repository_slug(value).as_deref(), Some("acme/widgets"), "{value}");
        }
        for value in ["widgets", "../widgets", "a/b/c", "https://example.com/acme/widgets"] {
            assert_eq!(repository_slug(value), None, "{value}");
        }
    }
}
