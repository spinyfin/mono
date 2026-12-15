//! The golden design is checked by format/oxc as ordinary Markdown. Comparing
//! real CLI output to it prevents formatter-required edits to generated blocks.
use common::run_boss_human;

#[test]
fn rendered_plan_appends_verbatim_to_a_formatted_design() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("plan.json");
    let output = dir.path().join("plan.md");
    std::fs::write(&input, include_str!("fixtures/project_plan.json")).unwrap();
    let socket = dir.path().join("unused.sock");
    let args = [
        "propose",
        "project-plan",
        "--file",
        input.to_str().unwrap(),
        "--render-markdown",
    ];
    let stdout = run_boss_human(socket.to_str().unwrap(), &args).unwrap();
    let design = format!("# Example design\n\nA design with a generated implementation plan.\n\n{stdout}");
    assert_eq!(design, include_str!("fixtures/project_plan.md"));
    let mut file_args = args.to_vec();
    file_args.push(output.to_str().unwrap());
    run_boss_human(socket.to_str().unwrap(), &file_args).unwrap();
    assert_eq!(std::fs::read_to_string(output).unwrap(), stdout);
}
