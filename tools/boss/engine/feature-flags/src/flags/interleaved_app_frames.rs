use crate::FeatureFlagSpec;

/// Debug-pane position: lower sorts first, ties break by name.
pub const RANK: u32 = 1000;

pub const INTERLEAVED_APP_FRAMES_FLAG: &str = "interleaved_app_frames";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: INTERLEAVED_APP_FRAMES_FLAG,
    description: "Write small interactive replies and engine requests to the app between the fragments of a large \
                  frame, such as a full board or the token usage rows. Off: every frame is written whole and small \
                  replies wait behind it. Applies from the next frame, without a reconnect.",
    category: "app",
    default_enabled: true,
    capability_id: None,
};
