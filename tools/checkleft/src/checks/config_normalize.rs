//! Shared normalization helpers for check config fields.
//!
//! `context` prefixes every error message so each check keeps its own
//! wording, e.g. `bazel-policies check config` or `code-patterns`.

use std::collections::HashSet;

use anyhow::{Result, bail};

/// Trims an optional string field, rejecting a present-but-blank value.
pub(super) fn normalize_optional_string(
    value: Option<String>,
    field_name: &str,
    context: &str,
) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("{context} `{field_name}` must not be empty when present");
    }
    Ok(Some(trimmed.to_owned()))
}

/// Trims every value and drops duplicates (keeping first occurrence order),
/// rejecting an empty list or any blank value.
pub(super) fn normalize_non_empty_unique_strings(
    values: Vec<String>,
    field_name: &str,
    context: &str,
) -> Result<Vec<String>> {
    if values.is_empty() {
        bail!("{context} `{field_name}` must contain at least one value");
    }

    let mut seen = HashSet::new();
    let mut output = Vec::with_capacity(values.len());
    for value in values {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            bail!("{context} `{field_name}` must not contain empty values");
        }
        if seen.insert(trimmed.to_owned()) {
            output.push(trimmed.to_owned());
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{normalize_non_empty_unique_strings, normalize_optional_string};

    #[test]
    fn optional_string_trims_and_passes_none_through() {
        assert_eq!(normalize_optional_string(None, "message", "ctx").unwrap(), None);
        assert_eq!(
            normalize_optional_string(Some("  hi  ".to_owned()), "message", "ctx").unwrap(),
            Some("hi".to_owned())
        );
    }

    #[test]
    fn optional_string_rejects_blank_with_context_prefix() {
        let error =
            normalize_optional_string(Some("   ".to_owned()), "rules[0].message", "demo check config").unwrap_err();
        assert_eq!(
            error.to_string(),
            "demo check config `rules[0].message` must not be empty when present"
        );
    }

    #[test]
    fn unique_strings_trims_and_dedups_in_order() {
        let values = vec![" b ".to_owned(), "a".to_owned(), "b".to_owned()];
        assert_eq!(
            normalize_non_empty_unique_strings(values, "values", "ctx").unwrap(),
            vec!["b".to_owned(), "a".to_owned()]
        );
    }

    #[test]
    fn unique_strings_rejects_empty_list_and_blank_values() {
        let empty = normalize_non_empty_unique_strings(Vec::new(), "values", "demo").unwrap_err();
        assert_eq!(empty.to_string(), "demo `values` must contain at least one value");

        let blank =
            normalize_non_empty_unique_strings(vec!["a".to_owned(), " ".to_owned()], "values", "demo").unwrap_err();
        assert_eq!(blank.to_string(), "demo `values` must not contain empty values");
    }
}
