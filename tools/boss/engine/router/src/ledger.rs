//! Bounded unknown-reading admission. Pure transitions: a prior ledger and
//! probe observations produce the next ledger. Unchanged, downward, stale, or
//! failed probes never renew a consumed slot.

use std::collections::BTreeMap;

use crate::{
    AdmissionEntry, AllowanceId, BoundedAdmissionLedger, CapacityParams, QuotaWindow, SampleFingerprint, SampleStatus,
};

impl BoundedAdmissionLedger {
    pub fn available(&self, id: AllowanceId, running: u32) -> bool {
        if running > 0 {
            return false;
        }
        match self.entries.get(&id) {
            None => true,
            Some(entry) => entry.remaining > 0 && entry.in_flight == 0,
        }
    }

    pub fn observe(&self, id: AllowanceId, windows: &[&QuotaWindow], policy: &CapacityParams) -> Self {
        let mut next = self.clone();
        let readable: Vec<&QuotaWindow> = windows
            .iter()
            .copied()
            .filter(|window| matches!(window.status, SampleStatus::Fresh | SampleStatus::Stale))
            .collect();
        if readable.is_empty() {
            return next;
        }
        let Some(entry) = next.entries.get_mut(&id) else {
            let baselines = readable
                .iter()
                .map(|window| (window.id.clone(), fingerprint(window)))
                .collect();
            next.entries.insert(
                id,
                AdmissionEntry {
                    remaining: 1,
                    in_flight: 0,
                    baselines,
                },
            );
            return next;
        };
        if entry.remaining > 0 {
            for window in readable {
                entry.baselines.insert(window.id.clone(), fingerprint(window));
            }
            return next;
        }
        let renewed = readable.iter().any(|window| {
            let current = fingerprint(window);
            accounts_for_consumption(entry.baselines.get(&window.id), &current, window, policy)
        });
        if renewed {
            let mut baselines = entry.baselines.clone();
            for window in readable {
                baselines.insert(window.id.clone(), fingerprint(window));
            }
            *entry = AdmissionEntry {
                remaining: 1,
                in_flight: 0,
                baselines,
            };
        } else {
            // Preserve existing consumption baselines so a downward dip or
            // non-qualifying reading cannot lower the baseline and trigger a
            // spurious renewal on rebound. Only seed a baseline for a window
            // that had none at consumption time.
            for window in readable {
                if window.status == SampleStatus::Fresh {
                    entry
                        .baselines
                        .entry(window.id.clone())
                        .or_insert_with(|| fingerprint(window));
                }
            }
        }
        next
    }

    pub fn consume(&self, id: AllowanceId, windows: &[&QuotaWindow]) -> Self {
        let mut next = self.clone();
        let mut baselines: BTreeMap<String, SampleFingerprint> = self
            .entries
            .get(&id)
            .map(|entry| entry.baselines.clone())
            .unwrap_or_default();
        for window in windows {
            if matches!(window.status, SampleStatus::Fresh | SampleStatus::Stale) {
                baselines.insert(window.id.clone(), fingerprint(window));
            }
        }
        next.entries.insert(
            id,
            AdmissionEntry {
                remaining: 0,
                in_flight: 1,
                baselines,
            },
        );
        next
    }
}

fn fingerprint(window: &QuotaWindow) -> SampleFingerprint {
    SampleFingerprint {
        observed_at_epoch_s: window.observed_at_epoch_s,
        used_bps: window.used_bps,
        credits_used_milli: window.credits_used_milli,
    }
}

fn accounts_for_consumption(
    previous: Option<&SampleFingerprint>,
    current: &SampleFingerprint,
    window: &QuotaWindow,
    policy: &CapacityParams,
) -> bool {
    if window.status != SampleStatus::Fresh {
        return false;
    }
    let Some(previous) = previous else {
        return false;
    };
    if current.observed_at_epoch_s <= previous.observed_at_epoch_s {
        return false;
    }
    let elapsed = current.observed_at_epoch_s.saturating_sub(previous.observed_at_epoch_s);
    if elapsed < policy.admission_observe_secs {
        return false;
    }
    match (current.credits_used_milli, previous.credits_used_milli) {
        (Some(now), Some(then)) => now > then,
        (None, None) => current.used_bps > previous.used_bps,
        _ => false,
    }
}
