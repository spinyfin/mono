//! Non-clobbering merge of `.claude/settings.local.json`.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Map, Value};

const PERMISSIONS_JSON: &str = include_str!(env!("COORDINATOR_PERMISSIONS_JSON"));

#[derive(Debug, Deserialize)]
struct CoordinatorPermissionsPolicy {
    shell_allow: Vec<ShellAllowRule>,
    claude_tools_allow: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ShellAllowRule {
    claude_rule: String,
}

/// Extra `autoMode.allow` rules, layered on top of `$defaults`. The
/// coordinator launches with `--permission-mode auto`, so `permissions.allow`
/// only clears the ordinary tool-permission gate — the harness's auto-mode
/// classifier still judges each Bash command. These verbs are reversible
/// taxonomy CRUD and handoff writes the coordinator uses constantly.
const AUTO_MODE_ALLOW: &[&str] = &[
    "Bash(boss task delete *)",
    "Bash(boss task restore *)",
    "Bash(boss task update *)",
    "Bash(boss chore update *)",
    "Bash(boss handoff write *)",
    "Bash(boss handoff show)",
    "Bash(boss handoff show *)",
    "Bash(boss handoff verify *)",
    "Bash(gh pr close *)",
    "Bash(gh pr comment *)",
    "Bash(gh pr ready *)",
    "Bash(gh pr edit *)",
];

fn policy() -> CoordinatorPermissionsPolicy {
    serde_json::from_str(PERMISSIONS_JSON).expect("embedded coordinator_permissions.json must be valid JSON")
}

/// Baseline `permissions.allow` rules the coordinator session needs.
pub fn baseline_permissions_allow() -> Vec<String> {
    let policy = policy();
    let mut rules: Vec<String> = policy.shell_allow.into_iter().map(|rule| rule.claude_rule).collect();
    rules.extend(policy.claude_tools_allow);
    rules
}

fn auto_mode_allow() -> Vec<String> {
    std::iter::once("$defaults".to_string())
        .chain(AUTO_MODE_ALLOW.iter().map(|rule| (*rule).to_string()))
        .collect()
}

/// Appends any `required` rule missing from `existing`, preserving
/// `existing`'s order and any hand-added entries.
pub fn merged_rules(existing: Option<&[String]>, required: &[String]) -> Vec<String> {
    let mut merged: Vec<String> = existing.unwrap_or(&[]).to_vec();
    for rule in required {
        if !merged.iter().any(|item| item == rule) {
            merged.push(rule.clone());
        }
    }
    merged
}

fn string_array(value: Option<&Value>) -> Option<Vec<String>> {
    let Value::Array(items) = value? else {
        return None;
    };
    let mut strings = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str()?;
        strings.push(text.to_string());
    }
    Some(strings)
}

enum ExistingSettings {
    Absent,
    Malformed,
    Parsed(Map<String, Value>),
}

fn existing_object(path: &Path) -> ExistingSettings {
    let Ok(bytes) = fs::read(path) else {
        return ExistingSettings::Absent;
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => ExistingSettings::Parsed(map),
        _ => ExistingSettings::Malformed,
    }
}

/// Merges the required allow-rules into whatever is already on disk.
pub fn write_settings_local_json(path: &Path) -> Result<()> {
    let mut root = match existing_object(path) {
        ExistingSettings::Absent => Map::new(),
        ExistingSettings::Parsed(object) => object,
        ExistingSettings::Malformed => {
            let backup = path.with_file_name("settings.local.json.bak");
            let _ = fs::remove_file(&backup);
            fs::rename(path, &backup)
                .with_context(|| format!("back up malformed {} to {}", path.display(), backup.display()))?;
            Map::new()
        }
    };

    let mut permissions = match root.remove("permissions") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let existing_allow = string_array(permissions.get("allow"));
    let required = baseline_permissions_allow();
    permissions.insert(
        "allow".to_string(),
        Value::Array(
            merged_rules(existing_allow.as_deref(), &required)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    root.insert("permissions".to_string(), Value::Object(permissions));

    let mut auto_mode = match root.remove("autoMode") {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    let existing_auto = string_array(auto_mode.get("allow"));
    let required_auto = auto_mode_allow();
    auto_mode.insert(
        "allow".to_string(),
        Value::Array(
            merged_rules(existing_auto.as_deref(), &required_auto)
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
    );
    root.insert("autoMode".to_string(), Value::Object(auto_mode));

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec_pretty(&Value::Object(root)).context("serialize settings.local.json")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn no_existing_file_writes_baseline_and_auto_mode_rules() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.local.json");
        write_settings_local_json(&path).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let allow = string_array(root.pointer("/permissions/allow")).unwrap();
        let auto = string_array(root.pointer("/autoMode/allow")).unwrap();
        assert!(allow.iter().any(|rule| rule == "Bash(boss *)"));
        assert!(auto.iter().any(|rule| rule == "$defaults"));
        assert!(auto.iter().any(|rule| rule == "Bash(boss task delete *)"));
        for verb in ["close", "comment", "ready", "edit"] {
            let rule = format!("Bash(gh pr {verb} *)");
            assert!(allow.contains(&rule));
            assert!(auto.contains(&rule));
        }
        assert!(!allow.iter().any(|rule| rule.contains("gh pr merge")));
        assert!(!auto.iter().any(|rule| rule.contains("gh pr merge")));
    }

    #[test]
    fn hand_added_rule_and_unrelated_key_survive_merge() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.local.json");
        fs::write(
            &path,
            r#"{"permissions":{"allow":["Bash(my-hand-added-rule *)"]},"env":{"MY_CUSTOM_VAR":"1"}}"#,
        )
        .unwrap();
        write_settings_local_json(&path).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let allow = string_array(root.pointer("/permissions/allow")).unwrap();
        assert!(allow.iter().any(|rule| rule == "Bash(my-hand-added-rule *)"));
        assert!(allow.iter().any(|rule| rule == "Bash(boss *)"));
        assert_eq!(root.pointer("/env/MY_CUSTOM_VAR").and_then(Value::as_str), Some("1"));
    }

    #[test]
    fn running_twice_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.local.json");
        write_settings_local_json(&path).unwrap();
        let first: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        write_settings_local_json(&path).unwrap();
        let second: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(first, second);
        let auto = string_array(second.pointer("/autoMode/allow")).unwrap();
        let unique: std::collections::BTreeSet<_> = auto.iter().collect();
        assert_eq!(unique.len(), auto.len());
    }

    #[test]
    fn malformed_file_is_backed_up_not_clobbered() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.local.json");
        fs::write(&path, "{not json").unwrap();
        write_settings_local_json(&path).unwrap();
        let bak = tmp.path().join("settings.local.json.bak");
        assert_eq!(fs::read_to_string(&bak).unwrap(), "{not json");
        let root: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(
            string_array(root.pointer("/permissions/allow"))
                .unwrap()
                .iter()
                .any(|rule| rule == "Bash(boss *)")
        );
    }
}
