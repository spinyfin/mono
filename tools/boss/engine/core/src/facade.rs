//! Compatibility surface for engine clients and the executable.

#[path = "../bootstrap.rs"]
pub mod app;
pub use boss_engine_app::metrics_init;
pub use boss_engine_runtime::*;
