use crate::FeatureFlagSpec;

pub const LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG: &str = "local_only_driver_host_placement";
pub const RANK: u32 = 1047;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: LOCAL_ONLY_DRIVER_HOST_PLACEMENT_FLAG,
    description: "Keep a driver that cannot launch remotely off remote worker hosts, including \
         hosts named by a pin or a host request, and do not count a remote host as able to run \
         it for the traffic split. DEFAULT ON. Kill switch: set false to restore placement by \
         installed binary alone; a remote launch of such a driver is still refused at spawn.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
