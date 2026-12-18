use super::support::{ExpectedCommand, FakeRunner};
use std::path::Path;

#[test]
fn fix_rebase_preserves_a_clean_pr_and_flag_off_restores_the_rebase() {
    let cwd = Path::new("/ws");
    for enabled in [true, false] {
        let mut commands = vec![
            ExpectedCommand::ok(
                cwd.to_path_buf(),
                "jj",
                &["git", "remote", "list"],
                "origin git@github.com:org/repo.git\n",
            ),
            ExpectedCommand::ok(
                cwd.to_path_buf(),
                "gh",
                &["api", "repos/org/repo/pulls/77"],
                r#"{"base":{"ref":"main"},"mergeable":true}"#,
            ),
            ExpectedCommand::ok(cwd.to_path_buf(), "jj", &["git", "fetch", "--remote", "origin"], ""),
        ];
        if !enabled {
            commands.extend([
                ExpectedCommand::ok(
                    cwd.to_path_buf(),
                    "jj",
                    &["rebase", "-b", "@", "-d", "\"main\"@\"origin\"", "--ignore-immutable"],
                    "rebased",
                ),
                ExpectedCommand::ok(
                    cwd.to_path_buf(),
                    "jj",
                    &[
                        "log",
                        "-r",
                        "\"main\"@\"origin\"..@",
                        "--no-graph",
                        "-T",
                        "commit_id ++ \" conflicts=\" ++ conflict ++ \"\\n\"",
                    ],
                    "head conflicts=false\n",
                ),
            ]);
        }
        let runner = FakeRunner::new(commands);
        let result =
            crate::app::workspace_local_rebase::rebase_with_policy(&runner, None, cwd, Some(77), None, None, enabled)
                .unwrap();
        assert_eq!(result.payload["rebased"], !enabled);
        runner.assert_exhausted();
    }
}
