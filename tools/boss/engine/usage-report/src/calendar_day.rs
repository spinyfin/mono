//! Calendar days in a client-selected IANA time zone.
use boss_engine_utils::local_time::resolve_local_to_utc;
use chrono::DateTime;
use chrono_tz::Tz;

pub(crate) fn parse_zone(name: Option<&str>) -> Result<Tz, String> {
    name.unwrap_or("UTC")
        .parse()
        .map_err(|_| "time_zone must be an IANA time zone".to_owned())
}

pub(crate) fn day_start(epoch_s: i64, zone: Tz) -> i64 {
    let Some(instant) = DateTime::from_timestamp(epoch_s, 0) else {
        return epoch_s;
    };
    let date = instant.with_timezone(&zone).date_naive();
    let midnight = date.and_hms_opt(0, 0, 0).expect("valid midnight");
    resolve_local_to_utc(midnight, zone).unwrap_or(epoch_s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midnight_gap_and_repeat_use_first_instant_of_the_day() {
        let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp();
        let havana = parse_zone(Some("America/Havana")).unwrap();
        assert_eq!(
            day_start(ts("2026-03-08T12:00:00Z"), havana),
            ts("2026-03-08T05:00:00Z")
        );
        assert_eq!(
            day_start(ts("2026-11-01T12:00:00Z"), havana),
            ts("2026-11-01T04:00:00Z")
        );
        assert!(parse_zone(Some("bad/zone")).is_err());
    }
}
