//! Human-readable slot layout facts for the coordinator instructions.
//!
//! This is the only renderer of that wording: the Rust instructions call it
//! directly and the Swift generator copies its output.

use crate::{BLOCKS, OVERFLOW_CAPACITY, SlotPool, regular_capacity};

/// Slot ranges of the review pool, e.g. `3–6`.
pub fn review_slots() -> String {
    slots(SlotPool::Review, false)
}

/// Every pool's regular slot ranges.
pub fn slot_ranges() -> String {
    let main_indexes = join_ranges(
        BLOCKS
            .iter()
            .filter(|block| block.pool == SlotPool::Main && !block.overflow)
            .map(|block| (block.first_index, block.last_index())),
    );
    format!(
        "interactive {} ({} slots, main workers {main_indexes}), automation {}, review {}, progression {}",
        slots(SlotPool::Main, false),
        regular_capacity(SlotPool::Main),
        slots(SlotPool::Automation, false),
        review_slots(),
        slots(SlotPool::Progression, false),
    )
}

/// How far explicit launches may exceed regular main capacity.
pub fn overflow_launch() -> String {
    format!(
        "uses up to {} main-pool overflow slots ({}) when regular slots are full. A {} overflow launch fails with a limit error.",
        cardinal(OVERFLOW_CAPACITY),
        slots(SlotPool::Main, true),
        ordinal(OVERFLOW_CAPACITY + 1),
    )
}

fn slots(pool: SlotPool, overflow: bool) -> String {
    join_ranges(
        BLOCKS
            .iter()
            .filter(|block| block.pool == pool && block.overflow == overflow)
            .map(|block| (u32::from(block.first_slot), u32::from(block.last_slot()))),
    )
}

/// `a–b`, `a–b and c–d`, `a–b, c–d and e–f`, with adjacent ranges merged.
fn join_ranges(ranges: impl Iterator<Item = (u32, u32)>) -> String {
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (first, last) in ranges {
        match merged.last_mut() {
            Some(previous) if previous.1 + 1 == first => previous.1 = last,
            _ => merged.push((first, last)),
        }
    }
    let parts: Vec<String> = merged.iter().map(|(first, last)| format!("{first}–{last}")).collect();
    match parts.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => parts.concat(),
    }
}

const CARDINALS: [&str; 13] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve",
];
const ORDINALS: [&str; 13] = [
    "zeroth", "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth", "tenth",
    "eleventh", "twelfth",
];

fn cardinal(n: usize) -> String {
    CARDINALS
        .get(n)
        .map_or_else(|| n.to_string(), |word| (*word).to_owned())
}

fn ordinal(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, rest) if rest != 11 => "st",
        (2, rest) if rest != 12 => "nd",
        (3, rest) if rest != 13 => "rd",
        _ => "th",
    };
    ORDINALS
        .get(n)
        .map_or_else(|| format!("{n}{suffix}"), |word| (*word).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_join_as_a_sentence_list() {
        let join = |ranges: &[(u32, u32)]| join_ranges(ranges.iter().copied());
        assert_eq!(join(&[(1, 2)]), "1–2");
        assert_eq!(join(&[(1, 2), (5, 6)]), "1–2 and 5–6");
        assert_eq!(join(&[(1, 2), (5, 6), (9, 10)]), "1–2, 5–6 and 9–10");
        assert_eq!(join(&[(1, 2), (3, 6), (9, 10)]), "1–6 and 9–10");
    }

    #[test]
    fn counts_are_spelled_only_while_short() {
        assert_eq!((cardinal(3), ordinal(4)), ("three".into(), "fourth".into()));
        assert_eq!((cardinal(13), ordinal(13)), ("13".into(), "13th".into()));
        assert_eq!(
            (ordinal(21), ordinal(22), ordinal(23)),
            ("21st".into(), "22nd".into(), "23rd".into())
        );
    }
}
