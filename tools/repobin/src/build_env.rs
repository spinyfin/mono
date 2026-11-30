use std::collections::{BTreeSet, HashSet};
use std::env;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sha2::{Digest, Sha256};

use crate::bazel::source_label_to_path;

/// Workspace-root files that govern toolchains, dependency resolution, lockfiles,
/// and package ignore rules outside individual target `deps(...)` queries.
const WORKSPACE_ROOT_INPUTS: &[&str] = &[
    ".bazelversion",
    ".bazelignore",
    "MODULE.bazel",
    "MODULE.bazel.lock",
    "WORKSPACE",
    "WORKSPACE.bazel",
    "WORKSPACE.bzlmod",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "rust-toolchain",
];

/// Compute a deterministic, Bazel-free digest of the build environment and
/// workspace-wide lockfile/toolchain inputs for `target`.
///
/// Two checkouts on the same host with identical lockfiles, `.bazelversion`,
/// effective `.bazelrc` rules, and build flags produce the exact same `env_key`
/// even when their workspace paths or scoped `$HOME` directories differ.
pub(crate) fn compute_env_key(
    cache_version: u32,
    repo_root: &Path,
    target: &str,
    build_flags: &[String],
    startup_flags: &[String],
) -> String {
    let mut hasher = Sha256::new();
    update_framed(&mut hasher, "cache_version", &cache_version.to_le_bytes());
    update_framed(&mut hasher, "target", target.as_bytes());
    update_framed(&mut hasher, "host_os", env::consts::OS.as_bytes());
    update_framed(&mut hasher, "host_arch", env::consts::ARCH.as_bytes());

    #[cfg(target_os = "macos")]
    {
        match fs::read_link("/var/db/xcode_select_link") {
            Ok(link) => update_framed(&mut hasher, "xcode_select_link:present", link.as_os_str().as_bytes()),
            Err(_) => update_framed(&mut hasher, "xcode_select_link:absent", b""),
        }
    }

    update_framed(
        &mut hasher,
        "build_flags_count",
        &(build_flags.len() as u64).to_le_bytes(),
    );
    for flag in build_flags {
        update_framed(&mut hasher, "build_flag", flag.as_bytes());
    }

    let bazelrc_lines = collect_effective_bazelrc_lines(
        repo_root,
        startup_flags,
        env::var_os("HOME").map(PathBuf::from).as_deref(),
    );
    update_framed(
        &mut hasher,
        "bazelrc_count",
        &(bazelrc_lines.len() as u64).to_le_bytes(),
    );
    for line in &bazelrc_lines {
        update_framed(&mut hasher, "bazelrc_line", line.as_bytes());
    }

    let inherited_vars = collect_inherited_env_vars(build_flags, &bazelrc_lines);
    update_framed(
        &mut hasher,
        "inherited_env_count",
        &(inherited_vars.len() as u64).to_le_bytes(),
    );
    for name in &inherited_vars {
        update_framed(&mut hasher, "inherited_env_name", name.as_bytes());
        match env::var_os(name) {
            Some(val) => update_framed(&mut hasher, "inherited_env_val:present", val.as_bytes()),
            None => update_framed(&mut hasher, "inherited_env_val:absent", b""),
        }
    }

    for rel in WORKSPACE_ROOT_INPUTS {
        update_framed(&mut hasher, "workspace_input_path", rel.as_bytes());
        match file_sha256(&repo_root.join(rel)) {
            Some(sha) => update_framed(&mut hasher, "workspace_input:present", sha.as_bytes()),
            None => update_framed(&mut hasher, "workspace_input:absent", b""),
        }
    }

    let module_refs = collect_module_bazel_referenced_files(repo_root);
    update_framed(
        &mut hasher,
        "module_refs_count",
        &(module_refs.len() as u64).to_le_bytes(),
    );
    for rel in &module_refs {
        update_framed(&mut hasher, "module_ref_path", rel.as_bytes());
        match file_sha256(&repo_root.join(rel)) {
            Some(sha) => update_framed(&mut hasher, "module_ref:present", sha.as_bytes()),
            None => update_framed(&mut hasher, "module_ref:absent", b""),
        }
    }

    if is_stamped_build(build_flags, &bazelrc_lines) {
        let head = read_repo_head(repo_root).unwrap_or_else(|| "unknown-head".to_string());
        update_framed(&mut hasher, "stamp:enabled", head.as_bytes());
    } else {
        update_framed(&mut hasher, "stamp:disabled", b"");
    }

    hex_digest(hasher)
}

pub(crate) fn update_framed(hasher: &mut Sha256, tag: &str, bytes: &[u8]) {
    hasher.update((tag.len() as u64).to_le_bytes());
    hasher.update(tag.as_bytes());
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

pub(crate) fn hex_digest(hasher: Sha256) -> String {
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn file_sha256(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    Some(hex_digest(hasher))
}

/// Parse `.bazelignore` directory prefixes (normalized without leading/trailing `/`).
pub(crate) fn parse_bazelignore(repo_root: &Path) -> BTreeSet<String> {
    let Ok(raw) = fs::read_to_string(repo_root.join(".bazelignore")) else {
        return BTreeSet::new();
    };
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.trim_matches('/').to_string())
        .filter(|line| !line.is_empty())
        .collect()
}

/// Enumerate all non-subpackage files inside `pkg_dir` (relative to `repo_root`).
///
/// In Bazel, `glob(...)` never crosses into subdirectories that carry their own
/// `BUILD` or `BUILD.bazel` file. Recording this sorted relative file list for
/// packages whose `BUILD` file uses `glob(` ensures adding or removing a
/// globbed file invalidates the cache without calling Bazel.
pub(crate) fn list_package_files(
    repo_root: &Path,
    pkg_dir: &str,
    bazelignore: &BTreeSet<String>,
) -> Option<Vec<String>> {
    let pkg_root = if pkg_dir.is_empty() {
        repo_root.to_path_buf()
    } else {
        repo_root.join(pkg_dir)
    };
    if !pkg_root.is_dir() {
        return None;
    }

    let mut out = Vec::new();
    walk_package_dir(repo_root, &pkg_root, &pkg_root, bazelignore, &mut out)?;
    out.sort();
    Some(out)
}

fn walk_package_dir(
    repo_root: &Path,
    pkg_root: &Path,
    current: &Path,
    bazelignore: &BTreeSet<String>,
    out: &mut Vec<String>,
) -> Option<()> {
    let entries = fs::read_dir(current).ok()?;
    let mut sorted_entries: Vec<_> = entries.filter_map(Result::ok).collect();
    sorted_entries.sort_by_key(|e| e.file_name());

    for entry in sorted_entries {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".DS_Store" | ".git" | ".jj" | ".agy" | "target" | "node_modules"
        ) {
            continue;
        }
        if current == repo_root && name_str.starts_with("bazel-") {
            continue;
        }

        let path = entry.path();
        if let Ok(repo_rel) = path.strip_prefix(repo_root) {
            let repo_rel_str = slash_path(repo_rel);
            if bazelignore.contains(&repo_rel_str) {
                continue;
            }
        }

        let file_type = entry.file_type().ok()?;
        if file_type.is_dir() {
            // Stop at Bazel subpackage boundaries.
            if path.join("BUILD.bazel").is_file() || path.join("BUILD").is_file() {
                continue;
            }
            walk_package_dir(repo_root, pkg_root, &path, bazelignore, out)?;
        } else {
            let rel = path.strip_prefix(pkg_root).ok()?;
            out.push(slash_path(rel));
        }
    }
    Some(())
}

pub(crate) fn slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_effective_bazelrc_lines(repo_root: &Path, startup_flags: &[String], home_dir: Option<&Path>) -> Vec<String> {
    let no_system_rc = startup_flags.iter().any(|f| f == "--nosystem_rc");
    let no_workspace_rc = startup_flags.iter().any(|f| f == "--noworkspace_rc");
    let no_home_rc = startup_flags.iter().any(|f| f == "--nohome_rc");

    let mut out = Vec::new();
    let mut visited = HashSet::new();

    if !no_system_rc {
        read_bazelrc_file(Path::new("/etc/bazel.bazelrc"), repo_root, true, &mut visited, &mut out);
    }
    if !no_workspace_rc {
        read_bazelrc_file(&repo_root.join(".bazelrc"), repo_root, true, &mut visited, &mut out);
    }
    if !no_home_rc && let Some(home) = home_dir {
        read_bazelrc_file(&home.join(".bazelrc"), repo_root, true, &mut visited, &mut out);
    }

    for (idx, flag) in startup_flags.iter().enumerate() {
        let rc_arg = if let Some(rest) = flag.strip_prefix("--bazelrc=") {
            Some(rest)
        } else if flag == "--bazelrc" {
            startup_flags.get(idx + 1).map(String::as_str)
        } else {
            None
        };
        if let Some(raw_rc) = rc_arg {
            if raw_rc == "/dev/null" {
                continue;
            }
            let rc_path = resolve_bazelrc_path(raw_rc, repo_root);
            read_bazelrc_file(&rc_path, repo_root, false, &mut visited, &mut out);
        }
    }

    out
}

fn resolve_bazelrc_path(raw: &str, repo_root: &Path) -> PathBuf {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    if let Some(rest) = trimmed.strip_prefix("%workspace%/") {
        return repo_root.join(rest);
    }
    if trimmed == "%workspace%" {
        return repo_root.to_path_buf();
    }
    let path = PathBuf::from(trimmed);
    if path.is_absolute() { path } else { repo_root.join(path) }
}

fn read_bazelrc_file(
    path: &Path,
    repo_root: &Path,
    optional: bool,
    visited: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    let canonical = match fs::canonicalize(path) {
        Ok(canon) => canon,
        Err(_) => {
            if !optional {
                out.push(format!(
                    "__missing_required_bazelrc__:{}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
            return;
        }
    };
    if !visited.insert(canonical.clone()) {
        return;
    }

    let Ok(contents) = fs::read_to_string(&canonical) else {
        if !optional {
            out.push(format!(
                "__unreadable_bazelrc__:{}",
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
        visited.remove(&canonical);
        return;
    };

    for raw_line in join_continued_lines(&contents) {
        let line = strip_unquoted_comment(&raw_line).trim().to_string();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        // Startup lines only configure daemon placement / idle TTL (e.g. scoped
        // worker HOME `startup --output_user_root=...`) and never alter build
        // actions; excluding them lets host and scoped-HOME workers share keys.
        if first == "startup" || first.starts_with("startup:") {
            continue;
        }
        if first == "import" || first == "try-import" {
            let rest = line[first.len()..].trim();
            if !rest.is_empty() {
                let imported = resolve_bazelrc_path(rest, repo_root);
                read_bazelrc_file(&imported, repo_root, first == "try-import", visited, out);
            }
            continue;
        }
        out.push(line);
    }

    visited.remove(&canonical);
}

fn join_continued_lines(contents: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    for line in contents.lines() {
        let trimmed_cr = line.strip_suffix('\r').unwrap_or(line);
        if let Some(prefix) = trimmed_cr.strip_suffix('\\') {
            current.push_str(prefix);
        } else {
            current.push_str(trimmed_cr);
            lines.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn strip_unquoted_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn collect_inherited_env_vars(build_flags: &[String], bazelrc_lines: &[String]) -> BTreeSet<String> {
    let mut vars = BTreeSet::from(["DEVELOPER_DIR".to_string(), "SDKROOT".to_string()]);
    for token in build_flags
        .iter()
        .map(String::as_str)
        .chain(bazelrc_lines.iter().flat_map(|line| line.split_whitespace()))
    {
        for prefix in ["--action_env=", "--host_action_env=", "--repo_env="] {
            if let Some(rest) = token.strip_prefix(prefix) {
                let cleaned = rest.trim_matches('"').trim_matches('\'');
                if !cleaned.is_empty() && !cleaned.contains('=') {
                    vars.insert(cleaned.to_string());
                }
            }
        }
    }
    vars
}

fn collect_module_bazel_referenced_files(repo_root: &Path) -> BTreeSet<String> {
    let Ok(contents) = fs::read_to_string(repo_root.join("MODULE.bazel")) else {
        return BTreeSet::new();
    };
    let mut out = BTreeSet::new();
    for literal in extract_double_quoted_literals(&contents) {
        let normalized = literal.strip_prefix("@@").unwrap_or(&literal);
        if !normalized.starts_with("//") {
            continue;
        }
        if let Some(rel_path) = source_label_to_path(normalized) {
            let abs = repo_root.join(&rel_path);
            if abs.is_file() {
                out.insert(slash_path(&rel_path));
            }
        }
        if let Some(rest) = normalized.strip_prefix("//") {
            let pkg = rest.split_once(':').map_or(rest, |(pkg, _)| pkg);
            let pkg_dir = if pkg.is_empty() {
                repo_root.to_path_buf()
            } else {
                repo_root.join(pkg)
            };
            for candidate in ["BUILD.bazel", "BUILD"] {
                let candidate_abs = pkg_dir.join(candidate);
                if candidate_abs.is_file()
                    && let Ok(rel) = candidate_abs.strip_prefix(repo_root)
                {
                    out.insert(slash_path(rel));
                }
            }
        }
    }
    out
}

fn extract_double_quoted_literals(contents: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in contents.lines() {
        let line = strip_unquoted_comment(raw_line);
        let mut chars = line.chars();
        while let Some(ch) = chars.next() {
            if ch == '"' {
                let mut buf = String::new();
                let mut escaped = false;
                for inner in chars.by_ref() {
                    if escaped {
                        buf.push(inner);
                        escaped = false;
                    } else if inner == '\\' {
                        escaped = true;
                    } else if inner == '"' {
                        break;
                    } else {
                        buf.push(inner);
                    }
                }
                out.push(buf);
            }
        }
    }
    out
}

fn is_stamped_build(build_flags: &[String], bazelrc_lines: &[String]) -> bool {
    let mut stamped = false;
    for line in bazelrc_lines {
        let mut tokens = line.split_whitespace();
        let Some(cmd) = tokens.next() else {
            continue;
        };
        // Plain `build` / `common` lines apply unconditionally; `build:release`
        // only applies if `--config=release` is selected in `build_flags`.
        if cmd == "build" || cmd == "common" {
            for tok in tokens {
                if tok == "--stamp" || tok == "--stamp=true" || tok == "--stamp=1" {
                    stamped = true;
                } else if tok == "--nostamp" || tok == "--stamp=false" || tok == "--stamp=0" {
                    stamped = false;
                }
            }
        }
    }
    for flag in build_flags {
        if flag == "--stamp" || flag == "--stamp=true" || flag == "--stamp=1" || flag == "--config=release" {
            stamped = true;
        } else if flag == "--nostamp" || flag == "--stamp=false" || flag == "--stamp=0" {
            stamped = false;
        }
    }
    stamped
}

fn read_repo_head(repo_root: &Path) -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use tempfile::TempDir;

    use super::{
        collect_effective_bazelrc_lines, collect_module_bazel_referenced_files, compute_env_key, list_package_files,
        parse_bazelignore,
    };

    #[test]
    fn scoped_home_bazelrc_and_host_bazelrc_produce_identical_lines() {
        let temp = TempDir::new().unwrap();
        let host_home = temp.path().join("host-home");
        let scoped_home = temp.path().join("scoped-home");
        let ws_a = temp.path().join("ws-a");
        let ws_b = temp.path().join("ws-b");
        fs::create_dir_all(&host_home).unwrap();
        fs::create_dir_all(&scoped_home).unwrap();
        fs::create_dir_all(&ws_a).unwrap();
        fs::create_dir_all(&ws_b).unwrap();

        let host_rc = host_home.join(".bazelrc");
        fs::write(
            &host_rc,
            "# host config\nstartup --max_idle_secs=7200\nbuild:dev-remote-endpoint --remote_cache=grpc://cache:9092\n",
        )
        .unwrap();
        fs::write(
            scoped_home.join(".bazelrc"),
            format!(
                "# Generated by Boss for a scoped worker HOME.\nstartup --output_user_root=/tmp/out\ntry-import {}\n",
                host_rc.display()
            ),
        )
        .unwrap();

        for ws in [&ws_a, &ws_b] {
            fs::write(
                ws.join(".bazelrc"),
                "build --jobs=200\nimport %workspace%/.ci.bazelrc\n",
            )
            .unwrap();
            fs::write(ws.join(".ci.bazelrc"), "build:ci --curses=no\n").unwrap();
        }

        let host_lines = collect_effective_bazelrc_lines(&ws_a, &[], Some(&host_home));
        let scoped_lines = collect_effective_bazelrc_lines(&ws_b, &[], Some(&scoped_home));
        assert_eq!(host_lines, scoped_lines);
        assert_eq!(
            host_lines,
            vec![
                "build --jobs=200",
                "build:ci --curses=no",
                "build:dev-remote-endpoint --remote_cache=grpc://cache:9092",
            ]
        );
    }

    #[test]
    fn env_key_changes_on_lockfile_toolchain_and_flag_edits_and_matches_across_workspaces() {
        let temp = TempDir::new().unwrap();
        let ws_a = temp.path().join("ws-a");
        let ws_b = temp.path().join("ws-b");
        for ws in [&ws_a, &ws_b] {
            fs::create_dir_all(ws.join("third_party/patches")).unwrap();
            fs::write(ws.join(".bazelversion"), "9.3.3\n").unwrap();
            fs::write(
                ws.join("MODULE.bazel"),
                "single_version_override(patches = [\"//third_party/patches:fix.patch\"])\n",
            )
            .unwrap();
            fs::write(ws.join("MODULE.bazel.lock"), "{\"lock\": 1}\n").unwrap();
            fs::write(ws.join("Cargo.lock"), "version = 4\n").unwrap();
            fs::write(ws.join("third_party/patches/fix.patch"), "diff 1\n").unwrap();
        }

        let flags = vec!["--compilation_mode=opt".to_string()];
        let key_a = compute_env_key(5, &ws_a, "//tools/checkleft:checkleft", &flags, &[]);
        let key_b = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]);
        assert_eq!(
            key_a, key_b,
            "identical workspaces at different paths must share env_key"
        );

        // Changing Cargo.lock changes env_key.
        fs::write(ws_b.join("Cargo.lock"), "version = 4\n# updated crate\n").unwrap();
        let key_cargo = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]);
        assert_ne!(key_a, key_cargo);

        // Changing .bazelversion changes env_key.
        fs::write(ws_b.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(ws_b.join(".bazelversion"), "9.4.0\n").unwrap();
        let key_bazelver = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]);
        assert_ne!(key_a, key_bazelver);

        // Changing a patch referenced in MODULE.bazel changes env_key.
        fs::write(ws_b.join(".bazelversion"), "9.3.3\n").unwrap();
        fs::write(ws_b.join("third_party/patches/fix.patch"), "diff 2\n").unwrap();
        let key_patch = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]);
        assert_ne!(key_a, key_patch);

        // Changing build flags changes env_key.
        let fastbuild_flags = vec![
            "--compilation_mode=opt".to_string(),
            "--compilation_mode=fastbuild".to_string(),
        ];
        let key_flags = compute_env_key(5, &ws_a, "//tools/checkleft:checkleft", &fastbuild_flags, &[]);
        assert_ne!(key_a, key_flags);

        let refs = collect_module_bazel_referenced_files(&ws_a);
        assert!(refs.contains("third_party/patches/fix.patch"));
    }

    #[test]
    fn list_package_files_stops_at_subpackage_boundaries_and_ignores_bazel_symlinks() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("tools/checkleft/src")).unwrap();
        fs::create_dir_all(root.join("tools/checkleft/subpkg/src")).unwrap();
        fs::write(root.join("tools/checkleft/BUILD.bazel"), "rust_binary(...)").unwrap();
        fs::write(root.join("tools/checkleft/src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("tools/checkleft/subpkg/BUILD.bazel"), "rust_library(...)").unwrap();
        fs::write(root.join("tools/checkleft/subpkg/src/lib.rs"), "pub fn f() {}").unwrap();
        fs::write(root.join(".bazelignore"), "tools/checkleft/ignored_dir\n").unwrap();
        fs::create_dir_all(root.join("tools/checkleft/ignored_dir")).unwrap();
        fs::write(root.join("tools/checkleft/ignored_dir/secret.rs"), "").unwrap();

        let ignore: BTreeSet<String> = parse_bazelignore(root);
        let files = list_package_files(root, "tools/checkleft", &ignore).unwrap();
        assert_eq!(files, vec!["BUILD.bazel", "src/main.rs"]);
    }
}
