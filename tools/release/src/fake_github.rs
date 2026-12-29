//! A stand-in for GitHub's releases API, for tests.
//!
//! It answers the `gh api` calls the release tool makes by what they ask, not
//! by their order, and keeps the state they change. It also reproduces the one
//! behaviour of the real API that broke releases: a draft release whose edit
//! does not name `tag_name` is detached from its tag, and GitHub reports its
//! tag as `untagged-<hash>` from then on.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::{Command, CommandOutput, CommandRunner, RunnerError};

/// The time the fake reports, so claims in notes are predictable.
pub(crate) const NOW: u64 = 1_800_000_000;

type Reply = std::result::Result<CommandOutput, RunnerError>;

#[derive(Debug, Clone)]
pub(crate) struct FakeAsset {
    pub id: u64,
    pub name: String,
    pub bytes: Vec<u8>,
    pub state: &'static str,
    pub created_at: &'static str,
    pub updated_at: &'static str,
}

#[derive(Debug, Clone)]
pub(crate) struct FakeRelease {
    pub id: u64,
    pub tag_name: String,
    pub name: String,
    pub draft: bool,
    pub body: String,
    pub target_commitish: String,
    pub assets: Vec<FakeAsset>,
}

/// A change made to the releases at a chosen moment.
type Hook = Box<dyn Fn(&FakeGitHub)>;

pub(crate) struct FakeGitHub {
    repo: String,
    releases: RefCell<Vec<FakeRelease>>,
    next_asset_id: Cell<u64>,
    /// Releases, by id, that turn out to be published when read by id.
    published_meanwhile: Vec<u64>,
    /// Releases, by id, whose notes differ when read by id from what the
    /// release list reported.
    claimed_meanwhile: Vec<(u64, String)>,
    /// Releases, by id, whose notes change after the first read by id, as when
    /// another run claims a draft partway through this one.
    claimed_after_first_read: Vec<(u64, String)>,
    reads_by_id: RefCell<Vec<u64>>,
    /// Command lines, by their start, that fail, and how many times more.
    failing: RefCell<Vec<(String, usize)>>,
    /// Uploads, still to come, that GitHub stores with a stray extra byte.
    corrupt_uploads: Cell<usize>,
    /// Names of assets for which GitHub reports no digest.
    digestless: RefCell<Vec<String>>,
    /// Assets whose reported size is overridden, by name.
    misreported_sizes: RefCell<Vec<(String, u64)>>,
    calls: RefCell<Vec<String>>,
    sleeps: RefCell<Vec<Duration>>,
    /// Edits sent to releases: the release id and what the edit contained.
    edits: RefCell<Vec<(u64, serde_json::Value)>>,
    /// Something that happens to the releases once the first checksum sidecar
    /// has been read, as another run's upload or edit would.
    during_first_sidecar_read: RefCell<Option<Hook>>,
    /// The same, once the first asset upload arrives.
    during_first_upload: RefCell<Option<Hook>>,
    /// Detach every edited draft, whatever the edit says, as a GitHub that
    /// does not honour `tag_name` would.
    detaches_every_edit: Cell<bool>,
    detaches_publish_edit: Cell<bool>,
    /// Public R2 URLs served by `fetch_public_bytes` and `download_public_file`.
    public_objects: RefCell<HashMap<String, Vec<u8>>>,
    /// Public R2 URLs that return a transport/HTTP error instead of 404/200.
    public_failures: RefCell<HashMap<String, String>>,
    /// Recorded Buildkite annotations: `(style, context, message)`.
    annotations: RefCell<Vec<(String, String, String)>>,
}

impl FakeGitHub {
    pub(crate) fn new(repo: &str) -> Self {
        Self {
            repo: repo.to_owned(),
            releases: RefCell::new(Vec::new()),
            next_asset_id: Cell::new(1000),
            published_meanwhile: Vec::new(),
            claimed_meanwhile: Vec::new(),
            claimed_after_first_read: Vec::new(),
            reads_by_id: RefCell::new(Vec::new()),
            failing: RefCell::new(Vec::new()),
            corrupt_uploads: Cell::new(0),
            digestless: RefCell::new(Vec::new()),
            misreported_sizes: RefCell::new(Vec::new()),
            calls: RefCell::new(Vec::new()),
            sleeps: RefCell::new(Vec::new()),
            edits: RefCell::new(Vec::new()),
            during_first_sidecar_read: RefCell::new(None),
            during_first_upload: RefCell::new(None),
            detaches_every_edit: Cell::new(false),
            detaches_publish_edit: Cell::new(false),
            public_objects: RefCell::new(HashMap::new()),
            public_failures: RefCell::new(HashMap::new()),
            annotations: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn set_public_object(&self, url: &str, bytes: impl Into<Vec<u8>>) {
        self.public_objects.borrow_mut().insert(url.to_owned(), bytes.into());
    }

    pub(crate) fn fail_public_url(&self, url: &str, message: &str) {
        self.public_failures
            .borrow_mut()
            .insert(url.to_owned(), message.to_owned());
    }

    pub(crate) fn annotations(&self) -> Vec<(String, String, String)> {
        self.annotations.borrow().clone()
    }

    /// Runs `change` once the first checksum sidecar has been served.
    pub(crate) fn during_first_sidecar_read(self, change: impl Fn(&FakeGitHub) + 'static) -> Self {
        *self.during_first_sidecar_read.borrow_mut() = Some(Box::new(change));
        self
    }

    /// Runs `change` once the first asset upload arrives.
    pub(crate) fn during_first_upload(self, change: impl Fn(&FakeGitHub) + 'static) -> Self {
        *self.during_first_upload.borrow_mut() = Some(Box::new(change));
        self
    }

    /// From now on, every edit leaves the release untagged, whatever it sends.
    pub(crate) fn detach_every_edit(&self) {
        self.detaches_every_edit.set(true);
    }

    pub(crate) fn detach_publish_edit(&self) {
        self.detaches_publish_edit.set(true);
    }

    /// Replaces the notes of a release without it being an edit by the tool.
    pub(crate) fn set_body(&self, id: u64, body: &str) {
        let mut releases = self.releases.borrow_mut();
        let release = releases.iter_mut().find(|release| release.id == id).expect("release");
        release.body = body.to_owned();
    }

    pub(crate) fn add_release(&self, release: FakeRelease) {
        self.releases.borrow_mut().push(release);
    }

    /// A release with no assets.
    pub(crate) fn release(id: u64, tag: &str, name: &str, draft: bool, body: &str) -> FakeRelease {
        FakeRelease {
            id,
            tag_name: tag.to_owned(),
            name: name.to_owned(),
            draft,
            body: body.to_owned(),
            target_commitish: "main".to_owned(),
            assets: Vec::new(),
        }
    }

    pub(crate) fn published_meanwhile(mut self, id: u64) -> Self {
        self.published_meanwhile.push(id);
        self
    }

    pub(crate) fn claimed_meanwhile(mut self, id: u64, notes: String) -> Self {
        self.claimed_meanwhile.push((id, notes));
        self
    }

    pub(crate) fn claimed_after_first_read(mut self, id: u64, notes: String) -> Self {
        self.claimed_after_first_read.push((id, notes));
        self
    }

    /// Makes commands whose line starts with `command_line` fail `times` times.
    pub(crate) fn fail(&self, command_line: &str, times: usize) {
        self.failing.borrow_mut().push((command_line.to_owned(), times));
    }

    /// Makes the next `count` uploads be stored with an extra byte.
    pub(crate) fn corrupt_uploads(&self, count: usize) {
        self.corrupt_uploads.set(count);
    }

    /// Makes GitHub report `size` bytes for the asset called `name`, whatever it holds.
    pub(crate) fn misreport_size(&self, name: &str, size: u64) {
        self.misreported_sizes.borrow_mut().push((name.to_owned(), size));
    }

    /// Makes GitHub report no digest for the asset called `name`.
    pub(crate) fn hide_digest(&self, name: &str) {
        self.digestless.borrow_mut().push(name.to_owned());
    }

    /// Puts an asset on a release, as an upload would.
    pub(crate) fn add_asset(&self, release_id: u64, name: &str, bytes: &[u8]) {
        self.add_asset_with_state(release_id, name, bytes, "uploaded");
    }

    /// Puts an incomplete (`starter`) asset on a release, as an interrupted
    /// upload leaves behind. Omitted from release views but visible via the
    /// dedicated assets endpoint.
    pub(crate) fn add_incomplete_asset(&self, release_id: u64, name: &str, bytes: &[u8]) {
        self.add_asset_with_state(release_id, name, bytes, "starter");
    }

    fn add_asset_with_state(&self, release_id: u64, name: &str, bytes: &[u8], state: &'static str) {
        let id = self.next_asset_id.get();
        self.next_asset_id.set(id + 1);
        let mut releases = self.releases.borrow_mut();
        let release = releases
            .iter_mut()
            .find(|release| release.id == release_id)
            .expect("release to add an asset to");
        release.assets.retain(|asset| asset.name != name);
        release.assets.push(FakeAsset {
            id,
            name: name.to_owned(),
            bytes: bytes.to_vec(),
            state,
            created_at: "2026-12-11T02:11:51Z",
            updated_at: "2026-12-11T02:11:51Z",
        });
    }

    /// Puts an asset on a release together with a sidecar that matches it.
    pub(crate) fn add_verified_asset(&self, release_id: u64, name: &str, bytes: &[u8]) {
        use sha2::{Digest, Sha256};
        self.add_asset(release_id, name, bytes);
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let sidecar = format!("{:x}  {name}\n", hasher.finalize());
        self.add_asset(release_id, &format!("{name}.sha256"), sidecar.as_bytes());
    }

    pub(crate) fn release_by_id(&self, id: u64) -> Option<FakeRelease> {
        self.releases.borrow().iter().find(|release| release.id == id).cloned()
    }

    pub(crate) fn releases(&self) -> Vec<FakeRelease> {
        self.releases.borrow().clone()
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    pub(crate) fn ran(&self, command_line: &str) -> bool {
        self.calls.borrow().iter().any(|call| call.starts_with(command_line))
    }

    pub(crate) fn count(&self, command_line: &str) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with(command_line))
            .count()
    }

    pub(crate) fn sleeps(&self) -> Vec<Duration> {
        self.sleeps.borrow().clone()
    }

    /// The edits sent to release `id`, oldest first.
    pub(crate) fn edits_of(&self, id: u64) -> Vec<serde_json::Value> {
        self.edits
            .borrow()
            .iter()
            .filter(|(edited, _)| *edited == id)
            .map(|(_, edit)| edit.clone())
            .collect()
    }

    /// The notes of the last edit that wrote notes to release `id`.
    pub(crate) fn notes_written_to(&self, id: u64) -> Option<String> {
        self.edits_of(id)
            .iter()
            .rev()
            .find_map(|edit| edit["body"].as_str().map(str::to_owned))
    }

    pub(crate) fn is_published(&self, id: u64) -> bool {
        self.release_by_id(id).is_some_and(|release| !release.draft)
    }

    fn asset_json(&self, asset: &FakeAsset) -> serde_json::Value {
        use sha2::{Digest, Sha256};
        serde_json::json!({
            "id": asset.id,
            "name": asset.name,
            "url": format!("https://api.github.com/repos/{}/releases/assets/{}", self.repo, asset.id),
            // Draft edits can regenerate this URL without replacing the asset.
            "browser_download_url": format!("https://github.com/{}/releases/download/untagged-{}/{}", self.repo, self.edits.borrow().len(), asset.name),
            "size": self
                .misreported_sizes
                .borrow()
                .iter()
                .find(|(name, _)| *name == asset.name)
                .map_or(asset.bytes.len() as u64, |(_, size)| *size),
            "created_at": asset.created_at,
            "updated_at": asset.updated_at,
            "state": asset.state,
            "digest": if self.digestless.borrow().contains(&asset.name) {
                serde_json::Value::Null
            } else {
                format!("sha256:{:x}", Sha256::digest(&asset.bytes)).into()
            },
        })
    }

    fn release_json(&self, release: &FakeRelease) -> serde_json::Value {
        serde_json::json!({
            "id": release.id,
            "tag_name": release.tag_name,
            "name": release.name,
            "draft": release.draft,
            "published_at": if release.draft { None } else { Some("2026-12-15T00:00:00Z") },
            "body": release.body,
            "target_commitish": release.target_commitish,
            "assets": release
                .assets
                .iter()
                .filter(|asset| asset.state == "uploaded")
                .map(|asset| self.asset_json(asset))
                .collect::<Vec<_>>(),
        })
    }

    fn all_assets_json(&self, release: &FakeRelease) -> serde_json::Value {
        serde_json::Value::Array(release.assets.iter().map(|asset| self.asset_json(asset)).collect())
    }

    /// The release as a read by id sees it, which is how the tool notices
    /// what changed since it read the release list.
    fn release_now(&self, id: u64) -> Option<serde_json::Value> {
        let mut release = self.releases.borrow().iter().find(|release| release.id == id)?.clone();
        if self.published_meanwhile.contains(&id) {
            release.draft = false;
        }
        if let Some((_, notes)) = self.claimed_meanwhile.iter().find(|(release, _)| *release == id) {
            release.body = notes.clone();
        }
        let earlier_reads = {
            let mut reads = self.reads_by_id.borrow_mut();
            let earlier = reads.iter().filter(|read| **read == id).count();
            reads.push(id);
            earlier
        };
        if earlier_reads > 0
            && let Some((_, notes)) = self.claimed_after_first_read.iter().find(|(release, _)| *release == id)
        {
            release.body = notes.clone();
        }
        Some(self.release_json(&release))
    }

    fn edit_release(&self, id: u64, edit: &serde_json::Value) -> Reply {
        self.edits.borrow_mut().push((id, edit.clone()));
        let mut releases = self.releases.borrow_mut();
        let Some(release) = releases.iter_mut().find(|release| release.id == id) else {
            return fails("Not Found (HTTP 404)");
        };
        if let Some(body) = edit["body"].as_str() {
            release.body = body.to_owned();
        }
        if let Some(target) = edit["target_commitish"].as_str() {
            release.target_commitish = target.to_owned();
        }
        match edit["tag_name"].as_str() {
            Some(_)
                if self.detaches_every_edit.get() || (self.detaches_publish_edit.get() && edit["draft"] == false) =>
            {
                release.tag_name = format!("untagged-{:012x}", release.id * 0x9e37_79b9);
            }
            Some(tag) => release.tag_name = tag.to_owned(),
            // The behaviour the release tool must never trigger.
            None if release.draft => release.tag_name = format!("untagged-{:012x}", release.id * 0x9e37_79b9),
            None => {}
        }
        if let Some(make_latest) = edit.get("make_latest") {
            let valid = matches!(make_latest.as_str(), Some("true" | "false" | "legacy"));
            if !valid {
                return fails("Validation Failed: make_latest must be \"true\", \"false\", or \"legacy\" (HTTP 422)");
            }
        }
        if let Some(draft) = edit["draft"].as_bool() {
            release.draft = draft;
        }
        ok(&self.release_json(release).to_string())
    }

    fn record(&self, line: String) -> bool {
        self.calls.borrow_mut().push(line.clone());
        {
            let mut failing = self.failing.borrow_mut();
            if let Some((_, times)) = failing
                .iter_mut()
                .find(|(start, times)| *times > 0 && line.starts_with(start))
            {
                *times -= 1;
                return false;
            }
        }
        true
    }

    fn handle_upload(&self, request: &crate::http_upload::UploadRequest) -> Reply {
        let upload_prefix = format!("https://uploads.github.com/repos/{}/releases/", self.repo);
        let url = &request.url;
        let file = &request.source;
        assert!(url.starts_with(&upload_prefix));
        let change = self.during_first_upload.borrow_mut().take();
        if let Some(change) = change {
            change(self);
        }
        let rest = &url[upload_prefix.len()..];
        let Some((id, name)) = rest.split_once("/assets?name=") else {
            return fails("Not Found (HTTP 404)");
        };
        let Ok(id) = id.parse::<u64>() else {
            return fails("Not Found (HTTP 404)");
        };
        if self.release_by_id(id).is_none() {
            return fails("Not Found (HTTP 404)");
        }
        if self
            .release_by_id(id)
            .is_some_and(|release| release.assets.iter().any(|asset| asset.name == name))
        {
            return fails("Validation Failed: already_exists (HTTP 422)");
        }
        let mut bytes = std::fs::read(file).expect("read the upload");
        if self.corrupt_uploads.get() > 0 {
            self.corrupt_uploads.set(self.corrupt_uploads.get() - 1);
            bytes.push(0);
        }
        self.add_asset(id, name, &bytes);
        // A zip takes time to upload; its sidecar is uploaded afterwards.
        let mut releases = self.releases.borrow_mut();
        let asset = releases
            .iter_mut()
            .find(|release| release.id == id)
            .expect("release")
            .assets
            .last_mut()
            .expect("uploaded asset");
        if name.ends_with(".sha256") {
            asset.created_at = "2026-12-11T02:12:08Z";
            asset.updated_at = asset.created_at;
        } else {
            asset.updated_at = "2026-12-11T02:12:06Z";
        }
        ok("{}")
    }

    fn handle(&self, args: &[&str]) -> Reply {
        let list = format!("repos/{}/releases", self.repo);
        let release_prefix = format!("repos/{}/releases/", self.repo);
        match args {
            ["api", path, rest @ ..] if *path == list && !rest.contains(&"PATCH") => {
                let releases = self.releases.borrow();
                // Newest first, as GitHub lists them.
                let mut listed = releases.iter().collect::<Vec<_>>();
                listed.sort_by_key(|release| std::cmp::Reverse(release.id));
                let listed = listed
                    .into_iter()
                    .map(|release| self.release_json(release))
                    .collect::<Vec<_>>();
                ok(&serde_json::Value::Array(listed).to_string())
            }
            ["api", path, "--paginate", "--slurp"] if path.starts_with(&release_prefix) => {
                let id = path[release_prefix.len()..]
                    .strip_suffix("/assets?per_page=100")
                    .and_then(|id| id.parse::<u64>().ok());
                let assets = id.and_then(|id| {
                    self.releases
                        .borrow()
                        .iter()
                        .find(|release| release.id == id)
                        .map(|release| self.all_assets_json(release))
                });
                match assets {
                    Some(assets) => ok(&serde_json::json!([assets]).to_string()),
                    None => fails("Not Found (HTTP 404)"),
                }
            }
            ["api", path] if path.starts_with(&release_prefix) && !path.contains("/assets/") => {
                match path[release_prefix.len()..]
                    .parse()
                    .ok()
                    .and_then(|id| self.release_now(id))
                {
                    Some(release) => ok(&release.to_string()),
                    None => fails("Not Found (HTTP 404)"),
                }
            }
            ["api", "-H", "Accept: application/octet-stream", path]
                if path.starts_with(&format!("{release_prefix}assets/")) =>
            {
                let Ok(asset_id) = path[release_prefix.len() + "assets/".len()..].parse::<u64>() else {
                    return fails("Not Found (HTTP 404)");
                };
                let asset = self
                    .releases
                    .borrow()
                    .iter()
                    .flat_map(|release| release.assets.iter())
                    .find(|asset| asset.id == asset_id)
                    .cloned();
                let Some(asset) = asset else {
                    return fails("Not Found (HTTP 404)");
                };
                let reply = ok(&String::from_utf8_lossy(&asset.bytes));
                // After the sidecar is served, so the pair being verified was read whole.
                if asset.name.ends_with(".sha256") {
                    let change = self.during_first_sidecar_read.borrow_mut().take();
                    if let Some(change) = change {
                        change(self);
                    }
                }
                reply
            }
            ["api", "-X", "PATCH", path, "--input", file] if path.starts_with(&release_prefix) => {
                let Ok(id) = path[release_prefix.len()..].parse() else {
                    return fails("Not Found (HTTP 404)");
                };
                let edit: serde_json::Value =
                    serde_json::from_str(&std::fs::read_to_string(file).expect("read the edit")).expect("edit json");
                self.edit_release(id, &edit)
            }
            ["api", "-X", "DELETE", path] if path.starts_with(&format!("{release_prefix}assets/")) => {
                let Ok(asset_id) = path[release_prefix.len() + "assets/".len()..].parse::<u64>() else {
                    return fails("Not Found (HTTP 404)");
                };
                for release in self.releases.borrow_mut().iter_mut() {
                    release.assets.retain(|asset| asset.id != asset_id);
                }
                ok("")
            }
            ["api", "-X", "DELETE", path] if path.starts_with(&release_prefix) => {
                let Ok(id) = path[release_prefix.len()..].parse::<u64>() else {
                    return fails("Not Found (HTTP 404)");
                };
                self.releases.borrow_mut().retain(|release| release.id != id);
                ok("")
            }
            ["auth", "token"] => ok("fixture-token\n"),
            _ => panic!(
                "the fake GitHub was asked something it has no answer for: gh {}",
                args.join(" ")
            ),
        }
    }
}

pub(crate) fn ok(stdout: &str) -> Reply {
    Ok(CommandOutput {
        success: true,
        stdout: stdout.to_owned(),
        stderr: String::new(),
    })
}

pub(crate) fn fails(stderr: &str) -> Reply {
    Ok(CommandOutput {
        success: false,
        stdout: String::new(),
        stderr: stderr.to_owned(),
    })
}

impl CommandRunner for FakeGitHub {
    fn upload_file(&self, request: &crate::http_upload::UploadRequest) -> Result<(), RunnerError> {
        if !self.record(format!("HTTP POST {}", request.url)) {
            return Err(RunnerError::new("scripted upload failure (HTTP 502)"));
        }
        let output = self.handle_upload(request)?;
        if output.success {
            Ok(())
        } else {
            Err(RunnerError::new(output.stderr))
        }
    }

    fn fetch_public_bytes(&self, url: &str) -> Result<Option<Vec<u8>>, RunnerError> {
        if !self.record(format!("HTTP GET {url}")) {
            return Err(RunnerError::new("scripted public read failure"));
        }
        if let Some(error) = self.public_failures.borrow().get(url) {
            return Err(RunnerError::new(error.clone()));
        }
        Ok(self.public_objects.borrow().get(url).cloned())
    }

    fn download_public_file(&self, url: &str, dest: &std::path::Path, expected_size: u64) -> Result<(), RunnerError> {
        if !self.record(format!("HTTP DOWNLOAD {url}")) {
            return Err(RunnerError::new("scripted public download failure"));
        }
        if let Some(error) = self.public_failures.borrow().get(url) {
            return Err(RunnerError::new(error.clone()));
        }
        let Some(bytes) = self.public_objects.borrow().get(url).cloned() else {
            return Err(RunnerError::new(format!("public R2 GET {url} returned HTTP 404")));
        };
        if bytes.len() as u64 != expected_size {
            return Err(RunnerError::new(format!(
                "R2 reported Content-Length {} bytes for {url}, expected {expected_size}",
                bytes.len()
            )));
        }
        std::fs::write(dest, &bytes).map_err(|error| RunnerError::new(format!("write download: {error}")))
    }
}

impl release_process::CommandRunner for FakeGitHub {
    fn run(&self, command: &Command) -> Reply {
        let line = std::iter::once(command.program.as_str())
            .chain(command.args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ");
        if !self.record(line.clone()) {
            return fails("scripted failure (HTTP 502)");
        }
        if command.program == "buildkite-agent" {
            let args: Vec<&str> = command.args.iter().map(String::as_str).collect();
            if let ["annotate", message, "--style", style, "--context", context] = args.as_slice() {
                self.annotations
                    .borrow_mut()
                    .push(((*style).to_owned(), (*context).to_owned(), (*message).to_owned()));
                return ok("");
            }
            return ok("");
        }
        assert_eq!(command.program, "gh", "the fake GitHub only answers gh: {line}");
        let args = command.args.iter().map(String::as_str).collect::<Vec<_>>();
        self.handle(&args)
    }

    fn sleep(&self, duration: Duration) {
        self.sleeps.borrow_mut().push(duration);
    }

    fn now(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(NOW)
    }
}
