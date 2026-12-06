use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::app::RepobinError;
use crate::bazel::BazelAdapter;
use crate::build_env::compute_env_key;
use crate::cache::cache_root_from_env;
use crate::config::RepoConfig;
use crate::dispatch_cache::{self, CACHE_VERSION};

const TRACE_ENV: &str = "REPOBIN_TRACE";
/// Bound on lock/recompute rounds when inputs change while waiting for a lock.
const MAX_LOCK_KEY_RETRIES: usize = 4;
const NO_CACHE_ENV: &str = "REPOBIN_NO_DISPATCH_CACHE";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchPlan {
    pub repo_root: PathBuf,
    pub tool_name: String,
    pub target: String,
    pub executable_path: PathBuf,
    pub original_cwd: PathBuf,
    pub forwarded_args: Vec<OsString>,
}

#[cfg(test)]
pub fn prepare_dispatch_from_repo_config<B: BazelAdapter>(
    bazel: &B,
    repo_config: RepoConfig,
    cwd: &Path,
    tool_name: &str,
    forwarded_args: &[OsString],
) -> Result<DispatchPlan, RepobinError> {
    prepare_dispatch_from_repo_config_with_options(bazel, repo_config, cwd, tool_name, forwarded_args, false)
}

pub fn prepare_dispatch_from_repo_config_with_options<B: BazelAdapter>(
    bazel: &B,
    repo_config: RepoConfig,
    cwd: &Path,
    tool_name: &str,
    forwarded_args: &[OsString],
    force_rebuild: bool,
) -> Result<DispatchPlan, RepobinError> {
    let tool = repo_config
        .config
        .tools
        .get(tool_name)
        .ok_or_else(|| RepobinError::ToolNotConfigured {
            tool: tool_name.to_string(),
            config_path: repo_config.config_path.clone(),
        })?;

    let cache_root = effective_cache_root();
    plan_from_target_with_options(
        bazel,
        cache_root.as_deref(),
        &repo_config.repo_root,
        tool_name,
        &tool.target,
        cwd,
        forwarded_args,
        force_rebuild,
    )
}

#[cfg(test)]
pub(crate) fn plan_from_target<B: BazelAdapter>(
    bazel: &B,
    cache_root: Option<&Path>,
    repo_root: &Path,
    tool_name: &str,
    target: &str,
    cwd: &Path,
    forwarded_args: &[OsString],
) -> Result<DispatchPlan, RepobinError> {
    plan_from_target_with_options(
        bazel,
        cache_root,
        repo_root,
        tool_name,
        target,
        cwd,
        forwarded_args,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_from_target_with_options<B: BazelAdapter>(
    bazel: &B,
    cache_root: Option<&Path>,
    repo_root: &Path,
    tool_name: &str,
    target: &str,
    cwd: &Path,
    forwarded_args: &[OsString],
    force_rebuild: bool,
) -> Result<DispatchPlan, RepobinError> {
    let build_flags = bazel.build_flags();
    let startup_flags = bazel.startup_flags();
    let compute_key =
        || cache_root.and_then(|_| compute_env_key(CACHE_VERSION, repo_root, target, &build_flags, &startup_flags));
    let mut reported_missing = false;
    let mut hit = |key: Option<&str>, stage: &str| -> Option<DispatchPlan> {
        if force_rebuild {
            return None;
        }
        let (root, key) = (cache_root?, key?);
        let executable_path = match dispatch_cache::lookup_outcome_in(root, repo_root, target, key) {
            dispatch_cache::LookupOutcome::Hit(path) => path,
            dispatch_cache::LookupOutcome::MissingCachedBinary { path } => {
                if !reported_missing && !crate::app::args_request_json(forwarded_args) {
                    reported_missing = true;
                    let mut stderr = std::io::stderr().lock();
                    let _ = writeln!(
                        stderr,
                        "repobin: cached executable for `{target}` at `{}` is missing or not executable; rebuilding with Bazel...",
                        path.display()
                    );
                }
                return None;
            }
            dispatch_cache::LookupOutcome::Miss => return None,
        };
        trace(format_args!(
            "dispatch-cache {stage} target={target} repo_root={}",
            repo_root.display()
        ));
        Some(DispatchPlan {
            repo_root: repo_root.to_path_buf(),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
            executable_path,
            original_cwd: cwd.to_path_buf(),
            forwarded_args: forwarded_args.to_vec(),
        })
    };

    let mut env_key_pre = compute_key();
    if let Some(plan) = hit(env_key_pre.as_deref(), "hit") {
        return Ok(plan);
    }

    // Single-flight cold misses per (env_key, checkout) so concurrent
    // invocations from one checkout share one Bazel build, while different
    // targets and different checkouts never wait on each other here. The key
    // is recomputed after the lock is acquired because inputs may have changed
    // while waiting; if it moved, the held lock no longer guards the key we
    // would build under, so release it and lock the new key instead.
    let mut _build_lock = None;
    for attempt in 0..=MAX_LOCK_KEY_RETRIES {
        let Some(root) = cache_root else { break };
        let Some(key) = env_key_pre.clone() else { break };
        _build_lock = Some(dispatch_cache::acquire_build_lock(
            root,
            &dispatch_cache::build_lock_id(&key, repo_root),
            target,
        )?);
        let key_after_lock = compute_key();
        if key_after_lock.as_deref() == Some(key.as_str()) {
            break;
        }
        trace(format_args!(
            "dispatch-cache env key changed while waiting for build lock of {target} (attempt {attempt})"
        ));
        _build_lock = None;
        env_key_pre = key_after_lock;
        if attempt == MAX_LOCK_KEY_RETRIES {
            // Inputs keep moving: build, but never publish under an unlocked key.
            env_key_pre = None;
        } else if let Some(plan) = hit(env_key_pre.as_deref(), "hit-after-lock") {
            return Ok(plan);
        }
    }
    if let Some(plan) = hit(env_key_pre.as_deref(), "hit-after-lock") {
        return Ok(plan);
    }

    // Outside CI every checkout builds into one shared per-repo output base, so
    // the build -> resolve -> publish sequence must be exclusive per output
    // base (Bazel only serialises its own commands, not that sequence). A
    // sibling that held it may have just published our content key.
    let _output_base_lock = match (cache_root, bazel.shared_output_base(repo_root)) {
        (Some(root), Some(output_base)) => {
            let lock = dispatch_cache::acquire_output_base_lock(root, &output_base, target)?;
            if let Some(plan) = hit(env_key_pre.as_deref(), "hit-after-output-base-lock") {
                return Ok(plan);
            }
            Some(lock)
        }
        _ => None,
    };

    // Snapshot the full input set (normalized source closure, witness hashes,
    // and glob directory listings) *before* invoking Bazel so we can re-query
    // and verify neither the dependency closure nor any input mutated mid-build
    // before publishing into the shared cache.
    let pre_snapshot = if cache_root.is_some() && env_key_pre.is_some() {
        match bazel.resolve_source_files(repo_root, target) {
            Ok(source_files) => {
                let closure = dispatch_cache::normalize_source_closure(repo_root, &source_files);
                let collected = dispatch_cache::collect_witnesses_and_globs(repo_root, target, &source_files);
                closure.zip(collected)
            }
            Err(error) => {
                trace(format_args!(
                    "dispatch-cache pre-build source query failed, skipping cache record: {error}"
                ));
                None
            }
        }
    } else {
        None
    };

    trace(format_args!(
        "dispatch-cache miss target={target} repo_root={} (running bazel build + cquery)",
        repo_root.display()
    ));
    bazel.build(repo_root, target)?;
    let mut executable_path = bazel.resolve_executable(repo_root, target)?;

    if let (Some(root), Some(key_pre), Some((closure_pre, inputs_pre))) =
        (cache_root, env_key_pre.as_deref(), pre_snapshot)
    {
        let env_key_post = compute_env_key(CACHE_VERSION, repo_root, target, &build_flags, &startup_flags);
        let post_snapshot = match bazel.resolve_source_files(repo_root, target) {
            Ok(source_files_post) => {
                let closure_post = dispatch_cache::normalize_source_closure(repo_root, &source_files_post);
                let inputs_post = dispatch_cache::collect_witnesses_and_globs(repo_root, target, &source_files_post);
                closure_post.zip(inputs_post)
            }
            Err(error) => {
                trace(format_args!(
                    "dispatch-cache post-build source query failed, skipping cache record: {error}"
                ));
                None
            }
        };
        let post_matches = matches!(
            &post_snapshot,
            Some((closure_post, inputs_post)) if closure_post == &closure_pre && inputs_post == &inputs_pre
        );
        if env_key_post.as_deref() == Some(key_pre) && post_matches {
            match dispatch_cache::record_snapshot_in(root, target, key_pre, &executable_path, &inputs_pre) {
                Ok(Some(cached_path)) => {
                    executable_path = cached_path;
                }
                Ok(None) => {}
                Err(error) => {
                    trace(format_args!("dispatch-cache record failed: {error}"));
                }
            }
        } else {
            trace(format_args!(
                "dispatch-cache inputs or dependency closure changed during build of {target}; running fresh binary without caching"
            ));
        }
    }

    Ok(DispatchPlan {
        repo_root: repo_root.to_path_buf(),
        tool_name: tool_name.to_string(),
        target: target.to_string(),
        executable_path,
        original_cwd: cwd.to_path_buf(),
        forwarded_args: forwarded_args.to_vec(),
    })
}

fn effective_cache_root() -> Option<PathBuf> {
    if env::var_os(NO_CACHE_ENV).is_some() {
        return None;
    }
    cache_root_from_env().ok()
}

fn trace(args: std::fmt::Arguments<'_>) {
    if env::var_os(TRACE_ENV).is_none() {
        return;
    }
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "repobin: {args}");
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    use tempfile::TempDir;

    use crate::bazel::BazelAdapter;
    use crate::config::{Config, RepoConfig, ToolConfig};

    use super::{plan_from_target, prepare_dispatch_from_repo_config};

    #[derive(Default)]
    struct FakeBazel {
        builds: RefCell<Vec<(PathBuf, String)>>,
        queries: RefCell<Vec<(PathBuf, String)>>,
        executable: PathBuf,
        source_files: Vec<PathBuf>,
        flags: Vec<String>,
    }

    impl BazelAdapter for FakeBazel {
        fn build(&self, repo_root: &Path, target: &str) -> Result<(), crate::app::RepobinError> {
            self.builds
                .borrow_mut()
                .push((repo_root.to_path_buf(), target.to_string()));
            Ok(())
        }

        fn resolve_executable(&self, repo_root: &Path, target: &str) -> Result<PathBuf, crate::app::RepobinError> {
            self.queries
                .borrow_mut()
                .push((repo_root.to_path_buf(), target.to_string()));
            Ok(self.executable.clone())
        }

        fn resolve_source_files(
            &self,
            _repo_root: &Path,
            _target: &str,
        ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
            Ok(self.source_files.clone())
        }

        fn build_flags(&self) -> Vec<String> {
            if self.flags.is_empty() {
                vec!["--compilation_mode=opt".to_string()]
            } else {
                self.flags.clone()
            }
        }
    }

    struct UnreachableBazel;

    impl BazelAdapter for UnreachableBazel {
        fn build(&self, _repo_root: &Path, _target: &str) -> Result<(), crate::app::RepobinError> {
            panic!("warm cache hit must not spawn bazel build");
        }

        fn resolve_executable(&self, _repo_root: &Path, _target: &str) -> Result<PathBuf, crate::app::RepobinError> {
            panic!("warm cache hit must not spawn bazel cquery");
        }

        fn resolve_source_files(
            &self,
            _repo_root: &Path,
            _target: &str,
        ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
            panic!("warm cache hit must not spawn bazel query");
        }
    }

    fn sample_repo_config() -> RepoConfig {
        RepoConfig {
            repo_root: PathBuf::from("/repo"),
            config_path: PathBuf::from("/repo/REPOBIN.toml"),
            config: Config {
                version: 1,
                tools: BTreeMap::from([(
                    "boss".to_string(),
                    ToolConfig {
                        target: "//tools/boss/cli:boss".to_string(),
                    },
                )]),
                pins: BTreeMap::new(),
            },
        }
    }

    #[test]
    fn prepare_dispatch_builds_and_resolves_target() {
        let bazel = FakeBazel {
            executable: PathBuf::from("/repo/bazel-bin/tools/boss/cli/boss"),
            ..FakeBazel::default()
        };

        let plan = prepare_dispatch_from_repo_config(
            &bazel,
            sample_repo_config(),
            Path::new("/repo/subdir"),
            "boss",
            &[std::ffi::OsString::from("task"), std::ffi::OsString::from("list")],
        )
        .expect("dispatch plan");

        assert_eq!(plan.tool_name, "boss");
        assert_eq!(plan.target, "//tools/boss/cli:boss");
        assert_eq!(plan.original_cwd, Path::new("/repo/subdir"));
        assert_eq!(
            bazel.builds.borrow().as_slice(),
            &[(PathBuf::from("/repo"), "//tools/boss/cli:boss".to_string())]
        );
        assert_eq!(
            bazel.queries.borrow().as_slice(),
            &[(PathBuf::from("/repo"), "//tools/boss/cli:boss".to_string())]
        );
    }

    #[test]
    fn warm_dispatch_skips_bazel_calls_across_workspaces() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let ws_a = temp.path().join("ws-a");
        let ws_b = temp.path().join("ws-b");
        let target = "//tools/checkleft:checkleft";

        for ws in [&ws_a, &ws_b] {
            fs::create_dir_all(ws.join("tools/checkleft/src")).unwrap();
            fs::write(ws.join("Cargo.lock"), b"version = 4\n").unwrap();
            fs::write(ws.join(".bazelversion"), b"9.3.3\n").unwrap();
            fs::write(ws.join("tools/checkleft/BUILD.bazel"), b"rust_binary(...)\n").unwrap();
            fs::write(ws.join("tools/checkleft/src/main.rs"), b"fn main() {}\n").unwrap();
        }
        let exe_a = ws_a.join("bazel-bin/tools/checkleft/checkleft");
        fs::create_dir_all(exe_a.parent().unwrap()).unwrap();
        fs::write(&exe_a, b"#!/bin/sh\necho checkleft-v1\n").unwrap();

        let bazel_a = FakeBazel {
            executable: exe_a.clone(),
            source_files: vec![ws_a.join("tools/checkleft/src/main.rs")],
            ..FakeBazel::default()
        };

        let cold_plan =
            plan_from_target(&bazel_a, Some(&cache_root), &ws_a, "checkleft", target, &ws_a, &[]).expect("cold plan");
        assert!(cold_plan.executable_path.starts_with(&cache_root));
        assert_eq!(bazel_a.builds.borrow().len(), 1);
        assert_eq!(bazel_a.queries.borrow().len(), 1);

        // Warm hit in ws_a with UnreachableBazel proves zero Bazel calls.
        let warm_a = plan_from_target(
            &UnreachableBazel,
            Some(&cache_root),
            &ws_a,
            "checkleft",
            target,
            &ws_a,
            &[],
        )
        .expect("warm hit in ws_a");
        assert_eq!(warm_a.executable_path, cold_plan.executable_path);

        // Warm hit in ws_b (different workspace path, no bazel-bin) also runs zero Bazel calls.
        let warm_b = plan_from_target(
            &UnreachableBazel,
            Some(&cache_root),
            &ws_b,
            "checkleft",
            target,
            &ws_b,
            &[],
        )
        .expect("warm hit in ws_b");
        assert_eq!(warm_b.executable_path, cold_plan.executable_path);
        assert_eq!(
            fs::read(&warm_b.executable_path).unwrap(),
            b"#!/bin/sh\necho checkleft-v1\n"
        );
    }

    #[test]
    fn source_lockfile_and_flag_changes_cause_rebuild() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/checkleft:checkleft";
        let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
        let build = repo_root.join("tools/checkleft/BUILD.bazel");
        let src = repo_root.join("tools/checkleft/src/main.rs");
        let lock = repo_root.join("Cargo.lock");

        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"v1").unwrap();
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&build, b"rust_binary(...)\n").unwrap();
        fs::write(&src, b"fn main() { /* v1 */ }\n").unwrap();
        fs::write(&lock, b"version = 4\n").unwrap();

        let bazel = FakeBazel {
            executable: exe.clone(),
            source_files: vec![src.clone()],
            ..FakeBazel::default()
        };

        let p1 = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .expect("initial build");
        assert_eq!(bazel.builds.borrow().len(), 1);
        assert_eq!(fs::read(&p1.executable_path).unwrap(), b"v1");

        // 1. Source change triggers rebuild and updates cached binary.
        fs::write(&src, b"fn main() { /* v2 */ }\n").unwrap();
        fs::write(&exe, b"v2").unwrap();
        let p2 = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .expect("rebuild after source edit");
        assert_eq!(bazel.builds.borrow().len(), 2);
        assert_eq!(fs::read(&p2.executable_path).unwrap(), b"v2");

        // Warm hit right after rebuild does not invoke Bazel.
        plan_from_target(
            &UnreachableBazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .expect("warm after source rebuild");

        // 2. Lockfile change triggers rebuild.
        fs::write(&lock, b"version = 4\n# bump\n").unwrap();
        fs::write(&exe, b"v3").unwrap();
        let p3 = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .expect("rebuild after Cargo.lock edit");
        assert_eq!(bazel.builds.borrow().len(), 3);
        assert_eq!(fs::read(&p3.executable_path).unwrap(), b"v3");

        // 3. Build flag change triggers rebuild.
        fs::write(&exe, b"v4-fastbuild").unwrap();
        let fastbuild_bazel = FakeBazel {
            executable: exe,
            source_files: vec![src],
            flags: vec!["--compilation_mode=fastbuild".to_string()],
            ..FakeBazel::default()
        };
        let p4 = plan_from_target(
            &fastbuild_bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .expect("rebuild after flag change");
        assert_eq!(fastbuild_bazel.builds.borrow().len(), 1);
        assert_eq!(fs::read(&p4.executable_path).unwrap(), b"v4-fastbuild");
    }

    #[test]
    fn concurrent_workspaces_share_one_build() {
        struct CountingSlowBazel {
            builds: Arc<AtomicUsize>,
            queries: Arc<AtomicUsize>,
        }

        impl BazelAdapter for CountingSlowBazel {
            fn build(&self, repo_root: &Path, _target: &str) -> Result<(), crate::app::RepobinError> {
                self.builds.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(120));
                let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
                fs::create_dir_all(exe.parent().unwrap()).unwrap();
                fs::write(&exe, b"#!/bin/sh\necho shared-build\n").unwrap();
                Ok(())
            }

            fn shared_output_base(&self, _repo_root: &Path) -> Option<PathBuf> {
                // Non-CI: all workspaces build in one shared per-repo output base.
                Some(PathBuf::from("/shared/output-base"))
            }

            fn resolve_executable(&self, repo_root: &Path, _target: &str) -> Result<PathBuf, crate::app::RepobinError> {
                self.queries.fetch_add(1, Ordering::SeqCst);
                Ok(repo_root.join("bazel-bin/tools/checkleft/checkleft"))
            }

            fn resolve_source_files(
                &self,
                repo_root: &Path,
                _target: &str,
            ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
                Ok(vec![repo_root.join("tools/checkleft/src/main.rs")])
            }
        }

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let target = "//tools/checkleft:checkleft";
        let worker_count = 6;
        let mut workspaces = Vec::new();
        for idx in 0..worker_count {
            let ws = temp.path().join(format!("mono-agent-{idx}"));
            fs::create_dir_all(ws.join("tools/checkleft/src")).unwrap();
            fs::write(ws.join("Cargo.lock"), b"version = 4\n").unwrap();
            fs::write(ws.join(".bazelversion"), b"9.3.3\n").unwrap();
            fs::write(ws.join("tools/checkleft/BUILD.bazel"), b"rust_binary(...)\n").unwrap();
            fs::write(ws.join("tools/checkleft/src/main.rs"), b"fn main() {}\n").unwrap();
            workspaces.push(ws);
        }

        let builds = Arc::new(AtomicUsize::new(0));
        let queries = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(worker_count));

        let handles: Vec<_> = workspaces
            .into_iter()
            .map(|ws| {
                let cache_root = cache_root.clone();
                let builds = Arc::clone(&builds);
                let queries = Arc::clone(&queries);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let bazel = CountingSlowBazel { builds, queries };
                    barrier.wait();
                    plan_from_target(&bazel, Some(&cache_root), &ws, "checkleft", target, &ws, &[])
                        .expect("concurrent dispatch plan")
                })
            })
            .collect();

        let plans: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "concurrent workspaces on identical sources must share a single Bazel build"
        );
        assert_eq!(
            queries.load(Ordering::SeqCst),
            1,
            "concurrent workspaces on identical sources must share a single Bazel cquery"
        );
        for plan in &plans {
            assert_eq!(plan.executable_path, plans[0].executable_path);
            assert!(plan.executable_path.starts_with(&cache_root));
        }
    }

    #[test]
    fn concurrent_different_targets_build_in_parallel() {
        struct ParallelBazel {
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
            builds: Arc<AtomicUsize>,
        }

        impl BazelAdapter for ParallelBazel {
            fn build(&self, repo_root: &Path, target: &str) -> Result<(), crate::app::RepobinError> {
                self.builds.fetch_add(1, Ordering::SeqCst);
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(current, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(150));
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                let rel = target.trim_start_matches("//");
                let exe = repo_root.join("bazel-bin").join(rel.replace(':', "/"));
                fs::create_dir_all(exe.parent().unwrap()).unwrap();
                fs::write(&exe, format!("binary-{target}")).unwrap();
                Ok(())
            }

            fn resolve_executable(&self, repo_root: &Path, target: &str) -> Result<PathBuf, crate::app::RepobinError> {
                let rel = target.trim_start_matches("//");
                Ok(repo_root.join("bazel-bin").join(rel.replace(':', "/")))
            }

            fn resolve_source_files(
                &self,
                repo_root: &Path,
                target: &str,
            ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
                let rel = target.trim_start_matches("//");
                let pkg = rel.split(':').next().unwrap_or(rel);
                Ok(vec![repo_root.join(pkg).join("src/main.rs")])
            }

            fn build_flags(&self) -> Vec<String> {
                vec!["--compilation_mode=opt".to_string()]
            }
        }

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let targets = ["//tools/checkleft:checkleft", "//tools/cube:cube"];
        for target in targets {
            let rel = target.trim_start_matches("//");
            let pkg = rel.split(':').next().unwrap_or(rel);
            fs::create_dir_all(repo_root.join(pkg).join("src")).unwrap();
            fs::write(repo_root.join("Cargo.lock"), b"version = 4\n").unwrap();
            fs::write(repo_root.join(".bazelversion"), b"9.3.3\n").unwrap();
            fs::write(repo_root.join(pkg).join("BUILD.bazel"), b"rust_binary(...)\n").unwrap();
            fs::write(
                repo_root.join(pkg).join("src/main.rs"),
                format!("fn main() {{ /* {target} */ }}\n"),
            )
            .unwrap();
        }

        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let builds = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(targets.len()));

        let handles: Vec<_> = targets
            .into_iter()
            .map(|target| {
                let cache_root = cache_root.clone();
                let repo_root = repo_root.clone();
                let in_flight = Arc::clone(&in_flight);
                let max_in_flight = Arc::clone(&max_in_flight);
                let builds = Arc::clone(&builds);
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let bazel = ParallelBazel {
                        in_flight,
                        max_in_flight,
                        builds,
                    };
                    barrier.wait();
                    plan_from_target(&bazel, Some(&cache_root), &repo_root, "tool", target, &repo_root, &[])
                        .expect("parallel dispatch plan")
                })
            })
            .collect();

        let plans: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(
            builds.load(Ordering::SeqCst),
            2,
            "distinct targets must each run their own Bazel build"
        );
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 2,
            "distinct targets must not wait on a shared per-repo build lock; max in-flight was {}",
            max_in_flight.load(Ordering::SeqCst)
        );
        for plan in &plans {
            assert!(plan.executable_path.starts_with(&cache_root));
        }
        assert_ne!(plans[0].executable_path, plans[1].executable_path);
    }

    #[test]
    fn same_target_in_different_checkouts_builds_in_parallel_with_private_output_bases() {
        struct SlowBazel {
            in_flight: Arc<AtomicUsize>,
            max_in_flight: Arc<AtomicUsize>,
        }

        impl BazelAdapter for SlowBazel {
            fn build(&self, repo_root: &Path, _target: &str) -> Result<(), crate::app::RepobinError> {
                let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_in_flight.fetch_max(current, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(250));
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                fs::write(repo_root.join("out-bin"), fs::read(repo_root.join("main.rs")).unwrap()).unwrap();
                Ok(())
            }

            fn resolve_executable(&self, repo_root: &Path, _target: &str) -> Result<PathBuf, crate::app::RepobinError> {
                Ok(repo_root.join("out-bin"))
            }

            fn resolve_source_files(
                &self,
                repo_root: &Path,
                _target: &str,
            ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
                Ok(vec![repo_root.join("main.rs")])
            }
        }

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|name| {
                // Identical flags, lockfile and toolchain => identical env_key.
                let ws = temp.path().join(format!("ws-{name}"));
                fs::create_dir_all(&ws).unwrap();
                fs::write(ws.join("Cargo.lock"), b"version = 4\n").unwrap();
                fs::write(ws.join(".bazelversion"), b"9.3.3\n").unwrap();
                fs::write(ws.join("main.rs"), format!("source-{name}")).unwrap();
                let (cache_root, barrier) = (cache_root.clone(), Arc::clone(&barrier));
                let bazel = SlowBazel {
                    in_flight: Arc::clone(&in_flight),
                    max_in_flight: Arc::clone(&max_in_flight),
                };
                thread::spawn(move || {
                    barrier.wait();
                    plan_from_target(&bazel, Some(&cache_root), &ws, "tool", "//t:t", &ws, &[]).unwrap()
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            max_in_flight.load(Ordering::SeqCst) >= 2,
            "checkouts with different sources and the same env_key must not share a build lock"
        );
    }

    #[test]
    fn shared_output_base_builds_publish_their_own_binary() {
        /// Models the non-CI configuration: every checkout builds into the same
        /// output tree, so the executable path is shared and a concurrent
        /// build by another checkout overwrites it.
        struct SharedOutputBazel {
            output_base: PathBuf,
            exe: PathBuf,
        }

        impl BazelAdapter for SharedOutputBazel {
            fn build(&self, repo_root: &Path, _target: &str) -> Result<(), crate::app::RepobinError> {
                let src = fs::read(repo_root.join("tools/checkleft/src/main.rs")).unwrap();
                fs::write(&self.exe, src).unwrap();
                // Widen the window in which a sibling can overwrite the output.
                thread::sleep(Duration::from_millis(200));
                Ok(())
            }

            fn resolve_executable(
                &self,
                _repo_root: &Path,
                _target: &str,
            ) -> Result<PathBuf, crate::app::RepobinError> {
                Ok(self.exe.clone())
            }

            fn resolve_source_files(
                &self,
                repo_root: &Path,
                _target: &str,
            ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
                Ok(vec![repo_root.join("tools/checkleft/src/main.rs")])
            }

            fn build_flags(&self) -> Vec<String> {
                vec!["--compilation_mode=opt".to_string()]
            }

            fn shared_output_base(&self, _repo_root: &Path) -> Option<PathBuf> {
                Some(self.output_base.clone())
            }
        }

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let output_base = temp.path().join("output-base");
        let exe = temp.path().join("shared-out-checkleft");
        let target = "//tools/checkleft:checkleft";
        let barrier = Arc::new(Barrier::new(2));

        let handles: Vec<_> = ["rev-a", "rev-b"]
            .into_iter()
            .map(|rev| {
                let ws = temp.path().join(format!("ws-{rev}"));
                fs::create_dir_all(ws.join("tools/checkleft/src")).unwrap();
                fs::write(ws.join("Cargo.lock"), b"version = 4\n").unwrap();
                fs::write(ws.join(".bazelversion"), b"9.3.3\n").unwrap();
                fs::write(ws.join("tools/checkleft/BUILD.bazel"), b"rust_binary(...)\n").unwrap();
                fs::write(ws.join("tools/checkleft/src/main.rs"), format!("source-{rev}")).unwrap();
                let (cache_root, output_base, exe) = (cache_root.clone(), output_base.clone(), exe.clone());
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    let bazel = SharedOutputBazel { output_base, exe };
                    barrier.wait();
                    let plan = plan_from_target(&bazel, Some(&cache_root), &ws, "checkleft", target, &ws, &[]).unwrap();
                    (rev, plan)
                })
            })
            .collect();

        for handle in handles {
            let (rev, plan) = handle.join().unwrap();
            assert!(plan.executable_path.starts_with(&cache_root), "{rev} must be cached");
            assert_eq!(
                fs::read_to_string(&plan.executable_path).unwrap(),
                format!("source-{rev}"),
                "binary published for {rev} must come from its own checkout, not a sibling's build"
            );
        }
    }

    #[test]
    fn corrupt_cache_falls_through_without_error() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/boss/cli:boss";
        let exe = repo_root.join("bazel-bin/tools/boss/cli/boss");

        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"#!/bin/sh\n").unwrap();

        let entry_dir = cache_root.join("manifests");
        fs::create_dir_all(&entry_dir).unwrap();
        fs::write(entry_dir.join("garbage.json"), b"\xff\x00not json").unwrap();

        let bazel = FakeBazel {
            executable: exe,
            ..FakeBazel::default()
        };
        let plan = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "boss",
            target,
            &repo_root,
            &[OsString::from("--help")],
        )
        .expect("dispatch plan");
        assert!(plan.executable_path.exists());
        assert_eq!(bazel.builds.borrow().len(), 1);
    }

    #[test]
    fn disabled_cache_runs_bazel_every_time() {
        let temp = TempDir::new().unwrap();
        let repo_root = temp.path().join("repo");
        let target = "//tools/boss/cli:boss";
        let exe = repo_root.join("bazel-bin/tools/boss/cli/boss");
        let build = repo_root.join("tools/boss/cli/BUILD.bazel");

        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"#!/bin/sh\n").unwrap();
        fs::create_dir_all(build.parent().unwrap()).unwrap();
        fs::write(&build, b"rust_binary(...)\n").unwrap();

        let bazel = FakeBazel {
            executable: exe,
            ..FakeBazel::default()
        };

        for _ in 0..3 {
            plan_from_target(&bazel, None, &repo_root, "boss", target, &repo_root, &[]).expect("plan");
        }
        assert_eq!(bazel.builds.borrow().len(), 3);
        assert_eq!(bazel.queries.borrow().len(), 3);
    }

    #[test]
    fn mid_build_source_mutation_skips_publishing_to_shared_cache() {
        struct MutatingBazel {
            src: PathBuf,
            exe: PathBuf,
            builds: AtomicUsize,
        }

        impl BazelAdapter for MutatingBazel {
            fn build(&self, _repo_root: &Path, _target: &str) -> Result<(), crate::app::RepobinError> {
                let n = self.builds.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Simulate an agent edit happening while Bazel is building v1.
                    fs::write(&self.exe, b"binary-built-from-v1").unwrap();
                    fs::write(&self.src, b"fn main() { /* v2 */ }\n").unwrap();
                } else {
                    fs::write(&self.exe, b"binary-built-from-v2").unwrap();
                }
                Ok(())
            }

            fn resolve_executable(
                &self,
                _repo_root: &Path,
                _target: &str,
            ) -> Result<PathBuf, crate::app::RepobinError> {
                Ok(self.exe.clone())
            }

            fn resolve_source_files(
                &self,
                _repo_root: &Path,
                _target: &str,
            ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
                Ok(vec![self.src.clone()])
            }
        }

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/checkleft:checkleft";
        let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
        let src = repo_root.join("tools/checkleft/src/main.rs");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(repo_root.join("tools/checkleft/BUILD.bazel"), b"rust_binary(...)\n").unwrap();
        fs::write(&src, b"fn main() { /* v1 */ }\n").unwrap();

        let bazel = MutatingBazel {
            src: src.clone(),
            exe: exe.clone(),
            builds: AtomicUsize::new(0),
        };

        // First call mutates `src` during build: must run the fresh binary directly
        // and NOT publish it into the shared cache under either v1 or v2.
        let p1 = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .unwrap();
        assert_eq!(p1.executable_path, exe, "mutated build must not publish to cache");
        assert!(
            !cache_root.join("manifests").exists()
                || fs::read_dir(cache_root.join("manifests")).unwrap().next().is_none()
        );

        // Second call sees stable v2, rebuilds cleanly, and caches binary-built-from-v2.
        let p2 = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .unwrap();
        assert!(p2.executable_path.starts_with(&cache_root));
        assert_eq!(fs::read(&p2.executable_path).unwrap(), b"binary-built-from-v2");
        assert_eq!(bazel.builds.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn mutation_during_lock_wait_recomputes_key_after_lock() {
        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/checkleft:checkleft";
        let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
        let src = repo_root.join("tools/checkleft/src/main.rs");
        let lockfile = repo_root.join("Cargo.lock");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(repo_root.join("tools/checkleft/BUILD.bazel"), b"rust_binary(...)\n").unwrap();
        fs::write(&src, b"fn main() {}\n").unwrap();
        fs::write(&lockfile, b"version = 4\n# lock-v1\n").unwrap();
        fs::write(&exe, b"binary-lock-v2").unwrap();

        // Hold the env_key lock while the worker thread enters plan_from_target (computing lock-v1 pre-lock).
        let key_v1 = crate::build_env::compute_env_key(
            crate::dispatch_cache::CACHE_VERSION,
            &repo_root,
            target,
            &["--compilation_mode=opt".to_string()],
            &[],
        )
        .unwrap();
        let held_lock = crate::dispatch_cache::acquire_build_lock(
            &cache_root,
            &crate::dispatch_cache::build_lock_id(&key_v1, &repo_root),
            target,
        )
        .unwrap();
        let cache_for_thread = cache_root.clone();
        let repo_for_thread = repo_root.clone();
        let exe_for_thread = exe.clone();
        let src_for_thread = src.clone();

        let worker = thread::spawn(move || {
            let bazel = FakeBazel {
                executable: exe_for_thread,
                source_files: vec![src_for_thread],
                ..FakeBazel::default()
            };
            plan_from_target(
                &bazel,
                Some(&cache_for_thread),
                &repo_for_thread,
                "checkleft",
                target,
                &repo_for_thread,
                &[],
            )
            .unwrap()
        });

        // Give the worker a moment to pass pre-lock lookup and block on the lock,
        // then mutate Cargo.lock to v2 before releasing the lock.
        thread::sleep(Duration::from_millis(60));
        fs::write(&lockfile, b"version = 4\n# lock-v2\n").unwrap();
        // Another caller already owns the lock for the *new* key.
        let key_v2 = crate::build_env::compute_env_key(
            crate::dispatch_cache::CACHE_VERSION,
            &repo_root,
            target,
            &["--compilation_mode=opt".to_string()],
            &[],
        )
        .unwrap();
        assert_ne!(key_v1, key_v2);
        let held_v2 = crate::dispatch_cache::acquire_build_lock(
            &cache_root,
            &crate::dispatch_cache::build_lock_id(&key_v2, &repo_root),
            target,
        )
        .unwrap();
        drop(held_lock);

        // The worker must not build under the stale lock: it has to move to the
        // new key's lock and wait for its holder.
        thread::sleep(Duration::from_millis(200));
        assert!(
            !worker.is_finished(),
            "worker must wait for the lock of the recomputed key, not build under the stale one"
        );
        drop(held_v2);

        let plan = worker.join().unwrap();
        assert!(plan.executable_path.starts_with(&cache_root));

        // The cached binary must hit for lock-v2 and MISS for lock-v1.
        let hit_v2 = plan_from_target(
            &UnreachableBazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        );
        assert!(hit_v2.is_ok(), "binary built after lock must be keyed under lock-v2");

        fs::write(&lockfile, b"version = 4\n# lock-v1\n").unwrap();
        let key_v1 = crate::build_env::compute_env_key(
            crate::dispatch_cache::CACHE_VERSION,
            &repo_root,
            target,
            &["--compilation_mode=opt".to_string()],
            &[],
        )
        .unwrap();
        assert!(
            crate::dispatch_cache::lookup_in(&cache_root, &repo_root, target, &key_v1).is_none(),
            "binary built from lock-v2 must never be cached under stale pre-lock lock-v1 key"
        );
    }

    #[test]
    fn build_edit_between_pre_query_and_witness_hash_skips_publishing() {
        struct ClosureRaceBazel {
            build_file: PathBuf,
            src_main: PathBuf,
            src_dep: PathBuf,
            exe: PathBuf,
            source_queries: AtomicUsize,
        }

        impl BazelAdapter for ClosureRaceBazel {
            fn build(&self, _repo_root: &Path, _target: &str) -> Result<(), crate::app::RepobinError> {
                fs::write(&self.exe, b"binary-with-new-dep").unwrap();
                Ok(())
            }

            fn resolve_executable(
                &self,
                _repo_root: &Path,
                _target: &str,
            ) -> Result<PathBuf, crate::app::RepobinError> {
                Ok(self.exe.clone())
            }

            fn resolve_source_files(
                &self,
                _repo_root: &Path,
                _target: &str,
            ) -> Result<Vec<PathBuf>, crate::app::RepobinError> {
                let call = self.source_queries.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    // Simulate a BUILD edit adding a new dependency *after* the pre-build
                    // query read the old BUILD file, right before collect_witnesses_and_globs
                    // hashes BUILD.bazel. Both pre and post hashes of BUILD.bazel will match
                    // the new text, so only re-querying post-build detects the expanded closure.
                    fs::write(
                        &self.build_file,
                        b"rust_binary(name = \"checkleft\", srcs = [\"src/main.rs\"], deps = [\"//lib/dep\"])\n",
                    )
                    .unwrap();
                    fs::write(&self.src_dep, b"pub fn dep() -> &'static str { \"v1\" }\n").unwrap();
                    Ok(vec![self.src_main.clone()])
                } else {
                    Ok(vec![self.src_main.clone(), self.src_dep.clone()])
                }
            }
        }

        let temp = TempDir::new().unwrap();
        let cache_root = temp.path().join("cache");
        let repo_root = temp.path().join("repo");
        let target = "//tools/checkleft:checkleft";
        let exe = repo_root.join("bazel-bin/tools/checkleft/checkleft");
        let build_file = repo_root.join("tools/checkleft/BUILD.bazel");
        let src_main = repo_root.join("tools/checkleft/src/main.rs");
        let src_dep = repo_root.join("lib/dep/src/lib.rs");

        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::create_dir_all(src_main.parent().unwrap()).unwrap();
        fs::create_dir_all(src_dep.parent().unwrap()).unwrap();
        fs::write(
            &build_file,
            b"rust_binary(name = \"checkleft\", srcs = [\"src/main.rs\"])\n",
        )
        .unwrap();
        fs::write(&src_main, b"fn main() {}\n").unwrap();

        let bazel = ClosureRaceBazel {
            build_file,
            src_main,
            src_dep,
            exe: exe.clone(),
            source_queries: AtomicUsize::new(0),
        };

        let plan = plan_from_target(
            &bazel,
            Some(&cache_root),
            &repo_root,
            "checkleft",
            target,
            &repo_root,
            &[],
        )
        .unwrap();

        assert_eq!(
            bazel.source_queries.load(Ordering::SeqCst),
            2,
            "plan_from_target must query source closure both before and after build"
        );
        assert_eq!(
            plan.executable_path, exe,
            "incomplete closure race must run fresh binary directly without publishing"
        );
        assert!(
            !cache_root.join("manifests").exists()
                || fs::read_dir(cache_root.join("manifests")).unwrap().next().is_none(),
            "nothing may be published into manifests/ when pre- and post-build closures differ"
        );
        assert!(
            !cache_root.join("binaries").exists()
                || fs::read_dir(cache_root.join("binaries")).unwrap().next().is_none(),
            "nothing may be published into binaries/ when pre- and post-build closures differ"
        );
    }
}
