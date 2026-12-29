//! Test-only construction, seeding, credentials, and worker/proposal fixtures.
//!
//! This crate never depends on the app. WorkerFixture and ProposalServer expose
//! only protocol/storage values and narrow operations needed by the recipes.
//! Concrete runtime and service variants belong to the app-fixtures wrapper
//! and the app's private test adapters.

pub mod prelude;
pub mod probe_helpers;
pub mod tmux_stub;
pub mod worker_fixture;
pub mod worker_helpers;
pub mod worker_shared;

pub mod credentials;
pub mod database_fixtures;
pub mod proposal_contract;
pub mod proposal_fakes;
pub mod proposal_fixtures;
pub mod server_config;
pub mod session_fixtures;
