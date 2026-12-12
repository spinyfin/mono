//! Refuse host Rust toolchain proxies before they can install into worker homes.

use std::io;
use std::path::Path;

pub const BARE_RUST_TOOLS: &[&str] = &["rustfmt", "rustc", "cargo", "rustup"];

/// A literal so the Python launch guard can embed the same advice with concat!.
/// Keep it safe inside the single-quoted Python in the shell hook.
#[macro_export]
macro_rules! rust_tool_refusal_message {
    () => {
        "Bare Rust tools are refused in Boss workers: host rustup proxies are not hermetic and may install a whole toolchain into the worker home. Format with bin/checkleft fix or bazel run @rules_rust//tools/upstream_wrapper:rustfmt -- <files>. Build and test with bazel build / bazel test; for Cargo maintenance use bazel run @rules_rust//tools/upstream_wrapper:cargo -- <args>. Use the Bazel toolchain, not rustup."
    };
}

pub(crate) fn write_refusals(dir: &Path) -> io::Result<()> {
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
}
