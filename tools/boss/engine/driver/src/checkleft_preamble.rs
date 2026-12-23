/// The checkleft sentence shared by every driver's `agent_rules_preamble`
/// (see [`crate::AgentDriver::agent_rules_preamble`]). `bin/checkleft` only exists
/// in a workspace whose `REPOBIN.toml` declares checkleft; a repo that
/// doesn't must not be told to run a path that isn't there.
pub fn checkleft_preamble_sentence(checkleft_pinned: bool) -> &'static str {
    if checkleft_pinned {
        "For ordinary pre-push validation, run `bin/checkleft run` with no flags; use\n\
         `bin/checkleft --all` only in CI, when modifying checkleft itself, or with a\n\
         strong stated justification."
    } else {
        "For ordinary pre-push validation, run this repository's sanctioned checkleft\n\
         entry point with no flags (whatever `checkleft` resolves to on PATH here); use\n\
         its all-checks mode only in CI, when modifying checkleft itself, or with a\n\
         strong stated justification."
    }
}

/// [`checkleft_preamble_sentence`] with the `ci_as_checkleft` option applied.
/// When `skip_prepush_checkleft_gate` is `false`, returns the control sentence
/// byte-for-byte. When `true`, instructs the worker not to run a pre-push
/// `checkleft run` (CI enforces checkleft on every push; individual checks may
/// still be run locally while fixing a specific lint failure).
pub fn checkleft_preamble_sentence_for_options(
    checkleft_pinned: bool,
    skip_prepush_checkleft_gate: bool,
) -> &'static str {
    if !skip_prepush_checkleft_gate {
        return checkleft_preamble_sentence(checkleft_pinned);
    }
    if checkleft_pinned {
        "Do NOT run a pre-push `bin/checkleft run` before pushing: CI runs checkleft\n\
         on every push for this run. Check CI after pushing, behind `propose wait`, and fix any checkleft\n\
         failures in the same session; you may still run individual checks locally\n\
         while fixing a specific lint failure (use `bin/checkleft --all` only when\n\
         modifying checkleft itself or with a strong stated justification)."
    } else {
        "Do NOT run a pre-push `checkleft run` before pushing: CI runs checkleft on\n\
         every push for this run. Check CI after pushing, behind `propose wait`, and fix any checkleft\n\
         failures in the same session; you may still run individual checks locally\n\
         while fixing a specific lint failure (use its all-checks mode only when\n\
         modifying checkleft itself or with a strong stated justification)."
    }
}

/// Render the CI instruction using the same waiting policy as the driver.
pub(crate) fn checkleft_preamble_for_launch(checkleft_pinned: bool, options: &crate::LaunchOptions) -> String {
    let sentence = checkleft_preamble_sentence_for_options(checkleft_pinned, options.skip_prepush_checkleft_gate);
    if options.disable_native_command_waiting {
        sentence.to_owned()
    } else {
        sentence.replace(
            "Check CI after pushing, behind `propose wait`,",
            "Check CI after pushing with `\"$BOSS_BIN\" pr checks --wait`,",
        )
    }
}
