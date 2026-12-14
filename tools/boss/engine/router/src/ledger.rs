//! Bounded unknown-reading admission. Pure transitions: a prior ledger and
//! a probe observation produce the next ledger. Unchanged or failed probes
//! never renew a consumed slot.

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

    pub fn observe(&self, id: AllowanceId, window: Option<&QuotaWindow>, policy: &CapacityParams) -> Self {
        let mut next = self.clone();
        let Some(window) = window else {
            return next;
        };
        if !matches!(window.status, SampleStatus::Fresh | SampleStatus::Stale) {
            return next;
        }
        let fingerprint = fingerprint(window);
        let Some(entry) = next.entries.get_mut(&id) else {
            next.entries.insert(
                id,
                AdmissionEntry {
                    remaining: 1,
                    in_flight: 0,
                    sample: Some(fingerprint),
                },
            );
            return next;
        };
        if entry.remaining > 0 {
            entry.sample = Some(fingerprint);
            return next;
        }
        if entry.sample.as_ref() == Some(&fingerprint) {
            return next;
        }
        if accounts_for_consumption(entry.sample.as_ref(), &fingerprint, window, policy) {
            *entry = AdmissionEntry {
                remaining: 1,
                in_flight: 0,
                sample: Some(fingerprint),
            };
        } else {
            entry.sample = Some(fingerprint);
        }
        next
    }

    pub fn consume(&self, id: AllowanceId, window: Option<&QuotaWindow>) -> Self {
        let mut next = self.clone();
        next.entries.insert(
            id,
            AdmissionEntry {
                remaining: 0,
                in_flight: 1,
                sample: window.map(fingerprint),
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
    let Some(previous) = previous else {
        return false;
    };
    if current.observed_at_epoch_s <= previous.observed_at_epoch_s {
        return false;
    }
    let used_increased = match (current.credits_used_milli, previous.credits_used_milli) {
        (Some(now), Some(then)) => now > then,
        _ => current.used_bps > previous.used_bps,
    };
    if !used_increased {
        return false;
    }
    let elapsed = current.observed_at_epoch_s.saturating_sub(previous.observed_at_epoch_s);
    elapsed >= policy.admission_observe_secs || window.status == SampleStatus::Fresh && used_increased
}
