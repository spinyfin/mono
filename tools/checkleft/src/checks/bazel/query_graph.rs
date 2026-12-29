//! Load the compile graph without asking Bazel to fetch unrelated runfiles.

use std::io::Write;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::external::declarative::ci_bazel_startup_flags;
use crate::external::environment;
use crate::external::timeout::{CheckDeadline, DECLARATIVE_HOST_CEILING_TIMEOUT_MS, output_with_timeout};

use super::dep_graph::{COMPILE_ATTRS, CompileGraph};

const CHECK_ID: &str = "bazel-forbidden-deps";

/// Expand compile attributes in bounded-depth batches. Unlike `deps()`, this
/// does not fetch runfiles or implicit toolchains before filtering the result.
/// The depth bounds one query, not coverage: any remaining inputs start another
/// batch, with all batches sharing the original deadline.
pub(super) fn collect_compile_graph(
    roots: &[String],
    initial_query: &str,
    timeout_ms: u64,
    mut query: impl FnMut(&str, u64) -> Result<String>,
) -> Result<CompileGraph> {
    let deadline = CheckDeadline::new(timeout_ms);
    let initial = format!("{} + {initial_query}", compile_query(roots.iter().map(String::as_str)));
    let mut graph = CompileGraph::parse_streamed_jsonproto(&query(&initial, deadline.remaining_ms())?)?;
    loop {
        let missing = graph.missing_compile_inputs(roots);
        if missing.is_empty() {
            return Ok(graph);
        }
        let remaining_ms = deadline.remaining_ms();
        if remaining_ms == 0 {
            bail!("{CHECK_ID}: compile graph queries exceeded their {timeout_ms} ms wall-clock limit");
        }
        let expression = compile_query(missing.iter().map(String::as_str));
        graph.merge_streamed_jsonproto(&query(&expression, remaining_ms)?)?;
        // A successful but incomplete response must not turn a missing node
        // into a leaf, or let this traversal loop until its deadline expires.
        for label in missing {
            if !graph.has_target(&label) {
                bail!("{CHECK_ID}: `bazel query` did not return compile input `{label}`");
            }
        }
    }
}

/// Let bindings keep the expression linear in depth and let Bazel share each
/// frontier across attributes. `labels` includes every select branch. Use the
/// same attribute list as the parser so collection and evaluation stay aligned.
fn compile_query<'a>(labels: impl IntoIterator<Item = &'a str>) -> String {
    const BATCH_DEPTH: usize = 8;
    let labels = labels
        .into_iter()
        .map(|label| format!("'{label}'"))
        .collect::<Vec<_>>()
        .join(" ");
    let mut expression = format!("let c0 = set({labels}) in ");
    for depth in 1..=BATCH_DEPTH {
        let previous = depth - 1;
        let edges = COMPILE_ATTRS
            .iter()
            .map(|attr| format!("labels('{attr}', $c{previous})"))
            .collect::<Vec<_>>()
            .join(" + ");
        expression.push_str(&format!("let c{depth} = $c{previous} + {edges} in "));
    }
    expression.push_str(&format!("$c{BATCH_DEPTH}"));
    expression
}

pub(super) fn run_bazel_query(repo_root: &Path, bazel: &Path, query_expr: &str, timeout_ms: u64) -> Result<String> {
    // Package batches can contain thousands of source labels. A query file
    // avoids platform argv limits without splitting one batch into many calls.
    let mut query_file = tempfile::NamedTempFile::new().context("create Bazel query file")?;
    query_file
        .write_all(query_expr.as_bytes())
        .context("write Bazel query file")?;
    let program = environment::locate(bazel);
    let mut command = Command::new(&program);
    command.current_dir(repo_root);
    command.args(ci_bazel_startup_flags());
    // Keep --keep_going off: a missing root, matcher, or compile input is an
    // execution error, never a partial graph that can pass the check.
    command.args([
        "query",
        "--output=streamed_jsonproto",
        "--proto:locations=false",
        "--proto:rule_inputs_and_outputs=false",
        "--proto:default_values=false",
        "--proto:include_starlark_rule_env=false",
        "--proto:flatten_selects=false",
        &format!("--proto:output_rule_attrs={}", COMPILE_ATTRS.join(",")),
    ]);
    command.arg(format!("--query_file={}", query_file.path().display()));

    let output = output_with_timeout(
        &mut command,
        CHECK_ID,
        "bazel query",
        timeout_ms.min(DECLARATIVE_HOST_CEILING_TIMEOUT_MS),
    )
    .with_context(|| format!("{CHECK_ID}: failed to run `bazel query`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_owned());
        bail!("{CHECK_ID}: `bazel query` failed (exit {code}): {}", stderr.trim());
    }
    String::from_utf8(output.stdout).context("bazel query stdout is not valid UTF-8")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn root_record() -> String {
        json!({"type":"RULE", "rule": {"name":"//root:lib", "attribute": [
            {"name":"deps", "stringListValue":["//next:lib"]}
        ]}})
        .to_string()
    }

    #[cfg(unix)]
    #[test]
    fn large_query_roundtrips_through_a_file_instead_of_argv() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let bazel = directory.path().join("fake-bazel");
        std::fs::write(&bazel, "#!/bin/sh\nfor arg do\ncase \"$arg\" in --query_file=*) exec cat \"${arg#--query_file=}\";; esac\ndone\nexit 2\n").unwrap();
        std::fs::set_permissions(&bazel, std::fs::Permissions::from_mode(0o755)).unwrap();
        let expression = "set(".to_owned() + &"'//package:source' ".repeat(20_000) + ")";
        assert_eq!(
            run_bazel_query(directory.path(), &bazel, &expression, 10_000).unwrap(),
            expression
        );
    }

    #[test]
    fn expansion_query_failure_is_not_a_partial_success() {
        let mut calls = 0;
        let error = collect_compile_graph(&["//root:lib".to_owned()], "set('//root:lib')", 10_000, |_, _| {
            calls += 1;
            if calls == 1 {
                Ok(root_record())
            } else {
                bail!("repository fetch failed")
            }
        })
        .unwrap_err();
        assert!(error.to_string().contains("repository fetch failed"));
    }

    #[test]
    fn incomplete_successful_expansion_fails_closed() {
        let error = collect_compile_graph(&["//root:lib".to_owned()], "set('//root:lib')", 10_000, |_, _| {
            Ok(root_record())
        })
        .unwrap_err();
        assert!(error.to_string().contains("did not return compile input `//next:lib`"));
    }

    #[test]
    fn all_batches_share_the_original_deadline() {
        let error = collect_compile_graph(&["//root:lib".to_owned()], "set('//root:lib')", 0, |_, _| {
            Ok(root_record())
        })
        .unwrap_err();
        assert!(error.to_string().contains("wall-clock limit"));
    }

    #[test]
    fn follows_select_branches_and_external_aliases_but_not_runfiles() {
        let initial = json!({"type":"RULE", "rule": {"name":"//root:lib", "attribute": [
            {"name":"proc_macro_deps", "type":"SELECTOR_LIST", "selectorList":{"elements":[
                {"entries":[
                    {"label":"//conditions:default", "stringListValue":["@@crates++index//macro+v:macro"]},
                    {"label":"//platform:other", "stringListValue":["//other:macro"]}
                ]}
            ]}},
            {"name":"data", "stringListValue":["@archive//:binary"]}
        ]}})
        .to_string();
        let mut calls = 0;
        let graph = collect_compile_graph(&["//root:lib".to_owned()], "set('//root:lib')", 10_000, |expr, _| {
            calls += 1;
            match calls {
                1 => Ok(initial.clone()),
                2 => {
                    assert!(expr.contains("'@@crates++index//macro+v:macro'"));
                    assert!(expr.contains("'//other:macro'"));
                    assert!(!expr.contains("archive"));
                    Ok([
                        json!({"type":"RULE", "rule":{"name":"@@crates++index//macro+v:macro", "attribute":[
                            {"name":"actual", "stringValue":"@@source//:macro"}
                        ]}})
                        .to_string(),
                        json!({"type":"RULE", "rule":{"name":"//other:macro"}}).to_string(),
                    ]
                    .join("\n"))
                }
                3 => {
                    assert!(expr.contains("'@@source//:macro'"));
                    Ok(json!({"type":"RULE", "rule":{"name":"@@source//:macro", "attribute":[
                        {"name":"deps", "stringListValue":["//root:lib"]}
                    ]}})
                    .to_string())
                }
                _ => panic!("cycle should not need another query"),
            }
        })
        .unwrap();
        let closure = graph.compile_bfs("//root:lib").unwrap();
        assert!(closure.contains("@@source//:macro"));
        assert!(closure.contains("//other:macro"));
        assert!(!closure.contains("@archive//:binary"));
    }
}
