//! Behaviour tests for `#[check(...)]` argument parsing and the
//! `export_checks!(...)` input parser.
//!
//! These exercise the parsers on `proc_macro2` token streams (via
//! `syn::parse_str`), so they run as ordinary unit tests without a compiler
//! invoking the macro.

use super::*;

fn parse_args(src: &str) -> CheckArgs {
    match syn::parse_str::<CheckArgs>(src) {
        Ok(args) => args,
        Err(err) => panic!("expected `{src}` to parse, got error: {err}"),
    }
}

fn parse_args_err(src: &str) -> String {
    match syn::parse_str::<CheckArgs>(src) {
        Ok(_) => panic!("expected `{src}` to be rejected, but it parsed"),
        Err(err) => err.to_string(),
    }
}

fn assert_contains(haystack: &str, needle: &str) {
    assert!(
        haystack.contains(needle),
        "expected error message to contain `{needle}`, got: {haystack}"
    );
}

fn globs_of(args: &CheckArgs) -> &[String] {
    match &args.access_scope {
        AccessScopeArg::Globs(patterns) => patterns,
        _ => panic!("expected access_scope = globs([...])"),
    }
}

// ── Accepted configurations ──────────────────────────────────────────────

#[test]
fn name_only_uses_documented_defaults() {
    let args = parse_args(r#"name = "my-check""#);
    assert_eq!(args.name, "my-check");
    assert!(args.description.is_none());
    assert!(matches!(args.severity, SeverityArg::Warning));
    assert!(matches!(args.access_scope, AccessScopeArg::ModifiedOnly));
    assert!(!args.needs_base_files);
    assert!(args.declared_exclusions.is_none());
    assert!(args.evaluate_exclusion.is_none());
    assert!(args.required_files.is_none());
    assert!(args.fix.is_none());
}

#[test]
fn trailing_comma_is_accepted() {
    let args = parse_args(r#"name = "my-check", severity = error,"#);
    assert_eq!(args.name, "my-check");
    assert!(matches!(args.severity, SeverityArg::Error));
}

#[test]
fn arguments_parse_in_any_order() {
    let args = parse_args(r#"severity = info, description = "Says hello", name = "late-name""#);
    assert_eq!(args.name, "late-name");
    assert_eq!(args.description.as_deref(), Some("Says hello"));
    assert!(matches!(args.severity, SeverityArg::Info));
}

#[test]
fn severity_error_is_accepted() {
    let args = parse_args(r#"name = "c", severity = error"#);
    assert!(matches!(args.severity, SeverityArg::Error));
}

#[test]
fn severity_warning_is_accepted() {
    let args = parse_args(r#"name = "c", severity = warning"#);
    assert!(matches!(args.severity, SeverityArg::Warning));
}

#[test]
fn severity_info_is_accepted() {
    let args = parse_args(r#"name = "c", severity = info"#);
    assert!(matches!(args.severity, SeverityArg::Info));
}

#[test]
fn access_scope_modified_only_is_accepted() {
    let args = parse_args(r#"name = "c", access_scope = modified_only"#);
    assert!(matches!(args.access_scope, AccessScopeArg::ModifiedOnly));
}

#[test]
fn access_scope_whole_repo_is_accepted() {
    let args = parse_args(r#"name = "c", access_scope = whole_repo"#);
    assert!(matches!(args.access_scope, AccessScopeArg::WholeRepo));
}

#[test]
fn access_scope_declared_files_is_accepted() {
    let args = parse_args(r#"name = "c", access_scope = declared_files, required_files = files_for"#);
    assert!(matches!(args.access_scope, AccessScopeArg::DeclaredFiles));
    assert_eq!(args.required_files.map(|i| i.to_string()).as_deref(), Some("files_for"));
}

#[test]
fn access_scope_globs_keeps_patterns_in_order() {
    let args = parse_args(r#"name = "c", access_scope = globs(["**/*.rs", "BUILD.bazel"])"#);
    assert_eq!(globs_of(&args), ["**/*.rs", "BUILD.bazel"]);
}

#[test]
fn access_scope_globs_accepts_empty_list_and_trailing_comma() {
    let empty = parse_args(r#"name = "c", access_scope = globs([])"#);
    assert!(globs_of(&empty).is_empty());

    let trailing = parse_args(r#"name = "c", access_scope = globs(["a/**",])"#);
    assert_eq!(globs_of(&trailing), ["a/**"]);
}

#[test]
fn hook_functions_are_recorded_by_name() {
    let args = parse_args(
        r#"name = "c",
           declared_exclusions = list_exclusions,
           evaluate_exclusion = judge_exclusion,
           fix = apply_fix"#,
    );
    let ident = |i: Option<Ident>| i.map(|i| i.to_string());
    assert_eq!(ident(args.declared_exclusions).as_deref(), Some("list_exclusions"));
    assert_eq!(ident(args.evaluate_exclusion).as_deref(), Some("judge_exclusion"));
    assert_eq!(ident(args.fix).as_deref(), Some("apply_fix"));
}

#[test]
fn needs_base_files_true_is_accepted() {
    let args = parse_args(r#"name = "c", needs_base_files = true"#);
    assert!(args.needs_base_files);
}

#[test]
fn needs_base_files_false_is_accepted() {
    let args = parse_args(r#"name = "c", needs_base_files = false"#);
    assert!(!args.needs_base_files);
}

// ── Rejected configurations ──────────────────────────────────────────────

#[test]
fn empty_arguments_require_a_name() {
    let err = parse_args_err("");
    assert_contains(&err, "#[check] requires `name = \"...\"` argument");
}

#[test]
fn missing_name_is_rejected_even_with_other_arguments() {
    let err = parse_args_err(r#"description = "no name here", severity = error"#);
    assert_contains(&err, "#[check] requires `name = \"...\"` argument");
}

#[test]
fn unknown_argument_key_is_rejected_by_name() {
    let err = parse_args_err(r#"name = "c", sevrity = error"#);
    assert_contains(&err, "unknown #[check] argument `sevrity`");
}

#[test]
fn unknown_severity_names_the_value_and_valid_choices() {
    let err = parse_args_err(r#"name = "c", severity = critical"#);
    assert_contains(&err, "unknown severity `critical`");
    assert_contains(&err, "expected `error`, `warning`, or `info`");
}

#[test]
fn unknown_access_scope_names_the_value_and_valid_choices() {
    let err = parse_args_err(r#"name = "c", access_scope = everything"#);
    assert_contains(&err, "unknown access_scope `everything`");
    assert_contains(
        &err,
        "expected `modified_only`, `whole_repo`, `declared_files`, or `globs([...])`",
    );
}

#[test]
fn globs_rejects_non_string_literal_patterns() {
    let err = parse_args_err(r#"name = "c", access_scope = globs(["ok/**", SOME_CONST])"#);
    assert_contains(&err, "expected string literal in globs([...]) patterns");
}

#[test]
fn globs_rejects_non_string_literals() {
    let err = parse_args_err(r#"name = "c", access_scope = globs([42])"#);
    assert_contains(&err, "expected string literal in globs([...]) patterns");
}

#[test]
fn globs_requires_parenthesised_list() {
    // `globs` without its `([...])` payload is not a complete scope.
    assert!(syn::parse_str::<CheckArgs>(r#"name = "c", access_scope = globs"#).is_err());
}

#[test]
fn name_must_be_a_string_literal() {
    let err = parse_args_err("name = my_check");
    assert_contains(&err, "expected string literal");
}

#[test]
fn needs_base_files_must_be_a_boolean_literal() {
    let err = parse_args_err(r#"name = "c", needs_base_files = "yes""#);
    assert_contains(&err, "expected boolean literal");
}

#[test]
fn argument_without_equals_sign_is_rejected() {
    let err = parse_args_err(r#"name "c""#);
    assert_contains(&err, "expected `=`");
}

// ── Expansion ────────────────────────────────────────────────────────────

fn expand(attr: &str) -> TokenStream2 {
    let args = parse_args(attr);
    let func: ItemFn = syn::parse_str(
        "fn my_check(input: ::checkleft_check_sdk::CheckInput) -> Vec<::checkleft_check_sdk::Finding> { let _ = input; Vec::new() }",
    )
    .expect("test fixture function parses");
    match expand_check(args, func) {
        Ok(tokens) => tokens,
        Err(err) => panic!("expected `{attr}` to expand, got error: {err}"),
    }
}

#[test]
fn expand_check_produces_well_formed_items_for_every_option() {
    for attr in [
        r#"name = "c""#,
        r#"name = "c", access_scope = whole_repo, severity = error"#,
        r#"name = "c", access_scope = globs(["a/**", "b/*.rs"])"#,
        r#"name = "c", access_scope = declared_files, required_files = files_for,
           declared_exclusions = list_exclusions, evaluate_exclusion = judge_exclusion,
           fix = apply_fix, needs_base_files = true"#,
    ] {
        let tokens = expand(attr);
        if let Err(err) = syn::parse2::<syn::File>(tokens) {
            panic!("expansion of `{attr}` is not a valid item list: {err}");
        }
    }
}

// ── export_checks! ───────────────────────────────────────────────────────

#[test]
fn export_checks_accepts_an_empty_list() {
    assert!(export_paths("").is_empty());
}

#[test]
fn export_checks_accepts_same_crate_and_cross_crate_paths_with_trailing_comma() {
    assert_eq!(
        export_paths("my_check, other_crate::nested::their_check,"),
        ["my_check", "other_crate::nested::their_check"]
    );
}

#[test]
fn export_checks_rejects_non_path_entries() {
    assert!(syn::parse_str::<ExportChecksInput>(r#""my_check""#).is_err());
}

#[test]
fn same_crate_entry_is_referenced_through_the_parent_module() {
    let path: Path = syn::parse_str("my_check").unwrap();
    assert_eq!(
        path_string(&entry_static_ref(&path)),
        "super::__CHECKLEFT_ENTRY_my_check"
    );
}

#[test]
fn cross_crate_entry_replaces_only_the_last_segment() {
    let path: Path = syn::parse_str("other_crate::nested::their_check").unwrap();
    assert_eq!(
        path_string(&entry_static_ref(&path)),
        "other_crate::nested::__CHECKLEFT_ENTRY_their_check"
    );
}

#[test]
fn expand_export_checks_produces_a_well_formed_module() {
    let input: ExportChecksInput = syn::parse_str("my_check, other_crate::their_check").unwrap();
    let tokens = expand_export_checks(input).expect("expansion succeeds");
    if let Err(err) = syn::parse2::<syn::File>(tokens) {
        panic!("export_checks! expansion is not a valid item list: {err}");
    }
}

fn path_string(path: &Path) -> String {
    quote!(#path).to_string().replace(' ', "")
}

fn export_paths(src: &str) -> Vec<String> {
    match syn::parse_str::<ExportChecksInput>(src) {
        Ok(input) => input.items.iter().map(|item| path_string(&item.path)).collect(),
        Err(err) => panic!("expected `{src}` to parse, got error: {err}"),
    }
}
