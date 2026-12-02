//! The **declarative** external-check runtime — one of the two external-check
//! runtimes (the other is `wasm`, for sandboxed pure computation).
//!
//! A declarative check ships *zero check-authored code*. The package manifest
//! fully describes how to run a wrapped tool, and the checkleft framework — not a
//! sandboxed guest — owns binary resolution and invocation. A declarative check
//! decomposes into: select files → resolve declared binaries → run declared
//! invocations → apply declared transforms → emit [`Finding`]s.
//!
//! This runtime is the single "framework runs declared invocations + transforms"
//! path. A custom binary that emits checkleft findings JSON directly is modelled
//! as a declarative invocation with the `passthrough` transform. buildifier is
//! the other representative example: file selection, binary resolution, ordered
//! invocations with explicit exit-code semantics, and a JSON→Finding projection —
//! but no guest computation, so it collapses to pure declaration.
//!
//! # Transform strategies
//!
//! `json` (selector + finding map) and `passthrough` (the binary already emits a
//! findings document) are implemented. `regex` and `sarif` are reserved as a
//! future strategy slot (see [`transform`]). Invocation sandboxing is explicitly
//! out of scope (deferred by design).
//!
//! [`Finding`]: crate::output::Finding

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::Deserialize;

use crate::external::ExternalCheckLimits;
use crate::output::Severity;

pub mod executor;
mod node;
pub mod resolve;
pub mod selector;
pub mod template;
pub mod transform;

// The declarative test surface is split by concern across these `tests_*`
// files, sharing fixtures/helpers via `tests_common`, to keep each file well
// under the repo file-size cap. All live under the `external::declarative::`
// test-name prefix so the `checkleft_lib_test_declarative` bazel shard covers
// them without a BUILD change (srcs are globbed).
#[cfg(test)]
mod tests_common;

#[cfg(test)]
mod tests_e2e;

#[cfg(test)]
mod tests_execution;

#[cfg(test)]
mod tests_manifest;

#[cfg(test)]
mod tests_passthrough;

#[cfg(test)]
mod tests_prettier;

#[cfg(test)]
mod tests_rustfmt;

#[cfg(test)]
mod tests_selection;

#[cfg(test)]
mod tests_selector_template;

#[cfg(test)]
mod tests_transform;

#[cfg(test)]
mod tests_bazel_aspect;

#[cfg(test)]
mod tests_lint_js;

#[cfg(test)]
mod tests_format_biome;

#[cfg(test)]
mod tests_lint_biome;

#[cfg(test)]
mod tests_format_oxc;

#[cfg(test)]
mod tests_lint_oxc;

#[cfg(test)]
mod tests_fix_block;

/// Hermetic end-to-end parity test against a real (runfiles-staged) buildifier.
#[cfg(test)]
mod parity_e2e;

/// Hermetic end-to-end regression test for the format/rust fix path against a
/// real (runfiles-staged), pinned-toolchain rustfmt.
#[cfg(test)]
mod rustfmt_skip_children_fix_e2e;

pub(crate) use executor::eligible_file_count;
pub(crate) use executor::run_declarative_check_with_progress;
pub use executor::{DeclarativeFixContext, FixInvocationOutcome, run_declarative_check, run_declarative_fix};

use selector::Selector;
use template::Template;

// ── validated package model ────────────────────────────────────────────────────

/// A fully-resolved declarative check package: the framework reads this and needs
/// nothing else (no guest code) to run the wrapped tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalCheckDeclarativePackage {
    /// Check-wide wall-clock budget using the shared component timeout formula.
    /// Declarative checks use their own host ceiling because Bazel resolution can
    /// legitimately wait longer than a WASM component execution.
    pub limits: Option<ExternalCheckLimits>,
    /// Declared binary requirements ("named holes"), keyed by name. Each carries a
    /// default binding; a CHECKS-config override may substitute a different one.
    pub needs: BTreeMap<String, BinaryRequirement>,
    /// File globs the check applies to. The framework selects matching changed
    /// files before running any invocation.
    pub applies_to: Vec<String>,
    /// Ordered, self-contained invocation specs. Findings from all invocations
    /// concatenate in order.
    pub invocations: Vec<Invocation>,
    /// When true, paths that are symlinks are excluded from the file list before
    /// any invocation runs. Detected via `symlink_metadata` (does NOT follow the
    /// link). Default: false. Use for tools that refuse symlinks (e.g. prettier
    /// exits 2 on a symlink path).
    pub skip_symlinks: bool,
}

/// A declared binary requirement with a default binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryRequirement {
    pub default: BinaryBinding,
    /// Optional fallback for when the default binding fails to resolve. Only
    /// meaningful when `default` is `bazel` or `npm` (a `path` default always
    /// resolves). Only alternate pinned Bazel/npm bindings may be used; legacy
    /// PATH fallbacks fail closed if primary resolution fails.
    pub fallback: Option<BinaryBinding>,
}

/// How a declared binary is resolved to a concrete executable path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryBinding {
    /// A Bazel label, built + resolved to its executable (environment-conditional:
    /// requires a Bazel workspace). Mirrors the built-in buildifier's
    /// `buildifier_target` path.
    Bazel(String),
    /// A direct path or PATH name — the portable fallback (no Bazel involved).
    Path(String),
    /// A version-pinned npm package, provisioned via `npx --yes <package>@<version>`
    /// Runs with checkleft's SHA-verified, pinned Node distribution; no host
    /// Node or npm installation is required.
    Npm { package: String, version: String },
}

/// One self-contained invocation of a declarative check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub id: String,
    pub kind: InvocationKind,
    pub exit: ExitSemantics,
    pub transform: transform::Transform,
    /// Optional fix invocation for the `fix` subcommand. `None` means this
    /// invocation has no declared fix — failing files are reported as "no fix
    /// available". Only present on `tool`-kind invocations.
    pub fix: Option<FixBlock>,
}

/// How an invocation produces tool output for its transform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvocationKind {
    /// Run a declared binary directly over the matched files; the transform
    /// projects its stdout.
    Tool(ToolInvocation),
    /// Run `bazel build` with an aspect over the targets that own the matched
    /// files, then read the artifact files the requested output groups produce;
    /// the transform projects each artifact's contents. The build system — not
    /// checkleft — runs the underlying tool, with full caching: if CI or the
    /// user already built with the same aspect/flags, every action is a cache
    /// hit and this invocation reduces to artifact lookup.
    BazelAspect(BazelAspectInvocation),
}

/// A tool-kind invocation: run a declared binary (key into
/// [`ExternalCheckDeclarativePackage::needs`]) with templated args.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInvocation {
    /// Which declared binary (key into [`ExternalCheckDeclarativePackage::needs`]).
    pub run: String,
    pub mode: InvocationMode,
    /// Argument templates. `{{files}}` (batch) expands to the matched file list;
    /// `{{file}}` (per-file) is substituted with the single file.
    pub args: Vec<String>,
}

/// A bazel_aspect-kind invocation: build matched files' owning targets with an
/// aspect and read the output-group artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazelAspectInvocation {
    /// The aspect label, e.g. `@rules_rust//rust:defs.bzl%rust_clippy_aspect`.
    pub aspect: String,
    /// Output groups whose artifact files carry the tool output.
    pub output_groups: Vec<String>,
    /// Extra flags for the `bazel build` / `bazel cquery` invocations (e.g.
    /// `--@rules_rust//rust/settings:clippy_error_format=json`).
    pub build_flags: Vec<String>,
    /// How each artifact file's contents are shaped before the transform.
    pub artifact_format: ArtifactFormat,
    /// Bazel rule kinds whose same-package direct rdeps of the found lib/binary
    /// targets should also receive the aspect. Absent/empty means no test-rdep
    /// extension. Multiple kinds are joined with `|` in a bazel `kind()` regex.
    /// Example: `["rust_test"]` covers `#[cfg(test)]` modules for Rust checks.
    pub test_rdeps_kinds: Vec<String>,
    /// If non-empty, restrict file-to-target mapping to these rule kinds
    /// (`kind("a|b", same_pkg_direct_rdeps(...))`). Empty keeps every same-package
    /// direct rdep, including filegroups and proto rules the aspect cannot lint.
    pub owner_kinds: Vec<String>,
    /// Rule kinds dropped from the owner set when they are `testonly`. Fixture
    /// `rust_library` twins that recompile the same srcs as the production library
    /// belong here: Clippy of the production library plus a crate-inheriting
    /// `rust_test` already covers production code, `#[cfg(test)]`, and
    /// `cfg(any(test, feature = "test-support"))`.
    pub exclude_testonly_kinds: Vec<String>,
}

/// The on-disk shape of an output-group artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactFormat {
    /// A single JSON document.
    Json,
    /// One JSON object per line (e.g. rustc/clippy `--error-format=json`
    /// diagnostics). Normalised to a JSON array before the transform runs, so
    /// `json` transforms select over it with `.[] | ...`.
    JsonLines,
}

/// Whether a tool invocation runs once over the whole matched batch or once per file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvocationMode {
    Batch,
    PerFile,
}

/// Explicit exit-code → outcome mapping. Load-bearing: a tool that exits nonzero
/// because it *crashed* must surface as a check error, never silently as "clean".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExitSemantics {
    /// Per-code outcomes (e.g. `0 → findings`).
    codes: BTreeMap<i32, ExitOutcome>,
    /// Fallback for any unlisted code.
    default: ExitOutcome,
}

impl ExitSemantics {
    /// Classify an exit code. A missing/None code (process killed by signal) is
    /// treated as the default outcome.
    pub fn classify(&self, code: Option<i32>) -> ExitOutcome {
        match code {
            Some(code) => self.codes.get(&code).copied().unwrap_or(self.default),
            None => self.default,
        }
    }
}

/// What an exit code means for a check run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitOutcome {
    /// Clean: no findings, no error.
    Ok,
    /// Run the transform over stdout to produce findings.
    Findings,
    /// The tool failed — surface as a check error (never silent).
    Error,
}

/// Exit-code → outcome mapping for a fix invocation. Reduced from [`ExitOutcome`]:
/// a fix either succeeded (`Ok`) or failed (`Error`); "findings" is not a valid
/// outcome (the fix either applied cleanly or it did not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixExitSemantics {
    /// Per-code outcomes.
    codes: BTreeMap<i32, FixExitOutcome>,
    /// Fallback for any unlisted code.
    default: FixExitOutcome,
}

impl FixExitSemantics {
    /// Build the default fix exit semantics: `0 => ok`, everything else => `error`.
    fn default_semantics() -> Self {
        let mut codes = BTreeMap::new();
        codes.insert(0, FixExitOutcome::Ok);
        FixExitSemantics {
            codes,
            default: FixExitOutcome::Error,
        }
    }

    /// Classify an exit code. A missing/None code (process killed by signal) is
    /// treated as the default outcome.
    pub fn classify(&self, code: Option<i32>) -> FixExitOutcome {
        match code {
            Some(code) => self.codes.get(&code).copied().unwrap_or(self.default),
            None => self.default,
        }
    }
}

/// What an exit code means for a fix run. A fix has no "findings" outcome — it
/// either applied successfully or it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixExitOutcome {
    /// Fix applied (or nothing to do) — proceed to copy-back.
    Ok,
    /// Fix failed — abort; real tree is left untouched.
    Error,
}

/// The optional fix invocation declared on a [`Invocation`]. When present, the
/// `fix` subcommand (T4+) can use this to apply the check's fix automatically.
/// Model only — no execution in this PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixBlock {
    /// Which declared binary (key into [`ExternalCheckDeclarativePackage::needs`]).
    /// Inherits from the parent invocation's `run` when absent in the manifest.
    pub run: String,
    /// Batch or per-file. Inherits from the parent invocation's `mode` when absent.
    pub mode: InvocationMode,
    /// Argument templates for the fix invocation (write/fix flags instead of
    /// check/report flags). Must include `{{files}}` (batch) or `{{file}}` (per-file).
    pub args: Vec<String>,
    /// Exit-code semantics for the fix run. Defaults: `0 => ok`, else `error`.
    pub exit: FixExitSemantics,
}

// ── raw manifest (TOML) → validated model ──────────────────────────────────────

/// Raw declarative fields grouped for validation. The individual fields are
/// deserialized on `RawExternalCheckPackage` (in the parent module) and gathered
/// here; they are rejected in artifact/exec modes and required in declarative mode.
#[derive(Debug)]
pub(super) struct RawDeclarativeFields {
    pub applies_to: Vec<String>,
    pub needs: BTreeMap<String, RawBinaryRequirement>,
    pub invocations: Vec<RawInvocation>,
    pub skip_symlinks: bool,
    pub limits: Option<ExternalCheckLimits>,
}

impl RawDeclarativeFields {
    /// True when none of the declarative-only fields are set — used by the parent
    /// module to reject them in artifact/exec modes.
    pub(super) fn is_empty(&self) -> bool {
        self.applies_to.is_empty()
            && self.needs.is_empty()
            && self.invocations.is_empty()
            && !self.skip_symlinks
            && self.limits.is_none()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawBinaryRequirement {
    default: RawBinaryBinding,
    #[serde(default)]
    fallback: Option<RawBinaryBinding>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBinaryBinding {
    #[serde(default)]
    bazel: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    npm: Option<RawNpmBinding>,
}

/// A version-pinned npm package binding. In a `default`/`fallback` binding both
/// fields are required; a CHECKS-config override may set only the field it wants to
/// change (the other is inherited from the default binding — see `resolve`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNpmBinding {
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    version: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawInvocation {
    id: String,
    /// Invocation kind: `tool` (default) or `bazel_aspect`.
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    run: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    /// bazel_aspect: the aspect label to apply.
    #[serde(default)]
    aspect: Option<String>,
    /// bazel_aspect: output groups whose artifacts carry the tool output.
    #[serde(default)]
    output_groups: Vec<String>,
    /// bazel_aspect: extra `bazel build`/`bazel cquery` flags.
    #[serde(default)]
    build_flags: Vec<String>,
    /// bazel_aspect: `json` (default) or `jsonl`.
    #[serde(default)]
    artifact_format: Option<String>,
    /// bazel_aspect: rule kinds to extend the target set with via same-package rdeps.
    #[serde(default)]
    test_rdeps_kinds: Vec<String>,
    /// bazel_aspect: if set, only these rule kinds are kept as file owners.
    #[serde(default)]
    owner_kinds: Vec<String>,
    /// bazel_aspect: drop testonly targets of these kinds from the owner set.
    #[serde(default)]
    exclude_testonly_kinds: Vec<String>,
    exit: BTreeMap<String, String>,
    transform: RawTransform,
    /// Optional fix invocation. Only valid on `tool` invocations; rejected on
    /// `bazel_aspect`. Absent means no fix is declared for this invocation.
    #[serde(default)]
    fix: Option<RawFixBlock>,
}

/// Raw fix block before validation. All fields are optional except `args`, which
/// carries the write/fix flags (distinguishing it from the check invocation's args).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFixBlock {
    /// Override the binary. Defaults to the parent invocation's `run`.
    #[serde(default)]
    run: Option<String>,
    /// Override the mode. Defaults to the parent invocation's `mode`.
    #[serde(default)]
    mode: Option<String>,
    /// The fix invocation's argument templates (required — these are the write/fix
    /// flags that distinguish this from the check invocation's args).
    args: Vec<String>,
    /// Exit-code → outcome map. Each value must be `ok` or `error` (not `findings`).
    /// Defaults to `{ "0": ok, default: error }` when absent.
    #[serde(default)]
    exit: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTransform {
    kind: String,
    #[serde(default)]
    select: Option<String>,
    #[serde(default)]
    finding: Option<RawFinding>,
    /// `linelist` transform: fixed message for each file-level finding.
    #[serde(default)]
    message: Option<String>,
    /// `linelist` transform: optional remediation strings.
    #[serde(default)]
    remediations: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawFinding {
    path: String,
    #[serde(default)]
    line: Option<String>,
    #[serde(default)]
    column: Option<String>,
    message: String,
    #[serde(default)]
    severity: Option<String>,
    #[serde(default)]
    remediations: Vec<String>,
}

/// Validate the raw declarative fields into the [`ExternalCheckDeclarativePackage`]
/// model. Called by the parent manifest validator for `mode = "declarative"`.
pub(super) fn validate_declarative_implementation(
    raw: RawDeclarativeFields,
) -> Result<ExternalCheckDeclarativePackage> {
    if raw.applies_to.is_empty() {
        bail!("declarative package must declare a non-empty `applies_to` glob list");
    }
    for (i, pattern) in raw.applies_to.iter().enumerate() {
        if let Some(reason) = crate::glob_scope::structurally_empty_reason(pattern, false) {
            bail!(
                "declarative package `applies_to[{i}]` pattern `{pattern}` can never match any \
                 changeset path: {reason}"
            );
        }
    }
    if raw.invocations.is_empty() {
        bail!("declarative package must declare at least one `invocations` entry");
    }

    let mut needs = BTreeMap::new();
    for (name, requirement) in raw.needs {
        needs.insert(name.clone(), validate_requirement(&name, requirement)?);
    }

    let mut invocations = Vec::with_capacity(raw.invocations.len());
    for raw_invocation in raw.invocations {
        invocations.push(validate_invocation(&needs, raw_invocation)?);
    }

    // `needs` is how tool invocations resolve their binary; bazel_aspect
    // invocations delegate execution to bazel and declare none. Require needs
    // exactly when a tool invocation exists.
    let has_tool_invocation = invocations
        .iter()
        .any(|invocation| matches!(invocation.kind, InvocationKind::Tool(_)));
    if has_tool_invocation && needs.is_empty() {
        bail!("declarative package with tool invocations must declare at least one binary in `needs`");
    }

    Ok(ExternalCheckDeclarativePackage {
        limits: raw.limits,
        needs,
        applies_to: raw.applies_to,
        invocations,
        skip_symlinks: raw.skip_symlinks,
    })
}

fn validate_requirement(name: &str, raw: RawBinaryRequirement) -> Result<BinaryRequirement> {
    let default = parse_binding(name, "default", raw.default)?;
    let fallback = raw.fallback.map(|f| parse_binding(name, "fallback", f)).transpose()?;
    if fallback.is_some() && matches!(default, BinaryBinding::Path(_)) {
        bail!(
            "binary `{name}` declares a `fallback` but `default` is a `path` binding; \
             a `path` default always resolves, so the fallback is unreachable — \
             fallback is only meaningful when `default` is `bazel` or `npm`"
        );
    }
    Ok(BinaryRequirement { default, fallback })
}

fn parse_binding(name: &str, field: &str, raw: RawBinaryBinding) -> Result<BinaryBinding> {
    let set_count = raw.bazel.is_some() as u8 + raw.path.is_some() as u8 + raw.npm.is_some() as u8;
    if set_count == 0 {
        bail!("binary `{name}` {field} binding must set one of `bazel`, `path`, or `npm`");
    }
    if set_count > 1 {
        bail!("binary `{name}` {field} binding must set exactly one of `bazel`, `path`, or `npm`");
    }
    if let Some(bazel) = raw.bazel {
        return Ok(BinaryBinding::Bazel(non_empty(
            &format!("needs.{name}.{field}.bazel"),
            bazel,
        )?));
    }
    if let Some(path) = raw.path {
        return Ok(BinaryBinding::Path(non_empty(
            &format!("needs.{name}.{field}.path"),
            path,
        )?));
    }
    let npm = raw.npm.expect("exactly one binding field set");
    let package = non_empty(
        &format!("needs.{name}.{field}.npm.package"),
        npm.package
            .ok_or_else(|| anyhow::anyhow!("binary `{name}` {field} `npm` binding must set `package`"))?,
    )?;
    let version = non_empty(
        &format!("needs.{name}.{field}.npm.version"),
        npm.version
            .ok_or_else(|| anyhow::anyhow!("binary `{name}` {field} `npm` binding must set `version`"))?,
    )?;
    Ok(BinaryBinding::Npm { package, version })
}

fn validate_invocation(needs: &BTreeMap<String, BinaryRequirement>, raw: RawInvocation) -> Result<Invocation> {
    let id = non_empty("invocations[].id", raw.id)?;
    let exit = validate_exit(&id, raw.exit)?;
    let transform = validate_transform(&id, raw.transform)?;
    let raw_fix = raw.fix;

    let (kind, fix) = match raw.kind.as_deref().unwrap_or("tool") {
        "tool" => {
            for (field, set) in [
                ("aspect", raw.aspect.is_some()),
                ("output_groups", !raw.output_groups.is_empty()),
                ("build_flags", !raw.build_flags.is_empty()),
                ("artifact_format", raw.artifact_format.is_some()),
                ("test_rdeps_kinds", !raw.test_rdeps_kinds.is_empty()),
                ("owner_kinds", !raw.owner_kinds.is_empty()),
                ("exclude_testonly_kinds", !raw.exclude_testonly_kinds.is_empty()),
            ] {
                if set {
                    bail!("tool invocation `{id}` must not set `{field}` (bazel_aspect-only field)");
                }
            }
            let run = non_empty(
                "invocations[].run",
                raw.run
                    .ok_or_else(|| anyhow::anyhow!("tool invocation `{id}` must set `run`"))?,
            )?;
            if !needs.contains_key(&run) {
                bail!("invocation `{id}` references unknown binary `{run}` (not declared in `needs`)");
            }
            let mode = match raw.mode.as_deref() {
                Some("batch") => InvocationMode::Batch,
                Some("per_file") => InvocationMode::PerFile,
                Some(other) => bail!("invocation `{id}` has invalid mode `{other}` (expected `batch` or `per_file`)"),
                None => bail!("tool invocation `{id}` must set `mode`"),
            };
            validate_args_for_mode(&id, mode, &raw.args)?;
            validate_arg_template_refs(&id, &raw.args)?;
            let tool_kind = InvocationKind::Tool(ToolInvocation {
                run: run.clone(),
                mode,
                args: raw.args,
            });
            let fix = raw_fix
                .map(|raw_fix| validate_fix_block(&id, needs, raw_fix, &run, mode))
                .transpose()?;
            (tool_kind, fix)
        }
        "bazel_aspect" => {
            if raw_fix.is_some() {
                bail!(
                    "bazel_aspect invocation `{id}` must not declare a `fix` block \
                     (bazel_aspect invocations have no auto-fix support in v1)"
                );
            }
            for (field, set) in [
                ("run", raw.run.is_some()),
                ("mode", raw.mode.is_some()),
                ("args", !raw.args.is_empty()),
            ] {
                if set {
                    bail!("bazel_aspect invocation `{id}` must not set `{field}` (tool-only field)");
                }
            }
            let aspect = non_empty(
                "invocations[].aspect",
                raw.aspect
                    .ok_or_else(|| anyhow::anyhow!("bazel_aspect invocation `{id}` must set `aspect`"))?,
            )?;
            if raw.output_groups.is_empty() {
                bail!("bazel_aspect invocation `{id}` must declare a non-empty `output_groups` list");
            }
            let artifact_format = match raw.artifact_format.as_deref().unwrap_or("json") {
                "json" => ArtifactFormat::Json,
                "jsonl" => ArtifactFormat::JsonLines,
                other => bail!(
                    "bazel_aspect invocation `{id}` has invalid artifact_format `{other}` (expected `json` or `jsonl`)"
                ),
            };
            (
                InvocationKind::BazelAspect(BazelAspectInvocation {
                    aspect,
                    output_groups: raw.output_groups,
                    build_flags: raw.build_flags,
                    artifact_format,
                    test_rdeps_kinds: raw.test_rdeps_kinds,
                    owner_kinds: raw.owner_kinds,
                    exclude_testonly_kinds: raw.exclude_testonly_kinds,
                }),
                None,
            )
        }
        other => bail!("invocation `{id}` has unknown kind `{other}` (expected `tool` or `bazel_aspect`)"),
    };

    Ok(Invocation {
        id,
        kind,
        exit,
        transform,
        fix,
    })
}

/// Validate a raw fix block, inheriting `run` and `mode` from the parent tool
/// invocation when they are absent.
fn validate_fix_block(
    id: &str,
    needs: &BTreeMap<String, BinaryRequirement>,
    raw: RawFixBlock,
    parent_run: &str,
    parent_mode: InvocationMode,
) -> Result<FixBlock> {
    let run = match raw.run {
        Some(r) => {
            let r = non_empty(&format!("invocations[{id}].fix.run"), r)?;
            if !needs.contains_key(&r) {
                bail!(
                    "invocation `{id}` fix block references unknown binary `{r}` \
                     (not declared in `needs`)"
                );
            }
            r
        }
        None => parent_run.to_owned(),
    };

    let mode = match raw.mode.as_deref() {
        Some("batch") => InvocationMode::Batch,
        Some("per_file") => InvocationMode::PerFile,
        Some(other) => bail!(
            "invocation `{id}` fix block has invalid mode `{other}` \
             (expected `batch` or `per_file`)"
        ),
        None => parent_mode,
    };

    if raw.args.is_empty() {
        bail!(
            "invocation `{id}` fix block must declare a non-empty `args` list \
             (the fix args must differ from the check args, e.g. `--write` instead of `--check`)"
        );
    }
    validate_args_for_mode(id, mode, &raw.args).map_err(|e| anyhow::anyhow!("invocation `{id}` fix block: {e}"))?;
    validate_arg_template_refs(id, &raw.args).map_err(|e| anyhow::anyhow!("invocation `{id}` fix block: {e}"))?;

    let exit = match raw.exit {
        Some(raw_exit) => validate_fix_exit(id, raw_exit)?,
        None => FixExitSemantics::default_semantics(),
    };

    Ok(FixBlock {
        run,
        mode,
        args: raw.args,
        exit,
    })
}

fn validate_fix_exit(id: &str, raw: BTreeMap<String, String>) -> Result<FixExitSemantics> {
    let mut codes = BTreeMap::new();
    let mut default = None;
    for (key, value) in raw {
        let outcome = parse_fix_outcome(id, &value)?;
        if key == "default" {
            default = Some(outcome);
        } else {
            let code: i32 = key.parse().map_err(|_| {
                anyhow::anyhow!("invocation `{id}` fix exit key `{key}` is not an integer or `default`")
            })?;
            codes.insert(code, outcome);
        }
    }
    let Some(default) = default else {
        bail!(
            "invocation `{id}` fix exit semantics must include a `default` outcome \
             (so crashes surface as errors)"
        );
    };
    Ok(FixExitSemantics { codes, default })
}

fn parse_fix_outcome(id: &str, raw: &str) -> Result<FixExitOutcome> {
    match raw {
        "ok" => Ok(FixExitOutcome::Ok),
        "error" => Ok(FixExitOutcome::Error),
        "findings" => bail!(
            "invocation `{id}` fix exit outcome `findings` is not valid for a fix block \
             (fix exit outcomes are `ok` or `error` only)"
        ),
        other => bail!(
            "invocation `{id}` fix block has invalid exit outcome `{other}` \
             (expected `ok` or `error`)"
        ),
    }
}

fn validate_args_for_mode(id: &str, mode: InvocationMode, args: &[String]) -> Result<()> {
    let has_files = args.iter().any(|a| a == "{{files}}");
    let has_file = args.iter().any(|a| a.contains("{{file}}"));
    match mode {
        InvocationMode::Batch if !has_files => {
            bail!("batch invocation `{id}` must include a standalone `{{{{files}}}}` arg")
        }
        InvocationMode::PerFile if !has_file => {
            bail!("per_file invocation `{id}` must include `{{{{file}}}}` in its args")
        }
        _ => Ok(()),
    }
}

/// Reject args that contain `{{...}}` tokens the framework doesn't recognise.
/// Unrecognised tokens would silently pass through unexpanded to the tool.
///
/// Recognized refs:
/// - `{{files}}` / `{{file}}` — the matched file set (batch/per-file mode)
/// - `{{repo_root}}` — absolute path to the repository root
/// - `{{config.KEY}}` — a top-level string value from the check's per-repo config
///   block (e.g. `config_file: "eslint.config.js"` in CHECKS.yaml). Missing keys
///   produce a clear runtime error at invocation time.
fn validate_arg_template_refs(id: &str, args: &[String]) -> Result<()> {
    for arg in args {
        let mut rest = arg.as_str();
        while let Some(open) = rest.find("{{") {
            let after = &rest[open + 2..];
            let close = after
                .find("}}")
                .ok_or_else(|| anyhow::anyhow!("invocation `{id}` arg has unterminated `{{{{` in `{arg}`"))?;
            let inner = &after[..close];
            match inner {
                "files" | "file" | "repo_root" => {}
                other if other.starts_with("config.") => {
                    let key = &other["config.".len()..];
                    if key.is_empty() || key.contains('.') {
                        bail!(
                            "invocation `{id}` arg contains invalid config ref `{{{{{other}}}}}` \
                             — key must be a single non-empty identifier (no dots)"
                        );
                    }
                }
                other => bail!(
                    "invocation `{id}` arg contains unknown template ref `{{{{{other}}}}}` \
                     (recognized in args: `{{{{files}}}}`, `{{{{file}}}}`, `{{{{repo_root}}}}`, `{{{{config.KEY}}}}`)"
                ),
            }
            rest = &after[close + 2..];
        }
    }
    Ok(())
}

fn validate_exit(id: &str, raw: BTreeMap<String, String>) -> Result<ExitSemantics> {
    if raw.is_empty() {
        bail!("invocation `{id}` must declare `exit` semantics");
    }
    let mut codes = BTreeMap::new();
    let mut default = None;
    for (key, value) in raw {
        let outcome = parse_outcome(id, &value)?;
        if key == "default" {
            default = Some(outcome);
        } else {
            let code: i32 = key
                .parse()
                .map_err(|_| anyhow::anyhow!("invocation `{id}` exit key `{key}` is not an integer or `default`"))?;
            codes.insert(code, outcome);
        }
    }
    let Some(default) = default else {
        bail!("invocation `{id}` exit semantics must include a `default` outcome (so crashes surface as errors)");
    };
    Ok(ExitSemantics { codes, default })
}

fn parse_outcome(id: &str, raw: &str) -> Result<ExitOutcome> {
    match raw {
        "ok" => Ok(ExitOutcome::Ok),
        "findings" => Ok(ExitOutcome::Findings),
        "error" => Ok(ExitOutcome::Error),
        other => bail!("invocation `{id}` has invalid exit outcome `{other}` (expected `ok`, `findings`, or `error`)"),
    }
}

fn validate_transform(id: &str, raw: RawTransform) -> Result<transform::Transform> {
    match raw.kind.as_str() {
        "json" => {
            let select = raw
                .select
                .ok_or_else(|| anyhow::anyhow!("json transform for invocation `{id}` requires `select`"))?;
            let finding = raw
                .finding
                .ok_or_else(|| anyhow::anyhow!("json transform for invocation `{id}` requires `finding`"))?;
            let selector = Selector::parse(&select)
                .map_err(|err| anyhow::anyhow!("invocation `{id}` has invalid `select`: {err}"))?;
            let finding = validate_finding(id, finding)?;
            Ok(transform::Transform::Json(transform::JsonTransform {
                selector,
                finding,
            }))
        }
        // The identity transform: the binary already emits checkleft findings JSON
        // directly. This is how an old `exec-v1` check expresses itself in the
        // unified declarative runtime — it ships no selector/finding map because
        // its stdout *is* the finding document.
        "passthrough" => {
            if raw.select.is_some() {
                bail!("passthrough transform for invocation `{id}` must not set `select`");
            }
            if raw.finding.is_some() {
                bail!("passthrough transform for invocation `{id}` must not set `finding`");
            }
            Ok(transform::Transform::Passthrough)
        }
        // Line-list transform: the binary prints one file path per stdout line for
        // files with violations. Each non-empty line becomes one file-level finding.
        // If the tool exits non-zero with no output, the transform treats it as an
        // operational error rather than "clean" (prevents silent swallowing of
        // rustfmt parse errors, which also exit 1 but produce no file-list output).
        "linelist" => {
            if raw.select.is_some() {
                bail!("linelist transform for invocation `{id}` must not set `select`");
            }
            if raw.finding.is_some() {
                bail!("linelist transform for invocation `{id}` must not set `finding`");
            }
            let raw_message = raw
                .message
                .ok_or_else(|| anyhow::anyhow!("linelist transform for invocation `{id}` requires `message`"))?;
            let parse = |field: &str, value: String| -> Result<Template> {
                Template::parse(&value)
                    .map_err(|err| anyhow::anyhow!("invocation `{id}` linelist.{field} is invalid: {err}"))
            };
            let message = parse("message", raw_message)?;
            let remediations = raw
                .remediations
                .into_iter()
                .map(|r| parse("remediations[]", r))
                .collect::<Result<Vec<_>>>()?;
            Ok(transform::Transform::LineList(transform::LineListTransform {
                message,
                remediations,
                severity: Severity::Warning,
            }))
        }
        // Future strategy slot — intentionally unbuilt. A `regex` strategy would
        // parse stdout lines; a `sarif` strategy would map SARIF results. Both fit
        // the same `(stdout, exit_code, context) → Vec<Finding>` seam;
        // richer/computed transforms are where the wasm pure-function tier takes over.
        "regex" | "sarif" => bail!(
            "transform kind `{}` is reserved for a future spike; only `json`, `passthrough`, and `linelist` are implemented",
            raw.kind
        ),
        other => bail!("invocation `{id}` has unknown transform kind `{other}`"),
    }
}

fn validate_finding(id: &str, raw: RawFinding) -> Result<transform::FindingTemplate> {
    let parse = |field: &str, value: String| -> Result<Template> {
        Template::parse(&value).map_err(|err| anyhow::anyhow!("invocation `{id}` finding.{field} is invalid: {err}"))
    };
    // `severity` may be a fixed string ("error"/"warning") OR a template
    // expression like `"{{item.sev}}"` that resolves to a severity string per row.
    // Detect template usage by presence of `{{`.
    let severity = match raw.severity.as_deref() {
        Some(s) if s.contains("{{") => {
            let tmpl = parse("severity", s.to_owned())?;
            transform::SeverityTemplate::Dynamic(tmpl)
        }
        other => transform::SeverityTemplate::Fixed(Severity::parse_with_default(other, Severity::Warning)),
    };
    Ok(transform::FindingTemplate {
        path: parse("path", raw.path)?,
        line: raw.line.map(|line| parse("line", line)).transpose()?,
        column: raw.column.map(|column| parse("column", column)).transpose()?,
        message: parse("message", raw.message)?,
        severity,
        remediations: raw
            .remediations
            .into_iter()
            .map(|remediation| parse("remediations[]", remediation))
            .collect::<Result<Vec<_>>>()?,
    })
}

fn non_empty(field: &str, value: String) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("field `{field}` must not be empty");
    }
    Ok(trimmed.to_owned())
}

/// Bazel startup options (e.g. `--bazelrc=...`, `--max_idle_secs=...`) that CI sets
/// via `CI_BAZEL_STARTUP_FLAGS` (see `.buildkite/steps/ci-env.sh`) and every CI
/// bazel invocation must reuse verbatim. Bazel spins up a brand-new server -- and
/// lets the old one linger for its full idle TTL -- whenever startup options
/// differ from the currently running server for the same output_base, so a
/// resolver or invocation that constructs its own ad hoc startup flags (or none at
/// all) silently doubles the workspace's daemon count. Outside CI the env var is
/// unset and bazel just uses its ambient defaults, matching a developer's own
/// `bazel` invocations.
pub(super) fn ci_bazel_startup_flags() -> Vec<String> {
    std::env::var("CI_BAZEL_STARTUP_FLAGS")
        .ok()
        .map(|val| val.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Per-command bazel flags (`--config=ci-<os>`, the host-sized disk-cache GC
/// cap, and this step's `--compilation_mode` / `--config=ci-strip`) that CI
/// sets via `CI_BAZEL_FLAGS` (see `.buildkite/steps/ci-env.sh`).
/// `build` and `cquery` invocations must carry them so they share the analysis
/// cache with the rest of the step and write to the same capped disk cache
/// (without them they fall back to the root `.bazelrc`'s off-CI disk cache
/// and its separate GC cap, so a second cache fills the same CI filesystem).
/// They must stay off `query`, which does not register build-configuration
/// options. Unset outside CI.
pub(super) fn ci_bazel_flags() -> Vec<String> {
    std::env::var("CI_BAZEL_FLAGS")
        .ok()
        .map(|val| val.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default()
}
