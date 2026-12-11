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
///
/// Returns `None` when stamping is enabled but the repository HEAD cannot be
/// resolved via `git` or `jj`, so stamped builds never collapse onto a single
/// constant key.
pub(crate) fn compute_env_key(
    cache_version: u32,
    repo_root: &Path,
    target: &str,
    build_flags: &[String],
    startup_flags: &[String],
) -> Option<String> {
    compute_env_key_with_policy(cache_version, repo_root, target, build_flags, startup_flags, None)
}

fn compute_env_key_with_policy(
    cache_version: u32,
    repo_root: &Path,
    target: &str,
    build_flags: &[String],
    startup_flags: &[String],
    external_module: Option<&str>,
) -> Option<String> {
    let mut hasher = Sha256::new();
    update_framed(&mut hasher, "cache_version", &cache_version.to_le_bytes());
    update_framed(&mut hasher, "target", target.as_bytes());
    update_framed(&mut hasher, "host_os", env::consts::OS.as_bytes());
    update_framed(&mut hasher, "host_arch", env::consts::ARCH.as_bytes());

    #[cfg(target_os = "macos")]
    hash_macos_xcode_identity(&mut hasher, Path::new("/var/db/xcode_select_link"));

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

    if let Some(module) = external_module {
        update_framed(&mut hasher, "env_key_inputs", b"external_tool_objects_v2");
        update_framed(&mut hasher, "external_module", module.as_bytes());
    }
    for rel in WORKSPACE_ROOT_INPUTS {
        if let Some(module) = external_module {
            if matches!(*rel, "Cargo.toml" | "Cargo.lock") {
                continue;
            }
            if *rel == "MODULE.bazel.lock" {
                update_framed(&mut hasher, "workspace_input_path", rel.as_bytes());
                match fs::read_to_string(repo_root.join(rel)) {
                    Ok(raw) => update_framed(
                        &mut hasher,
                        "workspace_input:module_pin",
                        lockfile_module_pin(&raw, module).as_bytes(),
                    ),
                    Err(_) => update_framed(&mut hasher, "workspace_input:absent", b""),
                }
                continue;
            }
        }
        update_framed(&mut hasher, "workspace_input_path", rel.as_bytes());
        match file_sha256(&repo_root.join(rel)) {
            Some(sha) => update_framed(&mut hasher, "workspace_input:present", sha.as_bytes()),
            None => update_framed(&mut hasher, "workspace_input:absent", b""),
        }
    }

    // `rules_rs` resolves feature unification across the entire Cargo
    // workspace (`crate.from_cargo(cargo_toml = "//:Cargo.toml", ...)`), so
    // editing any sibling member's dependency features can change shared
    // crates without touching Cargo.lock or a stale MODULE.bazel.lock.
    let cargo_members = if external_module.is_none() {
        collect_cargo_workspace_member_manifests(repo_root)
    } else {
        BTreeSet::new()
    };
    update_framed(
        &mut hasher,
        "cargo_members_count",
        &(cargo_members.len() as u64).to_le_bytes(),
    );
    for rel in &cargo_members {
        update_framed(&mut hasher, "cargo_member_path", rel.as_bytes());
        match file_sha256(&repo_root.join(rel)) {
            Some(sha) => update_framed(&mut hasher, "cargo_member:present", sha.as_bytes()),
            None => update_framed(&mut hasher, "cargo_member:absent", b""),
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
        let head = read_repo_head(repo_root)?;
        update_framed(&mut hasher, "stamp:enabled", head.as_bytes());
    } else {
        update_framed(&mut hasher, "stamp:disabled", b"");
    }

    Some(hex_digest(hasher))
}

/// External prebuilt tools omit Cargo inputs and use complete module lockfile
/// objects when the repository identity is unambiguous, otherwise the full lockfile.
pub(crate) fn compute_external_tool_env_key(
    cache_version: u32,
    repo_root: &Path,
    target: &str,
    build_flags: &[String],
    startup_flags: &[String],
) -> Option<String> {
    let module = bzlmod_repo_from_label(target)?;
    compute_env_key_with_policy(
        cache_version,
        repo_root,
        target,
        build_flags,
        startup_flags,
        Some(&module),
    )
}

/// Bzlmod repository name from an external label (`@repo//...` or `@@repo+//...`).
/// Main-repository labels (`//...`, `@//...`) return `None`.
pub(crate) fn bzlmod_repo_from_label(target: &str) -> Option<String> {
    let rest = target.strip_prefix("@@").or_else(|| target.strip_prefix('@'))?;
    let repo = rest.split("//").next()?.trim();
    if repo.is_empty() {
        return None;
    }
    Some(repo.trim_end_matches('+').to_string())
}

/// MODULE.bazel is the authoritative version pin; lockfile objects additionally
/// witness extension digests and generated downloads. Only direct module extension
/// identities are narrowed. Aliases and generated repositories fall back to the
/// entire lockfile because an apparent label alone cannot identify their inputs.
pub(crate) fn lockfile_module_pin(lockfile: &str, module: &str) -> String {
    let mut hasher = Sha256::new();
    let parsed = serde_json::from_str::<serde_json::Value>(lockfile).ok();
    let mut objects = std::collections::BTreeMap::new();
    if let Some(root) = parsed.as_ref().and_then(serde_json::Value::as_object) {
        if let Some(extensions) = root.get("moduleExtensions").and_then(serde_json::Value::as_object) {
            let prefix = format!("@@{module}+//");
            if extensions.keys().any(|key| key.starts_with(&prefix)) {
                for (key, value) in extensions {
                    if key.starts_with(&prefix) || value.to_string().contains(module) {
                        objects.insert(key.clone(), value.clone());
                    }
                }
            }
        } else {
            // Older lockfiles may store module facts directly at the root.
            let prefix = format!("modules/{module}/");
            for (key, value) in root {
                if key.starts_with(&prefix) {
                    objects.insert(key.clone(), value.clone());
                }
            }
        }
        if !objects.is_empty() {
            // Registry MODULE.bazel hashes also witness the direct repository,
            // independently of its extension's generated downloads.
            for (section, value) in root {
                if section == "moduleExtensions" {
                    continue;
                }
                if let Some(entries) = value.as_object() {
                    let matching: std::collections::BTreeMap<_, _> = entries
                        .iter()
                        .filter(|(key, _)| key.contains(&format!("/modules/{module}/")))
                        .collect();
                    if !matching.is_empty() {
                        objects.insert(
                            section.clone(),
                            serde_json::to_value(matching).expect("JSON values serialize"),
                        );
                    }
                }
            }
            if let Some(version) = root.get("lockFileVersion") {
                objects.insert("lockFileVersion".into(), version.clone());
            }
        }
    }
    if objects.is_empty() {
        update_framed(&mut hasher, "conservative_lockfile", lockfile.as_bytes());
    } else {
        update_framed(
            &mut hasher,
            "module_objects",
            &serde_json::to_vec(&objects).expect("JSON values serialize"),
        );
    }
    hex_digest(hasher)
}

#[cfg(any(target_os = "macos", test))]
fn hash_macos_xcode_identity(hasher: &mut Sha256, link_path: &Path) {
    match fs::read_link(link_path) {
        Ok(link) => {
            update_framed(hasher, "xcode_select_link:present", link.as_os_str().as_bytes());
            // Hash Xcode's `version.plist` (sibling of `Contents/Developer`) so
            // in-place Xcode upgrades at the same path invalidate the key.
            let plist_sha = link
                .parent()
                .and_then(|p| file_sha256(&p.join("version.plist")))
                .or_else(|| file_sha256(&link.join("version.plist")));
            match plist_sha {
                Some(sha) => update_framed(hasher, "xcode_version_plist:present", sha.as_bytes()),
                None => update_framed(hasher, "xcode_version_plist:absent", b""),
            }
        }
        Err(_) => {
            update_framed(hasher, "xcode_select_link:absent", b"");
            update_framed(hasher, "xcode_version_plist:absent", b"");
        }
    }
}

/// Derive a filesystem-safe repository identifier from `MODULE.bazel` or
/// `WORKSPACE*` so sibling workspaces of the same repository share one
/// dedicated Bazel output base while unrelated repositories (such as pinned
/// foreign repos) remain isolated.
pub(crate) fn repo_identity(repo_root: &Path) -> String {
    if let Ok(raw) = fs::read_to_string(repo_root.join("MODULE.bazel"))
        && let Some(name) = extract_call_name_arg(&raw, "module")
    {
        return name;
    }
    for ws_file in ["WORKSPACE.bazel", "WORKSPACE"] {
        if let Ok(raw) = fs::read_to_string(repo_root.join(ws_file))
            && let Some(name) = extract_call_name_arg(&raw, "workspace")
        {
            return name;
        }
    }
    "default".to_string()
}

fn extract_call_name_arg(contents: &str, fn_name: &str) -> Option<String> {
    // Strip comments and collapse whitespace so both single-line and multi-line
    // `module(\n    name = "mono",\n)` calls parse cleanly.
    let mut stripped = String::with_capacity(contents.len());
    for line in contents.lines() {
        let code = line.split('#').next().unwrap_or("");
        stripped.push_str(code);
        stripped.push(' ');
    }
    let needle = format!("{fn_name}(");
    let start = stripped.find(&needle)?;
    let after_open = &stripped[start + needle.len()..];
    let end = after_open.find(')')?;
    let body = &after_open[..end];
    let name_pos = body.find("name")?;
    let after_name = body[name_pos + "name".len()..].trim_start();
    let after_eq = after_name.strip_prefix('=')?.trim_start();
    let quote = after_eq.chars().next().filter(|&c| c == '"' || c == '\'')?;
    let rest = &after_eq[1..];
    let close = rest.find(quote)?;
    let sanitized: String = rest[..close]
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    (!sanitized.is_empty()).then_some(sanitized)
}

/// Collect all Cargo workspace member `Cargo.toml` paths (repo-relative) that
/// feed `rules_rs` feature unification, combining `[workspace].members`
/// (with glob and `exclude` support) from root `Cargo.toml` and any live
/// `FILE:@@//.../Cargo.toml` inputs recorded in `MODULE.bazel.lock`.
pub(crate) fn collect_cargo_workspace_member_manifests(repo_root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();

    if let Ok(raw) = fs::read_to_string(repo_root.join("Cargo.toml"))
        && let Ok(parsed) = toml::from_str::<toml::Value>(&raw)
        && let Some(ws) = parsed.get("workspace").and_then(toml::Value::as_table)
    {
        let excludes: Vec<String> = ws
            .get("exclude")
            .and_then(toml::Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(toml::Value::as_str)
                    .map(normalize_member_pattern)
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        if let Some(members) = ws.get("members").and_then(toml::Value::as_array) {
            for member in members.iter().filter_map(toml::Value::as_str) {
                let norm = normalize_member_pattern(member);
                if norm.is_empty() {
                    continue;
                }
                if norm.contains(['*', '?', '[']) {
                    let mut matched_dirs = Vec::new();
                    expand_member_glob(repo_root, &norm, &mut matched_dirs);
                    for dir in matched_dirs {
                        if excludes.iter().any(|ex| glob_match_path(ex, &dir)) {
                            continue;
                        }
                        let manifest = format!("{dir}/Cargo.toml");
                        if repo_root.join(&manifest).is_file() {
                            out.insert(manifest);
                        }
                    }
                } else if !excludes.iter().any(|ex| glob_match_path(ex, &norm)) {
                    out.insert(format!("{norm}/Cargo.toml"));
                }
            }
        }
    }

    if let Ok(lock_raw) = fs::read_to_string(repo_root.join("MODULE.bazel.lock")) {
        for line in lock_raw.lines() {
            if let Some(idx) = line.find("FILE:@@//") {
                let rest = &line[idx + "FILE:@@//".len()..];
                let path = rest.split_whitespace().next().unwrap_or("");
                if (path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
                    && !path.is_empty()
                    && Path::new(path)
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                {
                    out.insert(path.to_string());
                }
            }
        }
    }

    out.remove("Cargo.toml");
    out
}

fn normalize_member_pattern(raw: &str) -> String {
    raw.trim().trim_start_matches("./").trim_matches('/').to_string()
}

fn expand_member_glob(repo_root: &Path, pattern: &str, out: &mut Vec<String>) {
    fn walk(repo_root: &Path, dir: &Path, pattern: &str, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if matches!(name_str.as_ref(), ".git" | ".jj" | ".agy" | "target" | "node_modules")
                || (dir == repo_root && name_str.starts_with("bazel-"))
            {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let path = entry.path();
            if let Ok(rel) = path.strip_prefix(repo_root) {
                let rel_str = slash_path(rel);
                if glob_match_path(pattern, &rel_str) {
                    out.push(rel_str);
                }
                walk(repo_root, &path, pattern, out);
            }
        }
    }
    walk(repo_root, repo_root, pattern, out);
}

fn glob_match_path(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let path_segs: Vec<&str> = path.split('/').collect();
    fn match_segs(pat: &[&str], path: &[&str]) -> bool {
        match (pat.first(), path.first()) {
            (None, None) => true,
            (Some(&"**"), _) => match_segs(&pat[1..], path) || (!path.is_empty() && match_segs(pat, &path[1..])),
            (Some(&p), Some(&s)) => glob_match_segment(p, s) && match_segs(&pat[1..], &path[1..]),
            _ => false,
        }
    }
    match_segs(&pat_segs, &path_segs)
}

fn glob_match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let (mut star_p, mut star_t) = (None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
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
    let trimmed = raw.trim();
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

    let logical_lines = match crate::bazelrc_lex::logical_bazelrc_lines(&contents) {
        Ok(lines) => lines,
        Err(_) => {
            let sha = file_sha256(&canonical).unwrap_or_default();
            out.push(format!(
                "__malformed_bazelrc__:{}:{sha}",
                path.file_name().unwrap_or_default().to_string_lossy()
            ));
            visited.remove(&canonical);
            return;
        }
    };

    for (_line_no, raw_line) in logical_lines {
        let tokens = match crate::bazelrc_lex::shell_split(&raw_line) {
            Ok(tokens) => tokens,
            Err(_) => {
                let trimmed = raw_line.trim();
                if !trimmed.is_empty() {
                    out.push(format!("__malformed_bazelrc_line__:{trimmed}"));
                }
                continue;
            }
        };
        let Some(first) = tokens.first().map(String::as_str) else {
            continue;
        };
        // Startup lines only configure daemon placement / idle TTL (e.g. scoped
        // worker HOME `startup --output_user_root=...`) and never alter build
        // actions; excluding them lets host and scoped-HOME workers share keys.
        if first == "startup" || first.starts_with("startup:") {
            continue;
        }
        if first == "import" || first == "try-import" {
            if let Some(raw_import) = tokens.get(1) {
                let imported = resolve_bazelrc_path(raw_import, repo_root);
                read_bazelrc_file(&imported, repo_root, first == "try-import", visited, out);
            }
            continue;
        }
        out.push(tokens.join(" "));
    }

    visited.remove(&canonical);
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
    let mut bzl_queue = Vec::new();
    let mut visited_bzl = HashSet::new();

    for literal in extract_double_quoted_literals(&contents) {
        let normalized = literal.strip_prefix("@@").unwrap_or(&literal);
        if !normalized.starts_with("//") {
            continue;
        }
        if let Some(rel_path) = source_label_to_path(normalized) {
            let abs = repo_root.join(&rel_path);
            if abs.is_file() {
                let rel_str = slash_path(&rel_path);
                if rel_str.ends_with(".bzl") && visited_bzl.insert(rel_str.clone()) {
                    bzl_queue.push(rel_str.clone());
                }
                out.insert(rel_str);
            }
        }
        record_package_build_files(repo_root, normalized, &mut out);
    }

    // Follow first-party `load(...)` chains from MODULE.bazel extension `.bzl`
    // files (e.g. `load(":codex_cli_version.bzl", ...)` or `load("//pkg:defs.bzl", ...)`).
    while let Some(bzl_rel) = bzl_queue.pop() {
        let Ok(bzl_text) = fs::read_to_string(repo_root.join(&bzl_rel)) else {
            continue;
        };
        let bzl_pkg = Path::new(&bzl_rel).parent().map(slash_path).unwrap_or_default();
        for load_label in extract_bzl_load_labels(&bzl_text) {
            let normalized = load_label.strip_prefix("@@").unwrap_or(&load_label);
            let resolved_label = if let Some(local_file) = normalized.strip_prefix(':') {
                if bzl_pkg.is_empty() {
                    format!("//:{local_file}")
                } else {
                    format!("//{bzl_pkg}:{local_file}")
                }
            } else if normalized.starts_with("//") {
                normalized.to_string()
            } else {
                continue;
            };

            if let Some(rel_path) = source_label_to_path(&resolved_label) {
                let abs = repo_root.join(&rel_path);
                if abs.is_file() {
                    let rel_str = slash_path(&rel_path);
                    if rel_str.ends_with(".bzl") && visited_bzl.insert(rel_str.clone()) {
                        bzl_queue.push(rel_str.clone());
                    }
                    out.insert(rel_str);
                }
            }
            record_package_build_files(repo_root, &resolved_label, &mut out);
        }
    }

    out
}

fn record_package_build_files(repo_root: &Path, normalized_label: &str, out: &mut BTreeSet<String>) {
    if let Some(rest) = normalized_label.strip_prefix("//") {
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

/// Extract the first string literal argument from every `load(...)` call in a
/// Starlark `.bzl` file (handles both single-line and multi-line `load(\n "...").`).
fn extract_bzl_load_labels(contents: &str) -> Vec<String> {
    let mut stripped = String::with_capacity(contents.len());
    for line in contents.lines() {
        let mut in_s = false;
        let mut in_d = false;
        let mut esc = false;
        for ch in line.chars() {
            if esc {
                stripped.push(ch);
                esc = false;
                continue;
            }
            if ch == '\\' && (in_s || in_d) {
                stripped.push(ch);
                esc = true;
                continue;
            }
            if ch == '\'' && !in_d {
                in_s = !in_s;
            } else if ch == '"' && !in_s {
                in_d = !in_d;
            } else if ch == '#' && !in_s && !in_d {
                break;
            }
            stripped.push(ch);
        }
        stripped.push('\n');
    }

    let mut out = Vec::new();
    let bytes = stripped.as_bytes();
    let mut idx = 0;
    while let Some(rel_pos) = stripped[idx..].find("load(") {
        let pos = idx + rel_pos;
        let preceded_by_ident = pos > 0 && {
            let prev = bytes[pos - 1];
            prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'.'
        };
        idx = pos + "load(".len();
        if preceded_by_ident {
            continue;
        }
        let rest = stripped[idx..].trim_start();
        let Some(quote) = rest.chars().next().filter(|&c| c == '"' || c == '\'') else {
            continue;
        };
        let mut label = String::new();
        let mut escaped = false;
        for ch in rest[1..].chars() {
            if escaped {
                label.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                out.push(label);
                break;
            } else {
                label.push(ch);
            }
        }
    }
    out
}

fn extract_double_quoted_literals(contents: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in contents.lines() {
        let mut chars = raw_line.chars();
        while let Some(ch) = chars.next() {
            if ch == '#' {
                break;
            }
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
    if let Some(sha) = read_git_head_for_exact_root(repo_root) {
        return Some(sha);
    }
    // Cube secondary jj workspaces have no `.git/` at the workspace root; fall
    // back to `jj` with `--ignore-working-copy` so reading the cache key never
    // snapshots the working copy or mutates the workspace op log.
    let mut cmd = Command::new("jj");
    cmd.arg("--ignore-working-copy")
        .arg("-R")
        .arg(repo_root)
        .args(["log", "-r", "@", "--no-graph", "-T", "commit_id"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

fn read_git_head_for_exact_root(repo_root: &Path) -> Option<String> {
    let mut cmd = Command::new("git");
    cmd.args(["rev-parse", "--show-toplevel", "HEAD"])
        .current_dir(repo_root)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Prevent git from walking upward into an unrelated enclosing git repo
    // (for example, a non-git or jj workspace nested inside a parent repo).
    if let Some(parent) = repo_root.parent() {
        cmd.env("GIT_CEILING_DIRECTORIES", parent);
    }
    let output = cmd.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let toplevel = lines.next()?.trim();
    let sha = lines.next()?.trim();
    if toplevel.is_empty() || sha.is_empty() {
        return None;
    }
    let canon_root = fs::canonicalize(repo_root).ok()?;
    let canon_toplevel = fs::canonicalize(toplevel).ok()?;
    (canon_toplevel == canon_root).then(|| sha.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::fs;

    use tempfile::TempDir;

    use super::{
        bzlmod_repo_from_label, collect_effective_bazelrc_lines, collect_module_bazel_referenced_files,
        compute_env_key, compute_external_tool_env_key, list_package_files, lockfile_module_pin, parse_bazelignore,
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

        let no_system_rc = vec!["--nosystem_rc".to_string()];
        let host_lines = collect_effective_bazelrc_lines(&ws_a, &no_system_rc, Some(&host_home));
        let scoped_lines = collect_effective_bazelrc_lines(&ws_b, &no_system_rc, Some(&scoped_home));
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
        let key_a = compute_env_key(5, &ws_a, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        let key_b = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_eq!(
            key_a, key_b,
            "identical workspaces at different paths must share env_key"
        );

        // Changing Cargo.lock changes env_key.
        fs::write(ws_b.join("Cargo.lock"), "version = 4\n# updated crate\n").unwrap();
        let key_cargo = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(key_a, key_cargo);

        // Changing .bazelversion changes env_key.
        fs::write(ws_b.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(ws_b.join(".bazelversion"), "9.4.0\n").unwrap();
        let key_bazelver = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(key_a, key_bazelver);

        // Changing a patch referenced in MODULE.bazel changes env_key.
        fs::write(ws_b.join(".bazelversion"), "9.3.3\n").unwrap();
        fs::write(ws_b.join("third_party/patches/fix.patch"), "diff 2\n").unwrap();
        let key_patch = compute_env_key(5, &ws_b, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(key_a, key_patch);

        // Changing build flags changes env_key.
        let fastbuild_flags = vec![
            "--compilation_mode=opt".to_string(),
            "--compilation_mode=fastbuild".to_string(),
        ];
        let key_flags = compute_env_key(5, &ws_a, "//tools/checkleft:checkleft", &fastbuild_flags, &[]).unwrap();
        assert_ne!(key_a, key_flags);

        let refs = collect_module_bazel_referenced_files(&ws_a);
        assert!(refs.contains("third_party/patches/fix.patch"));
    }

    #[test]
    fn bzlmod_repo_from_label_strips_canonical_plus() {
        assert_eq!(
            bzlmod_repo_from_label("@buildifier_prebuilt//:buildifier").as_deref(),
            Some("buildifier_prebuilt")
        );
        assert_eq!(
            bzlmod_repo_from_label("@rules_rust//tools/upstream_wrapper:rustfmt").as_deref(),
            Some("rules_rust")
        );
        assert_eq!(
            bzlmod_repo_from_label("@@rules_rust+//tools/upstream_wrapper:rustfmt").as_deref(),
            Some("rules_rust")
        );
        assert_eq!(bzlmod_repo_from_label("//tools/checkleft:checkleft"), None);
        assert_eq!(bzlmod_repo_from_label("@//tools:fmt"), None);
    }

    #[test]
    fn lockfile_module_pin_falls_back_when_identity_is_unknown() {
        let before = "{\n  \"lockFileVersion\": 28,\n  \"other\": 1\n}\n";
        let after = "{\n  \"lockFileVersion\": 28,\n  \"other\": 2\n}\n";
        assert_ne!(
            lockfile_module_pin(before, "buildifier_prebuilt"),
            lockfile_module_pin(after, "buildifier_prebuilt")
        );
        let touched = "{\n  \"lockFileVersion\": 28,\n  \"modules/buildifier_prebuilt/7.3.1\": \"abc\"\n}\n";
        assert_ne!(
            lockfile_module_pin(before, "buildifier_prebuilt"),
            lockfile_module_pin(touched, "buildifier_prebuilt")
        );
    }

    #[test]
    fn nested_extension_digest_and_download_changes_invalidate_the_pin() {
        let original = serde_json::json!({
            "lockFileVersion": 28,
            "registryFileHashes": {"https://bcr.bazel.build/modules/buildifier_prebuilt/7.3.1/MODULE.bazel": "module-sha"},
            "moduleExtensions": {
                "@@buildifier_prebuilt+//:defs.bzl%buildifier_prebuilt_deps_extension": {
                    "general": {
                        "bzlTransitiveDigest": "code-a", "usagesDigest": "usage-a",
                        "generatedRepoSpecs": {"buildifier_darwin_arm64": {
                            "attributes": {"urls": ["https://example.test/tool"], "sha256": "sha-a"}
                        }}
                    }
                },
                "@@other+//:extension.bzl%other": {"general": {"usagesDigest": "unrelated"}}
            }
        });
        let key = |value: &serde_json::Value, name| lockfile_module_pin(&value.to_string(), name);
        for pointer in [
            "/registryFileHashes/https:~1~1bcr.bazel.build~1modules~1buildifier_prebuilt~17.3.1~1MODULE.bazel",
            "/moduleExtensions/@@buildifier_prebuilt+~1~1:defs.bzl%buildifier_prebuilt_deps_extension/general/bzlTransitiveDigest",
            "/moduleExtensions/@@buildifier_prebuilt+~1~1:defs.bzl%buildifier_prebuilt_deps_extension/general/usagesDigest",
            "/moduleExtensions/@@buildifier_prebuilt+~1~1:defs.bzl%buildifier_prebuilt_deps_extension/general/generatedRepoSpecs/buildifier_darwin_arm64/attributes/sha256",
            "/moduleExtensions/@@buildifier_prebuilt+~1~1:defs.bzl%buildifier_prebuilt_deps_extension/general/generatedRepoSpecs/buildifier_darwin_arm64/attributes/urls/0",
        ] {
            let mut changed = original.clone();
            *changed.pointer_mut(pointer).unwrap() = "changed".into();
            assert_ne!(
                key(&original, "buildifier_prebuilt"),
                key(&changed, "buildifier_prebuilt"),
                "{pointer}"
            );
            // An apparent alias has no provable module identity, so all lockfile inputs count.
            assert_ne!(key(&original, "formatter_alias"), key(&changed, "formatter_alias"));
        }
        let mut unrelated = original.clone();
        unrelated["moduleExtensions"]["@@other+//:extension.bzl%other"]["general"]["usagesDigest"] = "updated".into();
        assert_eq!(
            key(&original, "buildifier_prebuilt"),
            key(&unrelated, "buildifier_prebuilt")
        );
        assert_ne!(key(&original, "rules_rust"), key(&unrelated, "rules_rust"));
    }

    #[test]
    fn external_tool_env_key_survives_unrelated_lockfile_edits() {
        let temp = TempDir::new().unwrap();
        let ws = temp.path();
        fs::write(ws.join(".bazelversion"), "9.3.3\n").unwrap();
        fs::write(ws.join("MODULE.bazel"), "module(name = \"m\")\n").unwrap();
        fs::write(
            ws.join("MODULE.bazel.lock"),
            "{\n  \"other\": 1,\n  \"modules/buildifier_prebuilt/7.3.1\": \"abc\"\n}\n",
        )
        .unwrap();
        fs::write(ws.join("Cargo.lock"), "version = 4\n").unwrap();
        let target = "@buildifier_prebuilt//:buildifier";
        let before = compute_external_tool_env_key(5, ws, target, &[], &[]).unwrap();

        fs::write(
            ws.join("MODULE.bazel.lock"),
            "{\n  \"other\": 2,\n  \"modules/buildifier_prebuilt/7.3.1\": \"abc\"\n}\n",
        )
        .unwrap();
        fs::write(ws.join("Cargo.lock"), "version = 4\n# crate bump\n").unwrap();
        let after_unrelated = compute_external_tool_env_key(5, ws, target, &[], &[]).unwrap();
        assert_eq!(
            before, after_unrelated,
            "unrelated lockfile and Cargo.lock edits must not change an external tool key"
        );

        fs::write(
            ws.join("MODULE.bazel.lock"),
            "{\n  \"other\": 2,\n  \"modules/buildifier_prebuilt/7.3.1\": \"def\"\n}\n",
        )
        .unwrap();
        let after_pin = compute_external_tool_env_key(5, ws, target, &[], &[]).unwrap();
        assert_ne!(before, after_pin, "changing the module's own lockfile pin must miss");
    }

    #[test]
    fn sibling_cargo_member_feature_edit_changes_env_key_with_unchanged_lockfiles() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("tools/checkleft")).unwrap();
        fs::create_dir_all(root.join("crates/sibling")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"tools/checkleft\", \"crates/*\"]\n",
        )
        .unwrap();
        fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(root.join("MODULE.bazel.lock"), "{\"lock\": 1}\n").unwrap();
        fs::write(
            root.join("tools/checkleft/Cargo.toml"),
            "[package]\nname = \"checkleft\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/sibling/Cargo.toml"),
            "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\n[dependencies]\nserde_json = \"1\"\n",
        )
        .unwrap();

        let flags = vec!["--compilation_mode=opt".to_string()];
        let before = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();

        // Edit only the sibling member's dependency features; both lockfiles stay identical.
        fs::write(
            root.join("crates/sibling/Cargo.toml"),
            "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\n[dependencies]\nserde_json = { version = \"1\", features = [\"preserve_order\"] }\n",
        )
        .unwrap();
        let after = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(
            before, after,
            "sibling workspace member feature edit must invalidate env_key even when lockfiles are unchanged"
        );
    }

    #[test]
    fn bazelrc_escaped_import_path_and_line_continuation_affect_env_key() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        let spaced_dir = root.join("rc dir");
        fs::create_dir_all(&spaced_dir).unwrap();
        let imported = spaced_dir.join("extra.bazelrc");
        fs::write(&imported, "build --define=a=1\\\n2\n").unwrap();
        fs::write(
            root.join(".bazelrc"),
            "import %workspace%/rc\\ dir/extra.bazelrc\nbuild --define=msg=\"hi # not comment\" # comment\n",
        )
        .unwrap();

        let no_system_rc = vec!["--nosystem_rc".to_string()];
        let lines = collect_effective_bazelrc_lines(root, &no_system_rc, None);
        assert_eq!(
            lines,
            vec!["build --define=a=12", "build --define=msg=hi # not comment"]
        );

        let flags = vec!["--compilation_mode=opt".to_string()];
        let before = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        fs::write(&imported, "build --define=a=99\n").unwrap();
        let after = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(
            before, after,
            "editing an escaped-path imported bazelrc must change env_key"
        );
    }

    #[test]
    fn xcode_version_plist_change_at_same_symlink_path_changes_digest() {
        use sha2::{Digest, Sha256};

        let temp = TempDir::new().unwrap();
        let dev_dir = temp.path().join("Xcode.app/Contents/Developer");
        fs::create_dir_all(&dev_dir).unwrap();
        let plist = temp.path().join("Xcode.app/Contents/version.plist");
        fs::write(&plist, "<plist>16.0</plist>").unwrap();
        let link = temp.path().join("xcode_select_link");
        std::os::unix::fs::symlink(&dev_dir, &link).unwrap();

        let mut h1 = Sha256::new();
        super::hash_macos_xcode_identity(&mut h1, &link);
        let d1 = super::hex_digest(h1);

        fs::write(&plist, "<plist>16.1</plist>").unwrap();
        let mut h2 = Sha256::new();
        super::hash_macos_xcode_identity(&mut h2, &link);
        let d2 = super::hex_digest(h2);

        assert_ne!(d1, d2, "in-place Xcode upgrade must change digest");
    }

    #[test]
    fn stamped_build_without_vcs_returns_none_instead_of_constant_key() {
        let temp = TempDir::new().unwrap();
        let flags = vec!["--compilation_mode=opt".to_string(), "--stamp".to_string()];
        assert_eq!(
            compute_env_key(5, temp.path(), "//tools/checkleft:checkleft", &flags, &[]),
            None,
            "stamped build with unresolvable HEAD must skip caching"
        );
    }

    #[test]
    fn repo_identity_extracts_module_or_workspace_name() {
        let temp = TempDir::new().unwrap();
        assert_eq!(super::repo_identity(temp.path()), "default");

        fs::write(
            temp.path().join("MODULE.bazel"),
            "# comment\nmodule(\n    name = \"mono\",\n    version = \"0.1.0\",\n)\n",
        )
        .unwrap();
        assert_eq!(super::repo_identity(temp.path()), "mono");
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

    #[test]
    fn stamped_build_does_not_resolve_enclosing_parent_git_repo() {
        use std::process::Command;

        let temp = TempDir::new().unwrap();
        let parent_repo = temp.path().join("enclosing-git-repo");
        let nested_workspace = parent_repo.join("nested-non-git-workspace");
        fs::create_dir_all(&nested_workspace).unwrap();

        let init = Command::new("git")
            .arg("init")
            .current_dir(&parent_repo)
            .output()
            .unwrap();
        assert!(init.status.success(), "git init failed: {:?}", init);
        let symref = Command::new("git")
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .current_dir(&parent_repo)
            .output()
            .unwrap();
        assert!(symref.status.success(), "git symbolic-ref failed: {:?}", symref);
        let commit = Command::new("git")
            .args(["-c", "user.email=t@t.com", "-c", "user.name=T"])
            .args(["commit", "--allow-empty", "-m", "initial"])
            .current_dir(&parent_repo)
            .output()
            .unwrap();
        assert!(commit.status.success(), "git commit failed: {:?}", commit);

        assert!(
            super::read_repo_head(&parent_repo).is_some(),
            "exact git repo root must resolve HEAD"
        );
        assert_eq!(
            super::read_repo_head(&nested_workspace),
            None,
            "nested non-git directory must not inherit enclosing parent git repo HEAD"
        );
    }

    #[test]
    fn module_bazel_extension_transitive_bzl_load_changes_env_key() {
        let temp = TempDir::new().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("tools/ext")).unwrap();
        fs::create_dir_all(root.join("tools/shared")).unwrap();
        fs::write(
            root.join("MODULE.bazel"),
            "ext = use_extension(\"//tools/ext:ext.bzl\", \"my_ext\")\n",
        )
        .unwrap();
        fs::write(
            root.join("tools/ext/ext.bzl"),
            "load(\":version.bzl\", \"VER\")\nload(\"//tools/shared:defs.bzl\", \"DEF\")\n",
        )
        .unwrap();
        fs::write(root.join("tools/ext/version.bzl"), "VER = \"1.0\"\n").unwrap();
        fs::write(root.join("tools/shared/defs.bzl"), "DEF = \"a\"\n").unwrap();

        let refs = collect_module_bazel_referenced_files(root);
        assert!(refs.contains("tools/ext/ext.bzl"));
        assert!(refs.contains("tools/ext/version.bzl"));
        assert!(refs.contains("tools/shared/defs.bzl"));

        let flags = vec!["--compilation_mode=opt".to_string()];
        let k1 = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();

        fs::write(root.join("tools/ext/version.bzl"), "VER = \"2.0\"\n").unwrap();
        let k2 = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(k1, k2, "editing transitively loaded :version.bzl must change env_key");

        fs::write(root.join("tools/shared/defs.bzl"), "DEF = \"b\"\n").unwrap();
        let k3 = compute_env_key(5, root, "//tools/checkleft:checkleft", &flags, &[]).unwrap();
        assert_ne!(
            k2, k3,
            "editing transitively loaded //tools/shared:defs.bzl must change env_key"
        );
    }
}
