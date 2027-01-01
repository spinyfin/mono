//! Registration and deterministic fixture driving for recurring engine callbacks.
//!
//! Production wiring registers each callback once, with its schedule and a
//! type-erased invoker. The same registration is what the timer loop calls, so
//! a fixture driver can invoke the real callback directly without waiting for
//! an interval, advancing a clock, or maintaining a second list of callbacks.
//!
//! The observer contract is deliberately narrow: registration metadata,
//! invocation start, observed SQL statements, and completion. It is enough for
//! coverage tooling to prove that a callback ran and contributed statements,
//! without learning anything about engine internals.

mod adapters;
mod context;
mod coverage;
mod registry;

pub use adapters::{EventSubscriberAdapter, RpcHandlerAdapter, register_event_subscriber, register_rpc_handler};
pub use context::{
    CallbackContext, CallbackObserver, current_invocation, current_registration_id, current_registry,
    observe_statement, statement_observer_active,
};
pub use coverage::{CoverageError, StatementCoverage};
pub use registry::{
    CallbackCompletion, CallbackFn, CallbackFuture, CallbackKind, CallbackOutcome, CallbackRegistry, FixtureControl,
    FixtureDriver, FixtureError, InvocationRequest, InvocationTrigger, RegisteredCallback, RegistrationId,
    RegistrationMetadata, RegistrationSpec, Schedule, SchedulingMode, with_registration_name,
};
