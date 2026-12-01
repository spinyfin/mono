//! Invocation orchestration for declarative checks.
//!
//! Pipeline: select matched files → resolve declared binaries → run each
//! invocation (batch or per-file) → apply exit semantics → project stdout into
//! findings → concatenate. The framework owns every step; the check is data.
//!
//! Exit semantics are load-bearing and differ by invocation mode:
//!
//! - **Batch** (single invocation over all files): a `default → error` outcome aborts
//!   the whole check. The invocation has no per-file scope, so there is nowhere to
//!   attach a file-scoped error finding — the whole check is the unit of failure.
//! - **Per-file** (one invocation per file): a `default → error` outcome for one file
//!   is **isolated** — it becomes an error-severity finding scoped to that file, and
//!   the loop continues to the next file. This prevents a single bad file (e.g. a
//!   symlink that the tool refuses) from masking every other file's findings.
//!
//! In both modes, an `ok` exit short-circuits to no findings; a `findings` exit runs
//! the transform (which naturally yields zero findings for clean output). The
//! "never masquerade as clean" invariant is preserved in per_file mode: an errored
//! file surfaces as an error-severity finding, so the check still fails — it just
//! no longer suppresses the other files' results.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use tracing::warn;

use crate::external::sandbox::HostCeiling;
use crate::external::timeout::{
    CheckDeadline, DECLARATIVE_HOST_CEILING_TIMEOUT_MS, output_with_timeout, resolve_timeout_ms,
};
use crate::fix::safety::WritableSandbox;
use crate::input::{ChangeKind, ChangeSet, SourceTree};
use crate::output::{CheckResult, Finding, Location, Severity};
use crate::path_scope::PathScope;

use super::{
    ArtifactFormat, BazelAspectInvocation, ExitOutcome, ExternalCheckDeclarativePackage, FixBlock, FixExitOutcome,
    Invocation, InvocationKind, InvocationMode, ToolInvocation, resolve,
};

/// Run a declarative check end-to-end. `repo_root` is the working directory
/// invocations run from (and the Bazel workspace, when the `bazel` resolver is used).
///
/// `effective_severity` is the policy severity configured for this check instance
/// (from CHECKS.yaml). Declarative invocations may use it — e.g. `bazel_aspect`
/// supports `{{severity_deny_flag}}` in `build_flags`, which expands to `-Dwarnings`
/// when the severity is `error` and is dropped otherwise.
pub fn run_declarative_check(
    repo_root: &Path,
    package_id: &str,
    package: &ExternalCheckDeclarativePackage,
    changeset: &ChangeSet,
    config: &toml::Value,
    effective_severity: Option<Severity>,
) -> Result<CheckResult> {
    run_declarative_check_impl(
        repo_root,
        package_id,
        package,
        changeset,
        config,
        effective_severity,
        &PathScope::default(),
        None,
    )
}

/// Like [`run_declarative_check`] but emits per-file/per-chunk progress ticks
/// via `on_file_processed` (cumulative count of eligible files processed so far)
/// and narrows file selection by the framework `path_scope` (check-entry
/// `applies_to` ∩ effective exclude set) for this check instance.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_declarative_check_with_progress(
    repo_root: &Path,
    package_id: &str,
    package: &ExternalCheckDeclarativePackage,
    changeset: &ChangeSet,
    config: &toml::Value,
    effective_severity: Option<Severity>,
    path_scope: &PathScope,
    on_file_processed: Arc<dyn Fn(usize) + Send + Sync>,
) -> Result<CheckResult> {
    run_declarative_check_impl(
        repo_root,
        package_id,
        package,
        changeset,
        config,
        effective_severity,
        path_scope,
        Some(on_file_processed),
    )
}

#[allow(clippy::too_many_arguments)]
fn run_declarative_check_impl(
    repo_root: &Path,
    package_id: &str,
    package: &ExternalCheckDeclarativePackage,
    changeset: &ChangeSet,
    config: &toml::Value,
    effective_severity: Option<Severity>,
    path_scope: &PathScope,
    on_file_processed: Option<Arc<dyn Fn(usize) + Send + Sync>>,
) -> Result<CheckResult> {
    // The definition's `applies_to` (this check's intrinsic scope) intersected
    // with the framework `path_scope` (check-entry `applies_to` ∩ effective
    // exclude set) — the same `definition ∩ entry` composition the framework
    // applies everywhere, see decision 2 of the unify-include-side design.
    let files = select_files(
        repo_root,
        changeset,
        &package.applies_to,
        package.skip_symlinks,
        path_scope,
    )?;
    if files.is_empty() {
        return Ok(CheckResult {
            check_id: package_id.to_owned(),
            findings: Vec::new(),
        });
    }

    // Resolution is only needed for tool invocations; bazel_aspect invocations
    // delegate to bazel and declare no binaries (needs may be empty). The
    // deadline is shared by the whole check, including all per-file invocations.
    let timeout_ms = declarative_timeout_ms(package, files.len());
    let context = CheckExecutionContext {
        repo_root,
        check_id: package_id,
        deadline: CheckDeadline::new(timeout_ms),
        environment: config.get("environment"),
        binaries: None,
    };
    let binaries = if package
        .invocations
        .iter()
        .any(|invocation| matches!(invocation.kind, InvocationKind::Tool(_)))
    {
        resolve::resolve_all_with_deadline(repo_root, &package.needs, config, context.check_id, context.deadline)?
    } else {
        BTreeMap::new()
    };

    let context = CheckExecutionContext {
        binaries: Some(&binaries),
        ..context
    };

    // Extract top-level string values from the config blob for {{config.KEY}}
    // expansion in invocation args. Framework-level keys (needs) are consumed by
    // the binary resolver; remaining string values are user-defined parameters
    // (e.g. config_file for lint/js).
    let config_values = extract_config_string_values(config);

    let mut findings = Vec::new();
    for invocation in &package.invocations {
        findings.extend(run_invocation(
            context,
            &binaries,
            invocation,
            &files,
            effective_severity,
            &config_values,
            on_file_processed.as_deref(),
        )?);
    }

    // Deduplicate: some tools (e.g. rustfmt with per-file + module-tree recursion)
    // report the same file via multiple code paths. Keep first occurrence of each
    // (check_id, path, line, column, message, severity) tuple.
    findings = dedup_findings(findings);

    Ok(CheckResult {
        check_id: package_id.to_owned(),
        findings,
    })
}

/// Resolve the one deadline shared by binary resolution and every invocation
/// in a declarative check. The file count therefore reflects the complete
/// eligible changeset even when invocations run one subprocess per file.
pub(super) fn declarative_timeout_ms(package: &ExternalCheckDeclarativePackage, n_files: usize) -> u64 {
    resolve_timeout_ms(package.limits.as_ref(), n_files, DECLARATIVE_HOST_CEILING_TIMEOUT_MS)
}

/// Remove findings that describe the same location + issue as an earlier finding.
/// Key is `(path, line, column, message, severity)` — remediations are intentionally
/// excluded: two invocations may reach the same file via different code paths (e.g.
/// rustfmt recursing from a module root and directly from the child file), producing
/// the same issue but with slightly different remediation text.
fn dedup_findings(findings: Vec<Finding>) -> Vec<Finding> {
    use std::collections::HashSet;
    type Key = (Option<PathBuf>, Option<u32>, Option<u32>, String, u8);
    let mut seen: HashSet<Key> = HashSet::new();
    let mut out: Vec<Finding> = Vec::with_capacity(findings.len());
    for f in findings {
        let key: Key = (
            f.location.as_ref().map(|l| l.path.clone()),
            f.location.as_ref().and_then(|l| l.line),
            f.location.as_ref().and_then(|l| l.column),
            f.message.clone(),
            f.severity as u8,
        );
        if seen.insert(key) {
            out.push(f);
        }
    }
    out
}

/// Normalise finding paths to genuine repo-relative source paths so every finding
/// emitted by the declarative runtime can be matched against the changeset. This is
/// a framework-level guarantee covering two distinct path shapes tools may report:
///
/// 1. Absolute paths — tools invoked via the hermetic Bazel toolchain wrapper may
///    receive absolute input paths and echo them back; strip the repo root prefix.
/// 2. `bazel-out/<config>/bin/<path>` relative paths — `bazel_aspect` invocations
///    (e.g. `rust_clippy_aspect`) build sources through Bazel's sandbox, which
///    stages a crate's source files at their sandboxed bin-relative location for
///    hermetic, cache-stable builds. rustc's `--remap-path-prefix` flags collapse
///    the sandbox's absolute exec root down to that relative form, so diagnostic
///    spans report `bazel-out/.../bin/tools/foo/src/bar.rs` instead of
///    `tools/foo/src/bar.rs`. Left unstripped, this NEVER matches a real
///    repo-relative path in the changeset, so the change-scope filter
///    (`scope_findings_to_changeset`, a documented no-op under `--all`) silently
///    drops every such finding — a check that finds real warnings but never
///    reports them, in both scoped and `--all` runs alike.
fn normalize_finding_paths(findings: &mut [Finding], repo_root: &Path) {
    for finding in findings.iter_mut() {
        let Some(location) = &mut finding.location else {
            continue;
        };
        if location.path.is_absolute() {
            if let Ok(relative) = location.path.strip_prefix(repo_root) {
                location.path = relative.to_path_buf();
            }
        } else if let Some(stripped) = strip_bazel_out_bin_prefix(&location.path) {
            location.path = stripped;
        }
    }
}

/// Strip a leading `bazel-out/<config>/bin/` segment (the same prefix the
/// `bazel-bin` convenience symlink points at) from a relative path, returning the
/// genuine workspace-relative path underneath. Returns `None` for paths that don't
/// have this shape, including a bare `bazel-out/<config>/bin` with nothing after it.
fn strip_bazel_out_bin_prefix(path: &Path) -> Option<PathBuf> {
    let mut components = path.components();
    if components.next()?.as_os_str() != "bazel-out" {
        return None;
    }
    components.next()?; // the `<cpu>-<compilation_mode>` config segment; name varies
    if components.next()?.as_os_str() != "bin" {
        return None;
    }
    let rest: PathBuf = components.collect();
    if rest.as_os_str().is_empty() { None } else { Some(rest) }
}

/// Count the files in `changeset` that the declarative check will actually
/// process after applying the definition's `applies_to` glob filter. Falls
/// back to the full changeset size on glob-build errors.
///
/// `changeset` is expected to already be narrowed by the caller's framework
/// [`PathScope`] (check-entry `applies_to` ∩ effective exclude set) — the
/// runner seeds this from the same scope-filtered changeset used at execution
/// time (see `Runner::run_changeset_with_progress`), so passing
/// [`PathScope::default()`] here (a no-op) keeps this purely a definition-scope
/// count, mirroring the first step of [`run_declarative_check`].
pub(crate) fn eligible_file_count(
    repo_root: &Path,
    package: &ExternalCheckDeclarativePackage,
    changeset: &ChangeSet,
) -> usize {
    select_files(
        repo_root,
        changeset,
        &package.applies_to,
        package.skip_symlinks,
        &PathScope::default(),
    )
    .map(|f| f.len())
    .unwrap_or_else(|_| changeset.changed_files.len())
}

/// Build a `GlobSet` from `applies_to`-shaped glob patterns.
fn applies_to_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern).with_context(|| format!("invalid applies_to glob `{pattern}`"))?);
    }
    builder.build().context("failed to build applies_to glob set")
}

/// Select non-deleted changed files in scope for this check, sorted for
/// determinism. When `skip_symlinks` is true, paths that are symlinks (resolved
/// against `repo_root`) are excluded without following the link.
///
/// `definition_applies_to` is the check's own definition scope (the declarative
/// manifest's required `applies_to` list). `path_scope` is the framework's
/// per-instance scope: the check-entry `applies_to` (INTERSECTED with the
/// definition scope, never replacing it — decision 2 of the unify-include-side
/// design) and the effective exclude set, subtracted last so excludes always
/// win. A file must satisfy both the definition glob and `path_scope` to reach
/// the `{{files}}` argument list.
pub(crate) fn select_files(
    repo_root: &Path,
    changeset: &ChangeSet,
    definition_applies_to: &[String],
    skip_symlinks: bool,
    path_scope: &PathScope,
) -> Result<Vec<String>> {
    let definition_globset = applies_to_globset(definition_applies_to)?;
    let scoped = path_scope.filter_changeset(changeset);

    let mut files: Vec<String> = scoped
        .changed_files
        .iter()
        .filter(|file| !matches!(file.kind, ChangeKind::Deleted))
        .filter(|file| definition_globset.is_match(&file.path))
        .filter(|file| {
            if !skip_symlinks {
                return true;
            }
            let abs = repo_root.join(&file.path);
            !std::fs::symlink_metadata(&abs)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
        })
        .map(|file| file.path.to_string_lossy().into_owned())
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

fn run_invocation(
    context: CheckExecutionContext<'_>,
    binaries: &BTreeMap<String, resolve::ResolvedBinary>,
    invocation: &Invocation,
    files: &[String],
    effective_severity: Option<Severity>,
    config_values: &BTreeMap<String, String>,
    on_file_processed: Option<&(dyn Fn(usize) + Send + Sync)>,
) -> Result<Vec<Finding>> {
    let mut findings = match &invocation.kind {
        InvocationKind::Tool(tool) => run_tool_invocation(
            context,
            binaries,
            invocation,
            tool,
            files,
            config_values,
            on_file_processed,
        )?,
        InvocationKind::BazelAspect(aspect) => {
            run_bazel_aspect_invocation(context, invocation, aspect, files, effective_severity)?
        }
    };

    // Normalize absolute paths to repo-relative. Tools invoked via the hermetic
    // Bazel toolchain wrapper may receive absolute input paths and echo them back;
    // the framework strips the repo root prefix before the finding reaches the runner.
    normalize_finding_paths(&mut findings, context.repo_root);
    Ok(findings)
}

fn run_tool_invocation(
    context: CheckExecutionContext<'_>,
    binaries: &BTreeMap<String, resolve::ResolvedBinary>,
    invocation: &Invocation,
    tool: &ToolInvocation,
    files: &[String],
    config_values: &BTreeMap<String, String>,
    on_file_processed: Option<&(dyn Fn(usize) + Send + Sync)>,
) -> Result<Vec<Finding>> {
    let binary = binaries
        .get(&tool.run)
        .ok_or_else(|| anyhow::anyhow!("invocation `{}` binary `{}` was not resolved", invocation.id, tool.run))?;

    // Resolved prefix args (e.g. `npx --yes eslint@10.5.0`) precede the
    // invocation's own templated args.
    let with_prefix = |args: Vec<String>| -> Vec<String> {
        let mut all = binary.prefix_args.clone();
        all.extend(args);
        all
    };

    // Build the human-readable invocation map for {{needs.<name>.invocation}} templates.
    let needs_invocations: BTreeMap<String, String> = binaries
        .iter()
        .map(|(name, bin)| (name.clone(), bin.display_invocation.clone()))
        .collect();

    match tool.mode {
        InvocationMode::Batch => {
            // Compute the fixed argv cost (program + prefix args + non-{{files}} args)
            // to size file chunks. Files are split into chunks that keep the total
            // argv byte cost under ARG_BYTE_SAFE_THRESHOLD to avoid ARG_MAX errors
            // on large changesets.
            let fixed_cost = argv_byte_cost_of_path(&binary.program)
                + argv_byte_cost(&binary.prefix_args)
                + tool
                    .args
                    .iter()
                    .filter(|a| *a != "{{files}}")
                    .map(|a| a.replace("{{repo_root}}", &context.repo_root.to_string_lossy()))
                    .map(|a| a.len() + 1)
                    .sum::<usize>();
            let chunks = split_files_into_chunks(fixed_cost, files);
            let mut findings = Vec::new();
            // Cumulative file count for progress reporting. Each chunk is reported
            // as a single tick (one batch invocation per chunk).
            let mut processed = 0usize;
            for chunk in chunks {
                let args = with_prefix(expand_batch_args(context.repo_root, &tool.args, chunk, config_values)?);
                let output = spawn(context, &binary.program, &args, &invocation.id)?;
                findings.extend(classify_and_project(
                    invocation,
                    &output,
                    None,
                    Some(&needs_invocations),
                )?);
                processed += chunk.len();
                if let Some(cb) = on_file_processed {
                    cb(processed);
                }
            }
            Ok(findings)
        }
        InvocationMode::PerFile => {
            // Per-file errors are isolated: one file's error becomes an error-severity
            // finding scoped to that file, and the loop continues to the next file.
            // See module-level doc for the batch vs per_file asymmetry.
            let mut findings = Vec::new();
            let mut processed = 0usize;
            for file in files {
                crate::progress::note_active(file);
                let args = with_prefix(expand_per_file_args(
                    context.repo_root,
                    &tool.args,
                    file,
                    config_values,
                )?);
                let output = spawn(context, &binary.program, &args, &invocation.id)?;
                match invocation.exit.classify(output.exit_code) {
                    ExitOutcome::Ok => {}
                    ExitOutcome::Findings => {
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        findings.extend(
                            invocation
                                .transform
                                .apply(&output.stdout, output.exit_code, Some(file), Some(&needs_invocations))
                                .with_context(|| {
                                    let stderr_trimmed = stderr.trim();
                                    if stderr_trimmed.is_empty() {
                                        format!("transform for invocation `{}` (file: {file}) failed", invocation.id)
                                    } else {
                                        format!(
                                            "transform for invocation `{}` (file: {file}) failed; tool stderr:\n{stderr_trimmed}",
                                            invocation.id
                                        )
                                    }
                                })?,
                        );
                    }
                    ExitOutcome::Error => {
                        // Record an error finding for this file and continue.
                        // The check still fails (error-severity finding), but other
                        // files' findings are not suppressed.
                        let stderr = String::from_utf8_lossy(&output.stderr);
                        findings.push(Finding {
                            fixable: false,
                            severity: Severity::Error,
                            message: format!(
                                "declarative invocation `{}` failed for `{}` (exit {}): {}",
                                invocation.id,
                                file,
                                describe_exit(output.exit_code),
                                stderr.trim()
                            ),
                            location: Some(Location {
                                path: PathBuf::from(file),
                                line: None,
                                column: None,
                            }),
                            surface: None,
                            remediations: Vec::new(),
                            suggested_fix: None,
                        });
                    }
                }
                processed += 1;
                if let Some(cb) = on_file_processed {
                    cb(processed);
                }
            }
            Ok(findings)
        }
    }
}

/// Args for a `bazel query` that resolves labels; always led by `startup_flags`.
/// CI per-command flags (`CI_BAZEL_FLAGS`) stay off query: that command does
/// not register `--compilation_mode` / `--config=ci-strip`.
fn aspect_query_args(startup_flags: &[String], query: String) -> Vec<String> {
    let mut args = startup_flags.to_vec();
    args.extend([
        "query".to_owned(),
        "--keep_going".to_owned(),
        "--output=label".to_owned(),
        query,
    ]);
    args
}

/// Flags shared by the aspect build and cquery: CI's per-command flags first,
/// then the aspect and its output groups.
fn aspect_invocation_flags(ci_flags: Vec<String>, aspect: &BazelAspectInvocation) -> Vec<String> {
    let mut flags = ci_flags;
    flags.extend([
        format!("--aspects={}", aspect.aspect),
        format!("--output_groups={}", aspect.output_groups.join(",")),
    ]);
    flags
}

/// Args for the aspect `bazel build`; always led by `startup_flags`.
fn aspect_build_args(
    startup_flags: &[String],
    aspect_flags: &[String],
    build_flags: &[String],
    targets: &[String],
) -> Vec<String> {
    let mut args = startup_flags.to_vec();
    args.push("build".to_owned());
    args.extend(aspect_flags.iter().cloned());
    args.extend(build_flags.iter().cloned());
    args.extend(targets.iter().cloned());
    args
}

/// Args for the artifact-discovery `bazel cquery`; always led by `startup_flags`.
fn aspect_cquery_args(
    startup_flags: &[String],
    aspect_flags: &[String],
    build_flags: &[String],
    targets: &[String],
) -> Vec<String> {
    let mut args = startup_flags.to_vec();
    args.push("cquery".to_owned());
    args.extend(aspect_flags.iter().cloned());
    args.extend(build_flags.iter().cloned());
    args.push("--output=files".to_owned());
    args.push(format!("set({})", targets.join(" ")));
    args
}

fn bazel_query_set(labels: &[String]) -> String {
    labels
        .iter()
        .map(|label| format!("'{}'", label.replace('\'', "")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Map changed files to the targets that should receive the aspect.
///
/// Always starts from `same_pkg_direct_rdeps` of the files. `owner_kinds`
/// restricts that set to rule kinds the aspect can lint. `exclude_testonly_kinds`
/// drops a testonly owner only when non-testonly owners cover all its changed
/// sources. Standalone testonly libraries and owners of any uncovered changed
/// source remain eligible, even when other changed files have production owners.
fn aspect_owner_query(files: &[String], aspect: &BazelAspectInvocation) -> String {
    let inner = format!("same_pkg_direct_rdeps(set({}))", bazel_query_set(files));
    let mut query = inner.clone();
    if !aspect.owner_kinds.is_empty() {
        query = format!("kind(\"{}\", {inner})", aspect.owner_kinds.join("|"));
    }
    if !aspect.exclude_testonly_kinds.is_empty() {
        // Compare source coverage, not just the aggregate owner set: an unrelated
        // production owner must never hide a testonly-only file in the same batch.
        let uncovered = format!(
            "set({}) except labels(srcs, attr(testonly, 0, {query}))",
            bazel_query_set(files)
        );
        query = format!(
            "{query} except (attr(testonly, 1, kind(\"{}\", {inner})) except same_pkg_direct_rdeps({uncovered}))",
            aspect.exclude_testonly_kinds.join("|")
        );
    }
    query
}

/// Same-package direct rdeps of `targets` whose rule kind matches `kinds`,
/// regardless of tags (`manual` and `requires-credentials` tests are included).
/// A test that only needs different env or data than the default test should be
/// a `twin_test` of it, so it adds no second compile to this expansion.
#[cfg(test)]
fn aspect_test_rdeps_query(kinds: &[String], targets: &[String]) -> String {
    let kinds = kinds.join("|");
    format!(
        "kind(\"{kinds}\", same_pkg_direct_rdeps(set({})))",
        bazel_query_set(targets)
    )
}

/// Expand `{{severity_deny_flag}}` in a single `build_flags` entry.
///
/// Returns `Some(expanded)` to keep the entry (with the template replaced), or
/// `None` to drop the entry entirely. Currently the only recognised template is
/// `{{severity_deny_flag}}`, which resolves to `-Dwarnings` when the effective
/// severity is `Error` (so clippy violations fail the build action) and causes
/// the containing flag to be dropped when severity is anything else.
fn expand_build_flag(flag: &str, effective_severity: Option<Severity>) -> Option<String> {
    const SEVERITY_DENY_FLAG: &str = "{{severity_deny_flag}}";
    if flag.contains(SEVERITY_DENY_FLAG) {
        match effective_severity {
            Some(Severity::Error) => Some(flag.replace(SEVERITY_DENY_FLAG, "-Dwarnings")),
            _ => None,
        }
    } else {
        Some(flag.to_owned())
    }
}

/// The `bazel query` expression that resolves matched files to the targets the
/// aspect should build.
///
/// Starts from [`aspect_owner_query`] (which applies `owner_kinds` and
/// `exclude_testonly_kinds`). With `test_rdeps_kinds`, the same-package targets
/// of those kinds that directly depend on the owners are added in the same
/// query: test targets are compiled with test-only flags (e.g. `--cfg test`),
/// so the aspect on them covers code the lib/binary compilation never sees. The
/// kinds are joined with `|` as a bazel `kind()` regex.
fn aspect_target_query(files: &[String], aspect: &BazelAspectInvocation, test_rdeps_kinds: &[String]) -> String {
    let owners = aspect_owner_query(files, aspect);
    if test_rdeps_kinds.is_empty() {
        return owners;
    }
    let kinds = test_rdeps_kinds.join("|");
    format!("let owners = {owners} in $owners + kind(\"{kinds}\", same_pkg_direct_rdeps($owners))")
}

/// Extract, from a build event protocol JSON stream (one event per line), the
/// workspace-relative paths of every file in `output_groups` for every target
/// and aspect the build completed.
///
/// A completion event lists its output groups as references to named file
/// sets; a named file set lists files and may reference further sets. The
/// result is the transitive closure, sorted and de-duplicated. Paths are
/// `<path prefix>/<name>` (for example `bazel-out/<config>/bin/<pkg>/<file>`),
/// the same form `cquery --output=files` prints.
///
/// Files a group lists inline (rather than as named sets) are included too.
///
/// Fails when the stream holds no build events, or no target completion events,
/// so a caller can tell an unreadable stream from a build that produced no files
/// in those groups.
pub(super) fn output_group_files_from_build_events(events: &str, output_groups: &[String]) -> Result<Vec<String>> {
    use std::collections::{BTreeSet, HashMap};

    struct FileSet {
        files: Vec<String>,
        children: Vec<String>,
    }

    fn set_ids(value: &serde_json::Value) -> Vec<String> {
        value
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|set| set.get("id")?.as_str().map(str::to_owned))
            .collect()
    }

    fn file_path(file: &serde_json::Value) -> Option<String> {
        let name = file.get("name")?.as_str()?;
        let mut path: Vec<&str> = file
            .get("pathPrefix")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect();
        path.push(name);
        Some(path.join("/"))
    }

    let mut sets: HashMap<String, FileSet> = HashMap::new();
    let mut roots: Vec<String> = Vec::new();
    let mut inline_files: Vec<String> = Vec::new();
    let mut saw_event = false;
    let mut saw_completion = false;
    for (index, line) in events.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let event: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("build event stream line {} is not valid JSON", index + 1))?;
        let Some(id) = event.get("id") else {
            continue;
        };
        saw_event = true;

        if let Some(set_id) = id.pointer("/namedSet/id").and_then(serde_json::Value::as_str) {
            let named = event.get("namedSetOfFiles");
            let files = named
                .and_then(|named| named.get("files"))
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(file_path)
                .collect();
            let children = named
                .and_then(|named| named.get("fileSets"))
                .map(set_ids)
                .unwrap_or_default();
            sets.insert(set_id.to_owned(), FileSet { files, children });
            continue;
        }

        if id.get("targetCompleted").is_some() {
            saw_completion = true;
            for group in event
                .pointer("/completed/outputGroup")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
            {
                let wanted = group
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| output_groups.iter().any(|wanted| wanted == name));
                if wanted {
                    roots.extend(group.get("fileSets").map(set_ids).unwrap_or_default());
                    // `--experimental_build_event_output_group_mode` can ask for
                    // a group's files inline instead of as named sets.
                    inline_files.extend(
                        group
                            .get("inlineFiles")
                            .and_then(serde_json::Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(file_path),
                    );
                }
            }
        }
    }
    if !saw_event {
        bail!("the build event stream contains no events");
    }
    if !saw_completion {
        // Without completion events the stream says nothing about which files
        // the groups produced; an empty answer would read as "no findings".
        bail!("the build event stream contains no target completion events");
    }

    let mut files: BTreeSet<String> = inline_files.into_iter().collect();
    let mut visited = BTreeSet::new();
    let mut pending = roots;
    while let Some(set_id) = pending.pop() {
        if !visited.insert(set_id.clone()) {
            continue;
        }
        // A referenced set that never appeared means the stream is incomplete;
        // returning a partial list would silently drop artifacts.
        let set = sets
            .get(&set_id)
            .with_context(|| format!("build event stream references file set `{set_id}` but never defines it"))?;
        files.extend(set.files.iter().cloned());
        pending.extend(set.children.iter().cloned());
    }
    Ok(files.into_iter().collect())
}

/// Run a bazel_aspect invocation: map the matched files to their owning targets,
/// build those targets with the declared aspect, then read the output-group
/// artifacts and project each through the transform.
///
/// The build is fully cached by bazel: when CI (or the developer) has already run
/// a build with the same aspect and flags, every action is a cache hit and this
/// reduces to artifact lookup. Freshness is bazel's guarantee — checkleft never
/// reads an artifact bazel did not just account for.
fn run_bazel_aspect_invocation(
    context: CheckExecutionContext<'_>,
    invocation: &Invocation,
    aspect: &BazelAspectInvocation,
    files: &[String],
    effective_severity: Option<Severity>,
) -> Result<Vec<Finding>> {
    run_bazel_aspect_invocation_with(
        Path::new("bazel"),
        context,
        invocation,
        aspect,
        files,
        effective_severity,
    )
}

/// [`run_bazel_aspect_invocation`] with the Bazel launcher supplied, so the
/// command sequence can be tested against a stand-in launcher.
#[cfg(test)]
pub(super) fn run_bazel_aspect_with_launcher(
    bazel: &Path,
    repo_root: &Path,
    invocation: &Invocation,
    aspect: &BazelAspectInvocation,
    files: &[String],
    effective_severity: Option<Severity>,
) -> Result<Vec<Finding>> {
    let context = CheckExecutionContext {
        repo_root,
        check_id: "lint/rust",
        deadline: CheckDeadline::new(60_000),
        environment: None,
        binaries: None,
    };
    run_bazel_aspect_invocation_with(bazel, context, invocation, aspect, files, effective_severity)
}

fn run_bazel_aspect_invocation_with(
    bazel: &Path,
    context: CheckExecutionContext<'_>,
    invocation: &Invocation,
    aspect: &BazelAspectInvocation,
    files: &[String],
    effective_severity: Option<Severity>,
) -> Result<Vec<Finding>> {
    // CI's startup flags (--bazelrc, --max_idle_secs, ...) MUST prefix every
    // invocation below -- omitting them (or drifting from the wrapper `bazel()`
    // that CI scripts use) makes bazel spin up a second server for this same
    // workspace. See `ci_bazel_startup_flags` for why.
    let startup_flags = super::ci_bazel_startup_flags();

    // 1. Map changed files to the targets that own them, and — when the manifest
    //    names `test_rdeps_kinds` — to the same-package test targets that depend
    //    on those. Both come from one `bazel query`, because every Bazel command
    //    is a round trip through the workspace's single-command server and each
    //    one queues for it. Files that bazel does not
    //    know (not in any package) would fail the query; tolerate partial
    //    results via --keep_going (exit 3 = partial success). Owner-kind and
    //    testonly-twin filters (when configured) drop targets the aspect cannot
    //    lint or that recompile the same srcs as a production library.
    let query_output = spawn(
        context,
        bazel,
        &aspect_query_args(
            &startup_flags,
            aspect_target_query(files, aspect, &aspect.test_rdeps_kinds),
        ),
        &invocation.id,
    )?;
    let query_output = if !matches!(query_output.exit_code, Some(0) | Some(3)) && !aspect.test_rdeps_kinds.is_empty() {
        // The test-target half is an extension of coverage, not a precondition:
        // if the combined expression is rejected, lint the owning targets alone
        // rather than nothing, and say so.
        warn!(
            invocation_id = %invocation.id,
            exit = %describe_exit(query_output.exit_code),
            stderr = %String::from_utf8_lossy(&query_output.stderr).trim(),
            "bazel_aspect target query with test_rdeps_kinds failed; retrying without the test targets"
        );
        spawn(
            context,
            bazel,
            &aspect_query_args(&startup_flags, aspect_target_query(files, aspect, &[])),
            &invocation.id,
        )?
    } else {
        query_output
    };
    if !matches!(query_output.exit_code, Some(0) | Some(3)) {
        bail!(
            "bazel_aspect invocation `{}`: target query failed (exit {}): {}",
            invocation.id,
            describe_exit(query_output.exit_code),
            String::from_utf8_lossy(&query_output.stderr).trim()
        );
    }
    if query_output.exit_code == Some(3) {
        // --keep_going tolerates unresolvable labels (e.g. a matched file that
        // bazel does not own in any package), but a partial result must not look
        // identical to a full one: log how many files were dropped so a query that
        // silently degrades toward empty is visible in the logs, not just in an
        // ever-shrinking finding count.
        let dropped = String::from_utf8_lossy(&query_output.stderr)
            .lines()
            .filter(|line| line.trim_start().starts_with("ERROR: Skipping"))
            .count();
        warn!(
            invocation_id = %invocation.id,
            matched_files = files.len(),
            dropped_files = dropped,
            "bazel_aspect target query returned a partial result (--keep_going); some matched files could not be resolved to a target"
        );
    }
    let mut targets: Vec<String> = String::from_utf8_lossy(&query_output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with("//") || line.starts_with('@'))
        .map(str::to_owned)
        .collect();


    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        // A non-empty matched-file set that resolves to zero targets is always
        // suspicious — it means every file the check was supposed to cover was
        // either untracked by Bazel or dropped by a partial (--keep_going) query.
        // Silently returning no findings here would make that indistinguishable
        // from "these files really have no clippy violations"; warn so the gap is
        // visible instead of masquerading as a clean run.
        warn!(
            invocation_id = %invocation.id,
            matched_files = files.len(),
            "bazel_aspect target query resolved 0 targets from a non-empty matched-file set; no aspect coverage for this run"
        );
        return Ok(Vec::new());
    }

    // 2. Build the targets with the aspect. Exit semantics from the manifest
    //    classify the build's exit code (typically `0 → findings, default → error`).
    // CI's per-command flags (`--config=ci-<os>`, the host-sized disk-cache
    // GC cap, and the step's `--compilation_mode` / `--config=ci-strip`) lead
    // the build and cquery so this build writes to the same capped cache and
    // shares the analysis cache with every other CI bazel invocation. See
    // `ci_bazel_flags`. These flags stay off `query` (see `aspect_query_args`).
    let aspect_flags = aspect_invocation_flags(super::ci_bazel_flags(), aspect);
    let expanded_build_flags: Vec<String> = aspect
        .build_flags
        .iter()
        .filter_map(|f| expand_build_flag(f, effective_severity))
        .collect();
    // This build can hold the workspace's Bazel server for minutes, and the
    // checks that only need a formatter resolve it through the same server with
    // commands that take seconds. Let those finish first rather than queue them
    // behind the build.
    {
        let _span = crate::timings::span(|| "wait for other checks to resolve their Bazel tools".to_owned());
        resolve::wait_for_bazel_tool_resolutions(std::time::Duration::from_millis(context.deadline.remaining_ms()));
    }

    // The build also writes its build event protocol to a scratch file. That
    // stream names the files each requested output group produced, which is
    // exactly what step 3 needs, so the artifacts are known when the build
    // returns instead of after one more server round trip.
    let build_events = tempfile::Builder::new()
        .prefix("checkleft-aspect-bep-")
        .suffix(".json")
        .tempfile()
        .context("failed to create a scratch file for the aspect build's event stream")?;
    let mut build_only_flags = expanded_build_flags.clone();
    build_only_flags.push(format!("--build_event_json_file={}", build_events.path().display()));
    let build_args = aspect_build_args(&startup_flags, &aspect_flags, &build_only_flags, &targets);
    let build_output = spawn(context, bazel, &build_args, &invocation.id)?;
    match invocation.exit.classify(build_output.exit_code) {
        ExitOutcome::Ok => return Ok(Vec::new()),
        ExitOutcome::Findings => {}
        ExitOutcome::Error => bail!(
            "bazel_aspect invocation `{}`: bazel build exited with status {} (treated as error by exit semantics): {}",
            invocation.id,
            describe_exit(build_output.exit_code),
            String::from_utf8_lossy(&build_output.stderr).trim()
        ),
    }

    // 3. Discover the artifact files the output groups produced: read them from
    //    the build's own event stream. If that stream cannot be read (a Bazel
    //    whose event encoding this parser does not recognise), ask the server
    //    with `cquery --output=files` instead — the same answer, one more round
    //    trip. Unlike `build`, cquery takes a single query EXPRESSION — multiple
    //    positional targets are a parse error — so the targets are wrapped in
    //    `set(...)`.
    let from_events = std::fs::read_to_string(build_events.path())
        .context("failed to read the aspect build's event stream")
        .and_then(|events| output_group_files_from_build_events(&events, &aspect.output_groups));
    let artifacts = match from_events {
        Ok(artifacts) => artifacts,
        Err(err) => {
            warn!(
                invocation_id = %invocation.id,
                error = %format!("{err:#}"),
                "could not read output-group files from the build event stream; falling back to cquery"
            );
            let cquery_args = aspect_cquery_args(&startup_flags, &aspect_flags, &expanded_build_flags, &targets);
            let cquery_output = spawn(context, bazel, &cquery_args, &invocation.id)?;
            if cquery_output.exit_code != Some(0) {
                bail!(
                    "bazel_aspect invocation `{}`: artifact discovery (cquery --output=files) failed (exit {}): {}",
                    invocation.id,
                    describe_exit(cquery_output.exit_code),
                    String::from_utf8_lossy(&cquery_output.stderr).trim()
                );
            }
            String::from_utf8_lossy(&cquery_output.stdout)
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect()
        }
    };

    // 4. Read each artifact and project it through the transform. Empty artifacts
    //    are clean results (e.g. a crate with no clippy diagnostics). bazel_aspect
    //    invocations delegate to bazel and declare no binaries, so there are no
    //    needs_invocations to thread through here.
    let mut findings = Vec::new();
    for artifact in &artifacts {
        let path = context.repo_root.join(artifact);
        let contents = std::fs::read(&path).with_context(|| {
            format!(
                "bazel_aspect invocation `{}`: failed to read artifact `{}`",
                invocation.id,
                path.display()
            )
        })?;
        if contents.iter().all(|byte| byte.is_ascii_whitespace()) {
            continue;
        }
        let document = match aspect.artifact_format {
            ArtifactFormat::Json => contents,
            ArtifactFormat::JsonLines => jsonl_to_array(&contents).with_context(|| {
                format!(
                    "bazel_aspect invocation `{}`: artifact `{}` is not valid JSONL",
                    invocation.id,
                    path.display()
                )
            })?,
        };
        findings.extend(
            invocation
                .transform
                .apply(&document, Some(0), None, None)
                .with_context(|| {
                    format!(
                        "transform for invocation `{}` failed on artifact `{}`",
                        invocation.id, artifact
                    )
                })?,
        );
    }
    Ok(findings)
}

/// Normalise a JSONL document (one JSON value per non-empty line) into a single
/// JSON array, so `json` transforms can select over it with `.[] | ...`.
pub(super) fn jsonl_to_array(contents: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(contents).context("artifact is not valid UTF-8")?;
    let mut values = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value =
            serde_json::from_str(line).with_context(|| format!("line {} is not valid JSON: {line:?}", index + 1))?;
        values.push(value);
    }
    serde_json::to_vec(&serde_json::Value::Array(values)).context("failed to serialise JSONL array")
}

fn describe_exit(code: Option<i32>) -> String {
    match code {
        Some(code) => code.to_string(),
        None => "signal".to_owned(),
    }
}

/// Safe upper bound on argv byte cost per invocation, well below the OS ARG_MAX.
/// Linux's ARG_MAX is 2 MiB; macOS allows ~1 MiB but shrinks with large environments.
/// 128 KiB gives generous headroom on every platform.
pub(crate) const ARG_BYTE_SAFE_THRESHOLD: usize = 128 * 1024;

/// Approximate argv byte cost of a slice of argument strings.
/// Each argument contributes its byte length plus one byte for its null terminator.
fn argv_byte_cost(args: &[String]) -> usize {
    args.iter().map(|a| a.len() + 1).sum()
}

/// Approximate argv byte cost of a path (used for the program argument).
fn argv_byte_cost_of_path(path: &Path) -> usize {
    path.to_string_lossy().len() + 1
}

/// Split `files` into the smallest number of contiguous slices such that each
/// slice, when added to `fixed_cost`, keeps the total argv byte cost under
/// [`ARG_BYTE_SAFE_THRESHOLD`]. When a single file alone would exceed the
/// threshold there is no smaller unit to split at, so it is placed in its own
/// chunk and the invocation proceeds (the OS may still succeed).
pub(crate) fn split_files_into_chunks(fixed_cost: usize, files: &[String]) -> Vec<&[String]> {
    if files.is_empty() {
        return vec![files];
    }
    let available = ARG_BYTE_SAFE_THRESHOLD.saturating_sub(fixed_cost);
    let mut chunks: Vec<&[String]> = Vec::new();
    let mut start = 0;
    let mut chunk_cost: usize = 0;

    for (i, file) in files.iter().enumerate() {
        let file_cost = file.len() + 1;
        if chunk_cost + file_cost > available && i > start {
            chunks.push(&files[start..i]);
            start = i;
            chunk_cost = 0;
        }
        chunk_cost += file_cost;
    }
    chunks.push(&files[start..]);
    chunks
}

/// In batch mode the standalone `{{files}}` arg expands to N file args.
/// `{{repo_root}}` anywhere in an arg is substituted with the absolute repo root path.
/// `{{config.KEY}}` is substituted with the value of KEY from the config blob.
fn expand_batch_args(
    repo_root: &Path,
    args: &[String],
    files: &[String],
    config_values: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let repo_root_str = repo_root.to_string_lossy();
    let mut expanded = Vec::with_capacity(args.len() + files.len());
    for arg in args {
        if arg == "{{files}}" {
            expanded.extend(files.iter().cloned());
        } else {
            expanded.push(expand_config_refs(
                &arg.replace("{{repo_root}}", &repo_root_str),
                config_values,
            )?);
        }
    }
    Ok(expanded)
}

/// In per-file mode `{{file}}` is substituted in place within each arg.
/// `{{repo_root}}` anywhere in an arg is substituted with the absolute repo root path.
/// `{{config.KEY}}` is substituted with the value of KEY from the config blob.
fn expand_per_file_args(
    repo_root: &Path,
    args: &[String],
    file: &str,
    config_values: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let repo_root_str = repo_root.to_string_lossy();
    args.iter()
        .map(|arg| {
            expand_config_refs(
                &arg.replace("{{file}}", file).replace("{{repo_root}}", &repo_root_str),
                config_values,
            )
        })
        .collect()
}

/// Substitute `{{config.KEY}}` refs in a single arg string. Each ref is replaced
/// with the corresponding string value from `config_values`. Missing keys produce
/// a clear error directing the operator to add the key to their CHECKS config.
fn expand_config_refs(arg: &str, config_values: &BTreeMap<String, String>) -> Result<String> {
    const CONFIG_PREFIX: &str = "{{config.";
    const CLOSE: &str = "}}";
    if !arg.contains(CONFIG_PREFIX) {
        return Ok(arg.to_owned());
    }
    let mut result = String::with_capacity(arg.len());
    let mut rest = arg;
    while let Some(open) = rest.find(CONFIG_PREFIX) {
        result.push_str(&rest[..open]);
        let after = &rest[open + CONFIG_PREFIX.len()..];
        let close = after
            .find(CLOSE)
            .ok_or_else(|| anyhow::anyhow!("unterminated `{{{{config.` in arg `{arg}`"))?;
        let key = &after[..close];
        let value = config_values.get(key).ok_or_else(|| {
            anyhow::anyhow!(
                "required config key `{key}` is not set — \
                 add `{key}: <value>` to this check's `config:` block in CHECKS.yaml"
            )
        })?;
        result.push_str(value);
        rest = &after[close + CLOSE.len()..];
    }
    result.push_str(rest);
    Ok(result)
}

/// Extract top-level string values from a TOML config blob for `{{config.KEY}}`
/// arg expansion. Only immediate string leaves at the table root are included;
/// nested tables (e.g. `needs.*`, `applies_to`) are framework-level and skipped.
fn extract_config_string_values(config: &toml::Value) -> BTreeMap<String, String> {
    let Some(table) = config.as_table() else {
        return BTreeMap::new();
    };
    table
        .iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
        .collect()
}

#[cfg(test)]
#[path = "tests_bazel_environment.rs"]
mod bazel_environment_tests;

struct InvocationOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    exit_code: Option<i32>,
}

#[derive(Clone, Copy)]
struct CheckExecutionContext<'a> {
    repo_root: &'a Path,
    check_id: &'a str,
    deadline: CheckDeadline,
    environment: Option<&'a toml::Value>,
    binaries: Option<&'a BTreeMap<String, resolve::ResolvedBinary>>,
}

fn invocation_command(context: CheckExecutionContext<'_>, binary: &Path, args: &[String]) -> Result<Command> {
    let mut command = Command::new(crate::external::environment::locate(binary));
    if !crate::external::environment::is_bazel_launcher(Path::new(command.get_program()))
        && let Some(binaries) = context.binaries
    {
        let path = crate::external::environment::check_path(
            Path::new(command.get_program()),
            binaries.values().filter_map(|binary| binary.program.parent()),
        )?;
        command.env("PATH", path);
    }
    if let Some(environment) = context.environment {
        let entries = environment
            .as_table()
            .context("config.environment must be a string map")?;
        for (key, value) in entries {
            if key == "PATH" {
                bail!("config.environment cannot override the framework-owned PATH");
            }
            command.env(
                key,
                value.as_str().context("config.environment values must be strings")?,
            );
        }
    }
    command.args(args).current_dir(context.repo_root);
    Ok(command)
}

fn spawn(
    context: CheckExecutionContext<'_>,
    binary: &Path,
    args: &[String],
    invocation_id: &str,
) -> Result<InvocationOutput> {
    let mut command = invocation_command(context, binary, args)?;
    let output = output_with_timeout(
        &mut command,
        context.check_id,
        &format!("declarative invocation `{invocation_id}` binary `{}`", binary.display()),
        context.deadline.remaining_ms(),
    )?;
    Ok(InvocationOutput {
        stdout: output.stdout,
        stderr: output.stderr,
        exit_code: output.status.code(),
    })
}

fn classify_and_project(
    invocation: &Invocation,
    output: &InvocationOutput,
    input_file: Option<&str>,
    needs_invocations: Option<&BTreeMap<String, String>>,
) -> Result<Vec<Finding>> {
    match invocation.exit.classify(output.exit_code) {
        ExitOutcome::Ok => Ok(Vec::new()),
        ExitOutcome::Findings => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            invocation
                .transform
                .apply(&output.stdout, output.exit_code, input_file, needs_invocations)
                .with_context(|| {
                    let file_note = input_file.map(|f| format!(" (file: {f})")).unwrap_or_default();
                    let stderr_trimmed = stderr.trim();
                    if stderr_trimmed.is_empty() {
                        format!("transform for invocation `{}`{file_note} failed", invocation.id)
                    } else {
                        format!(
                            "transform for invocation `{}`{file_note} failed; tool stderr:\n{stderr_trimmed}",
                            invocation.id
                        )
                    }
                })
        }
        ExitOutcome::Error => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "declarative invocation `{}` exited with status {} (treated as error by exit semantics): {}",
                invocation.id,
                output
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "signal".to_owned()),
                stderr.trim()
            )
        }
    }
}

// ── Declarative fix executor ───────────────────────────────────────────────────

/// Outcome of executing one `fix` block from a declarative invocation inside
/// the T2 writable copy sandbox. Dropping the sandbox on error is implicit:
/// the [`WritableSandbox`] is owned locally and drops at the end of each
/// invocation's scope, so the real tree is untouched unless copy-back ran.
#[derive(Debug)]
pub struct FixInvocationOutcome {
    /// Invocation ID from the manifest, e.g. `"format"`.
    pub invocation_id: String,
    /// Repo-relative files atomically renamed into the real working tree (sorted).
    /// Each is a complete, valid file — the atomic rename guarantee from
    /// [`WritableSandbox::copy_back`] applies.
    pub applied: Vec<PathBuf>,
    /// Per-file errors when `fix.mode = per_file` (isolated failures). Each entry
    /// is `(file_path, error_message)` for a file whose fixer returned an error
    /// exit. Empty in batch mode and when all per-file runs succeed.
    pub per_file_errors: Vec<(PathBuf, String)>,
    /// Invocation-level error: binary resolution failure, spawn error, batch
    /// fixer error exit, or sandbox staging failure. On copy-back I/O error,
    /// this is also set — but `applied` may be non-empty in that case: those
    /// files were already atomically written to the real working tree before
    /// copy-back stopped. For all other error kinds, `applied` is empty and
    /// the real tree is untouched.
    pub error: Option<anyhow::Error>,
}

/// Operator-visible identity and root for a declarative fix invocation.
#[derive(Clone, Copy)]
pub struct DeclarativeFixContext<'a> {
    pub repo_root: &'a Path,
    pub check_id: &'a str,
}

/// Execute all declared `fix` blocks for `package` over `fixable_files`.
///
/// Each invocation's `fix` block gets its own fresh [`WritableSandbox`]: the
/// staged files are force-copied (never hardlinked) so an in-place write by the
/// fixer cannot escape to the real tree. Only the files that actually changed in
/// the sandbox are copied back, via a same-directory temp + atomic rename.
///
/// `fixable_files` are repo-relative paths; files absent from `source_tree` are
/// silently dropped by staging. Only files that match the package's definition
/// `applies_to` globs INTERSECTED with `path_scope` (the check-entry `applies_to`
/// ∩ effective exclude set) are staged and passed to the fixer — the same
/// `definition ∩ entry` composition [`select_files`] applies on the run path.
///
/// Invocations without a `fix` block are silently skipped. `bazel_aspect`
/// invocations likewise (they cannot declare a fix block by schema).
///
/// `on_file_processed` is called after each file is processed (per-file mode)
/// or after each batch invocation completes, with the running count of files
/// processed so far across all invocations.
///
/// `path_scope` is the framework path scope for this check instance. Excluded
/// paths, and paths outside the check-entry `applies_to`, are removed from the
/// fixable set up front, so `--write` never reformats a file outside scope —
/// the same guarantee `select_files` gives the run path.
pub fn run_declarative_fix(
    context: DeclarativeFixContext<'_>,
    package: &ExternalCheckDeclarativePackage,
    fixable_files: &[PathBuf],
    source_tree: &dyn SourceTree,
    config: &toml::Value,
    path_scope: &PathScope,
    on_file_processed: impl Fn(usize),
) -> Vec<FixInvocationOutcome> {
    // The definition's own `applies_to` narrows the fixable set the same way it
    // narrows the run path's file selection; this is invariant across every
    // invocation in this package (there is one definition scope per check), so
    // it is computed once up front rather than per invocation.
    let definition_globset = match applies_to_globset(&package.applies_to) {
        Ok(g) => g,
        Err(err) => {
            return package
                .invocations
                .iter()
                .filter(|inv| inv.fix.is_some())
                .map(|inv| FixInvocationOutcome {
                    invocation_id: inv.id.clone(),
                    applied: Vec::new(),
                    per_file_errors: Vec::new(),
                    error: Some(anyhow!("invalid `applies_to`: {err:#}")),
                })
                .collect();
        }
    };
    // Subtract framework scope (entry `applies_to` ∩ ¬exclude) and the
    // definition scope before any invocation sees the fixable set: a path
    // outside either must never be staged or rewritten on the fix path.
    let fixable_files: Vec<PathBuf> = fixable_files
        .iter()
        .filter(|path| path_scope.is_in_scope(path) && definition_globset.is_match(path))
        .cloned()
        .collect();
    let fixable_files = fixable_files.as_slice();

    let timeout_ms = declarative_timeout_ms(package, fixable_files.len());
    let context = CheckExecutionContext {
        repo_root: context.repo_root,
        check_id: context.check_id,
        deadline: CheckDeadline::new(timeout_ms),
        environment: config.get("environment"),
        binaries: None,
    };
    let binaries = match resolve::resolve_all_with_deadline(
        context.repo_root,
        &package.needs,
        config,
        context.check_id,
        context.deadline,
    ) {
        Ok(b) => b,
        Err(err) => {
            // Binary resolution failed: synthesize an error for every fix-capable
            // invocation so the caller sees one entry per invocation that would
            // have run (mirrors the run path's per-invocation error surfacing).
            return package
                .invocations
                .iter()
                .filter(|inv| inv.fix.is_some())
                .map(|inv| FixInvocationOutcome {
                    invocation_id: inv.id.clone(),
                    applied: Vec::new(),
                    per_file_errors: Vec::new(),
                    error: Some(anyhow!("binary resolution failed: {err:#}")),
                })
                .collect();
        }
    };

    let config_values = extract_config_string_values(config);
    let context = CheckExecutionContext {
        binaries: Some(&binaries),
        ..context
    };
    let ceiling = HostCeiling::new(context.repo_root);
    let mut outcomes = Vec::new();
    let mut total_processed = 0usize;

    for invocation in &package.invocations {
        let Some(fix) = &invocation.fix else { continue };
        // bazel_aspect invocations cannot declare a fix block (enforced by schema validator)
        let InvocationKind::Tool(_) = &invocation.kind else {
            continue;
        };

        if fixable_files.is_empty() {
            // No applicable files after filtering — record a no-op entry.
            outcomes.push(FixInvocationOutcome {
                invocation_id: invocation.id.clone(),
                applied: Vec::new(),
                per_file_errors: Vec::new(),
                error: None,
            });
            continue;
        }

        // Resolve the fix binary (defaults to the invocation's `run` binary).
        let binary = match binaries.get(&fix.run) {
            Some(b) => b,
            None => {
                outcomes.push(FixInvocationOutcome {
                    invocation_id: invocation.id.clone(),
                    applied: Vec::new(),
                    per_file_errors: Vec::new(),
                    error: Some(anyhow!(
                        "fix binary `{}` was not resolved (not declared in `needs`)",
                        fix.run
                    )),
                });
                continue;
            }
        };

        // Stage exactly `fixable_files` into a writable sandbox (force-copy; no hardlinks).
        let sandbox = match WritableSandbox::stage(fixable_files, source_tree, &ceiling) {
            Ok(s) => s,
            Err(err) => {
                outcomes.push(FixInvocationOutcome {
                    invocation_id: invocation.id.clone(),
                    applied: Vec::new(),
                    per_file_errors: Vec::new(),
                    error: Some(anyhow!("failed to stage writable fix sandbox: {err:#}")),
                });
                continue;
            }
        };

        // The staged paths are the subset of `fixable_files` present in the source tree.
        // Any absent paths were silently skipped by staging.
        let staged = sandbox.staged_paths();
        if staged.is_empty() {
            outcomes.push(FixInvocationOutcome {
                invocation_id: invocation.id.clone(),
                applied: Vec::new(),
                per_file_errors: Vec::new(),
                error: None,
            });
            continue;
        }
        let staged_strings: Vec<String> = staged.iter().map(|p| p.to_string_lossy().into_owned()).collect();

        let inv_file_count = staged_strings.len();
        let base_processed = total_processed;
        let outcome = match fix.mode {
            InvocationMode::Batch => execute_fix_batch(
                sandbox.root_path(),
                context,
                &binary.program,
                &binary.prefix_args,
                fix,
                &staged_strings,
                &config_values,
                &invocation.id,
                &sandbox,
                &mut || {
                    total_processed = base_processed + inv_file_count;
                    on_file_processed(total_processed);
                },
            ),
            InvocationMode::PerFile => execute_fix_per_file(
                sandbox.root_path(),
                context,
                &binary.program,
                &binary.prefix_args,
                fix,
                &staged_strings,
                &config_values,
                &invocation.id,
                &sandbox,
                &mut || {
                    total_processed += 1;
                    on_file_processed(total_processed);
                },
            ),
        };

        outcomes.push(outcome.unwrap_or_else(|err| FixInvocationOutcome {
            invocation_id: invocation.id.clone(),
            applied: Vec::new(),
            per_file_errors: Vec::new(),
            error: Some(err),
        }));
    }

    outcomes
}

/// Run a batch fix invocation: one process over all staged files (chunked when
/// necessary to stay under ARG_MAX). Any chunk error aborts the entire invocation
/// — the sandbox is dropped without copy-back, leaving the real tree untouched.
///
/// # cwd and config-file discovery
///
/// The fixer runs with `cwd = sandbox_root`. Config-discovering tools (biome,
/// prettier, eslint, rustfmt) walk up from cwd to find their config files, but
/// only the fixable files — not repo-root config files — are staged. A formatter
/// fix block will therefore run with DEFAULT config and may write mis-formatted
/// bytes back to the real tree. Until fix blocks stage config files alongside
/// fixable files, formatter fix args must pass `--config {{repo_root}}/...` explicitly.
#[allow(clippy::too_many_arguments)]
fn execute_fix_batch(
    sandbox_root: &Path,
    context: CheckExecutionContext<'_>,
    program: &Path,
    prefix_args: &[String],
    fix: &FixBlock,
    files: &[String],
    config_values: &BTreeMap<String, String>,
    invocation_id: &str,
    sandbox: &WritableSandbox,
    on_done: &mut dyn FnMut(),
) -> Result<FixInvocationOutcome> {
    let fixed_cost = argv_byte_cost_of_path(program)
        + argv_byte_cost(prefix_args)
        + fix
            .args
            .iter()
            .filter(|a| *a != "{{files}}")
            .map(|a| a.replace("{{repo_root}}", &context.repo_root.to_string_lossy()))
            .map(|a| a.len() + 1)
            .sum::<usize>();
    let chunks = split_files_into_chunks(fixed_cost, files);

    for chunk in chunks {
        let mut args = prefix_args.to_vec();
        args.extend(expand_batch_args(context.repo_root, &fix.args, chunk, config_values)?);
        let sandbox_context = CheckExecutionContext {
            repo_root: sandbox_root,
            ..context
        };
        let output = spawn(sandbox_context, program, &args, invocation_id)?;
        if fix.exit.classify(output.exit_code) == FixExitOutcome::Error {
            // Any chunk error → abort. Dropping `sandbox` removes staged work;
            // the real tree is untouched.
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Ok(FixInvocationOutcome {
                invocation_id: invocation_id.to_owned(),
                applied: Vec::new(),
                per_file_errors: Vec::new(),
                error: Some(anyhow!(
                    "fix invocation `{invocation_id}` exited with status {} (treated as error): {}",
                    describe_exit(output.exit_code),
                    stderr.trim()
                )),
            });
        }
    }

    // All chunks succeeded — detect which staged files changed and copy them back.
    on_done();
    let changed = sandbox
        .detect_changes()
        .context("failed to detect changes in fix sandbox")?;
    let report = sandbox.copy_back(&changed, context.repo_root);
    let error = report
        .failed
        .map(|(path, err)| anyhow!("copy-back stopped at {}: {err:#}", path.display()));
    Ok(FixInvocationOutcome {
        invocation_id: invocation_id.to_owned(),
        applied: report.applied,
        per_file_errors: Vec::new(),
        error,
    })
}

/// Run a per-file fix invocation: one process per staged file. Errors are
/// isolated per file (one file's error does not abort the others). After all
/// per-file runs, only the files whose fixer succeeded AND whose content changed
/// are copied back.
///
/// # cwd and config-file discovery
///
/// See the note on [`execute_fix_batch`]: the same cwd=sandbox/config-discovery
/// concern applies here. Formatter fix args must pass config explicitly via
/// `--config {{repo_root}}/...` until sandbox staging includes config files.
#[allow(clippy::too_many_arguments)]
fn execute_fix_per_file(
    sandbox_root: &Path,
    context: CheckExecutionContext<'_>,
    program: &Path,
    prefix_args: &[String],
    fix: &FixBlock,
    files: &[String],
    config_values: &BTreeMap<String, String>,
    invocation_id: &str,
    sandbox: &WritableSandbox,
    on_file_done: &mut dyn FnMut(),
) -> Result<FixInvocationOutcome> {
    let mut ok_files: HashSet<PathBuf> = HashSet::new();
    let mut per_file_errors: Vec<(PathBuf, String)> = Vec::new();

    for file in files {
        crate::progress::note_active(file);
        let mut args = prefix_args.to_vec();
        args.extend(expand_per_file_args(context.repo_root, &fix.args, file, config_values)?);
        let sandbox_context = CheckExecutionContext {
            repo_root: sandbox_root,
            ..context
        };
        match spawn(sandbox_context, program, &args, invocation_id) {
            Ok(output) => match fix.exit.classify(output.exit_code) {
                FixExitOutcome::Ok => {
                    ok_files.insert(PathBuf::from(file));
                }
                FixExitOutcome::Error => {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let msg = stderr.trim();
                    per_file_errors.push((
                        PathBuf::from(file),
                        if msg.is_empty() {
                            format!("exit {}", describe_exit(output.exit_code))
                        } else {
                            msg.to_owned()
                        },
                    ));
                }
            },
            Err(err) => {
                per_file_errors.push((PathBuf::from(file), err.to_string()));
            }
        }
        on_file_done();
    }

    // Detect which staged files changed, then copy back only those where the
    // fixer returned ok. Files that errored stay at their original bytes.
    let changed = sandbox
        .detect_changes()
        .context("failed to detect changes in fix sandbox")?;
    let to_copy_back: Vec<PathBuf> = changed.into_iter().filter(|p| ok_files.contains(p)).collect();
    let report = sandbox.copy_back(&to_copy_back, context.repo_root);
    let error = report
        .failed
        .map(|(path, err)| anyhow!("copy-back stopped at {}: {err:#}", path.display()));
    Ok(FixInvocationOutcome {
        invocation_id: invocation_id.to_owned(),
        applied: report.applied,
        per_file_errors,
        error,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::{TempDir, tempdir};

    use super::{CheckExecutionContext, execute_fix_batch, execute_fix_per_file, normalize_finding_paths};
    use crate::external::declarative::FixBlock;
    use crate::external::sandbox::HostCeiling;
    use crate::external::timeout::CheckDeadline;
    use crate::fix::safety::WritableSandbox;
    use crate::output::{Finding, Location, Severity};
    use crate::source_tree::LocalSourceTree;

    fn paths(p: &[&str]) -> Vec<PathBuf> {
        p.iter().map(PathBuf::from).collect()
    }

    fn disk_tree(entries: &[(&str, &[u8])]) -> (TempDir, LocalSourceTree) {
        let dir = tempdir().expect("temp dir");
        for (path, content) in entries {
            let full = dir.path().join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create dirs");
            }
            fs::write(&full, content).expect("write file");
        }
        let tree = LocalSourceTree::new(dir.path()).expect("create tree");
        (dir, tree)
    }

    /// Parse a minimal manifest to obtain a [`FixBlock`] with standard exit
    /// semantics (0 = ok, else = error) for the given `mode` and `args`.
    fn make_fix_block(mode_str: &str, args: &[&str]) -> FixBlock {
        use crate::external::{ExternalCheckPackageImplementation, parse_declarative_check_manifest};
        let args_yaml = args
            .iter()
            .map(|a| format!("\"{}\"", a.replace('"', "\\\"")))
            .collect::<Vec<_>>()
            .join(", ");
        // The check invocation uses batch/{{files}} regardless; only the fix block's
        // mode and args matter for our executor tests.
        let yaml = format!(
            r#"
id: test/fix
mode: declarative
runtime: declarative-v1
api_version: v1
applies_to: ["**"]
needs:
  bin:
    default:
      path: /bin/true
invocations:
  - id: inv
    run: bin
    mode: batch
    args: ["{{{{files}}}}"]
    exit:
      "0": ok
      default: error
    transform:
      kind: linelist
      message: "x"
    fix:
      mode: {mode_str}
      args: [{args_yaml}]
"#
        );
        let pkg = parse_declarative_check_manifest(&yaml).expect("parse test fix manifest");
        match pkg.implementation {
            ExternalCheckPackageImplementation::Declarative(d) => {
                d.invocations[0].fix.clone().expect("fix block present")
            }
            _ => panic!("expected declarative"),
        }
    }

    /// Create an executable shell script at `dir/name` and return its path.
    #[cfg(unix)]
    fn make_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        path
    }

    /// Per-file mode: when file A succeeds (with a change) and file B errors,
    /// only A is copied back to the real tree; B stays at its original bytes.
    #[cfg(unix)]
    #[test]
    fn per_file_ok_and_error_isolates() {
        let (dir, tree) = disk_tree(&[("a.txt", b"before"), ("b.txt", b"before")]);
        let scripts_dir = tempdir().expect("scripts dir");
        // Rewrites the file to "FIXED" then exits 0 for a.txt, 1 for b.txt.
        let script = make_script(
            scripts_dir.path(),
            "fixer.sh",
            r#"printf 'FIXED' > "$1"
case "$1" in *b.txt) exit 1 ;; *) exit 0 ;; esac"#,
        );

        let ceiling = HostCeiling::new(dir.path());
        let sandbox = WritableSandbox::stage(&paths(&["a.txt", "b.txt"]), &tree, &ceiling).expect("stage");
        let staged: Vec<String> = sandbox
            .staged_paths()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let fix = make_fix_block("per_file", &["{{file}}"]);
        // Run via interpreter so no thread holds a write fd to a file being execve'd.
        let prefix = vec![script.to_string_lossy().into_owned()];

        let outcome = execute_fix_per_file(
            sandbox.root_path(),
            CheckExecutionContext {
                repo_root: dir.path(),
                check_id: "test/fix",
                deadline: CheckDeadline::new(5_000),
                environment: None,
                binaries: None,
            },
            Path::new("/bin/sh"),
            &prefix,
            &fix,
            &staged,
            &BTreeMap::new(),
            "inv",
            &sandbox,
            &mut || {},
        )
        .expect("execute");

        assert_eq!(
            outcome.applied,
            paths(&["a.txt"]),
            "only the ok+changed file is copied back"
        );
        assert_eq!(outcome.per_file_errors.len(), 1, "b.txt should have a per-file error");
        assert_eq!(outcome.per_file_errors[0].0, PathBuf::from("b.txt"));
        assert!(outcome.error.is_none());
        assert_eq!(
            fs::read(dir.path().join("a.txt")).unwrap(),
            b"FIXED",
            "a.txt updated in real tree"
        );
        assert_eq!(
            fs::read(dir.path().join("b.txt")).unwrap(),
            b"before",
            "b.txt unchanged in real tree"
        );
    }

    /// Per-file mode: when the fixer modifies the sandbox copy but exits with
    /// error, the change must be discarded and the real tree must be untouched.
    #[cfg(unix)]
    #[test]
    fn per_file_changed_but_errored_discards_change() {
        let (dir, tree) = disk_tree(&[("a.txt", b"before")]);
        let scripts_dir = tempdir().expect("scripts dir");
        // Always rewrites the file AND always exits 1.
        let script = make_script(
            scripts_dir.path(),
            "fixer.sh",
            r#"printf 'FIXED' > "$1"
exit 1"#,
        );

        let ceiling = HostCeiling::new(dir.path());
        let sandbox = WritableSandbox::stage(&paths(&["a.txt"]), &tree, &ceiling).expect("stage");
        let staged: Vec<String> = sandbox
            .staged_paths()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let fix = make_fix_block("per_file", &["{{file}}"]);
        let prefix = vec![script.to_string_lossy().into_owned()];

        let outcome = execute_fix_per_file(
            sandbox.root_path(),
            CheckExecutionContext {
                repo_root: dir.path(),
                check_id: "test/fix",
                deadline: CheckDeadline::new(5_000),
                environment: None,
                binaries: None,
            },
            Path::new("/bin/sh"),
            &prefix,
            &fix,
            &staged,
            &BTreeMap::new(),
            "inv",
            &sandbox,
            &mut || {},
        )
        .expect("execute");

        assert!(
            outcome.applied.is_empty(),
            "errored file must not be copied back even if sandbox changed"
        );
        assert_eq!(outcome.per_file_errors.len(), 1);
        assert!(outcome.error.is_none());
        assert_eq!(
            fs::read(dir.path().join("a.txt")).unwrap(),
            b"before",
            "real tree unchanged"
        );
    }

    /// Batch mode: when the fixer exits with error, no copy-back occurs and the
    /// real tree is left untouched.
    #[cfg(unix)]
    #[test]
    fn batch_error_leaves_real_tree_untouched() {
        let (dir, tree) = disk_tree(&[("a.txt", b"before")]);
        let scripts_dir = tempdir().expect("scripts dir");
        // Always exits 1 without touching any files.
        let script = make_script(scripts_dir.path(), "fixer.sh", "exit 1");

        let ceiling = HostCeiling::new(dir.path());
        let sandbox = WritableSandbox::stage(&paths(&["a.txt"]), &tree, &ceiling).expect("stage");
        let staged: Vec<String> = sandbox
            .staged_paths()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let fix = make_fix_block("batch", &["{{files}}"]);
        let prefix = vec![script.to_string_lossy().into_owned()];

        let outcome = execute_fix_batch(
            sandbox.root_path(),
            CheckExecutionContext {
                repo_root: dir.path(),
                check_id: "test/fix",
                deadline: CheckDeadline::new(5_000),
                environment: None,
                binaries: None,
            },
            Path::new("/bin/sh"),
            &prefix,
            &fix,
            &staged,
            &BTreeMap::new(),
            "inv",
            &sandbox,
            &mut || {},
        )
        .expect("execute returns Ok(outcome) with error field set");

        assert!(outcome.applied.is_empty(), "no files must be applied on batch error");
        assert!(outcome.per_file_errors.is_empty());
        assert!(outcome.error.is_some(), "invocation-level error must be recorded");
        assert_eq!(
            fs::read(dir.path().join("a.txt")).unwrap(),
            b"before",
            "real tree untouched"
        );
    }

    /// A timed-out fixer never reaches copy-back, even if it already changed its
    /// sandbox copy before it stalled.
    #[cfg(unix)]
    #[test]
    fn batch_fix_timeout_leaves_real_tree_untouched() {
        let (dir, tree) = disk_tree(&[("a.txt", b"before")]);
        let scripts_dir = tempdir().expect("scripts dir");
        let script = make_script(scripts_dir.path(), "fixer.sh", "printf FIXED > \"$1\"\nsleep 1");
        let ceiling = HostCeiling::new(dir.path());
        let sandbox = WritableSandbox::stage(&paths(&["a.txt"]), &tree, &ceiling).expect("stage");
        let staged: Vec<String> = sandbox
            .staged_paths()
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let fix = make_fix_block("batch", &["{{files}}"]);
        let prefix = vec![script.to_string_lossy().into_owned()];
        let error = execute_fix_batch(
            sandbox.root_path(),
            CheckExecutionContext {
                repo_root: dir.path(),
                check_id: "test/fix",
                deadline: CheckDeadline::new(25),
                environment: None,
                binaries: None,
            },
            Path::new("/bin/sh"),
            &prefix,
            &fix,
            &staged,
            &BTreeMap::new(),
            "inv",
            &sandbox,
            &mut || {},
        )
        .expect_err("timed-out fixer must fail");
        let message = format!("{error:#}");
        assert!(message.contains("check `test/fix`"), "{message}");
        assert!(message.contains("ms wall-clock limit"), "{message}");
        assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"before");
    }

    #[test]
    fn strip_bazel_out_bin_prefix_strips_config_segment() {
        // The rust_clippy_aspect reports diagnostic spans using this exact shape:
        // bazel-out/<cpu>-<mode>/bin/<pkg-relative-path>. The middle config segment
        // varies by platform/mode (darwin_arm64-fastbuild, k8-opt, ...); the function
        // must not hardcode it.
        assert_eq!(
            super::strip_bazel_out_bin_prefix(Path::new(
                "bazel-out/darwin_arm64-fastbuild/bin/tools/boss/engine/core/src/app/comments.rs"
            )),
            Some(PathBuf::from("tools/boss/engine/core/src/app/comments.rs"))
        );
        assert_eq!(
            super::strip_bazel_out_bin_prefix(Path::new("bazel-out/k8-opt/bin/lib/rust/git_utils/src/lib.rs")),
            Some(PathBuf::from("lib/rust/git_utils/src/lib.rs"))
        );
    }

    #[test]
    fn strip_bazel_out_bin_prefix_ignores_non_matching_paths() {
        // A genuine repo-relative path (the common case for every other invocation
        // kind) must pass through untouched.
        assert_eq!(
            super::strip_bazel_out_bin_prefix(Path::new("tools/boss/engine/core/src/lib.rs")),
            None
        );
        // genfiles (not bin) is a different bazel-out subtree; not our concern here.
        assert_eq!(
            super::strip_bazel_out_bin_prefix(Path::new("bazel-out/k8-opt/genfiles/tools/foo.rs")),
            None
        );
        // A bare bazel-out/<config>/bin with nothing underneath isn't a file path.
        assert_eq!(
            super::strip_bazel_out_bin_prefix(Path::new("bazel-out/k8-opt/bin")),
            None
        );
    }

    #[test]
    fn normalize_finding_paths_rewrites_bazel_out_bin_relative_clippy_paths() {
        // Regression test for the lint/rust silent-miss: without this
        // normalization, every clippy finding's location.path never matches a real
        // changeset path, so `scope_findings_to_changeset` (the "no-op under --all"
        // change-scope filter) silently drops every finding — a check that finds
        // real warnings but never reports them, in both scoped and `--all` runs.
        let mut findings = vec![Finding {
            severity: Severity::Warning,
            message: "clippy::collapsible_if: this if statement can be collapsed".to_owned(),
            location: Some(Location {
                path: PathBuf::from("bazel-out/darwin_arm64-fastbuild/bin/tools/boss/engine/core/src/app/comments.rs"),
                line: Some(98),
                column: Some(9),
            }),
            surface: None,
            remediations: Vec::new(),
            suggested_fix: None,
            fixable: false,
        }];

        normalize_finding_paths(&mut findings, Path::new("/repo"));

        let location = findings[0].location.as_ref().expect("location retained");
        assert_eq!(
            location.path,
            PathBuf::from("tools/boss/engine/core/src/app/comments.rs"),
            "finding path must be repo-relative so the change-scope filter can match it against the changeset"
        );
    }
}
