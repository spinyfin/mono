//! The `boss handoff write` command the engine names next to the private
//! handoff credential (session-start brief, credential redelivery and reset
//! requests).
//!
//! A Codex coordinator runs shell commands under a read-only sandbox with
//! `approval_policy = "on-request"`. Codex runs a command outside the sandbox
//! without asking only when it parses as plain words (bare words, single-quoted
//! strings, and double-quoted strings without escapes or expansions) that match
//! an approved prefix such as `boss handoff`. A heredoc, pipe or redirection
//! makes the command complex, so it runs inside the sandbox. There, zsh cannot
//! create the here-document temp file, and the escalation that follows shows
//! the whole brief on a permission card.
//!
//! The inline form passes the brief as one single-quoted `--text` argument.
//! Each `'` in the brief is written as `'"'"'` (close the quote, a
//! double-quoted `'`, reopen), which Codex still parses as plain words. Every
//! other byte, newlines included, stays literal.

use crate::work::CoordinatorDriver;

/// Placeholder for the brief in the inline command shown to the coordinator.
pub const INLINE_TEXT_PLACEHOLDER: &str = "<handoff>";

/// How to quote the brief in the inline form, appended after the command.
const INLINE_TEXT_INSTRUCTIONS: &str = " Replace `<handoff>` with the whole handoff, newlines included, \
     and write every `'` in it as `'\"'\"'`; leave every other character as it is. Run it as one plain \
     command: no heredoc, pipe, redirection, `$(...)` or scratch file. Those run in the read-only sandbox, \
     which refuses the write and would show the handoff on a permission card.";

/// Which form of `boss handoff write` the engine names to a coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HandoffWriteForm {
    /// `boss handoff write --authorization <credential> -`, body on stdin.
    #[default]
    Stdin,
    /// `boss handoff write --authorization <credential> --text '<handoff>'`.
    InlineText,
}

impl HandoffWriteForm {
    /// The form for a session of `driver`. `inline_enabled` is the
    /// `codex_coordinator_inline_handoff_write` kill switch; the Claude
    /// driver always uses stdin.
    pub fn for_driver(driver: CoordinatorDriver, inline_enabled: bool) -> Self {
        if driver == CoordinatorDriver::Codex && inline_enabled {
            Self::InlineText
        } else {
            Self::Stdin
        }
    }

    /// The command the coordinator should run, with the credential filled in.
    pub fn command(self, authorization: &str) -> String {
        match self {
            Self::Stdin => format!("boss handoff write --authorization {authorization} -"),
            Self::InlineText => {
                format!("boss handoff write --authorization {authorization} --text '{INLINE_TEXT_PLACEHOLDER}'")
            }
        }
    }

    /// The command that saves this session's own working notes, used in place
    /// of [`Self::command`] while structured handoff is on. The inline form
    /// keeps the same placeholder so [`Self::instructions`] applies to both.
    pub fn notes_command(self, authorization: &str) -> String {
        match self {
            Self::Stdin => format!("boss handoff notes write --authorization {authorization} -"),
            Self::InlineText => {
                format!("boss handoff notes write --authorization {authorization} --text '{INLINE_TEXT_PLACEHOLDER}'")
            }
        }
    }

    /// Guidance that follows the command in an engine message: how to quote
    /// the brief for the inline form, nothing for stdin.
    pub fn instructions(self) -> &'static str {
        match self {
            Self::Stdin => "",
            Self::InlineText => INLINE_TEXT_INSTRUCTIONS,
        }
    }
}

/// `body` as the single shell word the inline form expects.
pub fn quote_inline_text(body: &str) -> String {
    format!("'{}'", body.replace('\'', "'\"'\"'"))
}

/// The complete inline command for `body`, as a coordinator following
/// [`HandoffWriteForm::InlineText`] writes it.
pub fn inline_write_command(authorization: &str, body: &str) -> String {
    format!(
        "boss handoff write --authorization {authorization} --text {}",
        quote_inline_text(body)
    )
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    /// Body with every character class that a shell could reinterpret.
    fn adversarial_body() -> String {
        [
            "it's the operator's call: don't merge 'mono#2303' yet",
            "''' leading and trailing quotes '",
            "backticks `date` and $(whoami) and ${HOME} and $HOME and \\$ and \\n",
            "double \"quotes\" and \\\"escaped\\\" ones; semicolons; pipes | && || > < >> 2>&1",
            "glob * ? [a-z] ~ ~root # not a comment ! history !! !$",
            "EOF",
            "HANDOFF",
            "unicode: café — naïve → ✓ 日本語",
            "\ttabbed\tline",
        ]
        .join("\n")
    }

    #[test]
    fn form_follows_driver_and_kill_switch() {
        assert_eq!(
            HandoffWriteForm::for_driver(CoordinatorDriver::Codex, true),
            HandoffWriteForm::InlineText
        );
        assert_eq!(
            HandoffWriteForm::for_driver(CoordinatorDriver::Codex, false),
            HandoffWriteForm::Stdin
        );
        assert_eq!(
            HandoffWriteForm::for_driver(CoordinatorDriver::Claude, true),
            HandoffWriteForm::Stdin
        );
        assert_eq!(
            HandoffWriteForm::Stdin.command("cred"),
            "boss handoff write --authorization cred -"
        );
        assert!(HandoffWriteForm::Stdin.instructions().is_empty());
        let inline = HandoffWriteForm::InlineText.command("cred");
        assert_eq!(inline, "boss handoff write --authorization cred --text '<handoff>'");
        assert!(HandoffWriteForm::InlineText.instructions().contains("`'\"'\"'`"));
    }

    /// The quoting rule round-trips through the shells a coordinator runs,
    /// byte for byte, for a small and a near-cap body.
    #[test]
    fn quoted_body_round_trips_through_real_shells() {
        let small = adversarial_body();
        let mut large = String::new();
        while large.len() < 16_000 {
            large.push_str(&small);
            large.push('\n');
        }
        large.push_str("end of brief '");
        assert!(
            large.len() <= crate::coordinator_handoff::MAX_HANDOFF_BYTES,
            "{}",
            large.len()
        );
        // `/bin/sh` is in every test's runtime. The hermetic wrapper grants
        // the login shell (zsh, which Codex runs commands through) only to
        // `:codex_handoff_write_live_test`, which runs this test too.
        let mut shells = vec!["/bin/sh".to_owned()];
        if let Some(login_shell) = std::env::var_os("BOSS_TEST_CODEX_LOGIN_SHELL") {
            shells.push(login_shell.to_string_lossy().into_owned());
        }
        for shell in &shells {
            for body in [&small, &large] {
                let script = format!("printf '%s' {}", quote_inline_text(body));
                let output = Command::new(shell)
                    .args(["-f", "-c", &script])
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .output()
                    .expect("run shell");
                assert!(output.status.success(), "{shell}: {:?}", output);
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap(),
                    *body,
                    "{shell} changed the body"
                );
            }
        }
    }

    #[test]
    fn inline_command_is_one_word_per_argument() {
        let command = inline_write_command("cred", "a'b");
        assert_eq!(command, "boss handoff write --authorization cred --text 'a'\"'\"'b'");
    }
}
