use boss_protocol::DRIVER_SLUG_KIRO;

use crate::RecordedLaunchArm;

const STOPPED: &str = "stopped";
const NOT_APPLICABLE: &str = "not_applicable";

/// Where one family stands for one experiment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Enrolment<'a> {
    /// Every launched execution recorded a valid arm set without this key.
    NotEnrolled,
    /// No execution recorded this key, and at least one launch had missing or
    /// unreadable arm data (or no execution launched before merge).
    NotRecorded,
    /// Launched while the experiment was running, on a driver outside the
    /// experiment's applicable drivers (or every launch recorded
    /// `not_applicable`).
    NotApplicable,
    /// Every launched execution recorded this one arm.
    Arm(&'a str),
    /// Launched executions recorded different arms, or some recorded this key
    /// while another recorded none.
    Mixed,
    /// Some execution recorded `stopped`.
    Stopped,
}

/// Classify a family from the arms its launched executions recorded for one
/// experiment. `first_driver` and `applicable_drivers` scope the experiment to
/// the drivers it applies to; `None` for the latter means every driver.
///
/// When `enrol_kiro` is false, a Kiro-first family is `not_applicable`
/// regardless of declared scope (the previous hard exclusion).
pub fn experiment_enrolment<'a>(
    arms: &'a [RecordedLaunchArm],
    first_driver: Option<&str>,
    applicable_drivers: Option<&[&str]>,
    enrol_kiro: bool,
) -> Enrolment<'a> {
    let mut recorded = arms.iter().filter_map(|arm| match arm {
        RecordedLaunchArm::Arm(value) => Some(value.as_str()),
        RecordedLaunchArm::NotEnrolled | RecordedLaunchArm::NotRecorded => None,
    });
    let Some(first) = recorded.next() else {
        if !arms.is_empty() && arms.iter().all(|arm| matches!(arm, RecordedLaunchArm::NotEnrolled)) {
            return Enrolment::NotEnrolled;
        }
        return Enrolment::NotRecorded;
    };
    if !enrol_kiro && first_driver == Some(DRIVER_SLUG_KIRO) {
        return Enrolment::NotApplicable;
    }
    if let Some(drivers) = applicable_drivers {
        let applicable = first_driver.is_some_and(|driver| drivers.contains(&driver));
        if !applicable {
            return Enrolment::NotApplicable;
        }
    }
    if arms
        .iter()
        .all(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value == NOT_APPLICABLE))
    {
        return Enrolment::NotApplicable;
    }
    if arms
        .iter()
        .any(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value == STOPPED))
    {
        return Enrolment::Stopped;
    }
    // Everything launched must have recorded the arm the family enrolled in;
    // a launch that recorded nothing for the experiment is as mixed as one that
    // recorded the other arm.
    if arms
        .iter()
        .all(|arm| matches!(arm, RecordedLaunchArm::Arm(value) if value == first))
    {
        Enrolment::Arm(first)
    } else {
        Enrolment::Mixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiro_enrolment_follows_the_kill_switch_and_declared_scope() {
        let arms = [RecordedLaunchArm::Arm("treatment".to_owned())];
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), None, true),
            Enrolment::Arm("treatment")
        );
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), Some(&[DRIVER_SLUG_KIRO]), true),
            Enrolment::Arm("treatment")
        );
        assert_eq!(
            experiment_enrolment(&arms, Some("claude"), Some(&["claude", DRIVER_SLUG_KIRO]), true),
            Enrolment::Arm("treatment")
        );
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), Some(&["claude"]), true),
            Enrolment::NotApplicable
        );
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), None, false),
            Enrolment::NotApplicable
        );
        assert_eq!(
            experiment_enrolment(&arms, Some(DRIVER_SLUG_KIRO), Some(&[DRIVER_SLUG_KIRO]), false),
            Enrolment::NotApplicable
        );
        assert_eq!(
            experiment_enrolment(&arms, Some("claude"), None, false),
            Enrolment::Arm("treatment")
        );
        assert_eq!(
            experiment_enrolment(&arms, Some("claude"), Some(&["claude"]), false),
            Enrolment::Arm("treatment")
        );
    }
}
