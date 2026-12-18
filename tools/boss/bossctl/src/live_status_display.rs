use boss_protocol::{LiveStatusDebugReport, LiveStatusSlotDebug};

pub(crate) fn print_live_status_debug_human(report: &LiveStatusDebugReport) {
    println!("live-status pipeline debug");
    println!("  engine_version:             {}", report.engine_version);
    println!(
        "  engine_build_sha:           {}{}",
        report.engine_build_sha,
        if report.engine_build_dirty { " (dirty)" } else { "" },
    );
    println!("  engine_build_time:          {}", report.engine_build_time);
    println!("  engine_binary_fingerprint:  {}", report.engine_binary_fingerprint,);
    println!("  engine_process_started_at:  {}", report.engine_process_started_at,);
    println!(
        "  anthropic_api_key_present:  {}",
        if report.anthropic_api_key_present {
            "yes"
        } else {
            "NO (summarizer cannot succeed)"
        },
    );
    println!("  tracked_slots:              {}", report.tracked_slot_count);
    println!("  disabled_slots:             {}", report.disabled_slot_count);
    if let Some(reenqueue) = &report.review_guide_reenqueue {
        println!(
            "  review_guides_reenqueued:   {} after a build change (build {})",
            reenqueue.count, reenqueue.build,
        );
        for pr_url in &reenqueue.pr_urls {
            println!("    {pr_url}");
        }
    }
    println!();
    print_dispatcher_stats(&report.dispatcher_stats);
    if report.slots.is_empty() {
        println!("  (no slots tracked)");
        return;
    }
    println!();
    for slot in &report.slots {
        print_live_status_slot_debug(slot);
    }
}

fn print_dispatcher_stats(stats: &boss_protocol::DispatcherStatsReport) {
    println!("dispatcher stats");
    println!(
        "  hook_events_total:                          {}",
        stats.hook_events_total
    );
    println!(
        "  hook_events_dropped_missing_run_id:         {}",
        stats.hook_events_dropped_missing_run_id,
    );
    println!(
        "  hook_events_with_transcript_path_in_payload:    {}",
        stats.hook_events_with_transcript_path_in_payload,
    );
    println!(
        "  hook_events_without_transcript_path_in_payload: {}",
        stats.hook_events_without_transcript_path_in_payload,
    );
    println!(
        "  transcript_path_persist_updated:             {}",
        stats.transcript_path_persist_updated,
    );
    println!(
        "  transcript_path_persist_noop:                {}",
        stats.transcript_path_persist_noop,
    );
    println!(
        "  transcript_path_persist_row_missing:         {}",
        stats.transcript_path_persist_row_missing,
    );
    println!(
        "  transcript_path_persist_err:                 {}",
        stats.transcript_path_persist_err,
    );
    println!(
        "  transcript_path_persist_from_cache:          {}",
        stats.transcript_path_persist_from_cache,
    );
    match (
        stats.last_hook_kind.as_deref(),
        stats.last_hook_run_id.as_deref(),
        stats.last_hook_at.as_deref(),
    ) {
        (Some(kind), Some(run_id), Some(at)) => {
            println!("  last_hook: {kind} for {run_id} @ {at}");
        }
        _ => println!("  last_hook: (no hook events dispatched yet)"),
    }
}

fn print_live_status_slot_debug(slot: &LiveStatusSlotDebug) {
    println!("slot {}", slot.slot_id);
    println!(
        "  task_running:        {}",
        if slot.task_running {
            "yes"
        } else {
            "no (notifies will drop)"
        },
    );
    println!("  disabled:            {}", if slot.disabled { "yes" } else { "no" },);
    println!(
        "  transcript_path:     {}",
        slot.transcript_path
            .as_deref()
            .unwrap_or("(unset — work_runs.transcript_path is NULL)"),
    );
    match (&slot.last_trigger_kind, &slot.last_trigger_at) {
        (Some(kind), Some(at)) => {
            println!("  last_trigger:        {kind} @ {at} (any source)");
        }
        _ => println!("  last_trigger:        (none yet)"),
    }
    match (&slot.last_real_trigger_kind, &slot.last_real_trigger_at) {
        (Some(kind), Some(at)) => {
            println!("  last_real_trigger:   {kind} @ {at} (from real hook fan-out)");
        }
        _ => println!("  last_real_trigger:   (none yet — no hook ever reached the slot loop)"),
    }
    match &slot.last_synthetic_trigger_at {
        Some(at) => println!("  last_synthetic:      timer-floor fired @ {at}"),
        None => println!("  last_synthetic:      (timer floor has not fired)"),
    }
    match (&slot.last_outcome_tag, &slot.last_outcome_at) {
        (Some(tag), Some(at)) => {
            println!("  last_outcome:        {tag} @ {at}");
            if let Some(detail) = &slot.last_outcome_detail {
                println!("    detail:            {detail}");
            }
        }
        _ => println!("  last_outcome:        (no summarizer attempt yet)"),
    }
    match (&slot.last_success_at, &slot.last_success_text) {
        (Some(at), Some(text)) => {
            println!("  last_success:        {at}");
            println!("    text:              {text}");
        }
        _ => println!("  last_success:        (no successful summary yet)"),
    }
    if let Some(bytes) = slot.last_redacted_bytes {
        println!("  last_redacted_bytes: {bytes}");
    }
    println!();
}
