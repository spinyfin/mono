//! Shared timer-wheel event source for the engine event bus.
//!
//! Producers `schedule_at`/`schedule_after` a deadline by id; when it
//! elapses the wheel publishes `Event::Timer { deadline_id }` onto the
//! bus. This is infrastructure only — see the event-bus design doc's
//! "Timer-wheel event source" task. Consumers: the automation scheduler
//! (`automation_scheduler.rs`), the envelope watchdog, and [`wake`] for
//! wake-ups that are persisted as wall-clock times.

pub mod wake;
mod wheel;

pub use wheel::TimerWheel;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wake_tests;
