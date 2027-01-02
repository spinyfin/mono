//! Test-only completion helper recipes.
//!
//! Each macro expands to helper items against whatever completion, execution
//! and observation types are in scope at the call site, so one implementation
//! serves both the fixture crate identities and the production ones.

mod branch_verifier;
mod collaborators;
mod detectors;
mod harness;
mod probe_queuer;
mod probes;
mod services;
mod transcript;

mod source_capture;
