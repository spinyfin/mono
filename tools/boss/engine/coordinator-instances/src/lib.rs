//! Multi-instance coordinator identity, isolated directory layout, shared
//! operator memory linking, and the in-memory instance registry.

mod instance_id;
mod registry;

pub use boss_protocol::MAIN_COORDINATOR_INSTANCE_ID;
pub use instance_id::{
    COORDINATOR_INSTANCES_DIR_NAME, COORDINATOR_SESSION_NAME, CoordinatorInstanceId, CoordinatorInstancePaths,
    DEVICE_INSTANCE_PREFIX, ensure_shared_memory_link,
};
pub use registry::{CoordinatorRegistry, InstanceSlot};
