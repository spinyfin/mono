//! Parser and compile-input graph walker for Bazel `streamed_jsonproto` query output.
//!
//! Follows the attributes that feed a compile action (`deps`, `proc_macro_deps`,
//! `srcs`, `compile_data`, `crate`, `crate_root`, and alias `actual`), through
//! every `select()` branch and through external aliases. `data` is ignored so
//! runfiles-only edges never count as compile dependencies.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use anyhow::{Context, Result};
use serde_json::Value;

pub(crate) const COMPILE_ATTRS: &[&str] = &[
    "deps",
    "proc_macro_deps",
    "srcs",
    "compile_data",
    "crate",
    "crate_root",
    "actual",
];

/// Drop the main-repo bzlmod prefix so comparisons use the `//pkg:name` form.
///
/// External repository labels (such as `@@rules_rs++crate+...//:foo` or
/// `@repo//:foo`) keep their repository prefix; only `@@//pkg:name` and
/// `@//pkg:name` (the main workspace) are folded.
pub(crate) fn canonical_label(label: &str) -> &str {
    if let Some(rest) = label.strip_prefix("@@//") {
        // Slice back to keep the leading `//`.
        &label[label.len() - rest.len() - 2..]
    } else if let Some(rest) = label.strip_prefix("@//") {
        &label[label.len() - rest.len() - 2..]
    } else {
        label
    }
}

/// Return both `//pkg:name` and the abbreviated `//pkg` form Bazel emits when
/// a target name matches the last segment of its package path.
pub(crate) fn label_forms(label: &str) -> Vec<String> {
    let label = canonical_label(label);
    let mut forms = vec![label.to_owned()];
    if let Some((pkg, name)) = label.rsplit_once(':') {
        let last_segment = pkg.rsplit('/').next().unwrap_or(pkg);
        if last_segment == name && pkg != "//" && !pkg.is_empty() && pkg != label {
            forms.push(pkg.to_owned());
        }
    } else if label.starts_with("//") && label != "//" {
        let last_segment = label.rsplit('/').next().unwrap_or("");
        if !last_segment.is_empty() {
            forms.push(format!("{label}:{last_segment}"));
        }
    }
    forms
}

/// True for labels from external repositories (apparent `@repo//...` or
/// canonical bzlmod `@@...` / `++crate+` forms).
pub(crate) fn is_external_label(label: &str) -> bool {
    let label = canonical_label(label);
    label.starts_with('@') || label.contains("++crate+")
}

/// A parsed Bazel dependency graph containing rule compile edges and the full
/// universe of targets emitted by the query (rules, source files, generated
/// files, and package groups).
#[derive(Debug, Default)]
pub(crate) struct CompileGraph {
    /// Canonical rule label -> deduplicated compile-input target labels.
    rules: HashMap<String, Vec<String>>,
    /// Alias forms (`//pkg` <-> `//pkg:pkg`) pointing to the canonical key in `rules`.
    rule_aliases: HashMap<String, String>,
    /// Every target name observed in the query output (canonical form), used to
    /// verify that forbidden/required labels and packages actually exist.
    universe: BTreeSet<String>,
}

impl CompileGraph {
    /// Parse one `streamed_jsonproto` Bazel query output (one JSON object per line).
    pub(crate) fn parse_streamed_jsonproto(text: &str) -> Result<Self> {
        let mut graph = Self::default();
        graph.merge_streamed_jsonproto(text)?;
        Ok(graph)
    }

    /// Parse and merge an additional `streamed_jsonproto` stream into this graph.
    pub(crate) fn merge_streamed_jsonproto(&mut self, text: &str) -> Result<()> {
        for (line_idx, raw_line) in text.lines().enumerate() {
            let line = raw_line.trim();
            if line.is_empty() {
                continue;
            }
            let record: Value = serde_json::from_str(line)
                .with_context(|| format!("bazel query jsonproto line {} is not valid JSON", line_idx + 1))?;
            let Some(record_type) = record.get("type").and_then(Value::as_str) else {
                continue;
            };
            match record_type {
                "RULE" => {
                    let Some(rule) = record.get("rule").and_then(Value::as_object) else {
                        continue;
                    };
                    let Some(raw_name) = rule.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let name = canonical_label(raw_name);
                    let mut compile_labels = Vec::new();
                    if let Some(attrs) = rule.get("attribute").and_then(Value::as_array) {
                        for attr in attrs {
                            let Some(attr_obj) = attr.as_object() else {
                                continue;
                            };
                            let Some(attr_name) = attr_obj.get("name").and_then(Value::as_str) else {
                                continue;
                            };
                            if COMPILE_ATTRS.contains(&attr_name) {
                                extract_attr_labels(attr_obj, &mut compile_labels);
                            }
                        }
                    }
                    self.insert_rule(name, compile_labels);
                }
                "SOURCE_FILE" => {
                    if let Some(name) = record
                        .pointer("/sourceFile/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.record_universe(name);
                    }
                }
                "GENERATED_FILE" => {
                    if let Some(name) = record
                        .pointer("/generatedFile/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        self.record_universe(name);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Fail loudly if the query produced no rule nodes at all.
    pub(crate) fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// True if `label` (or its abbreviated/expanded alias form) is a rule node in the graph.
    pub(crate) fn has_rule(&self, label: &str) -> bool {
        self.resolve_rule_key(label).is_some()
    }

    /// True if `label` (or its abbreviated/expanded alias form) appeared in the
    /// query output as a rule, source file, or generated file.
    pub(crate) fn has_target(&self, label: &str) -> bool {
        label_forms(label).iter().any(|form| self.universe.contains(form))
    }

    /// All canonical target labels observed in the query output.
    pub(crate) fn universe(&self) -> &BTreeSet<String> {
        &self.universe
    }

    /// Compute the shortest compile-input path from `root` to every reachable
    /// target. Returns a map of canonical label -> parent canonical label for
    /// reconstructing shortest paths via BFS.
    pub(crate) fn compile_bfs(&self, root: &str) -> Result<CompileClosure> {
        let start = self
            .resolve_rule_key(root)
            .map(str::to_owned)
            .with_context(|| format!("root target `{root}` is missing from the queried graph"))?;

        let mut parents: HashMap<String, Option<String>> = HashMap::new();
        let mut queue = VecDeque::new();
        parents.insert(start.clone(), None);
        queue.push_back(start);

        while let Some(current) = queue.pop_front() {
            let Some(edges) = self.rules.get(&current) else {
                continue;
            };
            for next in edges {
                if !next.starts_with("//") && !next.starts_with('@') {
                    continue;
                }
                // Normalize to the canonical rule key when a rule exists so
                // `//pkg` and `//pkg:pkg` share one visited entry and BFS keeps
                // shortest-path distances exact.
                let canonical_next = self
                    .resolve_rule_key(next)
                    .map(str::to_owned)
                    .unwrap_or_else(|| next.clone());
                if parents.contains_key(&canonical_next) {
                    continue;
                }
                parents.insert(canonical_next.clone(), Some(current.clone()));
                queue.push_back(canonical_next);
            }
        }

        // Preserve BFS distance order, breaking ties alphabetically, so callers
        // picking the first matching forbidden target always report a shortest path.
        let mut distances: Vec<(usize, String)> = parents
            .keys()
            .map(|label| {
                let mut dist = 0usize;
                let mut cursor = label.as_str();
                while let Some(Some(parent)) = parents.get(cursor) {
                    dist += 1;
                    cursor = parent.as_str();
                }
                (dist, label.clone())
            })
            .collect();
        distances.sort();
        let visited: Vec<String> = distances.into_iter().map(|(_, label)| label).collect();

        Ok(CompileClosure { parents, visited })
    }

    /// Inputs whose packages must be loaded to finish the roots compile graph.
    /// Unrelated rules returned alongside a root in a package are not roots.
    pub(crate) fn missing_compile_inputs(&self, roots: &[String]) -> BTreeSet<String> {
        let mut missing = BTreeSet::new();
        let mut visited = HashSet::new();
        let mut queue: VecDeque<_> = roots.iter().map(String::as_str).collect();
        while let Some(label) = queue.pop_front() {
            let Some(key) = self.resolve_rule_key(label) else {
                continue;
            };
            if !visited.insert(key) {
                continue;
            }
            for edge in &self.rules[key] {
                if !edge.starts_with("//") && !edge.starts_with('@') {
                    continue;
                }
                if self.has_target(edge) {
                    queue.push_back(edge);
                } else {
                    missing.insert(edge.clone());
                }
            }
        }
        missing
    }

    fn resolve_rule_key(&self, label: &str) -> Option<&str> {
        for form in label_forms(label) {
            if let Some(key) = self.rule_aliases.get(&form) {
                return Some(key.as_str());
            }
        }
        None
    }

    fn record_universe(&mut self, raw_label: &str) {
        for form in label_forms(raw_label) {
            self.universe.insert(form);
        }
    }

    fn insert_rule(&mut self, raw_name: &str, raw_edges: Vec<String>) {
        let forms = label_forms(raw_name);
        let key = forms
            .iter()
            .find_map(|form| self.rule_aliases.get(form).cloned())
            .unwrap_or_else(|| forms[0].clone());

        for form in &forms {
            self.rule_aliases.insert(form.clone(), key.clone());
            self.universe.insert(form.clone());
        }

        let entry = self.rules.entry(key).or_default();
        let mut seen: HashSet<String> = entry.iter().cloned().collect();
        for raw_edge in raw_edges {
            let edge = canonical_label(&raw_edge).to_owned();
            if seen.insert(edge.clone()) {
                entry.push(edge);
            }
        }
    }
}

/// Shortest-path BFS result rooted at a single target.
#[derive(Debug)]
pub(crate) struct CompileClosure {
    parents: HashMap<String, Option<String>>,
    visited: Vec<String>,
}

impl CompileClosure {
    /// Every reachable canonical target label, ordered by shortest path length
    /// then lexicographically.
    pub(crate) fn reachable(&self) -> &[String] {
        &self.visited
    }

    /// True if `label` (or its abbreviated/expanded alias form) was reached.
    #[cfg(test)]
    pub(crate) fn contains(&self, label: &str) -> bool {
        label_forms(label).iter().any(|form| self.parents.contains_key(form))
    }

    /// Reconstruct one shortest path from the BFS root to `target` (inclusive).
    pub(crate) fn shortest_path_to(&self, target: &str) -> Option<Vec<String>> {
        let start = label_forms(target)
            .into_iter()
            .find(|form| self.parents.contains_key(form))?;
        let mut path = vec![start.clone()];
        let mut cursor = start;
        while let Some(Some(parent)) = self.parents.get(&cursor) {
            path.push(parent.clone());
            cursor = parent.clone();
        }
        path.reverse();
        Some(path)
    }
}

fn extract_attr_labels(attr: &serde_json::Map<String, Value>, out: &mut Vec<String>) {
    if let Some(single) = attr
        .get("stringValue")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.push(single.to_owned());
    }
    if let Some(list) = attr.get("stringListValue").and_then(Value::as_array) {
        for item in list {
            if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                out.push(s.to_owned());
            }
        }
    }
    if let Some(elements) = attr
        .get("selectorList")
        .and_then(Value::as_object)
        .and_then(|list| list.get("elements"))
        .and_then(Value::as_array)
    {
        for element in elements {
            let Some(entries) = element.get("entries").and_then(Value::as_array) else {
                continue;
            };
            for entry in entries {
                if let Some(single) = entry
                    .get("stringValue")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    out.push(single.to_owned());
                }
                if let Some(list) = entry.get("stringListValue").and_then(Value::as_array) {
                    for item in list {
                        if let Some(s) = item.as_str().filter(|s| !s.is_empty()) {
                            out.push(s.to_owned());
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const LIST_ATTRS: &[&str] = &["deps", "proc_macro_deps", "srcs", "compile_data"];
    const LABEL_ATTRS: &[&str] = &["crate", "crate_root", "actual"];

    #[test]
    fn canonical_label_folds_main_repo_only() {
        assert_eq!(canonical_label("@@//pkg:target"), "//pkg:target");
        assert_eq!(canonical_label("@//pkg:target"), "//pkg:target");
        assert_eq!(canonical_label("//pkg:target"), "//pkg:target");
        assert_eq!(
            canonical_label("@@rules_rs++crate+mono_crates_rs__keyring-3.6.3//:keyring"),
            "@@rules_rs++crate+mono_crates_rs__keyring-3.6.3//:keyring"
        );
        assert_eq!(canonical_label("@hub//:credentials"), "@hub//:credentials");
    }

    #[test]
    fn label_forms_match_abbreviated_and_explicit_names() {
        assert_eq!(label_forms("//a/foo:foo"), vec!["//a/foo:foo", "//a/foo"]);
        assert_eq!(label_forms("//a/foo"), vec!["//a/foo", "//a/foo:foo"]);
        assert_eq!(label_forms("//a/foo:bar"), vec!["//a/foo:bar"]);
        assert_eq!(label_forms("@@//a/foo:foo"), vec!["//a/foo:foo", "//a/foo"]);
    }

    #[test]
    fn walker_follows_all_compile_attrs_and_selects_and_ignores_data() {
        let root = "//fixture:root";
        let alias = "//fixture:alias";
        let ext_alias = "@hub//:credentials";
        let hidden = "//fixture:hidden";

        for attr in LIST_ATTRS.iter().chain(LABEL_ATTRS).chain(&["data"]) {
            let is_label = LABEL_ATTRS.contains(attr);
            for use_select in [false, true] {
                let attr_obj = if use_select {
                    let entry = if is_label {
                        json!({"label": "//conditions:default", "stringValue": alias})
                    } else {
                        json!({"label": "//conditions:default", "stringListValue": [alias]})
                    };
                    json!({
                        "name": attr,
                        "type": "SELECTOR_LIST",
                        "selectorList": {
                            "type": if is_label { "LABEL" } else { "LABEL_LIST" },
                            "elements": [{"entries": [entry]}]
                        }
                    })
                } else if is_label {
                    json!({"name": attr, "type": "LABEL", "stringValue": alias})
                } else {
                    json!({"name": attr, "type": "LABEL_LIST", "stringListValue": [alias]})
                };

                let lines = [
                    json!({"type": "RULE", "rule": {"name": root, "attribute": [attr_obj]}}),
                    json!({
                        "type": "RULE",
                        "rule": {
                            "name": alias,
                            "ruleClass": "alias",
                            "attribute": [{"name": "actual", "type": "LABEL", "stringValue": ext_alias}]
                        }
                    }),
                    json!({
                        "type": "RULE",
                        "rule": {
                            "name": ext_alias,
                            "ruleClass": "alias",
                            "attribute": [{"name": "actual", "type": "LABEL", "stringValue": "@@//fixture:hidden"}]
                        }
                    }),
                    json!({"type": "SOURCE_FILE", "sourceFile": {"name": hidden}}),
                ];
                let text = lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n");
                let graph = CompileGraph::parse_streamed_jsonproto(&text).expect("parse graph");
                let closure = graph.compile_bfs(root).expect("bfs");

                if *attr == "data" {
                    assert!(
                        !closure.contains(alias) && !closure.contains(hidden),
                        "followed data edge for attr={attr} select={use_select}"
                    );
                } else {
                    assert!(
                        closure.contains(hidden),
                        "missed compile edge for attr={attr} select={use_select}"
                    );
                    assert_eq!(
                        closure.shortest_path_to(hidden).unwrap(),
                        vec![root, alias, ext_alias, hidden]
                    );
                }
            }
        }
    }

    #[test]
    fn bfs_reports_shortest_path() {
        let lines = [
            json!({
                "type": "RULE",
                "rule": {
                    "name": "//a:root",
                    "attribute": [{"name": "deps", "stringListValue": ["//a:long1", "//a:short"]}]
                }
            }),
            json!({
                "type": "RULE",
                "rule": {
                    "name": "//a:long1",
                    "attribute": [{"name": "deps", "stringListValue": ["//a:long2"]}]
                }
            }),
            json!({
                "type": "RULE",
                "rule": {
                    "name": "//a:long2",
                    "attribute": [{"name": "deps", "stringListValue": ["//a:target"]}]
                }
            }),
            json!({
                "type": "RULE",
                "rule": {
                    "name": "//a:short",
                    "attribute": [{"name": "deps", "stringListValue": ["//a:target"]}]
                }
            }),
            json!({
                "type": "RULE",
                "rule": {"name": "//a:target", "attribute": []}
            }),
        ];
        let text = lines.iter().map(|v| v.to_string()).collect::<Vec<_>>().join("\n");
        let graph = CompileGraph::parse_streamed_jsonproto(&text).expect("parse");
        let closure = graph.compile_bfs("//a:root").expect("bfs");
        assert_eq!(
            closure.shortest_path_to("//a:target").unwrap(),
            vec!["//a:root", "//a:short", "//a:target"]
        );
    }

    #[test]
    fn merges_duplicate_rule_records_without_dropping_edges() {
        let text = [
            json!({
                "type": "RULE",
                "rule": {
                    "name": "//a:root",
                    "attribute": [{"name": "deps", "stringListValue": ["//a:dep"]}]
                }
            }),
            json!({
                "type": "RULE",
                "rule": {
                    "name": "@@//a:root",
                    "attribute": [{"name": "srcs", "stringListValue": ["//a:src.rs"]}]
                }
            }),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n");
        let graph = CompileGraph::parse_streamed_jsonproto(&text).expect("parse");
        let closure = graph.compile_bfs("//a:root").expect("bfs");
        assert!(closure.contains("//a:dep"));
        assert!(closure.contains("//a:src.rs"));
    }
}
