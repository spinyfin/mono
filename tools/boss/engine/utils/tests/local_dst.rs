//! `parse_local_datetime` across daylight-saving changes. The Bazel target
//! pins `TZ` to Central European rules, so the transitions are at known times.

use boss_engine_utils::format_local::parse_local_datetime;
use boss_engine_utils::iso8601::format_epoch_iso8601;

fn utc(local: &str) -> String {
    format_epoch_iso8601(parse_local_datetime(local).expect("a local time"))
}

#[test]
fn a_date_is_read_with_the_offset_in_force_on_that_date() {
    // Summer time ends on 25 October 2026.
    assert_eq!(utc("2026-10-20 12:00"), "2026-10-20T10:00:00Z");
    assert_eq!(utc("2026-10-27 12:00"), "2026-10-27T11:00:00Z");
}

#[test]
fn a_skipped_time_means_the_first_time_after_the_gap() {
    // 28 March 2027: 02:00 becomes 03:00.
    assert_eq!(utc("2027-03-28 02:30"), "2027-03-28T01:00:00Z");
}

#[test]
fn a_repeated_time_means_its_first_occurrence() {
    // 25 October 2026: 02:00 to 03:00 happens twice.
    assert_eq!(utc("2026-10-25 02:30"), "2026-10-25T00:30:00Z");
}

#[test]
fn the_end_of_a_repeat_happens_once() {
    // 25 October 2026: 03:00 is CET (UTC+1), not the repeated 02:00 CEST.
    assert_eq!(utc("2026-10-25 03:00"), "2026-10-25T02:00:00Z");
}

#[test]
fn a_local_week_starts_monday_and_uses_each_boundary_offsets() {
    use boss_engine_utils::format_local::local_week_window;

    let (key, start, end) = local_week_window(parse_local_datetime("2026-12-16 12:00").unwrap()).unwrap();
    assert_eq!(key, "2026-12-14");
    assert_eq!(start, parse_local_datetime("2026-12-14 00:00").unwrap());
    assert_eq!(end, parse_local_datetime("2026-12-21 00:00").unwrap());
    assert_eq!(end - start, 168 * 3_600);

    let (key, start, end) = local_week_window(parse_local_datetime("2026-10-21 12:00").unwrap()).unwrap();
    assert_eq!(key, "2026-10-19");
    assert_eq!(start, parse_local_datetime("2026-10-19 00:00").unwrap());
    assert_eq!(end, parse_local_datetime("2026-10-26 00:00").unwrap());
    assert_eq!(end - start, 169 * 3_600, "fall-back week has a repeated hour");

    let (key, start, end) = local_week_window(parse_local_datetime("2027-03-24 12:00").unwrap()).unwrap();
    assert_eq!(key, "2027-03-22");
    assert_eq!(start, parse_local_datetime("2027-03-22 00:00").unwrap());
    assert_eq!(end, parse_local_datetime("2027-03-29 00:00").unwrap());
    assert_eq!(end - start, 167 * 3_600, "spring-forward week loses an hour");
}
