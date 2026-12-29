//! Rewrite a brief into text Kiro's composer hands to `UserPromptSubmit`
//! unchanged.
//!
//! Boss admits a Kiro prompt only when the SHA-256 of the text the
//! `boss-UserPromptSubmit` hook receives equals the digest Boss permitted for
//! that turn (`kiro-hook.py`). The permit is computed from the bytes Boss
//! pastes, but kiro-cli 3.8.2 edits a bracketed paste before the hook sees it.
//! Measured against the real CLI with a hook that holds every prompt (so no
//! model turn starts):
//!
//! - CRLF and lone CR become LF.
//! - Escape sequences (CSI, OSC, other ESC-introduced) are removed with their
//!   parameters, and every other C0/C1 control and DEL is dropped.
//! - Tabs expand to spaces at two-column tab stops.
//! - U+2028/U+2029 and format characters such as soft hyphen, zero-width
//!   space, bidi controls and isolates, word joiner and BOM are dropped.
//!   ZWJ, ZWNJ and emoji tag characters survive.
//!
//! A brief carrying any of these (a CRLF review comment, a coloured or
//! tab-indented CI log) reaches the hook with a different digest and is
//! rejected, so the first turn never starts. [`composer_stable`] makes the
//! same kinds of edit before the brief is written. It does not need to copy
//! Kiro's exact output (it drops a few format characters Kiro keeps, and
//! counts tab columns after removing escapes); it needs only to produce text
//! the composer leaves alone, so the pasted bytes, the permit and the hook's
//! view agree.

const TAB_STOP: usize = 2;

/// Format characters (Unicode general category `Cf`) the composer keeps.
fn kept_format_character(c: char) -> bool {
    matches!(c, '\u{200C}' | '\u{200D}' | '\u{E0020}'..='\u{E007F}')
}

/// Unicode general category `Cf` (Unicode 16.0).
fn is_format_character(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{0600}'..='\u{0605}'
            | '\u{061C}'
            | '\u{06DD}'
            | '\u{070F}'
            | '\u{0890}'..='\u{0891}'
            | '\u{08E2}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{110BD}'
            | '\u{110CD}'
            | '\u{13430}'..='\u{1343F}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0001}'
            | '\u{E0020}'..='\u{E007F}'
    )
}

fn dropped(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || (is_format_character(c) && !kept_format_character(c))
}

/// Return `text` in a form Kiro's composer delivers to `UserPromptSubmit`
/// byte for byte. Idempotent. Tabs are intentionally flattened to spaces.
pub fn composer_stable(text: &str) -> String {
    struct Stable {
        out: String,
        column: usize,
        skip_lf: bool,
    }
    impl Stable {
        fn newline(&mut self) {
            self.out.push('\n');
            self.column = 0;
        }
        fn push_visible(&mut self, c: char) {
            if dropped(c) {
                return;
            }
            self.out.push(c);
            self.column += 1;
        }
        fn tab(&mut self) {
            let pad = TAB_STOP - self.column % TAB_STOP;
            self.out.extend(std::iter::repeat_n(' ', pad));
            self.column += pad;
        }
    }
    impl anstyle_parse::Perform for Stable {
        fn print(&mut self, c: char) {
            self.skip_lf = false;
            self.push_visible(c);
        }
        fn execute(&mut self, byte: u8) {
            match byte {
                b'\n' if self.skip_lf => self.skip_lf = false,
                b'\n' => self.newline(),
                b'\r' => {
                    self.skip_lf = true;
                    self.newline();
                }
                b'\t' => {
                    self.skip_lf = false;
                    self.tab();
                }
                _ => self.skip_lf = false,
            }
        }
        fn csi_dispatch(&mut self, _params: &anstyle_parse::Params, _intermediates: &[u8], _ignore: bool, _action: u8) {
            self.skip_lf = false;
        }
        fn osc_dispatch(&mut self, _params: &[&[u8]], _bell_terminated: bool) {
            self.skip_lf = false;
        }
        fn esc_dispatch(&mut self, _intermediates: &[u8], _ignore: bool, _byte: u8) {
            self.skip_lf = false;
        }
    }
    let mut stable = Stable {
        out: String::with_capacity(text.len()),
        column: 0,
        skip_lf: false,
    };
    let mut parser = anstyle_parse::Parser::<anstyle_parse::DefaultCharAccumulator>::new();
    for byte in ansi_bytes_with_apc_as_osc(text) {
        parser.advance(&mut stable, byte);
    }
    stable.out
}

/// Buildkite timestamps are APC (`ESC _ … BEL`). `anstyle-parse` treats APC as
/// ST-terminated, so map the introducer to OSC (`ESC ]`) which BEL closes.
fn ansi_bytes_with_apc_as_osc(text: &str) -> Vec<u8> {
    let mut bytes = text.as_bytes().to_vec();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'_' {
            bytes[i + 1] = b']';
            i += 2;
        } else {
            i += 1;
        }
    }
    bytes
}
