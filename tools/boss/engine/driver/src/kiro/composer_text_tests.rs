//! `composer_stable` against kiro-cli 3.8.2's measured paste rewriting.

use super::composer_text::composer_stable;

/// Pasted text and what kiro-cli 3.8.2 handed `UserPromptSubmit`, recorded
/// from the real CLI with a hook that held every prompt.
const MEASURED_REWRITES: &[(&str, &str)] = &[
    (
        "probe three\r\nsecond line\r\nthird line",
        "probe three\nsecond line\nthird line",
    ),
    ("probe four\rsecond line", "probe four\nsecond line"),
    ("probe m\r\n\r\nend", "probe m\n\nend"),
    ("probe five\tcolumn\tcolumn", "probe five  column  column"),
    (
        "probe a\n\tindented\n\t\tdouble\nx\ty",
        "probe a\n  indented\n    double\nx y",
    ),
    ("probe b  \t  mixed\tend", "probe b     mixed end"),
    ("probe six \u{1b}[31mred\u{1b}[0m done", "probe six red done"),
    ("probe f \u{1b}[2K\u{1b}[1;5H\u{1b}[?25l moved", "probe f  moved"),
    (
        "probe e osc \u{1b}]0;title\u{07} after \u{1b}]8;;http://x\u{1b}\\link\u{1b}]8;;\u{1b}\\ end",
        "probe e osc  after link end",
    ),
    ("probe c lone esc \u{1b} end", "probe c lone esc nd"),
    (
        "probe d esc-letter \u{1b}M after \u{1b}7 save",
        "probe d esc-letter  after  save",
    ),
    (
        "probe seven bell\u{07} bs\u{08} vt\u{0b} ff\u{0c} end",
        "probe seven bell bs vt ff end",
    ),
    ("probe l nul\u{0} end", "probe l nul end"),
    ("probe twelve del\u{7f} end", "probe twelve del end"),
    ("probe g nel\u{85} csi\u{9b}31m c1end", "probe g nel csi31m c1end"),
    (
        "probe h zwsp\u{200b} zwj\u{200d} zwnj\u{200c} bom\u{feff} end",
        "probe h zwsp zwj\u{200d} zwnj\u{200c} bom end",
    ),
    (
        "probe i rlo\u{202e} lro\u{202d} lrm\u{200e} end",
        "probe i rlo lro lrm end",
    ),
    (
        "probe p wj\u{2060} isolate\u{2066}x\u{2069} alm\u{061c} end",
        "probe p wj isolatex alm end",
    ),
    ("probe ten\u{a0}nbsp \u{2028}ls \u{2029}ps", "probe ten\u{a0}nbsp ls ps"),
    ("soft\u{ad}hyphen", "softhyphen"),
];

/// Text kiro-cli 3.8.2 delivered unchanged.
const MEASURED_UNCHANGED: &[&str] = &[
    "probe two\nsecond line\nthird line",
    "probe eleven\n\n\n\nafter blanks",
    "probe nine \u{2014} \u{2192} \u{201c}curly\u{201d} \u{1F600} e\u{301}",
    "probe o ideo\u{3000}space en\u{2002}space thin\u{2009} end",
    "probe q flag \u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F} end",
    "probe r pua\u{e000} pua2\u{f8ff} spua\u{F0000} end",
    "probe s nonchar\u{fffe} \u{ffff} \u{fdd0} end",
    "probe u obj\u{fffc} vs\u{E0100} comb a\u{301}\u{302} start",
    "repl\u{fffd} vs16\u{2764}\u{fe0f} cjk\u{4e2d}\u{6587} full\u{ff21} emoji\u{1F468}\u{200d}\u{1F469}",
];

#[test]
fn matches_the_composer_rewrites_measured_on_kiro_cli() {
    for (pasted, delivered) in MEASURED_REWRITES {
        assert_eq!(composer_stable(pasted), *delivered, "pasted {pasted:?}");
    }
}

#[test]
fn leaves_text_the_composer_delivered_unchanged_alone() {
    for text in MEASURED_UNCHANGED {
        assert_eq!(composer_stable(text), *text);
    }
}

#[test]
fn output_is_a_fixed_point_with_no_tabs_carriage_returns_or_escapes() {
    // A tab-indented, coloured CI log with CRLF line ends, the shape of
    // failure output quoted into a revision brief.
    let ci_log = "CI failed\r\n\u{1b}[0m\u{1b}[1;31mERROR\u{1b}[0m: //tools:foo FAILED in 12.3s\r\n\
                  \t\u{1b}[32mPASSED\u{1b}[0m\ttest_a\r\n\u{1b}]1337;SetMark\u{07}\u{1b}(B\u{1b}=done\r\n";
    let stable = composer_stable(ci_log);
    assert_eq!(
        stable,
        "CI failed\nERROR: //tools:foo FAILED in 12.3s\n  PASSED  test_a\ndone\n"
    );
    for pasted in MEASURED_REWRITES.iter().map(|(pasted, _)| *pasted).chain([ci_log]) {
        let once = composer_stable(pasted);
        assert_eq!(composer_stable(&once), once, "not idempotent for {pasted:?}");
        assert!(
            !once.contains(['\t', '\r', '\u{1b}']),
            "composer would still rewrite {once:?}"
        );
    }
}

#[test]
fn strips_bel_terminated_apc_sequences() {
    let once = composer_stable("probe bk \u{1b}_bk;t=1792517979290\u{07}next");
    assert_eq!(once, "probe bk next");
    assert_eq!(composer_stable(&once), once);
}

#[test]
fn escape_sequence_between_cr_and_lf_preserves_both_line_breaks() {
    assert_eq!(composer_stable("a\r\u{1b}[K\nb"), "a\n\nb");
    assert_eq!(composer_stable("a\r\u{1b}]0;title\u{07}\nb"), "a\n\nb");
    assert_eq!(composer_stable("a\r\u{1b}M\nb"), "a\n\nb");
}

#[test]
fn adversarial_escape_sequences_are_idempotent() {
    for text in [
        "nested \u{1b}\u{1b}[31mred",
        "split \u{1b}\u{200b}[31mred",
        "unterminated \u{1b}]0;title",
        "unterminated \u{1b}]0;title\u{1b}",
        "incomplete \u{1b}[31",
        "lone \u{1b}",
        "controls \u{1b}\u{0}[31m\tend",
        "nested OSC \u{1b}]title\u{1b}]other\u{07}end",
    ] {
        let once = composer_stable(text);
        assert_eq!(composer_stable(&once), once, "not idempotent for {text:?}");
        assert!(!once.contains(['\t', '\r', '\u{1b}']), "{once:?}");
    }
}
