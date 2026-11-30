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

pub fn prepare_dispatch_from_repo_config<B: BazelAdapter>(
    bazel: &B,
    repo_config: RepoConfig,
    cwd: &Path,
    tool_name: &str,
    forwarded_args: &[OsString],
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
    plan_from_target(
        bazel,
        cache_root.as_deref(),
        &repo_config.repo_root,
        tool_name,
        &tool.target,
        cwd,
        forwarded_args,
    )
}

pub(crate) fn plan_from_target<B: BazelAdapter>(
    bazel: &B,
    cache_root: Option<&Path>,
    repo_root: &Path,
    tool_name: &str,
    target: &str,
    cwd: &Path,
    forwarded_args: &[OsString],
) -> Result<DispatchPlan, RepobinError> {
    let env_key = cache_root.map(|_| {
        compute_env_key(
            CACHE_VERSION,
            repo_root,
            target,
            &bazel.build_flags(),
            &bazel.startup_flags(),
        )
    });

    if let (Some(root), Some(key)) = (cache_root, env_key.as_deref())
        && let Some(executable_path) = dispatch_cache::lookup_in(root, repo_root, target, key)
    {
        trace(format_args!(
            "dispatch-cache hit target={target} repo_root={}",
            repo_root.display()
        ));
        return Ok(DispatchPlan {
            repo_root: repo_root.to_path_buf(),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
            executable_path,
            original_cwd: cwd.to_path_buf(),
            forwarded_args: forwarded_args.to_vec(),
        });
    }

    // Single-flight cold misses across concurrent workspaces and protect
    // repobin's shared dedicated Bazel output base from concurrent callers.
    let _build_lock = match cache_root {
        Some(root) => Some(dispatch_cache::acquire_build_lock(root)?),
        None => None,
    };

    if let (Some(root), Some(key)) = (cache_root, env_key.as_deref())
        && let Some(executable_path) = dispatch_cache::lookup_in(root, repo_root, target, key)
    {
        trace(format_args!(
            "dispatch-cache hit-after-lock target={target} repo_root={}",
            repo_root.display()
        ));
        return Ok(DispatchPlan {
            repo_root: repo_root.to_path_buf(),
            tool_name: tool_name.to_string(),
            target: target.to_string(),
            executable_path,
            original_cwd: cwd.to_path_buf(),
            forwarded_args: forwarded_args.to_vec(),
        });
    }

    trace(format_args!(
        "dispatch-cache miss target={target} repo_root={} (running bazel build + cquery)",
        repo_root.display()
    ));
    bazel.build(repo_root, target)?;
    let mut executable_path = bazel.resolve_executable(repo_root, target)?;

    if let (Some(root), Some(key)) = (cache_root, env_key.as_deref()) {
        match bazel.resolve_source_files(repo_root, target) {
            Ok(source_files) => {
                match dispatch_cache::record_in(root, repo_root, target, key, &executable_path, &source_files) {
                    Ok(Some(cached_path)) => {
                        executable_path = cached_path;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        trace(format_args!("dispatch-cache record failed: {error}"));
                    }
                }
            }
            Err(error) => {
                trace(format_args!(
                    "dispatch-cache source query failed, skipping cache record: {error}"
                ));
            }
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
}
