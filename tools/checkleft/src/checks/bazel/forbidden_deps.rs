//! Built-in `bazel-forbidden-deps` check.
//!
//! Enforces transitive compile-input dependency boundaries using batched
//! queries that follow only compile-input attributes. Unlike Bazel
//! `visibility`, this catches indirect paths (`a -> helper -> forbidden`), distinguishes individual
//! targets inside the same package (e.g. binary vs test), ignores runfiles
//! `data` edges, and ties every boundary to an explicit rule name and reason.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use serde::Deserialize;

use crate::check::{Check, ConfiguredCheck};
use crate::checks::config_normalize::normalize_optional_string;
use crate::input::{ChangeSet, SourceTree};
use crate::output::{CheckResult, Finding, Severity};

use super::dep_graph::{CompileGraph, canonical_label, is_external_label};
use super::query_graph::{collect_compile_graph, run_bazel_query};

const CHECK_ID: &str = "bazel-forbidden-deps";
const CONFIG_CONTEXT: &str = "bazel-forbidden-deps check config";
const DEFAULT_QUERY_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Default)]
pub(crate) struct BazelForbiddenDepsCheck {
    #[cfg(test)]
    bazel_override: Option<std::path::PathBuf>,
}

#[cfg(test)]
impl BazelForbiddenDepsCheck {
    pub(crate) fn with_bazel_binary(path: std::path::PathBuf) -> Self {
        Self {
            bazel_override: Some(path),
        }
    }
}

#[async_trait]
impl Check for BazelForbiddenDepsCheck {
    fn id(&self) -> &str {
        CHECK_ID
    }

    fn description(&self) -> &str {
        "enforces transitive Bazel compile-input dependency boundaries via compile-input queries"
    }

    fn configure(&self, config: &toml::Value) -> Result<Arc<dyn ConfiguredCheck>> {
        #[cfg(test)]
        let mut parsed = parse_config(config)?;
        #[cfg(not(test))]
        let parsed = parse_config(config)?;
        #[cfg(test)]
        {
            parsed.bazel_override = self.bazel_override.clone();
        }
        Ok(Arc::new(parsed))
    }
}

#[async_trait]
impl ConfiguredCheck for CompiledForbiddenDepsConfig {
    fn applicable_file_count(&self, changeset: &ChangeSet) -> usize {
        // The check runs once for the entire graph whenever at least one
        // in-scope file changed.
        usize::from(!changeset.changed_files.is_empty())
    }

    async fn run_with_progress(
        &self,
        changeset: &ChangeSet,
        tree: &dyn SourceTree,
        on_file_processed: Arc<dyn Fn(usize) + Send + Sync>,
    ) -> Result<CheckResult> {
        if changeset.changed_files.is_empty() {
            return Ok(CheckResult {
                check_id: CHECK_ID.to_owned(),
                findings: Vec::new(),
            });
        }

        let Some(repo_root) = tree.workspace_root() else {
            bail!("{CHECK_ID} requires a local source tree root to execute `bazel query`");
        };

        let query_expr = build_query_expression(&self.rules);
        #[cfg(test)]
        let bazel_bin = self.bazel_override.as_deref().unwrap_or_else(|| Path::new("bazel"));
        #[cfg(not(test))]
        let bazel_bin = Path::new("bazel");
        let roots: Vec<_> = self.rules.iter().flat_map(|rule| rule.from.iter().cloned()).collect();
        let graph = collect_compile_graph(&roots, &query_expr, DEFAULT_QUERY_TIMEOUT_MS, |query, remaining_ms| {
            run_bazel_query(repo_root, bazel_bin, query, remaining_ms)
        })?;
        let findings = evaluate_rules(&self.rules, &graph, self.default_severity)?;

        on_file_processed(1);
        Ok(CheckResult {
            check_id: CHECK_ID.to_owned(),
            findings,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForbiddenDepsConfig {
    #[serde(default)]
    rules: Vec<ForbiddenDepsRuleConfig>,
    #[serde(default)]
    severity: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForbiddenDepsRuleConfig {
    name: String,
    from: Vec<String>,
    #[serde(default)]
    forbid: Vec<TargetSpecConfig>,
    #[serde(default)]
    require: Vec<TargetSpecConfig>,
    reason: String,
    #[serde(default)]
    severity: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum TargetSpecConfig {
    LabelOrPackage(String),
    ExternalPattern(ExternalPatternConfig),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalPatternConfig {
    external_pattern: String,
    #[serde(default)]
    allow_unmatched: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CompiledForbiddenDepsConfig {
    rules: Vec<CompiledRule>,
    default_severity: Severity,
    #[cfg(test)]
    bazel_override: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    name: String,
    from: Vec<String>,
    forbid: Vec<TargetMatcher>,
    require: Vec<TargetMatcher>,
    reason: String,
    severity: Severity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetMatcher {
    ExactLabel(String),
    Package {
        /// Canonical package prefix, e.g. `//tools/boss/keychain` or `//`.
        package: String,
        /// Original configured string, e.g. `//tools/boss/keychain:*`.
        raw: String,
    },
    ExternalPattern {
        pattern: String,
        allow_unmatched: bool,
    },
}

impl TargetMatcher {
    fn matches(&self, label: &str) -> bool {
        let label = canonical_label(label);
        match self {
            Self::ExactLabel(expected) => super::dep_graph::label_forms(label)
                .iter()
                .any(|form| form == expected || super::dep_graph::label_forms(expected).contains(form)),
            Self::Package { package, .. } => {
                if package == "//" {
                    label.starts_with("//:")
                } else {
                    label == package
                        || label
                            .strip_prefix(package.as_str())
                            .is_some_and(|rest| rest.starts_with(':'))
                }
            }
            Self::ExternalPattern { pattern, .. } => is_external_label(label) && label.contains(pattern.as_str()),
        }
    }

    fn display(&self) -> String {
        match self {
            Self::ExactLabel(label) => label.clone(),
            Self::Package { raw, .. } => raw.clone(),
            Self::ExternalPattern { pattern, .. } => format!("external_pattern({pattern})"),
        }
    }
}

fn parse_config(config: &toml::Value) -> Result<CompiledForbiddenDepsConfig> {
    let parsed: ForbiddenDepsConfig = config
        .clone()
        .try_into()
        .context("invalid bazel-forbidden-deps config")?;
    if parsed.rules.is_empty() {
        bail!("{CONFIG_CONTEXT} must contain at least one `rules` entry");
    }

    let default_severity = Severity::parse_with_default(parsed.severity.as_deref(), Severity::Error);
    let mut seen_names = HashSet::new();
    let mut rules = Vec::with_capacity(parsed.rules.len());

    for (index, rule) in parsed.rules.into_iter().enumerate() {
        let prefix = format!("rules[{index}]");
        let name = rule.name.trim().to_owned();
        if name.is_empty() {
            bail!("{CONFIG_CONTEXT} `{prefix}.name` must not be empty");
        }
        if !seen_names.insert(name.clone()) {
            bail!("{CONFIG_CONTEXT} contains duplicate rule name `{name}`");
        }
        let reason = normalize_optional_string(Some(rule.reason), &format!("{prefix}.reason"), CONFIG_CONTEXT)?
            .ok_or_else(|| anyhow::anyhow!("{CONFIG_CONTEXT} `{prefix}.reason` must not be empty"))?;

        if rule.from.is_empty() {
            bail!("{CONFIG_CONTEXT} rule `{name}` must declare at least one `from` target");
        }
        let mut from = Vec::with_capacity(rule.from.len());
        for (i, label) in rule.from.into_iter().enumerate() {
            let trimmed = validate_exact_label(&label, &format!("{prefix}.from[{i}]"))?;
            from.push(trimmed);
        }

        if rule.forbid.is_empty() && rule.require.is_empty() {
            bail!("{CONFIG_CONTEXT} rule `{name}` must declare at least one `forbid` or `require` entry");
        }

        let mut forbid = Vec::with_capacity(rule.forbid.len());
        for (i, spec) in rule.forbid.into_iter().enumerate() {
            forbid.push(compile_matcher(spec, &format!("{prefix}.forbid[{i}]"), true)?);
        }

        let mut require = Vec::with_capacity(rule.require.len());
        for (i, spec) in rule.require.into_iter().enumerate() {
            require.push(compile_matcher(spec, &format!("{prefix}.require[{i}]"), false)?);
        }

        let severity = Severity::parse_with_default(rule.severity.as_deref(), default_severity);
        rules.push(CompiledRule {
            name,
            from,
            forbid,
            require,
            reason,
            severity,
        });
    }

    Ok(CompiledForbiddenDepsConfig {
        rules,
        default_severity,
        #[cfg(test)]
        bazel_override: None,
    })
}

fn validate_exact_label(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("{CONFIG_CONTEXT} `{field}` must not be empty");
    }
    if !trimmed.starts_with("//") && !trimmed.starts_with('@') {
        bail!("{CONFIG_CONTEXT} `{field}` label `{trimmed}` must start with `//` or `@`");
    }
    if trimmed.contains('\'') || trimmed.chars().any(char::is_whitespace) || trimmed.chars().any(char::is_control) {
        bail!("{CONFIG_CONTEXT} `{field}` label `{trimmed}` contains invalid characters");
    }
    if trimmed.ends_with(":*") || trimmed.ends_with("/...") || trimmed == "//..." {
        bail!("{CONFIG_CONTEXT} `{field}` expects an exact target label, not wildcard `{trimmed}`");
    }
    Ok(canonical_label(trimmed).to_owned())
}

fn compile_matcher(spec: TargetSpecConfig, field: &str, allow_unmatched_option: bool) -> Result<TargetMatcher> {
    match spec {
        TargetSpecConfig::LabelOrPackage(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                bail!("{CONFIG_CONTEXT} `{field}` must not be empty");
            }
            if !trimmed.starts_with("//") && !trimmed.starts_with('@') {
                bail!("{CONFIG_CONTEXT} `{field}` target `{trimmed}` must start with `//` or `@`");
            }
            if trimmed.contains('\'')
                || trimmed.chars().any(char::is_whitespace)
                || trimmed.chars().any(char::is_control)
            {
                bail!("{CONFIG_CONTEXT} `{field}` target `{trimmed}` contains invalid characters");
            }
            if let Some(pkg) = trimmed.strip_suffix(":*") {
                let package = canonical_label(pkg);
                if package.is_empty() || package == "@" || package == "@@" {
                    bail!("{CONFIG_CONTEXT} `{field}` package pattern `{trimmed}` is missing a package path");
                }
                return Ok(TargetMatcher::Package {
                    package: package.to_owned(),
                    raw: trimmed.to_owned(),
                });
            }
            if trimmed.ends_with("/...") || trimmed == "//..." {
                bail!(
                    "{CONFIG_CONTEXT} `{field}` recursive wildcard `{trimmed}` is not supported; \
                     use an exact label or single-package `//pkg:*`"
                );
            }
            Ok(TargetMatcher::ExactLabel(canonical_label(trimmed).to_owned()))
        }
        TargetSpecConfig::ExternalPattern(cfg) => {
            let pattern = cfg.external_pattern.trim();
            if pattern.is_empty() {
                bail!("{CONFIG_CONTEXT} `{field}.external_pattern` must not be empty");
            }
            if !allow_unmatched_option && cfg.allow_unmatched {
                bail!("{CONFIG_CONTEXT} `{field}.allow_unmatched` is only valid on `forbid` entries, not `require`");
            }
            Ok(TargetMatcher::ExternalPattern {
                pattern: pattern.to_owned(),
                allow_unmatched: cfg.allow_unmatched,
            })
        }
    }
}

fn quote_query_label(label: &str) -> String {
    format!("'{label}'")
}

/// Build the initial query validating all configured roots and matchers.
///
/// The query collects:
/// - every root target, without traversing runfiles or implicit dependencies,
/// - every exact `forbid` / `require` target (so Bazel fails loudly on a mistyped
///   or renamed target, and source/generated files appear in the universe), and
/// - every `//pkg:*` package selector referenced in `forbid` / `require` (so Bazel
///   fails loudly if the package no longer exists and emits its targets).
fn build_query_expression(rules: &[CompiledRule]) -> String {
    let mut roots = BTreeSet::new();
    let mut exact_checks = BTreeSet::new();
    let mut packages = BTreeSet::new();

    for rule in rules {
        for root in &rule.from {
            roots.insert(root.clone());
        }
        for matcher in rule.forbid.iter().chain(rule.require.iter()) {
            match matcher {
                TargetMatcher::ExactLabel(label) => {
                    exact_checks.insert(label.clone());
                }
                TargetMatcher::Package { raw, .. } => {
                    packages.insert(raw.clone());
                }
                TargetMatcher::ExternalPattern { .. } => {}
            }
        }
    }

    let roots_expr = roots
        .iter()
        .map(|label| quote_query_label(label))
        .collect::<Vec<_>>()
        .join(" ");
    let mut parts = vec![format!("set({roots_expr})")];

    if !exact_checks.is_empty() {
        let checks_expr = exact_checks
            .iter()
            .map(|label| quote_query_label(label))
            .collect::<Vec<_>>()
            .join(" ");
        parts.push(format!("set({checks_expr})"));
    }
    for pkg in packages {
        // Quote target patterns too: external repository and package names
        // can contain query operators such as `+`.
        parts.push(quote_query_label(&pkg));
    }

    parts.join(" + ")
}

/// Validate the queried graph and evaluate every configured rule.
///
/// Missing roots, empty graphs, unmatched forbidden labels/packages, and
/// unmatched external patterns (unless `allow_unmatched: true`) all produce
/// error-severity findings so the check never passes by accident.
fn evaluate_rules(rules: &[CompiledRule], graph: &CompileGraph, default_severity: Severity) -> Result<Vec<Finding>> {
    if graph.is_empty() {
        return Ok(vec![Finding {
            fixable: false,
            severity: default_severity,
            message: format!("{CHECK_ID}: `bazel query` returned an empty graph; refusing to pass vacuously"),
            location: None,
            surface: None,
            remediations: vec![
                "Check the configured `from` targets and verify `bazel query` returns rule nodes.".to_owned(),
            ],
            suggested_fix: None,
        }]);
    }

    let mut findings = Vec::new();
    let universe = graph.universe();

    for rule in rules {
        // Validate every forbid/require matcher against the queried universe.
        for matcher in &rule.forbid {
            if let Some(message) = unmatched_matcher_message(rule, matcher, graph, universe, "forbid") {
                findings.push(Finding {
                    fixable: false,
                    severity: rule.severity,
                    message,
                    location: None,
                    surface: None,
                    remediations: vec![
                        "Update the target in CHECKS.yaml if it was renamed or removed, or set `allow_unmatched: true` for an optional external crate pattern."
                            .to_owned(),
                    ],
                    suggested_fix: None,
                });
            }
        }
        for matcher in &rule.require {
            if let Some(message) = unmatched_matcher_message(rule, matcher, graph, universe, "require") {
                findings.push(Finding {
                    fixable: false,
                    severity: rule.severity,
                    message,
                    location: None,
                    surface: None,
                    remediations: vec![
                        "Update the required target in CHECKS.yaml if it was renamed or removed.".to_owned(),
                    ],
                    suggested_fix: None,
                });
            }
        }

        for root in &rule.from {
            if !graph.has_rule(root) {
                findings.push(Finding {
                    fixable: false,
                    severity: rule.severity,
                    message: format!(
                        "rule `{}`: root target `{root}` was not found in the queried Bazel graph (reason: {})",
                        rule.name, rule.reason
                    ),
                    location: None,
                    surface: None,
                    remediations: vec!["Update `from` in CHECKS.yaml if the target was renamed or removed.".to_owned()],
                    suggested_fix: None,
                });
                continue;
            }

            let closure = graph.compile_bfs(root)?;

            for matcher in &rule.forbid {
                let first_hit = closure.reachable().iter().find(|label| matcher.matches(label));
                if let Some(hit) = first_hit {
                    let path = closure
                        .shortest_path_to(hit)
                        .map(|steps| steps.join(" -> "))
                        .unwrap_or_else(|| format!("{root} -> {hit}"));
                    findings.push(Finding {
                        fixable: false,
                        severity: rule.severity,
                        message: format!(
                            "rule `{}`: `{root}` reaches forbidden dependency `{hit}` (matched `{}`). Reason: {} Shortest path: {path}",
                            rule.name,
                            matcher.display(),
                            punctuated_reason(&rule.reason)
                        ),
                        location: None,
                        surface: None,
                        remediations: vec![format!(
                            "Break the compile-input path `{path}`, or update rule `{}` in CHECKS.yaml if this boundary is intentionally being removed.",
                            rule.name
                        )],
                        suggested_fix: None,
                    });
                }
            }

            for matcher in &rule.require {
                if !closure.reachable().iter().any(|label| matcher.matches(label)) {
                    findings.push(Finding {
                        fixable: false,
                        severity: rule.severity,
                        message: format!(
                            "rule `{}`: `{root}` is missing required compile dependency `{}`. Reason: {}",
                            rule.name,
                            matcher.display(),
                            punctuated_reason(&rule.reason)
                        ),
                        location: None,
                        surface: None,
                        remediations: vec![format!(
                            "Restore the compile dependency on `{}` or update rule `{}` in CHECKS.yaml.",
                            matcher.display(),
                            rule.name
                        )],
                        suggested_fix: None,
                    });
                }
            }
        }
    }

    Ok(findings)
}

fn punctuated_reason(reason: &str) -> String {
    format!("{}.", reason.trim().trim_end_matches('.'))
}

fn unmatched_matcher_message(
    rule: &CompiledRule,
    matcher: &TargetMatcher,
    graph: &CompileGraph,
    universe: &BTreeSet<String>,
    kind: &str,
) -> Option<String> {
    match matcher {
        TargetMatcher::ExactLabel(label) => {
            if graph.has_target(label) {
                None
            } else {
                Some(format!(
                    "rule `{}`: {kind} target `{label}` did not match any target in the queried Bazel graph (reason: {})",
                    rule.name, rule.reason
                ))
            }
        }
        TargetMatcher::Package { raw, .. } => {
            if universe.iter().any(|label| matcher.matches(label)) {
                None
            } else {
                Some(format!(
                    "rule `{}`: {kind} package `{raw}` did not match any target in the queried Bazel graph (reason: {})",
                    rule.name, rule.reason
                ))
            }
        }
        TargetMatcher::ExternalPattern {
            pattern,
            allow_unmatched,
        } => {
            if *allow_unmatched || universe.iter().any(|label| matcher.matches(label)) {
                None
            } else {
                Some(format!(
                    "rule `{}`: {kind} external pattern `{pattern}` matched no external targets in the queried Bazel graph (reason: {})",
                    rule.name, rule.reason
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rule_record(name: &str, deps: &[&str], data: &[&str]) -> String {
        let mut attrs = Vec::new();
        if !deps.is_empty() {
            attrs.push(json!({"name": "deps", "stringListValue": deps}));
        }
        if !data.is_empty() {
            attrs.push(json!({"name": "data", "stringListValue": data}));
        }
        json!({"type": "RULE", "rule": {"name": name, "attribute": attrs}}).to_string()
    }

    fn source_record(name: &str) -> String {
        json!({"type": "SOURCE_FILE", "sourceFile": {"name": name}}).to_string()
    }

    #[test]
    fn parses_yaml_and_toml_config_shapes() {
        let yaml = r#"
rules:
  - name: boundary
    reason: "Keep layering clean."
    from:
      - "//a:lib"
    forbid:
      - "//b:secret"
      - "//c:*"
      - external_pattern: "keyring"
        allow_unmatched: true
    require:
      - "//a:src/lib.rs"
"#;
        let toml_val: toml::Value = serde_yaml::from_str(yaml).expect("yaml -> toml::Value");
        let parsed = parse_config(&toml_val).expect("parse config");
        assert_eq!(parsed.rules.len(), 1);
        assert_eq!(parsed.rules[0].forbid.len(), 3);
        assert_eq!(parsed.rules[0].require.len(), 1);
        let expr = build_query_expression(&parsed.rules);
        assert!(expr.contains("set('//a:lib')"), "{expr}");
        assert!(expr.contains("set('//a:src/lib.rs' '//b:secret')"), "{expr}");
        assert!(expr.contains("//c:*"), "{expr}");
        assert!(expr.contains("'//c:*'"), "{expr}");
    }

    #[test]
    fn rejects_invalid_configs() {
        for bad in [
            "rules: []\n",
            r#"rules: [{ name: "", reason: "r", from: ["//a:b"], forbid: ["//c:d"] }]"#,
            r#"rules: [{ name: "x", reason: " ", from: ["//a:b"], forbid: ["//c:d"] }]"#,
            r#"rules: [{ name: "x", reason: "r", from: [], forbid: ["//c:d"] }]"#,
            r#"rules: [{ name: "x", reason: "r", from: ["//a:b"] }]"#,
            r#"rules: [{ name: "x", reason: "r", from: ["//a:*"], forbid: ["//c:d"] }]"#,
            r#"rules: [{ name: "x", reason: "r", from: ["//a:b"], require: [{ external_pattern: "foo", allow_unmatched: true }] }]"#,
            r#"rules: [{ name: "x", reason: "r", from: ["//a:b"], forbid: ["//c/..."] }]"#,
            r#"
rules:
  - { name: "dup", reason: "r", from: ["//a:b"], forbid: ["//c:d"] }
  - { name: "dup", reason: "r", from: ["//a:b"], forbid: ["//c:d"] }
"#,
        ] {
            let val: toml::Value = serde_yaml::from_str(bad).expect("valid yaml");
            assert!(parse_config(&val).is_err(), "expected error for config: {bad}");
        }
    }

    #[test]
    fn reports_shortest_path_rule_name_and_reason() {
        let cfg: toml::Value = serde_yaml::from_str(
            r#"
rules:
  - name: cli-no-engine
    reason: "CLI speaks over RPC."
    from: ["//cli:bin"]
    forbid: ["//engine:*"]
"#,
        )
        .unwrap();
        let parsed = parse_config(&cfg).unwrap();
        let graph_text = [
            rule_record("//cli:bin", &["//cli:mid", "//engine:zzz"], &[]),
            rule_record("//cli:mid", &["//engine:aaa"], &[]),
            rule_record("//engine:aaa", &[], &[]),
            rule_record("//engine:zzz", &[], &[]),
        ]
        .join("\n");
        let graph = CompileGraph::parse_streamed_jsonproto(&graph_text).unwrap();
        let findings = evaluate_rules(&parsed.rules, &graph, parsed.default_severity).unwrap();
        assert_eq!(findings.len(), 1);
        let msg = &findings[0].message;
        assert!(msg.contains("cli-no-engine"), "{msg}");
        assert!(msg.contains("CLI speaks over RPC."), "{msg}");
        // Even though `//engine:aaa` sorts before `//engine:zzz`, `//engine:zzz` is closer.
        assert!(msg.contains("//cli:bin -> //engine:zzz"), "{msg}");
    }

    #[test]
    fn batched_queries_find_direct_and_indirect_forbidden_dependencies() {
        for indirect in [false, true] {
            let config: toml::Value = serde_yaml::from_str(
                r#"rules: [{name: boundary, reason: Keep layering clean., from: ["//cli:bin"], forbid: ["//engine:core"]}]"#,
            ).unwrap();
            let parsed = parse_config(&config).unwrap();
            let initial = build_query_expression(&parsed.rules);
            let mut calls = 0;
            let graph = collect_compile_graph(&["//cli:bin".to_owned()], &initial, 10_000, |expression, _| {
                calls += 1;
                if calls == 1 {
                    assert!(!expression.contains("deps("));
                    let dependency = if indirect { "//helper:lib" } else { "//engine:core" };
                    Ok([
                        rule_record("//cli:bin", &[dependency], &["//runfiles:expensive"]),
                        rule_record("//engine:core", &[], &[]),
                    ]
                    .join("\n"))
                } else {
                    assert!(indirect);
                    assert!(expression.contains("'//helper:lib'"));
                    assert!(!expression.contains("//runfiles"));
                    Ok([
                        rule_record("//helper:lib", &["//engine:core"], &[]),
                        // Unrelated rules in the result must not become roots.
                        rule_record("//helper:unrelated", &["//runfiles:expensive"], &[]),
                    ]
                    .join("\n"))
                }
            })
            .unwrap();
            let findings = evaluate_rules(&parsed.rules, &graph, parsed.default_severity).unwrap();
            assert_eq!(findings.len(), 1, "{findings:?}");
            let expected = if indirect {
                "//cli:bin -> //helper:lib -> //engine:core"
            } else {
                "//cli:bin -> //engine:core"
            };
            assert!(findings[0].message.contains(expected), "{findings:?}");
        }
    }

    #[test]
    fn ignores_data_deps_and_allows_unlisted_test_targets() {
        let cfg: toml::Value = serde_yaml::from_str(
            r#"
rules:
  - name: cli-no-engine
    reason: "CLI speaks over RPC."
    from: ["//cli:bin"]
    forbid: ["//engine:core"]
"#,
        )
        .unwrap();
        let parsed = parse_config(&cfg).unwrap();
        let graph_text = [
            rule_record("//cli:bin", &[], &["//engine:core"]),
            rule_record("//cli:bin_test", &["//engine:core"], &[]),
            rule_record("//engine:core", &[], &[]),
        ]
        .join("\n");
        let graph = CompileGraph::parse_streamed_jsonproto(&graph_text).unwrap();
        let findings = evaluate_rules(&parsed.rules, &graph, parsed.default_severity).unwrap();
        assert!(findings.is_empty(), "unexpected findings: {findings:?}");
    }

    #[test]
    fn fails_on_empty_graph_missing_root_and_unmatched_forbidden_targets() {
        let cfg: toml::Value = serde_yaml::from_str(
            r#"
rules:
  - name: strict
    reason: "Must never pass vacuously."
    from: ["//missing:root"]
    forbid:
      - "//missing:forbidden"
      - "//missing_pkg:*"
      - external_pattern: "nope"
"#,
        )
        .unwrap();
        let parsed = parse_config(&cfg).unwrap();

        let empty = CompileGraph::parse_streamed_jsonproto("").unwrap();
        let findings = evaluate_rules(&parsed.rules, &empty, parsed.default_severity).unwrap();
        assert_eq!(findings.len(), 1);
        assert!(findings[0].message.contains("empty graph"));

        let unrelated = CompileGraph::parse_streamed_jsonproto(&rule_record("//other:lib", &[], &[])).unwrap();
        let findings = evaluate_rules(&parsed.rules, &unrelated, parsed.default_severity).unwrap();
        assert_eq!(findings.len(), 4, "{findings:?}");
    }

    #[test]
    fn matches_package_source_file_and_optional_external_pattern() {
        let cfg: toml::Value = serde_yaml::from_str(
            r#"
rules:
  - name: cred-boundary
    reason: "Only facade may touch native credentials."
    from: ["//app:app"]
    forbid:
      - "//keychain:*"
      - "//core:bootstrap.rs"
      - external_pattern: "keyring"
        allow_unmatched: true
    require:
      - "//contract:contract"
"#,
        )
        .unwrap();
        let parsed = parse_config(&cfg).unwrap();

        // Clean graph: keyring matches nothing (allowed), subpackage //keychain/sub is distinct.
        let clean = [
            rule_record("//app:app", &["//contract:contract", "//keychain/sub:helper"], &[]),
            rule_record("//contract:contract", &[], &[]),
            rule_record("//keychain/sub:helper", &[], &[]),
            rule_record("//keychain:keychain", &[], &[]),
            source_record("//core:bootstrap.rs"),
        ]
        .join("\n");
        let graph = CompileGraph::parse_streamed_jsonproto(&clean).unwrap();
        assert!(
            evaluate_rules(&parsed.rules, &graph, parsed.default_severity)
                .unwrap()
                .is_empty()
        );

        // Violation: registry crate matching `keyring` + missing required dep.
        let bad = [
            rule_record(
                "//app:app",
                &["@@rules_rs++crate+mono_crates_rs__keyring-3.6.3//:keyring"],
                &[],
            ),
            rule_record("//contract:contract", &[], &[]),
            rule_record("//keychain:keychain", &[], &[]),
            source_record("//core:bootstrap.rs"),
        ]
        .join("\n");
        let graph = CompileGraph::parse_streamed_jsonproto(&bad).unwrap();
        let findings = evaluate_rules(&parsed.rules, &graph, parsed.default_severity).unwrap();
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings.iter().any(|f| f.message.contains("keyring")));
        assert!(
            findings
                .iter()
                .any(|f| f.message.contains("missing required compile dependency"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn failing_bazel_query_returns_error() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_bazel = dir.path().join("fake-bazel");
        std::fs::write(&fake_bazel, "#!/bin/sh\necho 'no such target' >&2\nexit 7\n").unwrap();
        let mut perms = std::fs::metadata(&fake_bazel).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_bazel, perms).unwrap();

        let err = run_bazel_query(dir.path(), &fake_bazel, "//missing:target", 10_000).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("exit 7"), "{msg}");
        assert!(msg.contains("no such target"), "{msg}");
    }

    #[test]
    fn unavailable_bazel_binary_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let err = run_bazel_query(dir.path(), Path::new("/nonexistent/bazel"), "//a:b", 10_000).unwrap_err();
        assert!(format!("{err:#}").contains("bazel query"));
    }
}
