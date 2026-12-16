//! The `tool_class` breakdown: a run's recorded tokens by the tool-call class
//! that caused each model round.
//!
//! Capture attributes rounds; this reconciles them with the run's recorded
//! total, so every breakdown adds up to the token figure printed beside it and
//! whatever was not attributed is named rather than spread over the classes.

use boss_protocol::{RoundTokens, RunToolCalls, ToolClassBreakdown};

use crate::RunTokens;
use crate::classify::RunFacts;

/// Break `tokens` (already normalised to net input) down by tool-call class.
/// `None` for a run with no recorded tokens.
///
/// Attribution that exceeds the run's own total in any token class contradicts
/// it, so none of it is used and the whole run is unattributed.
pub fn tool_class_breakdown(
    tokens: RunTokens,
    rounds: Option<i64>,
    tool_calls: Option<&RunToolCalls>,
) -> Option<ToolClassBreakdown> {
    if !tokens.is_measured() {
        return None;
    }
    let recorded = RoundTokens {
        rounds: rounds.unwrap_or(0),
        input: tokens.input.unwrap_or(0),
        output: tokens.output.unwrap_or(0),
        cache_creation: tokens.cache_creation.unwrap_or(0),
        cache_read: tokens.cache_read.unwrap_or(0),
    };
    let attributed = tool_calls
        .and_then(|calls| calls.round_tokens.as_ref())
        .map(|rounds| (rounds, rounds.attributed()))
        .filter(|(_, sum)| sum.rounds > 0 && sum.tokens_fit_within(&recorded));
    let Some((by_round, sum)) = attributed else {
        return Some(ToolClassBreakdown {
            unattributed: recorded,
            runs_unattributed: 1,
            ..Default::default()
        });
    };
    let rest = recorded.remainder(&sum);
    Some(ToolClassBreakdown {
        by_class: by_round.by_class.clone(),
        no_tool_call: by_round.no_tool_call,
        // A round the run counted but that carried no usage has no tokens to report.
        unattributed: if rest.total() > 0 { rest } else { RoundTokens::default() },
        runs_attributed: 1,
        runs_unattributed: 0,
    })
}

/// [`tool_class_breakdown`] of one classified run.
pub(crate) fn run_tool_class(facts: &RunFacts<'_>) -> Option<ToolClassBreakdown> {
    tool_class_breakdown(facts.sample().tokens, facts.rec.rounds, facts.tool_calls.as_ref())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use boss_protocol::{ToolCallClass, ToolClassTokens};

    use super::*;

    fn tokens(input: i64, output: i64, cache_read: i64) -> RunTokens {
        RunTokens {
            input: Some(input),
            output: Some(output),
            cache_creation: None,
            cache_read: Some(cache_read),
        }
    }

    fn round(rounds: i64, input: i64, output: i64, cache_read: i64) -> RoundTokens {
        RoundTokens {
            rounds,
            input,
            output,
            cache_creation: 0,
            cache_read,
        }
    }

    fn calls(poll: RoundTokens, no_tool_call: RoundTokens) -> RunToolCalls {
        RunToolCalls {
            round_tokens: Some(ToolClassTokens {
                by_class: BTreeMap::from([(ToolCallClass::Poll, poll)]),
                no_tool_call,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn the_breakdown_adds_up_to_the_recorded_total() {
        let run = tokens(100, 50, 1_000);
        let calls = calls(round(2, 60, 20, 900), round(1, 30, 10, 0));
        let breakdown = tool_class_breakdown(run, Some(4), Some(&calls)).unwrap();
        assert_eq!(breakdown.unattributed, round(1, 10, 20, 100));
        assert_eq!(breakdown.total_tokens(), run.known_total());
        assert_eq!((breakdown.runs_attributed, breakdown.runs_unattributed), (1, 0));
    }

    #[test]
    fn attribution_larger_than_the_run_is_discarded_whole() {
        let run = tokens(100, 50, 1_000);
        let calls = calls(round(2, 60, 20, 1_001), RoundTokens::default());
        let breakdown = tool_class_breakdown(run, Some(2), Some(&calls)).unwrap();
        assert!(breakdown.by_class.is_empty());
        assert_eq!(breakdown.unattributed, round(2, 100, 50, 1_000));
        assert_eq!((breakdown.runs_attributed, breakdown.runs_unattributed), (0, 1));
    }

    #[test]
    fn a_run_without_round_tokens_is_unattributed_and_one_without_tokens_is_absent() {
        let run = tokens(7, 2, 3);
        for calls in [None, Some(RunToolCalls::default())] {
            let breakdown = tool_class_breakdown(run, None, calls.as_ref()).unwrap();
            assert_eq!(breakdown.unattributed, round(0, 7, 2, 3));
            assert_eq!(breakdown.runs_unattributed, 1);
        }
        assert_eq!(tool_class_breakdown(RunTokens::default(), Some(3), None), None);
    }
}
