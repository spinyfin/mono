use serde_json::{Value, json};

use super::*;

const RUN_TWO: &str = r#"const results = await Promise.all([
  tools.exec_command({cmd: "bazel test //a"}), tools.exec_command({cmd: "bazel test //b"}),
]);
"#;

fn exited(code: i64) -> String {
    json!({"chunk_id": "c", "exit_code": code, "output": ""}).to_string()
}

fn exits(plan: &CellPlan, blocks: &[String]) -> Vec<(usize, Option<i64>)> {
    plan.readings(blocks)
        .into_iter()
        .filter_map(|reading| match reading.status {
            Status::Exited(code) => Some((reading.call, code)),
            Status::Running => None,
        })
        .collect()
}

fn plan(script: &str) -> CellPlan {
    plan_cell_script(script).unwrap_or_else(|| panic!("no plan for {script}"))
}

#[test]
fn every_supported_way_of_printing_two_results_attributes_them_in_order() {
    let two_blocks = [
        "for (const r of results) text(r);",
        "for (const r of results) { text(r); }",
        "results.forEach(text);",
        "results.forEach((r, i) => { text(JSON.stringify(r)); });",
        "text(results[0]); text(results[1]);",
        "for (const r of results) text(JSON.stringify(r, null, 2));",
    ];
    for printing in two_blocks {
        let found = exits(&plan(&format!("{RUN_TWO}{printing}")), &[exited(0), exited(3)]);
        assert_eq!(found, [(0, Some(0)), (1, Some(3))], "{printing}");
    }
}

#[test]
fn a_settled_value_prints_as_the_result_itself() {
    let script = format!(
        "{}for (const r of results) text(r.value);",
        RUN_TWO.replace("Promise.all", "Promise.allSettled")
    );
    assert_eq!(
        exits(&plan(&script), &[exited(0), exited(3)]),
        [(0, Some(0)), (1, Some(3))]
    );
}

#[test]
fn a_printed_array_is_read_element_by_element() {
    let settled = json!([
        {"status": "rejected", "reason": {"exit_code": 0}},
        {"status": "fulfilled", "value": {"exit_code": 2, "output": ""}},
    ]);
    let script = format!("{}text(results);", RUN_TWO.replace("Promise.all", "Promise.allSettled"));
    let found = exits(&plan(&script), &[settled.to_string()]);
    assert_eq!(found, [(1, Some(2))]);

    let destructured = r#"// verify
const [a, b] = await Promise.all([
  exec_command({cmd: "a"}), exec_command({cmd: "b"})
]);
text(b); text(a);"#;
    assert_eq!(
        exits(&plan(destructured), &[exited(2), exited(1)]),
        [(1, Some(2)), (0, Some(1))]
    );
}

#[test]
fn a_block_that_is_not_a_whole_result_is_never_read() {
    for printing in [
        "text(a.output); text(b.output);",
        "text(a.exit_code); text(`${b.output}`);",
        r#"text("{\"exit_code\":0}"); text(JSON.stringify(b.output));"#,
        "text(JSON.stringify(a, rewrite)); text(JSON.stringify(b, rewrite));",
    ] {
        let script = format!(
            r#"const a = await tools.exec_command({{cmd: "a"}});
const b = await tools.exec_command({{cmd: "b"}});
{printing}"#
        );
        assert_eq!(exits(&plan(&script), &[exited(0), exited(0)]), [], "{printing}");
    }
}

#[test]
fn a_block_count_that_does_not_match_the_script_attributes_nothing() {
    let plan = plan(&format!("{RUN_TWO}for (const r of results) text(r);"));
    assert_eq!(exits(&plan, &[exited(0)]), []);
    assert_eq!(exits(&plan, &[exited(0), exited(0), exited(0)]), []);
}

#[test]
fn a_script_whose_block_order_cannot_be_trusted_has_no_plan() {
    for script in [
        // Printing depends on the result.
        format!("{RUN_TWO}for (const r of results) if (r.status) text(r);"),
        format!("{RUN_TWO}results.filter(Boolean).forEach(text);"),
        // A call the statements do not account for.
        format!("{RUN_TWO}text(await wrap(tools.exec_command({{cmd: 'c'}})));"),
        // Calls finishing in an order the script does not state.
        r#"tools.exec_command({cmd: "a"}).then(text); tools.exec_command({cmd: "b"}).then(text);"#.to_owned(),
        // A single command is decided by the single-result rules.
        r#"text(await tools.exec_command({cmd: "a"}));"#.to_owned(),
        // Starts and polls together.
        r#"text(await tools.exec_command({cmd: "a"})); text(await tools.write_stdin({session_id: 1}));"#.to_owned(),
    ] {
        assert_eq!(plan_cell_script(&script), None, "{script}");
    }
}

#[test]
fn the_plan_parser_uses_the_shared_lexer_for_regex_and_template_literals() {
    let script = r#"const results = await Promise.all([
  tools.exec_command({cmd: "a"}), tools.exec_command({cmd: "b"})
]);
const pattern = /}/;
const note = `outer ${`inner ${/}/.source}`} ${"}"}`;
for (const result of results) text(result);"#;
    assert_eq!(
        exits(&plan(script), &[exited(0), exited(3)]),
        [(0, Some(0)), (1, Some(3))]
    );
}

#[test]
fn a_poll_plan_names_the_session_each_result_belongs_to() {
    let script = r#"const results = await Promise.all([
  tools.write_stdin({session_id: 11, chars: ""}), tools.write_stdin({session_id: 12, chars: ""})
]);
for (const r of results) text(r);"#;
    let blocks = [exited(0), json!({"chunk_id": "d", "session_id": 12}).to_string()];
    let readings = plan(script).readings(&blocks);
    assert_eq!(readings[0].session_id.as_deref(), Some("11"));
    assert_eq!(readings[0].status, Status::Exited(Some(0)));
    assert_eq!(readings[1].session_id.as_deref(), Some("12"));
    assert_eq!(readings[1].status, Status::Running);
}

#[test]
fn printed_blocks_drop_the_header_and_split_concatenated_documents() {
    let header = "Script completed\nWall time 2.0 seconds\nOutput:\n";
    let array = json!([{"type": "input_text", "text": header}, {"type": "input_text", "text": exited(0)}]);
    assert_eq!(printed_blocks(&array), [exited(0)]);

    let joined = Value::String(format!("{header}{}\n{}", exited(0), exited(1)));
    assert_eq!(printed_blocks(&joined).len(), 2);

    let prose = Value::String(format!("{header}{}\ndone", exited(0)));
    assert_eq!(printed_blocks(&prose).len(), 1);
}

#[test]
fn malformed_literals_and_comments_fail_closed() {
    for suffix in [
        "'unfinished",
        "\"unfinished",
        "/* unfinished",
        "/unfinished",
        "`unfinished",
        "`x${'unfinished}`",
    ] {
        let source = format!("{RUN_TWO}for (const r of results) text(r); {suffix}");
        assert!(plan_cell_script(&source).is_none(), "accepted {source}");
    }
}
