//! Shared text rendering for the online and offline Boss control commands.

use boss_protocol::DispatchFocusState;

/// Human-readable lines for a focus state, shared by every surface that
/// prints it (`focus show`, `dispatch state`, `state`).
pub fn focus_lines(focus: &DispatchFocusState) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(err) = &focus.restore_error {
        lines.push(format!(
            "WARNING: the persisted focus set could not be loaded at engine start, so dispatch started \
             unrestricted ({err}). Re-apply it with `bossctl dispatch focus set`."
        ));
    }
    if !focus.active {
        lines.push("focus: off — every project and product is in scope".to_owned());
        return lines;
    }
    lines.push(format!(
        "focus: on — automatic dispatch is restricted to {} target(s); rows outside it are held with reason `{}`",
        focus.targets.len(),
        boss_protocol::DISPATCH_WAIT_REASON_FOCUS_MODE,
    ));
    for target in &focus.targets {
        let short = target.short_id.map(|n| format!("P{n} ")).unwrap_or_default();
        let name = if target.name.is_empty() {
            "(no longer exists)"
        } else {
            target.name.as_str()
        };
        lines.push(format!("  {} {short}{name} ({})", target.kind.as_str(), target.id));
    }
    lines.push(format!("  held by focus: {} ready execution(s)", focus.held_count));
    lines
}

/// Format a non-negative duration in seconds as a single largest unit bucket
/// (`s`, `m`, `h`, or `d`). Negative values are clamped to `0s`.
pub fn format_compact_duration(elapsed_secs: i64) -> String {
    let secs = elapsed_secs.max(0);
    if secs >= 86_400 {
        format!("{}d", secs / 86_400)
    } else if secs >= 3_600 {
        format!("{}h", secs / 3_600)
    } else if secs >= 60 {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[cfg(test)]
mod tests {
    use super::format_compact_duration;

    #[test]
    fn formats_seconds_minutes_hours_days_and_clamps_negatives() {
        assert_eq!(format_compact_duration(-10), "0s");
        assert_eq!(format_compact_duration(0), "0s");
        assert_eq!(format_compact_duration(59), "59s");
        assert_eq!(format_compact_duration(60), "1m");
        assert_eq!(format_compact_duration(3_599), "59m");
        assert_eq!(format_compact_duration(3_600), "1h");
        assert_eq!(format_compact_duration(86_399), "23h");
        assert_eq!(format_compact_duration(86_400), "1d");
        assert_eq!(format_compact_duration(12 * 86_400), "12d");
    }
}
