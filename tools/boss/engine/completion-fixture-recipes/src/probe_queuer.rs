//! Probe-queue recorder.

/// `RecordingProbeQueuer`.
///
/// Requires in scope: `ProbeQueuer`, `NudgeDelivery`; the expanding crate
/// depends on `bon`.
#[macro_export]
macro_rules! recording_probe_queuer {
    () => {
        #[derive(Default, bon::Builder)]
        #[builder(on(String, into))]
        struct RecordingProbeFlags {
            /// The pending nudge has been written and is waiting for its turn, rather
            /// than sitting in the queue, so it cannot be withdrawn.
            nudge_in_flight: std::sync::atomic::AtomicBool,
            /// When set, a queued turn-boundary ask stays pending until the test
            /// clears it, so later sweeps retry delivery instead of charging a new
            /// strike.
            hold_pending_turn_boundary: std::sync::atomic::AtomicBool,
            pending_turn_boundary: std::sync::atomic::AtomicBool,
            pending_without_turn_boundary: std::sync::atomic::AtomicBool,
            /// When set, a question asked without a turn boundary is refused, as the
            /// adapter does while another probe is still queued or in flight.
            refuse_without_turn_boundary: std::sync::atomic::AtomicBool,
            /// Questions asked through [`ProbeQueuer::queue_probe_without_turn_boundary`],
            /// whether or not they were accepted.
            without_turn_boundary_asks: std::sync::atomic::AtomicUsize,
        }

        #[derive(Default, bon::Builder)]
        pub struct RecordingProbeQueuer {
            #[builder(default)]
            pub calls: std::sync::Mutex<Vec<(String, String)>>,
            #[builder(default)]
            pub clear_calls: std::sync::Mutex<Vec<String>>,
            #[builder(default)]
            pub clear_details: std::sync::Mutex<Vec<(String, String)>>,
            #[builder(default)]
            pub provider_limit_drop_calls: std::sync::Mutex<Vec<(String, String)>>,
            #[builder(default)]
            pub deliver_calls: std::sync::Mutex<Vec<String>>,
            #[builder(default)]
            pub recheck_expired_wait_calls: std::sync::Mutex<Vec<String>>,
            /// What [`ProbeQueuer::nudge_delivery`] answers. `None` is the trait
            /// default (`Settled`): every nudge arrived.
            #[builder(default)]
            pub delivery: std::sync::Mutex<Option<NudgeDelivery>>,
            #[builder(skip)]
            flags: RecordingProbeFlags,
        }

        impl ProbeQueuer for RecordingProbeQueuer {
            fn recheck_expired_wait(&self, run_id: &str) {
                self.recheck_expired_wait_calls
                    .lock()
                    .unwrap()
                    .push(run_id.to_owned());
            }

            fn queue_probe_at_turn_boundary(&self, run_id: &str, text: &str) -> bool {
                if self
                    .flags
                    .hold_pending_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
                    && self
                        .flags
                        .pending_turn_boundary
                        .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return false;
                }
                self.queue_probe(run_id, text);
                if self
                    .flags
                    .hold_pending_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    self.flags
                        .pending_turn_boundary
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                true
            }

            fn can_queue_turn_boundary_probe(&self, _run_id: &str) -> bool {
                !self
                    .flags
                    .pending_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
            }

            fn queue_probe_without_turn_boundary(&self, run_id: &str, text: &str) -> bool {
                self.flags
                    .without_turn_boundary_asks
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self
                    .flags
                    .refuse_without_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return false;
                }
                self.queue_probe(run_id, text);
                if matches!(self.nudge_delivery(run_id), NudgeDelivery::Pending { .. }) {
                    self.flags
                        .pending_without_turn_boundary
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                }
                true
            }

            fn retry_probe_without_turn_boundary(&self, run_id: &str) {
                if self
                    .flags
                    .pending_without_turn_boundary
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                {
                    self.deliver_calls.lock().unwrap().push(run_id.to_owned());
                    self.set_delivery(NudgeDelivery::Settled);
                }
            }

            fn clear_pending_declaration_probes(&self, run_id: &str, reason: &str) -> bool {
                let boundary = self.clear_pending_turn_boundary_probes(run_id, reason);
                let without_boundary = self
                    .flags
                    .pending_without_turn_boundary
                    .swap(false, std::sync::atomic::Ordering::SeqCst);
                if without_boundary {
                    self.set_delivery(NudgeDelivery::Withdrawn {
                        nudge_id: run_id.to_owned(),
                    });
                }
                boundary || without_boundary
            }

            fn has_pending_turn_boundary_probe(&self, _run_id: &str) -> bool {
                self.flags
                    .pending_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
            }

            fn retry_pending_turn_boundary_probe(&self, run_id: &str) {
                if self
                    .flags
                    .pending_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    self.deliver_calls
                        .lock()
                        .expect("RecordingProbeQueuer mutex poisoned")
                        .push(run_id.to_owned());
                }
            }

            fn clear_pending_turn_boundary_probes(&self, run_id: &str, _reason: &str) -> bool {
                if !self
                    .flags
                    .pending_turn_boundary
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return false;
                }
                self.flags
                    .pending_turn_boundary
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                self.clear_calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .push(run_id.to_owned());
                true
            }

            fn queue_probe(&self, run_id: &str, text: &str) {
                self.calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .push((run_id.to_owned(), text.to_owned()));
            }

            fn clear_pending_probes(&self, run_id: &str, reason: &str) {
                self.clear_calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .push(run_id.to_owned());
                self.clear_details
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .push((run_id.to_owned(), reason.to_owned()));
            }

            fn drop_engine_probes_for_provider_limit(&self, run_id: &str, detail: &str) {
                self.provider_limit_drop_calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .push((run_id.to_owned(), detail.to_owned()));
            }

            fn deliver_queued_probes_now(&self, run_id: &str) {
                self.deliver_calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .push(run_id.to_owned());
            }

            fn nudge_delivery(&self, _run_id: &str) -> NudgeDelivery {
                self.delivery
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .clone()
                    .unwrap_or(NudgeDelivery::Settled)
            }

            /// A scripted `Pending` nudge is modelled as still queued, so it can be
            /// taken back, unless the test marked it in flight; anything else has
            /// nothing left to withdraw.
            fn withdraw_nudge(&self, _run_id: &str, _reason: &str) -> bool {
                if self
                    .flags
                    .nudge_in_flight
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return false;
                }
                let mut delivery = self.delivery.lock().expect("RecordingProbeQueuer mutex poisoned");
                let Some(NudgeDelivery::Pending { nudge_id }) = delivery.clone() else {
                    return false;
                };
                *delivery = Some(NudgeDelivery::Withdrawn { nudge_id });
                true
            }
        }

        impl RecordingProbeQueuer {
            /// Script what became of the most recent nudge.
            pub fn set_delivery(&self, delivery: NudgeDelivery) {
                *self.delivery.lock().expect("RecordingProbeQueuer mutex poisoned") = Some(delivery);
            }

            pub fn snapshot(&self) -> Vec<(String, String)> {
                self.calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .clone()
            }

            /// The first write recovered; later sweeps may charge a new strike.
            pub fn mark_turn_boundary_probe_delivered(&self) {
                self.flags
                    .pending_turn_boundary
                    .store(false, std::sync::atomic::Ordering::SeqCst);
            }

            pub fn set_nudge_in_flight(&self, in_flight: bool) {
                self.flags
                    .nudge_in_flight
                    .store(in_flight, std::sync::atomic::Ordering::SeqCst);
            }

            pub fn hold_pending_turn_boundary(&self, hold: bool) {
                self.flags
                    .hold_pending_turn_boundary
                    .store(hold, std::sync::atomic::Ordering::SeqCst);
            }

            pub fn refuse_without_turn_boundary(&self, refuse: bool) {
                self.flags
                    .refuse_without_turn_boundary
                    .store(refuse, std::sync::atomic::Ordering::SeqCst);
            }

            pub fn without_turn_boundary_asks(&self) -> usize {
                self.flags
                    .without_turn_boundary_asks
                    .load(std::sync::atomic::Ordering::SeqCst)
            }

            pub fn clear_snapshot(&self) -> Vec<String> {
                self.clear_calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .clone()
            }

            /// Run ids for which an out-of-band delivery was requested — i.e. the
            /// caller queued a probe on a path with no Stop fan-out to carry it.
            pub fn deliver_snapshot(&self) -> Vec<String> {
                self.deliver_calls
                    .lock()
                    .expect("RecordingProbeQueuer mutex poisoned")
                    .clone()
            }
        }
    };
}
