use std::env;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;

use tempfile::TempDir;

fn repobin_bin() -> PathBuf {
    let raw = env::var("REPOBIN_E2E_BIN").expect("REPOBIN_E2E_BIN must be set by Bazel");
    fs::canonicalize(raw).expect("canonicalize REPOBIN_E2E_BIN")
}

fn write_executable(path: &Path, script: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn create_workspace(ws: &Path, tool_marker: &str) {
    fs::create_dir_all(ws.join("tools/checkleft/src")).unwrap();
    fs::write(
        ws.join("REPOBIN.toml"),
        "version = 1\n\n[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft\"\n",
    )
    .unwrap();
    fs::write(ws.join("MODULE.bazel"), "module(name = \"mono\")\n").unwrap();
    fs::write(ws.join("MODULE.bazel.lock"), "{\"lock\":1}\n").unwrap();
    fs::write(ws.join("Cargo.toml"), "[workspace]\nmembers = [\"tools/checkleft\"]\n").unwrap();
    fs::write(ws.join("Cargo.lock"), "version = 4\n").unwrap();
    fs::write(ws.join(".bazelversion"), "9.3.3\n").unwrap();
    fs::write(ws.join(".bazelrc"), "build --jobs=8\n").unwrap();
    fs::write(
        ws.join("tools/checkleft/Cargo.toml"),
        "[package]\nname = \"checkleft\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("tools/checkleft/BUILD.bazel"),
        "rust_binary(name = \"checkleft\", srcs = glob([\"src/**/*.rs\"]))\n",
    )
    .unwrap();
    fs::write(
        ws.join("tools/checkleft/src/main.rs"),
        format!("// {tool_marker}\nfn main() {{}}\n"),
    )
    .unwrap();
}

/// Write a fake `bazel` CLI that:
/// - records every invocation line to `invocations_log`
/// - increments `build_log` on each `build`
/// - optionally sleeps inside `build` to exercise cross-workspace concurrency
/// - materializes the fake `checkleft` binary inside `<output_base>/execroot/_main/bazel-out/...`
///   reading the workspace's `tools/checkleft/src/main.rs` first line so each
///   source revision produces a distinguishable binary!
fn install_fake_bazel(bin_dir: &Path, invocations_log: &Path, build_log: &Path, sleep_secs: Option<&str>) {
    let sleep_cmd = sleep_secs.map(|s| format!("sleep {s}\n")).unwrap_or_default();
    let script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         printf '%s\\n' \"$*\" >> '{}'\n\
         sub=''\n\
         ob=''\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             --output_base=*) ob=\"${{arg#--output_base=}}\" ;;\n\
             build|cquery|query|info)\n\
               if [ -z \"$sub\" ]; then sub=\"$arg\"; fi\n\
               ;;\n\
           esac\n\
         done\n\
         rel_exe='bazel-out/fake-opt/bin/tools/checkleft/checkleft'\n\
         if [ -n \"$ob\" ]; then\n\
           exec_root=\"$ob/execroot/_main\"\n\
         else\n\
           exec_root=\"$(pwd -P)\"\n\
         fi\n\
         case \"$sub\" in\n\
           build)\n\
             printf 'build\\n' >> '{}'\n\
             {sleep_cmd}\
             marker=$(sed -n '1s|^// ||p' tools/checkleft/src/main.rs)\n\
             out_bin=\"$exec_root/$rel_exe\"\n\
             mkdir -p \"$(dirname \"$out_bin\")\"\n\
             printf '#!/bin/sh\\nprintf \"marker=%%s cwd=%%s args=%%s\\\\n\" \"%s\" \"$(pwd -P)\" \"$*\"\\n' \"$marker\" > \"$out_bin\"\n\
             chmod 0755 \"$out_bin\"\n\
             ;;\n\
           cquery)\n\
             printf '\"%s\"\\n' \"$rel_exe\"\n\
             ;;\n\
           query)\n\
             printf '//tools/checkleft:BUILD.bazel\\n//tools/checkleft:Cargo.toml\\n//tools/checkleft:src/main.rs\\n'\n\
             ;;\n\
           info)\n\
             printf '%s\\n' \"$exec_root\"\n\
             ;;\n\
           *)\n\
             printf 'unexpected fake bazel subcommand: %s\\n' \"$*\" >&2\n\
             exit 2\n\
             ;;\n\
         esac\n",
        invocations_log.display(),
        build_log.display(),
    );
    write_executable(&bin_dir.join("bazel"), &script);
}

fn install_poison_bazel(bin_dir: &Path, poison_marker: &Path) {
    let script = format!(
        "#!/bin/sh\n\
         printf 'poison bazel invoked: %s\\n' \"$*\" >> '{}'\n\
         exit 99\n",
        poison_marker.display()
    );
    write_executable(&bin_dir.join("bazel"), &script);
}

#[test]
fn e2e_cache_hit_skips_bazel_and_rebuilds_on_source_or_lockfile_change() {
    let temp = TempDir::new().unwrap();
    let repobin = repobin_bin();
    let cache_dir = temp.path().join("repobin-cache");
    let fake_bin = temp.path().join("fake-bin");
    let poison_bin = temp.path().join("poison-bin");
    let invocations_log = temp.path().join("bazel-invocations.log");
    let build_log = temp.path().join("bazel-builds.log");
    let poison_marker = temp.path().join("poison-invoked.log");

    install_fake_bazel(&fake_bin, &invocations_log, &build_log, None);
    install_poison_bazel(&poison_bin, &poison_marker);

    let ws_a = temp.path().join("ws-a");
    let ws_b = temp.path().join("ws-b");
    create_workspace(&ws_a, "v1");
    create_workspace(&ws_b, "v1");
    fs::create_dir_all(ws_a.join("subdir")).unwrap();

    let base_path = env::var("PATH").unwrap_or_default();
    let path_with_fake = format!("{}:{base_path}", fake_bin.display());
    let path_with_poison = format!("{}:{base_path}", poison_bin.display());

    // 1. Cold run in ws_a builds in the dedicated output base without creating convenience symlinks.
    let cold = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(ws_a.join("subdir"))
        .env("PATH", &path_with_fake)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(
        cold.status.success(),
        "cold exec failed: stdout={} stderr={}",
        String::from_utf8_lossy(&cold.stdout),
        String::from_utf8_lossy(&cold.stderr)
    );
    let cold_stdout = String::from_utf8_lossy(&cold.stdout);
    assert!(cold_stdout.contains("marker=v1"), "stdout={cold_stdout}");
    assert!(cold_stdout.contains("args=run"), "stdout={cold_stdout}");
    assert!(
        cold_stdout.contains("ws-a/subdir"),
        "caller cwd must be preserved: stdout={cold_stdout}"
    );

    let invocations = fs::read_to_string(&invocations_log).unwrap();
    assert!(
        invocations.contains(&format!("--output_base={}/bazel-output-base/mono", cache_dir.display())),
        "cold miss must build in repobin's per-repo dedicated output base: {invocations}"
    );
    assert!(
        invocations.contains("--experimental_convenience_symlinks=ignore"),
        "cold miss must not touch workspace convenience symlinks: {invocations}"
    );
    assert!(
        !ws_a.join("bazel-out").exists() && !ws_a.join("bazel-bin").exists(),
        "workspace convenience symlinks must remain untouched"
    );
    assert_eq!(fs::read_to_string(&build_log).unwrap().lines().count(), 1);

    // 2. Warm hit in ws_a with poison bazel on PATH runs directly without spawning Bazel.
    let warm_a = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&ws_a)
        .env("PATH", &path_with_poison)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(warm_a.status.success(), "warm_a failed: {:?}", warm_a);
    assert!(String::from_utf8_lossy(&warm_a.stdout).contains("marker=v1"));
    assert!(
        !poison_marker.exists(),
        "warm hit must never spawn bazel: {:?}",
        fs::read_to_string(&poison_marker)
    );

    // 3. Sibling workspace ws_b on identical checkleft sources also hits without spawning Bazel.
    let warm_b = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&ws_b)
        .env("PATH", &path_with_poison)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(warm_b.status.success(), "warm_b failed: {:?}", warm_b);
    assert!(String::from_utf8_lossy(&warm_b.stdout).contains("marker=v1"));
    assert!(!poison_marker.exists(), "sibling warm hit must never spawn bazel");

    // 4. Editing checkleft source in ws_b causes a rebuild and serves v2, never stale v1.
    fs::write(
        ws_b.join("tools/checkleft/src/main.rs"),
        "// v2\nfn main() { /* updated */ }\n",
    )
    .unwrap();
    let rebuilt = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&ws_b)
        .env("PATH", &path_with_fake)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(rebuilt.status.success());
    assert!(
        String::from_utf8_lossy(&rebuilt.stdout).contains("marker=v2"),
        "source change must serve newly built binary, got: {}",
        String::from_utf8_lossy(&rebuilt.stdout)
    );
    assert_eq!(fs::read_to_string(&build_log).unwrap().lines().count(), 2);

    // 5. Editing Cargo.lock invalidates and causes a rebuild.
    fs::write(ws_b.join("Cargo.lock"), "version = 4\n# new dep\n").unwrap();
    let lock_rebuilt = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&ws_b)
        .env("PATH", &path_with_fake)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(lock_rebuilt.status.success());
    assert_eq!(
        fs::read_to_string(&build_log).unwrap().lines().count(),
        3,
        "Cargo.lock change must trigger a rebuild"
    );

    // 6. Editing a sibling Cargo workspace member's dependency features with both
    //    Cargo.lock and MODULE.bazel.lock unchanged invalidates and rebuilds.
    fs::create_dir_all(ws_b.join("tools/sibling")).unwrap();
    fs::write(
        ws_b.join("Cargo.toml"),
        "[workspace]\nmembers = [\"tools/checkleft\", \"tools/sibling\"]\n",
    )
    .unwrap();
    fs::write(
        ws_b.join("tools/sibling/Cargo.toml"),
        "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\n[dependencies]\nserde_json = \"1\"\n",
    )
    .unwrap();
    let sib_initial = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&ws_b)
        .env("PATH", &path_with_fake)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(sib_initial.status.success());
    assert_eq!(fs::read_to_string(&build_log).unwrap().lines().count(), 4);

    // Now edit ONLY the sibling's dependency features; root Cargo.toml, Cargo.lock, and MODULE.bazel.lock stay identical.
    fs::write(
        ws_b.join("tools/sibling/Cargo.toml"),
        "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\n[dependencies]\nserde_json = { version = \"1\", features = [\"preserve_order\"] }\n",
    )
    .unwrap();
    let sib_rebuilt = Command::new(&repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&ws_b)
        .env("PATH", &path_with_fake)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .env_remove("REPOBIN_BAZEL_FLAGS")
        .output()
        .unwrap();
    assert!(sib_rebuilt.status.success());
    assert_eq!(
        fs::read_to_string(&build_log).unwrap().lines().count(),
        5,
        "sibling Cargo workspace member feature edit must trigger a rebuild even with unchanged lockfiles"
    );
}

#[test]
fn e2e_concurrent_workspaces_share_single_build_across_processes() {
    let temp = TempDir::new().unwrap();
    let repobin = repobin_bin();
    let cache_dir = temp.path().join("shared-cache");
    let fake_bin = temp.path().join("fake-bin");
    let invocations_log = temp.path().join("bazel-invocations.log");
    let build_log = temp.path().join("bazel-builds.log");

    install_fake_bazel(&fake_bin, &invocations_log, &build_log, Some("0.2"));

    let base_path = env::var("PATH").unwrap_or_default();
    let path_with_fake = format!("{}:{base_path}", fake_bin.display());

    let worker_count = 6;
    let mut workspaces = Vec::new();
    for i in 0..worker_count {
        let ws = temp.path().join(format!("mono-agent-{i}"));
        create_workspace(&ws, "shared-v1");
        workspaces.push(ws);
    }

    let barrier = Arc::new(Barrier::new(worker_count));
    let handles: Vec<_> = workspaces
        .into_iter()
        .map(|ws| {
            let repobin = repobin.clone();
            let cache_dir = cache_dir.clone();
            let path_with_fake = path_with_fake.clone();
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                barrier.wait();
                Command::new(&repobin)
                    .args(["exec", "checkleft", "--", "run"])
                    .current_dir(&ws)
                    .env("PATH", &path_with_fake)
                    .env("REPOBIN_CACHE_DIR", &cache_dir)
                    .env_remove("CI_BAZEL_STARTUP_FLAGS")
                    .env_remove("REPOBIN_BAZEL_FLAGS")
                    .output()
                    .unwrap()
            })
        })
        .collect();

    for handle in handles {
        let out = handle.join().unwrap();
        assert!(
            out.status.success(),
            "concurrent repobin exec failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("marker=shared-v1"), "stdout={stdout}");
    }

    let total_builds = fs::read_to_string(&build_log).unwrap().lines().count();
    assert_eq!(
        total_builds, 1,
        "all {worker_count} concurrent workspace processes must share a single Bazel build"
    );
}

#[test]
fn e2e_default_mode_checkout_advance_materializes_binary_and_rebuilds_loudly_when_evicted() {
    let temp = TempDir::new().unwrap();
    let repobin = repobin_bin();
    let cache_dir = temp.path().join("repobin-cache");
    let fake_bin = temp.path().join("fake-bin");
    let build_log = temp.path().join("bazel-builds.log");

    // Fake Bazel implementing Build-without-the-Bytes: `.bazelrc` defaults to
    // `minimal`, and `build` only writes `checkleft_opt` to disk when the LAST
    // `--remote_download_outputs=*` / `--remote_download_minimal` flag on the
    // command line is `toplevel` (unless `FAKE_BAZEL_OMIT_OUTPUT=1` simulates a
    // broken un-materialized target).
    let bazel_script = format!(
        "#!/bin/sh\n\
         set -eu\n\
         sub=''\n\
         ob=''\n\
         dl='minimal'\n\
         for arg in \"$@\"; do\n\
           case \"$arg\" in\n\
             --output_base=*) ob=\"${{arg#--output_base=}}\" ;;\n\
             --remote_download_minimal|--remote_download_outputs=minimal) dl='minimal' ;;\n\
             --remote_download_outputs=toplevel|--remote_download_outputs=all) dl='toplevel' ;;\n\
             build|cquery|query|info)\n\
               if [ -z \"$sub\" ]; then sub=\"$arg\"; fi\n\
               ;;\n\
           esac\n\
         done\n\
         rel_exe='bazel-out/fake-opt/bin/tools/checkleft/checkleft_opt'\n\
         if [ -n \"$ob\" ]; then\n\
           exec_root=\"$ob/execroot/_main\"\n\
         else\n\
           exec_root=\"$(pwd -P)\"\n\
         fi\n\
         case \"$sub\" in\n\
           build)\n\
             printf 'build dl=%s\\n' \"$dl\" >> '{}'\n\
             out_bin=\"$exec_root/$rel_exe\"\n\
             rm -f \"$out_bin\"\n\
             if [ \"$dl\" = 'toplevel' ] && [ -z \"${{FAKE_BAZEL_OMIT_OUTPUT:-}}\" ]; then\n\
               marker=$(sed -n '1s|^// ||p' tools/checkleft/src/main.rs)\n\
               mkdir -p \"$(dirname \"$out_bin\")\"\n\
               printf '#!/bin/sh\\nprintf \"checkleft=%%s cwd=%%s args=%%s\\\\n\" \"%s\" \"$(pwd -P)\" \"$*\"\\n' \"$marker\" > \"$out_bin\"\n\
               chmod 0755 \"$out_bin\"\n\
             fi\n\
             ;;\n\
           cquery)\n\
             printf '\"%s\"\\n' \"$rel_exe\"\n\
             ;;\n\
           query)\n\
             printf '//tools/checkleft:BUILD.bazel\\n//tools/checkleft:Cargo.toml\\n//tools/checkleft:src/main.rs\\n'\n\
             ;;\n\
           info)\n\
             printf '%s\\n' \"$exec_root\"\n\
             ;;\n\
           *)\n\
             exit 2\n\
             ;;\n\
         esac\n",
        build_log.display(),
    );
    write_executable(&fake_bin.join("bazel"), &bazel_script);

    // Create a bare git remote representing `spinyfin/mono` with
    // `build --remote_download_outputs=minimal` in `.bazelrc`.
    let remote = temp.path().join("mono-remote.git");
    let author_work = temp.path().join("mono-author");
    assert!(
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&remote)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .current_dir(&remote)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["clone", "-q"])
            .arg(&remote)
            .arg(&author_work)
            .status()
            .unwrap()
            .success()
    );
    create_workspace(&author_work, "commit-1");
    fs::write(
        author_work.join("REPOBIN.toml"),
        "version = 1\n\n[tools.checkleft]\ntarget = \"//tools/checkleft:checkleft_opt\"\n",
    )
    .unwrap();
    fs::write(
        author_work.join(".bazelrc"),
        "build --remote_download_outputs=minimal\n",
    )
    .unwrap();
    for args in [
        &["add", "."][..],
        &[
            "-c",
            "user.email=t@t.com",
            "-c",
            "user.name=T",
            "commit",
            "-q",
            "-m",
            "c1",
        ],
        &["push", "-q", "origin", "HEAD:main"],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&author_work)
                .status()
                .unwrap()
                .success()
        );
    }

    // Model Boss.app's bundled `repobin` (no sibling `repobin.yaml`) alongside a
    // stale `~/bin/repobin` on PATH that DOES have `~/bin/repobin.yaml`.
    let bundle_bin = temp.path().join("Boss.app/Contents/Resources/bin");
    fs::create_dir_all(&bundle_bin).unwrap();
    let bundled_repobin = bundle_bin.join("repobin");
    fs::copy(&repobin, &bundled_repobin).unwrap();
    fs::set_permissions(&bundled_repobin, fs::Permissions::from_mode(0o755)).unwrap();

    let stale_user_bin = temp.path().join("user-home/bin");
    let stale_marker = temp.path().join("stale-repobin-ran");
    write_executable(
        &stale_user_bin.join("repobin"),
        &format!("#!/bin/sh\necho stale > '{}'\nexit 88\n", stale_marker.display()),
    );
    fs::write(
        stale_user_bin.join("repobin.yaml"),
        format!(
            "version: 1\ntools:\n  checkleft:\n    repo: file://{}\n",
            remote.display()
        ),
    )
    .unwrap();

    // Unconfigured consumer workspace (the `isse` shape: no REPOBIN.toml).
    let isse_ws = temp.path().join("isse-agent-1");
    fs::create_dir_all(&isse_ws).unwrap();

    let base_path = env::var("PATH").unwrap_or_default();
    let composed_path = format!(
        "{}:{}:{}:{base_path}",
        fake_bin.display(),
        bundle_bin.display(),
        stale_user_bin.display()
    );

    // 1. Initial default-mode run from `isse` discovers `user-home/bin/repobin.yaml`,
    //    clones `mono`, overrides `--remote_download_minimal`, and serves commit-1.
    let run1 = Command::new(&bundled_repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&isse_ws)
        .env("PATH", &composed_path)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env("REPOBIN_DEFAULTS_TTL_SECS", "0")
        .env("REPOBIN_BAZEL_FLAGS", "--remote_download_minimal")
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .output()
        .unwrap();
    assert!(
        run1.status.success(),
        "initial default-mode run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run1.stdout),
        String::from_utf8_lossy(&run1.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run1.stdout).contains("checkleft=commit-1"),
        "stdout={}",
        String::from_utf8_lossy(&run1.stdout)
    );
    assert!(!stale_marker.exists(), "stale ~/bin/repobin must never execute");

    // 2. Advance `mono` main to commit-2; repobin fetches + resets its checkout
    //    and materializes the updated binary on disk despite minimal .bazelrc.
    fs::write(
        author_work.join("tools/checkleft/src/main.rs"),
        "// commit-2\nfn main() { /* updated main */ }\n",
    )
    .unwrap();
    for args in [
        &["add", "."][..],
        &[
            "-c",
            "user.email=t@t.com",
            "-c",
            "user.name=T",
            "commit",
            "-q",
            "-m",
            "c2",
        ],
        &["push", "-q", "origin", "HEAD:main"],
    ] {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(&author_work)
                .status()
                .unwrap()
                .success()
        );
    }

    let run2 = Command::new(&bundled_repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&isse_ws)
        .env("PATH", &composed_path)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env("REPOBIN_DEFAULTS_TTL_SECS", "0")
        .env("REPOBIN_BAZEL_FLAGS", "--remote_download_minimal")
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .output()
        .unwrap();
    assert!(
        run2.status.success(),
        "post-update default-mode run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run2.stdout),
        String::from_utf8_lossy(&run2.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run2.stdout).contains("checkleft=commit-2"),
        "post-update run must serve commit-2: stdout={}",
        String::from_utf8_lossy(&run2.stdout)
    );
    assert_eq!(fs::read_to_string(&build_log).unwrap().lines().count(), 2);

    // 3. Evict every cached binary under `binaries/*/bin` while leaving manifests
    //    intact: repobin must report the missing cached binary on stderr and
    //    rebuild + re-materialize it cleanly.
    for entry in fs::read_dir(cache_dir.join("binaries")).unwrap().flatten() {
        let bin_file = entry.path().join("bin");
        if bin_file.exists() {
            fs::remove_file(&bin_file).unwrap();
        }
    }
    let run3 = Command::new(&bundled_repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&isse_ws)
        .env("PATH", &composed_path)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env("REPOBIN_DEFAULTS_TTL_SECS", "300")
        .env("REPOBIN_BAZEL_FLAGS", "--remote_download_minimal")
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .output()
        .unwrap();
    assert!(
        run3.status.success(),
        "rebuild after binary eviction failed: stdout={} stderr={}",
        String::from_utf8_lossy(&run3.stdout),
        String::from_utf8_lossy(&run3.stderr)
    );
    let stderr3 = String::from_utf8_lossy(&run3.stderr);
    assert!(
        stderr3.contains("cached executable for `//tools/checkleft:checkleft_opt`")
            && stderr3.contains("rebuilding with Bazel"),
        "expected loud missing-cache rebuild diagnostic on stderr, got: {stderr3}"
    );
    assert!(String::from_utf8_lossy(&run3.stdout).contains("checkleft=commit-2"));
    assert_eq!(fs::read_to_string(&build_log).unwrap().lines().count(), 3);

    // 4. If Bazel itself fails to materialize the binary on disk after a cache
    //    miss, repobin fails loudly with `BuiltExecutableUnavailable`.
    for entry in fs::read_dir(cache_dir.join("binaries")).unwrap().flatten() {
        let _ = fs::remove_file(entry.path().join("bin"));
    }
    let run4 = Command::new(&bundled_repobin)
        .args(["exec", "checkleft", "--", "run"])
        .current_dir(&isse_ws)
        .env("PATH", &composed_path)
        .env("REPOBIN_CACHE_DIR", &cache_dir)
        .env("FAKE_BAZEL_OMIT_OUTPUT", "1")
        .env_remove("CI_BAZEL_STARTUP_FLAGS")
        .output()
        .unwrap();
    assert!(!run4.status.success(), "unmaterialized build output must fail loudly");
    let stderr4 = String::from_utf8_lossy(&run4.stderr);
    assert!(
        stderr4.contains("built executable for `//tools/checkleft:checkleft_opt`")
            && stderr4.contains("is unavailable"),
        "expected BuiltExecutableUnavailable diagnostic, got: {stderr4}"
    );
}

#[test]
fn install_can_suppress_path_advice_without_changing_interactive_default() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    create_workspace(&ws, "install advice");
    for suppress in [false, true] {
        let bin_dir = ws.join(if suppress { "ci-bin" } else { "interactive-bin" });
        let mut command = Command::new(repobin_bin());
        command
            .current_dir(&ws)
            .args(["install", "--no-defaults", "--bin-dir"])
            .arg(&bin_dir);
        command.env("PATH", "").env("SHELL", "/bin/zsh");
        if suppress {
            command.arg("--no-path-warning");
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(stderr.contains("is not on PATH"), !suppress, "{stderr}");
        assert_eq!(stderr.contains("Add this to"), !suppress, "{stderr}");
        assert!(bin_dir.join("checkleft").exists());
        assert!(String::from_utf8_lossy(&output.stdout).contains("Installed"));
    }
}
