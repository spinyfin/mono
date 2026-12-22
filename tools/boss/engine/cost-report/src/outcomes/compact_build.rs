//! Shared CLI/macOS receipt readout; never substitutes use for assignment.
use std::collections::BTreeMap;

use boss_protocol::{CompactBuildUsage, RunToolCalls};

use super::FamilyOutcomeRecord;

pub(super) fn notes(cohorts: &BTreeMap<&str, Vec<&FamilyOutcomeRecord>>) -> Vec<String> {
    cohorts.iter().map(|(arm, families)| {
        let mut usage = CompactBuildUsage::default();
        let mut observed = 0;
        let mut missing = 0;
        let mut used = 0;
        for run in families.iter().flat_map(|family| &family.runs)
            .filter(|run| matches!(run.execution_kind.as_str(),
                "task_implementation" | "chore_implementation" | "revision_implementation")) {
            let receipts = run.tool_calls_json.as_deref()
                .and_then(RunToolCalls::decode_json).and_then(|calls| calls.compact_build);
            if let Some(receipts) = receipts {
                observed += 1;
                used += u64::from(receipts.invocations > 0);
                usage.invocations += receipts.invocations;
                usage.summaries += receipts.summaries;
                usage.fallbacks += receipts.fallbacks;
                usage.log_reads += receipts.log_reads;
            } else {
                missing += 1;
            }
        }
        format!("Compact build actual use ({arm}, eligible implementation kinds; primary stage filed_work): {used} runs used the command; {} invocations, {} summaries, {} original-output fallbacks, {} full-log reads. Receipt coverage: {observed} runs observed, {missing} unknown. Counts come from deduplicated tool-result receipts, not assignment; direct file reads have no receipt. Primary stage tokens include all retries, tool outputs, diagnostic reads and prompt overhead, whether or not a command was used.",
            usage.invocations, usage.summaries, usage.fallbacks, usage.log_reads)
    }).collect()
}
