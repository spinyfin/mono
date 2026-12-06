//! Self-contained leaf utilities extracted from `boss-engine` (engine/core).
//!
//! These are small, pure, dependency-light helpers with no reference back to
//! the rest of the engine. They live in their own crate so that changes to
//! the ~220k-line `engine/core` monolith do not force them to recompile, and
//! vice versa. The dependency edge is strictly one-directional: `engine/core`
//! depends on `boss_engine_utils`, never the reverse.

pub mod claude_limit;
pub mod duration;
pub mod env_parse;
pub mod epoch_time;
pub mod format_local;
pub mod heap_future;
pub mod host;
pub mod iso8601;
pub mod json_extract;
pub mod local_time;
pub mod notes_fence;
pub mod process_args;
pub mod quoted_field;
pub mod reset_time;
pub mod string_clip;
pub mod thread_cpu;
pub mod token;

pub mod atomic_blob;

/// Match an HTTP status code at provider-message token boundaries.
pub fn has_status_token(lower: &str, code: &str) -> bool {
    lower
        .split(|c: char| {
            c.is_ascii_whitespace()
                || matches!(c, ':' | ',' | '.' | ';' | '=' | '"' | '[' | ']' | '{' | '}' | '(' | ')')
        })
        .any(|word| word == code)
}
