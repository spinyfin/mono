//! Empirically calibrated transport, delta-ring, and idle-reap bounds for
//! `boss.client.v1` gRPC services.
//!
//! See `tools/boss/docs/investigations/client-grpc-traffic-limits-calibration.md`
//! for the measurements and headroom derivations behind every value below.
//! All enforcement is gated behind the default-on `client_api_limits` kill switch;
//! disabling the flag restores `tonic` library defaults and disables idle reaping.

use std::time::Duration;

use boss_feature_flags::{CLIENT_API_LIMITS_FLAG, FeatureFlagsStore};

/// `tonic 0.12.3` codec default (`src/codec/mod.rs:100`): 4 MiB decode limit.
/// Exposed for documentation and kill-switch tests.
pub const TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// Maximum inbound/outbound gRPC message size (`M_frame`): 32 MiB.
///
/// Covers `SendMessageRequest` at the engine's 15 MB raw multi-image limit
/// (`15,016,717` B encoded, 2.23× headroom) and extreme 500-item
/// `ConversationSnapshot` frames (`1,897,799` B encoded, 17.7× headroom).
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Per-stream outbound `mpsc` queue capacity (`B_stream`): 1,024 frames.
///
/// Matches `ChatService::PUSH_CHANNEL_CAPACITY` and gives 16× headroom over
/// the measured 64-frame live reconnect replay (128 s at 8 deltas/s).
pub const STREAM_BUFFER_CAPACITY: usize = 1024;

/// HTTP/2 server `PING` keepalive interval (`T_keepalive`): 30 s.
///
/// Keeps Tailscale/CGNAT mappings warm (typical idle cliff ≥60–120 s) with
/// minimal mobile battery impact (2 tiny PING frames/min).
pub const HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);

/// HTTP/2 server `PING` keepalive timeout (`T_keepalive_timeout`): 20 s.
///
/// Matches `tonic 0.12.3`'s `DEFAULT_HTTP2_KEEPALIVE_TIMEOUT_SECS`; combined
/// with `HTTP2_KEEPALIVE_INTERVAL`, detects half-open peers within 50 s.
pub const HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Per-product `WatchNavigator` delta-ring revision capacity (`N_ring`): 4,096.
///
/// Covers 15.9× steady-state 64-worker traffic over 15 min (257 revisions) and
/// 3.4× extreme uncoalesced 64-PR merge-poller bursts (1,217 revisions).
pub const NAVIGATOR_DELTA_RING_CAPACITY: usize = 4096;

/// Secondary `device:<id>` coordinator idle-reap window (`T_idle`): 60 min.
///
/// 4× `main`'s 15-minute `COORDINATOR_AUTO_UPGRADE_IDLE_THRESHOLD` and 2× a
/// 30-minute CI/review wait. `main` is never reaped by this timer.
pub const SECONDARY_COORDINATOR_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

/// Complete set of calibrated bounds enforced when `client_api_limits` is ON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct ClientApiLimits {
    pub max_frame_bytes: usize,
    pub stream_buffer_capacity: usize,
    pub http2_keepalive_interval: Duration,
    pub http2_keepalive_timeout: Duration,
    pub navigator_delta_ring_capacity: usize,
    pub secondary_coordinator_idle_timeout: Duration,
}

impl ClientApiLimits {
    pub const CALIBRATED: Self = Self {
        max_frame_bytes: MAX_FRAME_BYTES,
        stream_buffer_capacity: STREAM_BUFFER_CAPACITY,
        http2_keepalive_interval: HTTP2_KEEPALIVE_INTERVAL,
        http2_keepalive_timeout: HTTP2_KEEPALIVE_TIMEOUT,
        navigator_delta_ring_capacity: NAVIGATOR_DELTA_RING_CAPACITY,
        secondary_coordinator_idle_timeout: SECONDARY_COORDINATOR_IDLE_TIMEOUT,
    };

    /// Returns `Some(Self::CALIBRATED)` when `client_api_limits` is enabled,
    /// or `None` when disabled so callers fall back to library defaults and no
    /// idle reap.
    pub fn for_flags(flags: &FeatureFlagsStore) -> Option<Self> {
        flags.is_enabled(CLIENT_API_LIMITS_FLAG).then_some(Self::CALIBRATED)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calibrated_limits_exceed_tonic_decode_default_and_preserve_positive_bounds() {
        let limits = ClientApiLimits::CALIBRATED;
        assert!(limits.max_frame_bytes > TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE);
        assert!(limits.stream_buffer_capacity >= 1024);
        assert!(limits.http2_keepalive_interval > Duration::ZERO);
        assert!(limits.http2_keepalive_timeout > Duration::ZERO);
        assert!(limits.navigator_delta_ring_capacity >= 1024);
        assert!(limits.secondary_coordinator_idle_timeout >= Duration::from_secs(15 * 60));
    }
}
