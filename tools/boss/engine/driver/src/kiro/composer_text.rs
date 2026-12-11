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

use std::iter::Peekable;
use std::str::Chars;

const ESC: char = '\u{1b}';
const BEL: char = '\u{07}';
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
    let mut out = String::with_capacity(text.len());
    let mut column = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' | '\n' => {
                if c == '\r' {
                    chars.next_if_eq(&'\n');
                }
                out.push('\n');
                column = 0;
            }
            ESC => skip_escape_sequence(&mut chars),
            '\t' => {
                let pad = TAB_STOP - column % TAB_STOP;
                out.extend(std::iter::repeat_n(' ', pad));
                column += pad;
            }
            c if dropped(c) => {}
            c => {
                out.push(c);
                column += 1;
            }
        }
    }
    out
}

/// Consume the rest of an escape sequence whose ESC was already read. A
/// character that cannot continue a sequence is left for the caller.
fn skip_escape_sequence(chars: &mut Peekable<Chars<'_>>) {
    let Some(&introducer) = chars.peek() else {
        return;
    };
    match introducer {
        '[' => {
            chars.next();
            while chars.next_if(|c| ('\u{20}'..='\u{3f}').contains(c)).is_some() {}
            chars.next_if(|c| ('\u{40}'..='\u{7e}').contains(c));
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            chars.next();
            // String sequences end at ST (ESC \); OSC also ends at BEL.
            while let Some(c) = chars.next() {
                if c == BEL && introducer == ']' {
                    break;
                }
                if c == ESC && chars.next_if_eq(&'\\').is_some() {
                    break;
                }
            }
        }
        _ => {
            while chars.next_if(|c| ('\u{20}'..='\u{2f}').contains(c)).is_some() {}
            chars.next_if(|c| ('\u{30}'..='\u{7e}').contains(c));
        }
    }
}
