use super::*;
use crate::{boss_bin_in, cube_bin_in, write_boss_launcher, write_cube_launcher};
use std::process::Command;

#[test]
fn project_path_prepends_beat_host_tools_in_worker_shells() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("worker bin's");
    let bundle = root.path().join("bundle bin's");
    let host = root.path().join("host");
    let project = root.path().join("project bin's");
    for dir in [&host, &project] {
        write_launcher(dir, "python", "#!/bin/sh\nexit 0\n").unwrap();
        write_launcher(dir, "checkleft", "#!/bin/sh\nexit 92\n").unwrap();
    }
    write_launcher(&bundle, "boss", "#!/bin/sh\nexit 0\n").unwrap();
    write_repo_tool_launcher(&bin, "checkleft", None).unwrap();
    write_shell_environment(&bin).unwrap();
    #[cfg(target_os = "macos")]
    let shells = ["/bin/bash", "/bin/zsh"];
    #[cfg(not(target_os = "macos"))]
    let shells = ["/bin/bash"];
    for shell in shells {
        for bundled in [false, true] {
            let script = format!(
                "export PATH={}:{}:/usr/bin:/bin; {} {} -c {}",
                sh_quote(&bin.to_string_lossy()),
                sh_quote(&host.to_string_lossy()),
                shell_environment_clause(&bin),
                shell,
                sh_quote(&format!(
                    "export PATH={}:\"$PATH\"; command -v python; command -v checkleft; printf '%s\\n' \"$PATH\"; printf '%s\\n' \"$PATH\"",
                    sh_quote(&project.to_string_lossy()),
                )),
            );
            let mut command = Command::new("/bin/sh");
            command.env_remove("BOSS_BIN_DIR");
            if bundled {
                command.env("BOSS_BIN_DIR", &bundle);
            }
            let output = command.args(["-c", &script]).output().unwrap();
            assert!(output.status.success(), "{shell}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            let lines: Vec<_> = stdout.lines().collect();
            assert_eq!(lines[0], project.join("python").to_str().unwrap(), "{shell}");
            assert_eq!(lines[1], bin.join("checkleft").to_str().unwrap(), "{shell}");
            let prefix = if bundled {
                format!("{}:{}:", bin.display(), bundle.display())
            } else {
                format!("{}:", bin.display())
            };
            assert!(lines[2].starts_with(&format!("{prefix}{}:", project.display())));
            assert_eq!(lines[2], lines[3], "restoring an intact prefix must be idempotent");
            assert_eq!(lines[2].matches(host.to_str().unwrap()).count(), 1);
        }
    }
}

#[test]
fn declarations_use_toml_syntax_and_ignore_string_contents() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("bin");
    for section in ["tools", "pins"] {
        for declaration in [
            format!("[{section}.\"checkleft\"]\ntarget = '//:tool#name'"),
            format!("[ {section}.checkleft ]\ntarget = '//:tool'"),
            format!("[{section}]\n\"checkleft\" = {{ target = '//:tool' }}"),
            format!("{section}.checkleft.target = '//:tool'"),
            format!("{section} = {{ checkleft = {{ target = '//:tool' }} }}"),
        ] {
            std::fs::write(root.path().join(REPOBIN_CONFIG_NAME), &declaration).unwrap();
            sync_checkleft_launcher(&bin, root.path(), None).unwrap();
            assert!(bin.join("checkleft").is_file(), "{declaration}");
        }
    }
    for text in [
        "description = '''\n[tools.checkleft]\n'''",
        "description = \"\"\"\n[pins.checkleft]\n\"\"\"",
        "# [tools.checkleft]\nversion = 1",
        "[tools.checkleft]\ntarget =",
    ] {
        std::fs::write(root.path().join(REPOBIN_CONFIG_NAME), text).unwrap();
        write_repo_tool_launcher(&bin, "checkleft", None).unwrap();
        sync_checkleft_launcher(&bin, root.path(), None).unwrap();
        assert!(!bin.join("checkleft").exists(), "{text}");
    }
    std::fs::write(root.path().join(REPOBIN_CONFIG_NAME), "[tools.checkleft]").unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    assert!(!workspace_declares_repo_tool(&bin, "checkleft"));
}

/// A decoy `cube` and `boss` earlier on the inherited `PATH` — the shape of the
/// user's `~/bin` repobin shims — must lose to the Boss-bundled binaries in the
/// worker's tool shells, however a driver reaches its shell:
///
/// * `claude`: a shell snapshot re-exports `PATH` after startup files ran;
/// * `codex`: the driver demotes the launcher directory behind the decoys;
/// * `grok`: a login shell under a scoped `HOME` whose profile prepends them.
///
/// The launchers are the real ones the engine writes (`write_boss_launcher` /
/// `write_cube_launcher`), pinned to bundled stand-ins by absolute path. The
/// decoy fails loudly if it ever runs, as the shim's Xcode-pin build did.
#[test]
fn bundled_cube_and_boss_beat_decoys_on_the_inherited_path_for_every_driver_shell() {
    let root = tempfile::tempdir().unwrap();
    let bin = root.path().join("worker bin's");
    let bundle = root.path().join("Boss.app/Contents/Resources/bin");
    let decoys = root.path().join("home bin");
    for name in ["boss", "cube"] {
        write_launcher(&bundle, name, &format!("#!/bin/sh\necho bundled-{name}\n")).unwrap();
        write_launcher(
            &decoys,
            name,
            &format!("#!/bin/sh\necho 'repobin: building //tools/{name}:{name}' >&2\nexit 36\n"),
        )
        .unwrap();
    }
    write_boss_launcher(&bin, Some(&bundle.join("boss"))).unwrap();
    write_cube_launcher(&bin, Some(&bundle.join("cube"))).unwrap();
    write_shell_environment(&bin).unwrap();

    let home = root.path().join("scoped home");
    std::fs::create_dir_all(&home).unwrap();
    let profile = format!("export PATH={}:\"$PATH\"\n", sh_quote(&decoys.to_string_lossy()));
    std::fs::write(home.join(".bash_profile"), &profile).unwrap();
    std::fs::write(home.join(".zprofile"), &profile).unwrap();
    let snapshot = root.path().join("snapshot.sh");
    std::fs::write(
        &snapshot,
        format!("export PATH={}:/usr/bin:/bin\n", sh_quote(&decoys.to_string_lossy())),
    )
    .unwrap();

    let probe = "command -v boss; boss; command -v cube; cube; \"$BOSS_BIN\"; \"$CUBE_BIN\"";
    #[cfg(target_os = "macos")]
    let shells = ["/bin/bash", "/bin/zsh"];
    #[cfg(not(target_os = "macos"))]
    let shells = ["/bin/bash"];
    for shell in shells {
        for (driver, tool_shell) in [
            (
                "claude",
                format!(
                    "{shell} -c {}",
                    sh_quote(&format!(
                        "source {} && eval {}",
                        sh_quote(&snapshot.to_string_lossy()),
                        sh_quote(probe)
                    ))
                ),
            ),
            (
                "codex",
                format!(
                    "export PATH={}:{}:\"$PATH\"; {shell} -c {}",
                    sh_quote(&decoys.to_string_lossy()),
                    sh_quote(&bin.to_string_lossy()),
                    sh_quote(probe)
                ),
            ),
            ("grok", format!("{shell} -lc {}", sh_quote(probe))),
        ] {
            let script = format!(
                "export PATH={}:/usr/bin:/bin; export BOSS_BIN={} CUBE_BIN={}; {} {tool_shell}",
                sh_quote(&decoys.to_string_lossy()),
                sh_quote(&boss_bin_in(&bin).to_string_lossy()),
                sh_quote(&cube_bin_in(&bin).to_string_lossy()),
                shell_environment_clause(&bin),
            );
            let output = Command::new("/bin/sh")
                .env("HOME", &home)
                .env("BOSS_BIN_DIR", &bundle)
                .args(["-c", &script])
                .output()
                .unwrap();
            assert!(output.status.success(), "{driver}/{shell}: {output:?}");
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert_eq!(
                stdout.lines().collect::<Vec<_>>(),
                [
                    bin.join("boss").to_str().unwrap(),
                    "bundled-boss",
                    bin.join("cube").to_str().unwrap(),
                    "bundled-cube",
                    "bundled-boss",
                    "bundled-cube",
                ],
                "{driver}/{shell}: bare names must resolve to the worker launchers, never a decoy",
            );
        }
    }
}

#[test]
fn undeclared_workspace_routes_host_repobin_shim_checkleft_to_bundled_repobin() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("isse-agent-1");
    std::fs::create_dir_all(&workspace).unwrap();
    let bin = root.path().join("worker-bin");
    let bundle = root.path().join("Boss.app/Contents/Resources/bin");
    let host_home = root.path().join("host-home");
    let stale_bin = host_home.join("bin");
    std::fs::create_dir_all(&stale_bin).unwrap();

    let bundled_repobin = write_launcher(&bundle, "repobin", "#!/bin/sh\necho \"bundled-repobin:$*\"\n").unwrap();
    write_launcher(
        &stale_bin,
        "repobin",
        "#!/bin/sh\necho 'stale ~/bin/repobin ran' >&2\nexit 89\n",
    )
    .unwrap();
    symlink("repobin", stale_bin.join("checkleft")).unwrap();
    std::fs::write(
        stale_bin.join("repobin.yaml"),
        "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
    )
    .unwrap();

    sync_checkleft_launcher(&bin, &workspace, Some(&bundled_repobin)).unwrap();
    // Simulate GUI launchd PATH omitting ~/bin while HOME still holds ~/bin/checkleft -> repobin.
    sync_default_checkleft_launcher(
        &bin,
        &workspace,
        Some(&bundled_repobin),
        Some(std::ffi::OsStr::new("/usr/bin:/bin")),
        Some(&host_home),
    )
    .unwrap();
    write_shell_environment(&bin).unwrap();

    assert!(
        !bin.join("checkleft").exists(),
        "$BOSS_WORKER_BIN_DIR/checkleft must remain absent when REPOBIN.toml does not declare checkleft"
    );

    let scoped_home = root.path().join("scoped-home");
    std::fs::create_dir_all(&scoped_home).unwrap();
    let snapshot = root.path().join("snapshot.sh");
    std::fs::write(
        &snapshot,
        format!("export PATH={}:/usr/bin:/bin\n", sh_quote(&stale_bin.to_string_lossy())),
    )
    .unwrap();

    #[cfg(target_os = "macos")]
    let shells = ["/bin/bash", "/bin/zsh"];
    #[cfg(not(target_os = "macos"))]
    let shells = ["/bin/bash"];
    for shell in shells {
        let script = format!(
            "export PATH={}:/usr/bin:/bin; {} {} -c {}",
            sh_quote(&stale_bin.to_string_lossy()),
            shell_environment_clause(&bin),
            shell,
            sh_quote(&format!(
                "source {} && eval 'checkleft run'",
                sh_quote(&snapshot.to_string_lossy())
            )),
        );
        let output = Command::new("/bin/sh")
            .env("HOME", &scoped_home)
            .env("BOSS_BIN_DIR", &bundle)
            .args(["-c", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{shell}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "bundled-repobin:exec checkleft run",
            "{shell}: bare `checkleft run` in an undeclared workspace must route to bundled repobin"
        );
    }
}

#[test]
fn default_checkleft_launcher_requires_a_repobin_entry_beside_yaml() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let bin = root.path().join("worker-bin");
    let bundle = root.path().join("bundle");
    let host_home = root.path().join("host-home");
    let host_bin = host_home.join("bin");
    std::fs::create_dir_all(&host_bin).unwrap();
    let bundled_repobin = write_launcher(&bundle, "repobin", "#!/bin/sh\nexit 0\n").unwrap();
    write_launcher(&host_bin, "repobin-shim.sh", "#!/bin/sh\nexit 0\n").unwrap();
    symlink("repobin-shim.sh", host_bin.join("checkleft")).unwrap();
    std::fs::write(
        host_bin.join("repobin.yaml"),
        "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
    )
    .unwrap();

    sync_default_checkleft_launcher(
        &bin,
        &workspace,
        Some(&bundled_repobin),
        Some(std::ffi::OsStr::new("/usr/bin:/bin")),
        Some(&host_home),
    )
    .unwrap();
    let mut defaults = bin.as_os_str().to_os_string();
    defaults.push(".defaults");
    assert!(
        !std::path::PathBuf::from(defaults).join("checkleft").exists(),
        "yaml without a `repobin` entry must not count as a default-mode install"
    );
}

#[test]
fn default_checkleft_launcher_follows_repobin_first_matching_yaml() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let bin = root.path().join("worker-bin");
    let bundle = root.path().join("bundle");
    let earlier_dir = root.path().join("earlier-bin");
    let host_home = root.path().join("host-home");
    let later_dir = host_home.join("bin");
    std::fs::create_dir_all(&earlier_dir).unwrap();
    std::fs::create_dir_all(&later_dir).unwrap();

    let bundled_repobin = write_launcher(&bundle, "repobin", "#!/bin/sh\nexit 0\n").unwrap();

    // Earlier PATH directory has repobin + repobin.yaml WITHOUT checkleft.
    write_launcher(&earlier_dir, "repobin", "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::write(
        earlier_dir.join("repobin.yaml"),
        "version: 1\ntools:\n  other:\n    repo: git@github.com:spinyfin/other.git\n",
    )
    .unwrap();

    // Later directory (~/bin) has repobin + repobin.yaml WITH checkleft + checkleft shim.
    write_launcher(&later_dir, "repobin", "#!/bin/sh\nexit 0\n").unwrap();
    symlink("repobin", later_dir.join("checkleft")).unwrap();
    std::fs::write(
        later_dir.join("repobin.yaml"),
        "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
    )
    .unwrap();

    let path_var = std::env::join_paths([&earlier_dir, &later_dir]).unwrap();
    sync_default_checkleft_launcher(
        &bin,
        &workspace,
        Some(&bundled_repobin),
        Some(&path_var),
        Some(&host_home),
    )
    .unwrap();

    let mut defaults = bin.as_os_str().to_os_string();
    defaults.push(".defaults");
    assert!(
        !std::path::PathBuf::from(defaults).join("checkleft").exists(),
        "must not write .defaults/checkleft when the first matching repobin.yaml does not configure checkleft"
    );
}

#[test]
fn refresh_stale_host_repobin_upgrades_divergent_regular_file_and_skips_symlinks() {
    use std::os::unix::fs::symlink;
    use std::time::{Duration, SystemTime};

    let root = tempfile::tempdir().unwrap();
    let bundle = root.path().join("bundle");
    let host_home = root.path().join("home");
    let host_bin = host_home.join("bin");
    std::fs::create_dir_all(&host_bin).unwrap();

    let bundled = write_launcher(&bundle, "repobin", "#!/bin/sh\necho new-bundled\n").unwrap();
    let stale = write_launcher(&host_bin, "repobin", "#!/bin/sh\necho stale-host\n").unwrap();
    std::fs::write(
        host_bin.join("repobin.yaml"),
        "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
    )
    .unwrap();

    let now = SystemTime::now();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(now - Duration::from_secs(120))
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&bundled)
        .unwrap()
        .set_modified(now)
        .unwrap();

    let refreshed = refresh_stale_host_repobin(&bundled, Some(std::ffi::OsStr::new("/usr/bin")), Some(&host_home))
        .unwrap()
        .expect("older regular-file peer repobin must be refreshed");
    assert_eq!(refreshed, stale);
    assert_eq!(
        std::fs::read_to_string(&stale).unwrap(),
        "#!/bin/sh\necho new-bundled\n"
    );
    assert_eq!(
        std::fs::metadata(&stale).unwrap().modified().unwrap(),
        std::fs::metadata(&bundled).unwrap().modified().unwrap(),
        "refresh must preserve the bundled binary's mtime, not stamp now"
    );

    // Calling again when contents already match must be a no-op even if
    // someone later stamps the peer with a newer mtime.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&stale)
        .unwrap()
        .set_modified(now + Duration::from_secs(120))
        .unwrap();
    assert!(
        refresh_stale_host_repobin(&bundled, Some(std::ffi::OsStr::new("/usr/bin")), Some(&host_home))
            .unwrap()
            .is_none(),
        "peer with identical bytes must not be rewritten"
    );

    // A symlink peer must never be overwritten or replaced.
    let target = write_launcher(root.path(), "dev-repobin", "#!/bin/sh\necho dev-target\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&target)
        .unwrap()
        .set_modified(now - Duration::from_secs(120))
        .unwrap();
    std::fs::remove_file(&stale).unwrap();
    symlink(&target, &stale).unwrap();
    assert!(
        refresh_stale_host_repobin(&bundled, Some(std::ffi::OsStr::new("/usr/bin")), Some(&host_home))
            .unwrap()
            .is_none(),
        "symlink peer repobin must not be modified"
    );
    assert!(std::fs::symlink_metadata(&stale).unwrap().file_type().is_symlink());
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "#!/bin/sh\necho dev-target\n"
    );
}

#[test]
fn refresh_stale_host_repobin_replaces_older_release_with_preserved_build_mtime() {
    // Two prebuilt releases, both already built (B's mtime is in the past).
    // Installing A preserves its build mtime, allowing a later install of B
    // to refresh the peer even though B was built before A was installed.
    use std::time::{Duration, SystemTime};

    let root = tempfile::tempdir().unwrap();
    let host_home = root.path().join("home");
    let host_bin = host_home.join("bin");
    std::fs::create_dir_all(&host_bin).unwrap();
    std::fs::write(
        host_bin.join("repobin.yaml"),
        "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
    )
    .unwrap();

    let release_a_dir = root.path().join("release-a");
    let release_b_dir = root.path().join("release-b");
    let release_a = write_launcher(&release_a_dir, "repobin", "#!/bin/sh\necho release-a\n").unwrap();
    let release_b = write_launcher(&release_b_dir, "repobin", "#!/bin/sh\necho release-b\n").unwrap();

    let now = SystemTime::now();
    let a_built = now - Duration::from_secs(3600);
    let b_built = now - Duration::from_secs(1800);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&release_a)
        .unwrap()
        .set_modified(a_built)
        .unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&release_b)
        .unwrap()
        .set_modified(b_built)
        .unwrap();

    let peer = write_launcher(&host_bin, "repobin", "#!/bin/sh\necho older-host\n").unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&peer)
        .unwrap()
        .set_modified(a_built - Duration::from_secs(120))
        .unwrap();
    refresh_stale_host_repobin(&release_a, Some(std::ffi::OsStr::new("/usr/bin")), Some(&host_home))
        .unwrap()
        .expect("install A must refresh the older peer");
    assert_eq!(
        std::fs::metadata(&peer).unwrap().modified().unwrap(),
        std::fs::metadata(&release_a).unwrap().modified().unwrap(),
    );

    let refreshed = refresh_stale_host_repobin(&release_b, Some(std::ffi::OsStr::new("/usr/bin")), Some(&host_home))
        .unwrap()
        .expect("A peer with its preserved build timestamp must be replaced by B");
    assert_eq!(refreshed, peer);
    assert_eq!(std::fs::read_to_string(&peer).unwrap(), "#!/bin/sh\necho release-b\n");
    assert_eq!(
        std::fs::metadata(&peer).unwrap().modified().unwrap(),
        std::fs::metadata(&release_b).unwrap().modified().unwrap(),
        "replaced peer must carry B's bundled mtime"
    );
}

#[test]
fn refresh_stale_host_repobin_preserves_newer_or_same_age_regular_file_build() {
    use std::time::{Duration, SystemTime};

    let root = tempfile::tempdir().unwrap();
    let host_home = root.path().join("home");
    let host_bin = host_home.join("bin");
    let bundled = write_launcher(&root.path().join("bundle"), "repobin", "#!/bin/sh\necho bundled\n").unwrap();
    let peer = write_launcher(&host_bin, "repobin", "#!/bin/sh\necho local-build\n").unwrap();
    std::fs::write(
        host_bin.join("repobin.yaml"),
        "version: 1\ntools:\n  checkleft:\n    repo: git@github.com:spinyfin/mono.git\n",
    )
    .unwrap();
    let built = SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&bundled)
        .unwrap()
        .set_modified(built)
        .unwrap();
    for peer_mtime in [built, built + Duration::from_secs(120)] {
        std::fs::File::options()
            .write(true)
            .open(&peer)
            .unwrap()
            .set_modified(peer_mtime)
            .unwrap();
        let before = std::fs::metadata(&peer).unwrap().modified().unwrap();
        assert!(
            refresh_stale_host_repobin(&bundled, Some(std::ffi::OsStr::new("/usr/bin")), Some(&host_home))
                .unwrap()
                .is_none(),
            "a newer or same-age regular-file local build must not be downgraded"
        );
        assert_eq!(std::fs::read_to_string(&peer).unwrap(), "#!/bin/sh\necho local-build\n");
        assert_eq!(std::fs::metadata(&peer).unwrap().modified().unwrap(), before);
    }
}
