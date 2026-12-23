//! Non-clobbering merge of `.claude/settings.local.json`.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Map, Value};

const PERMISSIONS_JSON: &str = include_str!(env!("COORDINATOR_PERMISSIONS_JSON"));

#[derive(Debug, Deserialize)]
struct CoordinatorPermissionsPolicy {
    shell_allow: Vec<ShellAllowRule>,
    claude_tools_allow: Vec<String>,
    /// Extra `autoMode.allow` rules, layered on top of `$defaults`. The
    /// coordinator launches with `--permission-mode auto`, so
    /// `permissions.allow` only clears the ordinary tool-permission gate; the
    /// harness's auto-mode classifier still judges each Bash command. These
    /// verbs are reversible and the coordinator uses them constantly.
    claude_auto_mode_allow: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ShellAllowRule {
    claude_rule: String,
}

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
        .chain(policy().claude_auto_mode_allow)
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

/// [`string_array`] for a field of the on-disk settings, warning when the
/// field is present but its entries cannot be kept.
fn existing_string_array(value: Option<&Value>, field: &str) -> Option<Vec<String>> {
    let strings = string_array(value);
    if value.is_some() && strings.is_none() {
        tracing::warn!(
            field,
            "coordinator settings.local.json: field is not an array of strings; replacing it with the required rules"
        );
    }
    strings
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

/// Only a missing file is absent. Any other read error is returned so an
/// existing file we could not read is never overwritten.
fn existing_object(path: &Path) -> Result<ExistingSettings> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(ExistingSettings::Absent),
        Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
    };
    Ok(match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => ExistingSettings::Parsed(map),
        _ => ExistingSettings::Malformed,
    })
}

/// Merges the required allow-rules into whatever is already on disk.
pub fn write_settings_local_json(path: &Path) -> Result<()> {
    let mut root = match existing_object(path)? {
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
    let existing_allow = existing_string_array(permissions.get("allow"), "permissions.allow");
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
    let existing_auto = existing_string_array(auto_mode.get("allow"), "autoMode.allow");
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
    fn unreadable_settings_are_an_error_and_left_in_place() {
        let tmp = TempDir::new().unwrap();
        // A directory at the settings path fails to read with something other
        // than NotFound.
        let path = tmp.path().join("settings.local.json");
        fs::create_dir(&path).unwrap();
        let error = write_settings_local_json(&path).unwrap_err();
        assert!(format!("{error:#}").starts_with("read "), "{error:#}");
        assert!(path.is_dir());
    }

    #[test]
    fn wrong_shaped_allow_is_replaced_with_the_required_rules() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("settings.local.json");
        fs::write(&path, r#"{"permissions":{"allow":"Bash(x)"},"autoMode":{"allow":[1]}}"#).unwrap();
        write_settings_local_json(&path).unwrap();
        let root: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            string_array(root.pointer("/permissions/allow")).unwrap(),
            baseline_permissions_allow()
        );
        assert_eq!(
            string_array(root.pointer("/autoMode/allow")).unwrap(),
            auto_mode_allow()
        );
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
