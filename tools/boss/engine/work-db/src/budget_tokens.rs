//! Shared display accounting for provider budget periods.

use boss_usage_report::{RunTokens, normalise_run_tokens};

pub(crate) fn display_tokens(driver: &str, tokens: RunTokens) -> (u64, u64) {
    let tokens = normalise_run_tokens(Some(driver), tokens);
    (
        u64::try_from(tokens.known_total()).unwrap_or(0),
        u64::try_from(tokens.cache_read.unwrap_or(0)).unwrap_or(0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gross_input_counts_cached_tokens_once_for_both_budget_drivers() {
        for driver in ["bedrock", "openrouter"] {
            assert_eq!(
                display_tokens(
                    driver,
                    RunTokens {
                        input: Some(100),
                        output: Some(20),
                        cache_creation: Some(10),
                        cache_read: Some(60),
                    }
                ),
                (130, 60),
            );
        }
    }

    #[test]
    fn partial_and_unmeasured_runs_use_only_known_tokens() {
        assert_eq!(display_tokens("bedrock", RunTokens::default()), (0, 0));
        assert_eq!(
            display_tokens(
                "openrouter",
                RunTokens {
                    output: Some(20),
                    cache_read: Some(60),
                    ..RunTokens::default()
                }
            ),
            (80, 60),
        );
    }
}
