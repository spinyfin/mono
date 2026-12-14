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
                    consumed_at_epoch_s: None,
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
            accounts_for_consumption(
                entry.baselines.get(&window.id),
                &current,
                window,
                entry.consumed_at_epoch_s,
                policy,
            )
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
                consumed_at_epoch_s: None,
            };
        } else {
            // Keep consumption high-water marks across dips and metadata changes.
            // Missing reset metadata can be seeded without renewing admission.
            for window in readable {
                if window.status != SampleStatus::Fresh {
                    continue;
                }
                let current = fingerprint(window);
                match entry.baselines.get_mut(&window.id) {
                    None => {
                        entry.baselines.insert(window.id.clone(), current);
                    }
                    Some(previous) => {
                        if !credits_comparable(previous, &current) {
                            previous.credits_used_milli = current.credits_used_milli;
                            previous.used_bps = previous.used_bps.max(current.used_bps);
                        }
                        if previous.resets_at_epoch_s.is_none() {
                            previous.resets_at_epoch_s = current.resets_at_epoch_s;
                        }
                        if previous.resets_at_date.is_none() {
                            previous.resets_at_date = current.resets_at_date;
                        }
                    }
                }
            }
        }
        next
    }

    pub fn consume(&self, id: AllowanceId, windows: &[&QuotaWindow], now_epoch_s: i64) -> Self {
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
                consumed_at_epoch_s: Some(now_epoch_s),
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
        resets_at_epoch_s: window.resets_at_epoch_s,
        resets_at_date: window.resets_at_date.clone(),
    }
}

fn period_changed(previous: &SampleFingerprint, current: &SampleFingerprint) -> bool {
    let epoch_advanced = match (previous.resets_at_epoch_s, current.resets_at_epoch_s) {
        (Some(then), Some(now)) => now > then && then <= current.observed_at_epoch_s,
        _ => false,
    };
    let date_advanced = match (&previous.resets_at_date, &current.resets_at_date) {
        (Some(then), Some(now)) => now > then,
        _ => false,
    };
    epoch_advanced || date_advanced
}

fn credits_comparable(previous: &SampleFingerprint, current: &SampleFingerprint) -> bool {
    previous.credits_used_milli.is_some() == current.credits_used_milli.is_some()
}

fn accounts_for_consumption(
    previous: Option<&SampleFingerprint>,
    current: &SampleFingerprint,
    window: &QuotaWindow,
    consumed_at_epoch_s: Option<i64>,
    policy: &CapacityParams,
) -> bool {
    if window.status != SampleStatus::Fresh {
        return false;
    }
    let Some(previous) = previous else {
        return false;
    };
    let start = consumed_at_epoch_s.unwrap_or(previous.observed_at_epoch_s);
    if current.observed_at_epoch_s < start.saturating_add(policy.admission_observe_secs) {
        return false;
    }
    if period_changed(previous, current) {
        return true;
    }
    match (current.credits_used_milli, previous.credits_used_milli) {
        (Some(now), Some(then)) => now > then,
        (None, None) => current.used_bps > previous.used_bps,
        _ => false,
    }
}
