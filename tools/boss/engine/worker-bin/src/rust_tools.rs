//! Refuse host Rust toolchain proxies before they can install into worker homes.
//!
//! Refusing launchers are written only when the workspace uses a Bazel Rust
//! toolchain (`rules_rust` / `rules_rs` in `MODULE.bazel` or a `WORKSPACE`
//! file). Cargo-only repositories keep host `cargo` / `rustc` / `rustfmt`.

use std::io;
use std::path::Path;

pub const BARE_RUST_TOOLS: &[&str] = &["rustfmt", "rustc", "cargo", "rustup"];

const BAZEL_MODULE_FILES: &[&str] = &["MODULE.bazel", "WORKSPACE.bazel", "WORKSPACE"];

/// A literal so the Python launch guard can embed the same advice with concat!.
/// Keep it safe inside the single-quoted Python in the shell hook.
#[macro_export]
macro_rules! rust_tool_refusal_message {
    () => {
        "Bare Rust tools are refused in Boss workers: host rustup proxies are not hermetic and may install a whole toolchain into the worker home. Format with bin/checkleft fix or bazel run @rules_rust//tools/upstream_wrapper:rustfmt -- <files>. Build and test with bazel build / bazel test; for Cargo maintenance use bazel run @rules_rust//tools/upstream_wrapper:cargo -- <args>. Use the Bazel toolchain, not rustup."
    };
}

/// True when the workspace's Bazel module (or WORKSPACE file) declares
/// `rules_rust` or `rules_rs`. A Cargo-only checkout has neither and must
/// keep host cargo.
pub fn workspace_uses_bazel_rust_toolchain(workspace: &Path) -> bool {
    BAZEL_MODULE_FILES.iter().any(|name| {
        std::fs::read_to_string(workspace.join(name))
            .ok()
            .is_some_and(|text| starlark_declares_rust_rules(&text))
    })
}

fn starlark_declares_rust_rules(text: &str) -> bool {
    text.lines().any(|raw| {
        let code = raw.split_once('#').map(|(c, _)| c).unwrap_or(raw);
        let collapsed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        collapsed.contains("name=\"rules_rust\"")
            || collapsed.contains("name='rules_rust'")
            || collapsed.contains("name=\"rules_rs\"")
            || collapsed.contains("name='rules_rs'")
            || collapsed.contains("@rules_rust")
            || collapsed.contains("@rules_rs")
    })
}

/// Write refusing launchers when the workspace uses a Bazel Rust toolchain;
/// remove leftovers otherwise so a reused worker-bin directory cannot keep
/// blocking host cargo in a Cargo-only repo.
pub fn sync_refusals(dir: &Path, workspace: &Path) -> io::Result<()> {
    if workspace_uses_bazel_rust_toolchain(workspace) {
        write_refusals(dir)
    } else {
        remove_refusals(dir)
    }
}

fn write_refusals(dir: &Path) -> io::Result<()> {
    for name in BARE_RUST_TOOLS {
        let message = format!("{name}: {}", rust_tool_refusal_message!());
        crate::write_launcher(
            dir,
            name,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' {} >&2\nexit 127\n",
                crate::sh_quote(&message)
            ),
        )?;
    }
    Ok(())
}

fn remove_refusals(dir: &Path) -> io::Result<()> {
    for name in BARE_RUST_TOOLS {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::environment::{shell_environment_clause, write_shell_environment};
    use crate::{sh_quote, write_launcher};
    use std::process::Command;

    #[test]
    fn worker_shells_refuse_host_rust_but_allow_explicit_toolchain_paths() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("worker bin");
        let host = root.path().join("host");
        let home = root.path().join("isolated home");
        std::fs::create_dir_all(&home).unwrap();
        for name in BARE_RUST_TOOLS {
            write_launcher(&host, name, "#!/bin/sh\necho host-proxy-ran\nexit 99\n").unwrap();
        }
        // Model the Bazel wrapper executing its resolved toolchain binary by
        // path, rather than looking up a bare tool name in the worker PATH.
        let hermetic = write_launcher(
            &root.path().join("toolchain"),
            "rustfmt",
            "#!/bin/sh\necho hermetic-tool\n",
        )
        .unwrap();
        write_launcher(
            &host,
            "bazel",
            &format!("#!/bin/sh\nexec {}\n", sh_quote(&hermetic.to_string_lossy())),
        )
        .unwrap();
        std::fs::write(
            root.path().join("MODULE.bazel"),
            "bazel_dep(name = \"rules_rs\", version = \"0.2.5\")\n",
        )
        .unwrap();
        sync_refusals(&bin, root.path()).unwrap();
        write_shell_environment(&bin).unwrap();
        let reset = format!("export PATH={}:/usr/bin:/bin", sh_quote(&host.to_string_lossy()));
        let snapshot = root.path().join("snapshot.sh");
        std::fs::write(&snapshot, &reset).unwrap();
        std::fs::write(home.join(".bash_profile"), &reset).unwrap();
        std::fs::write(home.join(".zprofile"), &reset).unwrap();

        #[cfg(target_os = "macos")]
        let shells = ["/bin/bash", "/bin/zsh"];
        #[cfg(not(target_os = "macos"))]
        let shells = ["/bin/bash"];
        for shell in shells {
            for (mode, flags, prefix) in [
                ("inherited PATH", "-c", String::new()),
                ("login with isolated HOME", "-lc", String::new()),
                (
                    "snapshot",
                    "-c",
                    format!("source {} && ", sh_quote(&snapshot.to_string_lossy())),
                ),
                ("PATH reset", "-c", format!("{reset}; ")),
            ] {
                for (probe, expected_code) in [
                    ("rustfmt --edition 2024 example.rs", 127),
                    ("cargo fmt", 127),
                    ("rustc --version", 127),
                    ("rustup show", 127),
                    ("bazel run @rules_rust//tools/upstream_wrapper:rustfmt -- example.rs", 0),
                ] {
                    let script = format!(
                        "{reset}; {} {shell} {flags} {}",
                        shell_environment_clause(&bin),
                        sh_quote(&format!("{prefix}{probe}")),
                    );
                    let output = Command::new("/bin/sh")
                        .env("HOME", &home)
                        .env_remove("BOSS_BIN_DIR")
                        .args(["-c", &script])
                        .output()
                        .unwrap();
                    assert_eq!(
                        output.status.code(),
                        Some(expected_code),
                        "{shell}/{mode}/{probe}: {output:?}"
                    );
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if expected_code == 127 {
                        assert!(stdout.is_empty(), "host proxy must never run: {stdout}");
                        assert!(stderr.contains("bin/checkleft fix"), "{stderr}");
                        assert!(
                            stderr.contains("bazel run @rules_rust//tools/upstream_wrapper:rustfmt"),
                            "{stderr}"
                        );
                        assert!(
                            stderr.contains("bazel run @rules_rust//tools/upstream_wrapper:cargo"),
                            "{stderr}"
                        );
                    } else {
                        assert_eq!(stdout.trim(), "hermetic-tool");
                    }
                    assert!(!home.join(".rustup").exists());
                    assert!(!home.join(".cargo").exists());
                }
            }
        }
    }

    #[test]
    fn non_bazel_workspace_gets_no_rust_refusal_launchers() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("appoint");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("Cargo.toml"), "[package]\nname = \"appoint\"\n").unwrap();
        sync_refusals(&bin, &workspace).unwrap();
        for name in BARE_RUST_TOOLS {
            assert!(
                !bin.join(name).exists(),
                "{name} must not be refused in a Cargo-only workspace"
            );
        }
        assert!(!workspace_uses_bazel_rust_toolchain(&workspace));
    }

    #[test]
    fn bazel_rules_rs_workspace_writes_rust_refusal_launchers() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("mono");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("MODULE.bazel"),
            "module(name = \"mono\")\nbazel_dep(\n    name = \"rules_rs\",\n    version = \"0.2.5\",\n)\n",
        )
        .unwrap();
        sync_refusals(&bin, &workspace).unwrap();
        for name in BARE_RUST_TOOLS {
            assert!(bin.join(name).is_file(), "{name} must be a refusing launcher");
        }
        assert!(workspace_uses_bazel_rust_toolchain(&workspace));
    }

    #[test]
    fn leftover_refusals_are_removed_when_workspace_has_no_rust_rules() {
        let root = tempfile::tempdir().unwrap();
        let bazel = root.path().join("mono");
        let cargo_only = root.path().join("appoint");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bazel).unwrap();
        std::fs::create_dir_all(&cargo_only).unwrap();
        std::fs::write(
            bazel.join("MODULE.bazel"),
            "bazel_dep(name = \"rules_rs\", version = \"0.2.5\")\n",
        )
        .unwrap();
        sync_refusals(&bin, &bazel).unwrap();
        assert!(bin.join("cargo").is_file());
        sync_refusals(&bin, &cargo_only).unwrap();
        for name in BARE_RUST_TOOLS {
            assert!(!bin.join(name).exists(), "leftover {name} must be removed");
        }
    }

    #[test]
    fn commented_rules_rs_mention_does_not_enable_refusals() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("MODULE.bazel"),
            "# bazel_dep(name = \"rules_rs\", version = \"0.2.5\")\nmodule(name = \"py\")\n",
        )
        .unwrap();
        assert!(!workspace_uses_bazel_rust_toolchain(root.path()));
    }

    #[test]
    fn starlark_detects_bazel_labels_and_bazel_dep_names() {
        assert!(starlark_declares_rust_rules(
            r#"load("@rules_rust//rust:repositories.bzl", "rules_rust_dependencies")"#
        ));
        assert!(starlark_declares_rust_rules(
            r#"http_archive(
    name = "rules_rust",
    sha256 = "abc",
)"#
        ));
        assert!(starlark_declares_rust_rules(
            r#"bazel_dep(name = "rules_rs", version = "0.2.5")"#
        ));
        assert!(!starlark_declares_rust_rules(
            r#"# bazel_dep(name = "rules_rs", version = "0.2.5")"#
        ));
        assert!(!starlark_declares_rust_rules(
            r#"bazel_dep(name = "rules_python", version = "1.0")"#
        ));
    }

    #[test]
    fn workspace_file_load_of_rules_rust_enables_refusals() {
        let root = tempfile::tempdir().unwrap();
        let contents = r#"http_archive(
    name = "rules_rust",
    sha256 = "abc",
)
"#;
        std::fs::write(root.path().join("WORKSPACE.bazel"), contents).unwrap();
        let read = std::fs::read_to_string(root.path().join("WORKSPACE.bazel")).unwrap();
        assert!(
            starlark_declares_rust_rules(&read),
            "detector missed WORKSPACE contents: {read:?}"
        );
        assert!(workspace_uses_bazel_rust_toolchain(root.path()));
    }
}
