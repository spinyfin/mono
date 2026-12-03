//! Merge worker permissions without interpreting quoted instruction text as flags.

use std::ops::Range;

pub fn apply_permission_extra_args(command: &str, extra_args: &[String]) -> String {
    if extra_args.is_empty() {
        return command.to_owned();
    }
    let mut cmd = command.to_owned();
    let mut i = 0;
    while i < extra_args.len() {
        let arg = &extra_args[i];
        if arg.starts_with('-') {
            let takes_value = i + 1 < extra_args.len() && !extra_args[i + 1].starts_with('-');
            let tokens = token_ranges(&cmd);
            if let Some(index) = tokens.iter().position(|range| &cmd[range.clone()] == arg) {
                let start = tokens[index].start;
                let end = if takes_value {
                    tokens.get(index + 1).unwrap_or(&tokens[index]).end
                } else {
                    tokens[index].end
                };
                let start = cmd[..start].trim_end_matches([' ', '\t']).len();
                cmd.replace_range(start..end, "");
                if start == 0 {
                    cmd = cmd.trim_start().to_owned();
                }
            }
            i += if takes_value { 2 } else { 1 };
        } else {
            i += 1;
        }
    }
    let insert = extra_args
        .iter()
        .map(|a| boss_ssh_transport::shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let tokens = token_ranges(&cmd);
    let position = ["-m", "<"].iter().find_map(|needle| {
        tokens
            .iter()
            .find(|range| &cmd[(*range).clone()] == *needle)
            .map(|range| range.start)
    });
    let pos = position
        .map(|start| cmd[..start].trim_end().len())
        .unwrap_or_else(|| cmd.trim_end().len());
    format!("{} {}{}", &cmd[..pos], insert, &cmd[pos..])
}

/// Byte ranges of words in engine-generated shell lines, preserving quoting.
/// Quotes and escapes stay in the range so only bare option tokens match.
fn token_ranges(command: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            start.get_or_insert(index);
            escaped = true;
        } else if quote == Some(ch) {
            quote = None;
        } else if quote.is_none() && matches!(ch, '\'' | '"') {
            start.get_or_insert(index);
            quote = Some(ch);
        } else if quote.is_none() && ch.is_whitespace() {
            if let Some(begin) = start.take() {
                ranges.push(begin..index);
            }
        } else {
            start.get_or_insert(index);
        }
    }
    if let Some(begin) = start {
        ranges.push(begin..command.len());
    }
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_only_bare_flags_and_their_complete_quoted_values() {
        let command = "cli --rules 'keep --sandbox fake -m text' --sandbox 'old value' -m model\n";
        assert_eq!(
            apply_permission_extra_args(command, &["--sandbox".into(), "new".into()]),
            "cli --rules 'keep --sandbox fake -m text' '--sandbox' 'new' -m model\n"
        );
    }
}
