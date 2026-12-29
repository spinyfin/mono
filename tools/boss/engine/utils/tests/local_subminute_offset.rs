//! Sub-minute UTC offset formatting through the public formatters. The Bazel
//! target pins `TZ` to `LMT0:44:30` (a fixed `-00:44:30` POSIX rule, matching
//! historical Africa/Monrovia at epoch 0 without depending on system tzdata).

use boss_engine_utils::format_local::{format_local_epoch, format_local_exact, format_local_ms};

#[test]
fn subminute_offset_is_truncated_not_rounded() {
    // Epoch 0 at UTC-00:44:30 is 1969-12-31 23:15:30; offset truncates to -00:44.
    assert_eq!(format_local_ms(0), "1969-12-31 23:15:30 -0044");
    assert_eq!(format_local_epoch(0), "1969-12-31T23:15:30-00:44");
    assert_eq!(format_local_exact(0), "Dec 31, 1969 at 11:15:30 PM GMT-00:44");
}
