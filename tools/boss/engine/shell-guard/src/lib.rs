//! Shared fail-closed shell-command parsing helper for Python `PreToolUse` guards.
//!
//! Each consumer writes [`GUARD_COMMON_PY`] alongside its own policy script
//! (`guard.py`) inside the run directory, keeping shell tokenization,
//! metacharacter rejection, and `-file` flag checking in one place while each
//! guard owns only its allow policy.

/// Python module filename expected by guard scripts.
pub const GUARD_COMMON_PY_FILENAME: &str = "guard_common.py";

/// Source of the shared `guard_common.py` Python helper.
pub const GUARD_COMMON_PY: &str = include_str!("guard_common.py");

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn guard_common_py_rejects_shell_syntax_and_validates_file_flags() {
        let script = format!(
            "{GUARD_COMMON_PY}\n{}",
            r##"
assert split_simple_command('boss task show x') == ['boss', 'task', 'show', 'x']
assert split_simple_command('boss msg "a;b" --note "#ok"') == ['boss', 'msg', 'a;b', '--note', '#ok']
for bad in [
    '',
    'boss task show x && ls',
    'boss task show x | cat',
    'boss task show x > out',
    'boss task show x # comment',
    'boss task show $(id)',
    'boss task show `id`',
    'boss task show "unclosed',
    'boss task show a\nb',
    'boss task show a\\b',
]:
    assert split_simple_command(bad) is None, f'expected None for {bad!r}'
assert split_simple_command('echo $HOME', forbid_dollar=False) == ['echo', '$HOME']
assert check_file_flag_args(['--brief-file', 'ok.md'], lambda p: p == 'ok.md')
assert not check_file_flag_args(['--brief-file', '/etc/passwd'], lambda p: p == 'ok.md')
assert not check_file_flag_args(['--brief-file=/etc/passwd'], lambda p: p == 'ok.md')
assert not check_file_flag_args(['--file', '/etc/passwd'], lambda p: p == 'ok.md')
assert check_file_flag_args(['--file=ok.md'], lambda p: p == 'ok.md')
"##
        );
        let status = Command::new("python3").arg("-c").arg(script).status().unwrap();
        assert!(status.success());
    }
}
