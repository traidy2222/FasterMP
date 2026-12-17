//! Pure receiver-side orientation helpers. The game's headings and world velocity are
//! different quantities: an aiming avatar can travel opposite its body yaw.
pub(super) fn travel_lead(v: [f32; 3], lead: f32) -> [f32; 2] {
    let speed = v[0].hypot(v[1]);
    if speed.is_finite() && speed > 0.1 && lead.is_finite() && lead > 0.0 {
        [lead * (v[0] / speed), lead * (v[1] / speed)]
    } else {
        [0.0, 0.0]
    }
}

pub(super) fn idle_turn_needed(local: f32, remote: f32) -> bool {
    ((remote - local + 180.0).rem_euclid(360.0) - 180.0).abs() > 2.0
}

// Let the engine play its locomotion task. Persistent positional error by itself
// does not change the destination direction; restarting the same task repeatedly
// interrupts acceleration. React promptly to turns without restarting every frame.
pub(super) fn retask_due(age: std::time::Duration, old_pace: f32, pace: f32, old_course: f32, course: f32) -> bool {
    let turn = ((course - old_course + 180.0).rem_euclid(360.0) - 180.0).abs();
    age >= super::RETASK || (age.as_millis() >= 120 && (old_pace != pace || turn > 20.0))
}

pub(super) fn travel_course(v: [f32; 3], fallback: f32) -> f32 {
    if v[0].is_finite() && v[1].is_finite() && v[0].hypot(v[1]) > 0.3 {
        (-v[0]).atan2(v[1]).to_degrees().rem_euclid(360.0)
    } else { fallback }
}

pub(super) fn foot_lead(speed: f32) -> f32 {
    // The native stops within 0.5 m; keep its destination beyond the next refresh.
    (speed.max(0.0) * (super::RETASK.as_secs_f32() + 0.15) + 0.5).clamp(1.5, 10.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_straight_sprint_can_accelerate_without_restarting_every_quarter_second() {
        use std::time::Duration as D;
        for ms in [150, 250, 500, 750, 999] {
            assert!(!retask_due(D::from_millis(ms), 3.0, 3.0, 359.0, 1.0));
        }
        assert!(retask_due(D::from_millis(1000), 3.0, 3.0, 0.0, 0.0));
        assert!(foot_lead(6.9) > 6.9 + 0.5);
    }

    #[test]
    fn turns_follow_world_motion_without_per_frame_task_restarts() {
        use std::time::Duration as D;
        let north = travel_course([0.0, 2.0, 0.0], 180.0);
        let east = travel_course([2.0, 0.0, 0.0], 180.0);
        assert_eq!(north, 0.0);
        assert_eq!(east, 270.0);
        assert!(!retask_due(D::from_millis(16), 1.0, 1.0, north, east));
        assert!(retask_due(D::from_millis(120), 1.0, 1.0, north, east));
        assert_eq!(travel_course([0.0; 3], 35.0), 35.0);
    }

    #[test]
    fn idle_half_turn_and_north_seam() {
        assert!(idle_turn_needed(27.0, 207.0));
        assert!(!idle_turn_needed(359.5, 0.5));
        assert!(idle_turn_needed(359.0, 5.0));
        assert!(!idle_turn_needed(0.0, f32::NAN));
    }

    #[test]
    fn strafing_backpedalling_and_no_motion() {
        assert_eq!(travel_lead([2.0, 0.0, 0.0], 3.0), [3.0, 0.0]);
        assert_eq!(travel_lead([0.0, -4.0, 0.0], 3.0), [0.0, -3.0]);
        assert_eq!(travel_lead([0.0, 0.0, 3.0], 3.0), [0.0; 2]);
        assert_eq!(travel_lead([f32::NAN, 0.0, 0.0], 3.0), [0.0; 2]);
    }
}
