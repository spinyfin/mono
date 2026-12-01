//! Contract test ensuring `repobin::bazelrc_lex` stays in exact behavioral
//! parity with `//lib/rust/bazel_support`.

use repobin::bazelrc_lex;

#[test]
fn logical_bazelrc_lines_matches_bazel_support() {
    let cases = [
        "",
        "build --jobs=8\n",
        "startup --output_base=/tmp/ab\\\ncd\n",
        "build --define=a=1\\\n2\\\n3\nbuild --foo=bar\n",
        "build --a=1\r\nbuild --b=2\r\n",
        "startup \\",
        "line1\nline2\\",
        "# comment\\\ncontinued\n",
    ];

    for input in cases {
        let ours = bazelrc_lex::logical_bazelrc_lines(input).ok();
        let canonical = bazel_support::logical_bazelrc_lines(input).ok();
        assert_eq!(
            ours, canonical,
            "logical_bazelrc_lines diverged from bazel_support for input {input:?}"
        );
    }
}

#[test]
fn shell_split_matches_bazel_support() {
    let cases = [
        "",
        "   \t  ",
        "# pure comment",
        r#"startup --output_base="/tmp/a # b" # ignored"#,
        r"import /tmp/a\ b",
        r"build --define=msg='single # quote \\ literal'",
        r#"build --define=msg="double \" escaped" # trailing"#,
        "import 'unterminated",
        "import \"unterminated",
        "build --trailing-backslash\\",
        "build   --a=1\t--b=2",
    ];

    for input in cases {
        let ours = bazelrc_lex::shell_split(input).ok();
        let canonical = bazel_support::shell_split(input).ok();
        assert_eq!(
            ours, canonical,
            "shell_split diverged from bazel_support for input {input:?}"
        );
    }
}
