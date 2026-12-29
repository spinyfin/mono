//! Test-only construction, seeding, credentials, and worker/proposal fixtures.
//!
//! This crate never depends on the app. WorkerFixture and ProposalServer expose
//! only the service handles and operations needed by the recipes; the app
//! implements their adapters beside its private ServerState. Runtime and other
//! dependency variants remain identical to the app fixture graph.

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
pub mod server_services;
pub mod session_fixtures;
