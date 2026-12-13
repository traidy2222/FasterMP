//! Keeps the copies of someone else's street cars up with them.
//!
//! The game puts a car some way from the camera to sleep when it stands: it
//! does not move however its velocity is written, until it is given a forward
//! speed. Street cars stop at every light, so their copies slept there while
//! their owners drove on, and were then too far behind for the old, narrow
//! wake-up (2026-12-13, public server: 26,741 stalls, a push made in one of
//! ten). Near us one push is enough and it drives on. Farther off, or out of
//! sight, the game lets it go for a single step (0.7 m at 20 m/s) and it
//! sleeps again: no push gets such a copy anywhere.
//!
//! One rule for all of them: a copy that stands while it should go is woken;
//! one that sleeps on is carried along its owner's way, and tried again every
//! few seconds; one left behind for a second is put back on that way.

use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, Vector3, natives as n};

use crate::world;

/// How long after a push the copy shows whether it goes on: a few of the
/// game's steps. And until the next, when something was in its way.
const SHOWS_AFTER: Duration = Duration::from_millis(120);
const BLOCKED_FOR: Duration = Duration::from_millis(500);
/// Pushes that came to nothing before it is carried, and how long until a
/// carried one is tried again.
const TRIES: u8 = 2;
const CARRY_FOR: Duration = Duration::from_secs(3);
/// Moving this long, it is awake.
const AWAKE: Duration = Duration::from_millis(300);
/// Farther behind than driving closes soon, and how long that may last.
const BEHIND_M: f32 = 12.0;
const BEHIND_FOR: Duration = Duration::from_secs(1);
const PLACE_EVERY: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Next {
    /// Steered by its velocity like any car.
    Drive,
    /// Given this speed along its nose once.
    Wake(f32),
    /// Put on its owner's place once, if that is free.
    Place,
    /// Put there every tick: the game does not move it.
    Carry,
}

#[derive(Debug, Default)]
pub(crate) struct Street {
    born: Option<(Guid, Instant)>,
    /// Standing, or else moving, since.
    stood: Option<Instant>,
    went: Option<Instant>,
    /// The last push, and whether it was made.
    woken: Option<(Instant, bool)>,
    unmoved: u8,
    carried: Option<Instant>,
    /// Being tried again after it was carried.
    retried: bool,
    behind: Option<Instant>,
    placed: Option<Instant>,
}

impl Street {
    /// `stands`: its measured speed is nothing. `goes`: it is asked to move.
    /// `push`: the speed along its nose that takes it its owner's way, if it
    /// faces that way. `gap`: metres across to where it should be.
    pub(crate) fn next(&mut self, now: Instant, car: Guid, stands: bool, goes: bool, push: Option<f32>, gap: f32) -> Next {
        let past = |t: Option<Instant>, d: Duration| t.is_some_and(|t| now.saturating_duration_since(t) >= d);
        if self.born.is_none_or(|(g, _)| g != car) {
            *self = Street { born: Some((car, now)), ..Default::default() };
        }
        // Waking a copy made a frame before crashed the game (2026-12-12).
        if !past(self.born.map(|b| b.1), Duration::from_secs(1)) {
            return Next::Drive;
        }
        if self.carried.is_some() && goes {
            if !past(self.carried, CARRY_FOR) { return Next::Carry; }
            // Once more: it may have come near enough to drive.
            *self = Street { born: self.born, unmoved: TRIES - 1, retried: true, placed: self.placed, ..Default::default() };
        }
        self.stood = stands.then(|| self.stood.unwrap_or(now));
        self.went = (!stands).then(|| self.went.unwrap_or(now));
        self.behind = (gap > BEHIND_M).then(|| self.behind.unwrap_or(now));
        if past(self.went, AWAKE) { (self.unmoved, self.woken, self.retried) = (0, None, false); }
        if stands && goes {
            match self.woken {
                Some((at, true)) if !past(Some(at), SHOWS_AFTER) => return Next::Drive,
                Some((_, true)) => (self.unmoved, self.woken) = (self.unmoved + 1, None),
                _ => {}
            }
            let turned_away = push.is_none() && gap > 2.0 && past(self.stood, Duration::from_secs(1));
            if self.unmoved >= TRIES || turned_away {
                self.carried = Some(now);
                return Next::Carry;
            }
            if let Some(push) = push && self.woken.is_none_or(|(at, _)| past(Some(at), BLOCKED_FOR)) {
                return Next::Wake(push);
            }
        }
        if past(self.behind, BEHIND_FOR) && (self.placed.is_none() || past(self.placed, PLACE_EVERY)) {
            (self.placed, self.behind) = (Some(now), None);
            return Next::Place;
        }
        Next::Drive
    }

    /// Not carried after all: woken afresh.
    pub(crate) fn let_go(&mut self) {
        *self = Street { born: self.born, placed: self.placed, ..Default::default() };
    }

    /// What became of a wake-up: one held back by traffic says nothing of
    /// whether the game moves the car. One that was carried is carried on,
    /// or it would sleep behind any car its owner follows.
    pub(crate) fn pushed(&mut self, now: Instant, made: bool) {
        self.woken = Some((now, made));
        if !made && self.retried { self.carried = Some(now); }
    }
}

/// Gives a sleeping copy its speed. False, and nothing done, with a car or a
/// person (`someone`) in front of it.
pub(crate) fn wake(m: &Mod, car: Guid, at: Vector3, heading: f32, speed: f32, someone: impl Fn(Vector3) -> bool) -> bool {
    let (sin, cos) = heading.to_radians().sin_cos();
    let way = speed.signum();
    // A second ahead, 40 m at most.
    let blocked = (0..((speed.abs() + 3.0).min(40.0) / 2.5).ceil() as u32).any(|i| {
        let d = way * (3.5 + i as f32 * 2.5);
        let point = Vector3::new(at.x - sin * d, at.y + cos * d, at.z);
        someone(point) || world::closest_vehicle_read(m, point, 2.5, 0) != Some(None)
    });
    let args = || Args::new().guid(car);
    if blocked { return false; }
    // Its owner drives: nothing may hold it here.
    if m.call(n::IS_ENTITY_STATIC, &args()).is_some_and(|r| r.bool()) {
        m.call(n::SET_ENTITY_DYNAMIC, &args().bool(true));
    }
    if m.call(n::_IS_VEHICLE_BROUGHT_TO_HALT, &args()).is_some_and(|r| r.bool()) {
        m.call(n::STOP_BRINGING_VEHICLE_TO_HALT, &args());
    }
    m.call(n::SET_VEHICLE_FORWARD_SPEED, &args().float(speed).bool(false)).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAR: Guid = Guid { low: 1, high: 2 };
    fn at(start: Instant, ms: u64) -> Instant { start + Duration::from_millis(ms) }

    #[test]
    fn a_sleeping_copy_is_woken_at_once_and_then_left_to_drive() {
        let (mut s, t) = (Street::default(), Instant::now());
        assert_eq!(s.next(t, CAR, true, true, Some(6.0), 2.0), Next::Drive, "just made");
        assert_eq!(s.next(at(t, 1000), CAR, true, true, Some(6.0), 3.0), Next::Wake(6.0));
        s.pushed(at(t, 1000), true);
        for ms in [1033, 1400, 4000] {
            assert_eq!(s.next(at(t, ms), CAR, false, true, Some(6.0), 4.0), Next::Drive);
        }
        // Standing where it should be is no reason for anything.
        assert_eq!(s.next(at(t, 9000), CAR, true, false, None, 0.2), Next::Drive);
        assert_eq!(s.next(at(t, 9500), CAR, true, true, Some(6.0), 1.0), Next::Wake(6.0), "the next light");
    }

    /// As measured 240 m off: one step a push, and asleep again.
    #[test]
    fn a_copy_that_sleeps_on_is_carried_and_tried_again() {
        let (mut s, t) = (Street::default(), Instant::now());
        s.next(t, CAR, true, true, Some(6.0), 2.0);
        for ms in [1000, 1133] {
            assert_eq!(s.next(at(t, ms), CAR, true, true, Some(6.0), 2.0), Next::Wake(6.0));
            s.pushed(at(t, ms), true);
            assert_eq!(s.next(at(t, ms + 33), CAR, false, true, Some(6.0), 2.0), Next::Drive, "its one step");
            assert_eq!(s.next(at(t, ms + 66), CAR, true, true, Some(6.0), 2.0), Next::Drive, "not told yet");
        }
        // Its speed while carried is ours and says nothing.
        for (ms, stands) in [(1266, true), (1300, false), (2000, false), (4200, true)] {
            assert_eq!(s.next(at(t, ms), CAR, stands, true, Some(6.0), 0.2), Next::Carry);
        }
        assert_eq!(s.next(at(t, 4300), CAR, true, true, Some(6.0), 0.2), Next::Wake(6.0));
        s.pushed(at(t, 4300), true);
        assert_eq!(s.next(at(t, 4433), CAR, true, true, Some(6.0), 1.0), Next::Carry, "asleep still: one try is enough");
        assert_eq!(s.next(at(t, 7500), CAR, true, true, Some(6.0), 0.2), Next::Wake(6.0));
        s.pushed(at(t, 7500), true);
        for ms in [7533, 7700, 9000, 12000] {
            assert_eq!(s.next(at(t, ms), CAR, false, true, Some(6.0), 0.5), Next::Drive, "near enough now");
        }
    }

    #[test]
    fn a_carried_copy_that_comes_near_is_woken_instead() {
        let (mut s, t) = (Street::default(), Instant::now());
        s.next(t, CAR, true, true, None, 4.0);
        s.next(at(t, 1000), CAR, true, true, None, 4.0);
        assert_eq!(s.next(at(t, 2000), CAR, true, true, None, 4.0), Next::Carry);
        s.let_go();
        assert_eq!(s.next(at(t, 2016), CAR, true, true, Some(6.0), 0.3), Next::Wake(6.0));
    }

    #[test]
    fn a_copy_held_up_in_traffic_is_not_carried_through_it() {
        let (mut s, t) = (Street::default(), Instant::now());
        s.next(t, CAR, true, true, Some(6.0), 2.0);
        for ms in [1000, 1500, 2000, 2500] {
            assert_eq!(s.next(at(t, ms), CAR, true, true, Some(6.0), 5.0), Next::Wake(6.0));
            s.pushed(at(t, ms), false);
            assert_eq!(s.next(at(t, ms + 200), CAR, true, true, Some(6.0), 5.0), Next::Drive);
        }
    }

    #[test]
    fn a_carried_copy_behind_another_car_is_carried_on() {
        let (mut s, t) = (Street::default(), Instant::now());
        s.next(t, CAR, true, true, None, 4.0);
        s.next(at(t, 1000), CAR, true, true, None, 4.0);
        assert_eq!(s.next(at(t, 2000), CAR, true, true, None, 4.0), Next::Carry);
        for ms in [5100, 8200, 11300] {
            assert_eq!(s.next(at(t, ms), CAR, true, true, Some(6.0), 0.2), Next::Wake(6.0), "{ms}");
            s.pushed(at(t, ms), false);
            for on in [16, 1000, 2900] {
                assert_eq!(s.next(at(t, ms + on), CAR, on > 16, true, Some(6.0), 0.2), Next::Carry, "{ms}+{on}");
            }
        }
        // Awake again, a car in its way is waited for like any other's.
        assert_eq!(s.next(at(t, 14400), CAR, true, true, Some(6.0), 0.2), Next::Wake(6.0));
        s.pushed(at(t, 14400), true);
        for ms in [14433, 14800] { assert_eq!(s.next(at(t, ms), CAR, false, true, Some(6.0), 0.5), Next::Drive); }
        assert_eq!(s.next(at(t, 20000), CAR, true, true, Some(6.0), 3.0), Next::Wake(6.0));
        s.pushed(at(t, 20000), false);
        assert_eq!(s.next(at(t, 20200), CAR, true, true, Some(6.0), 3.0), Next::Drive);
    }

    #[test]
    fn a_copy_left_behind_is_put_back_once_in_a_while() {
        let (mut s, t) = (Street::default(), Instant::now());
        s.next(t, CAR, false, true, None, 30.0);
        for (ms, next) in [(1200, Next::Drive), (2300, Next::Place), (2400, Next::Drive), (4000, Next::Drive), (5400, Next::Place)] {
            assert_eq!(s.next(at(t, ms), CAR, false, true, None, 30.0), next, "{ms}");
        }
        // Another car starts afresh.
        assert_eq!(s.next(at(t, 9000), Guid { low: 3, high: 2 }, false, true, None, 30.0), Next::Drive);
    }

    #[test]
    fn a_standing_copy_that_faces_the_wrong_way_is_carried() {
        let (mut s, t) = (Street::default(), Instant::now());
        s.next(t, CAR, true, true, None, 4.0);
        assert_eq!(s.next(at(t, 1000), CAR, true, true, None, 4.0), Next::Drive);
        assert_eq!(s.next(at(t, 2000), CAR, true, true, None, 4.0), Next::Carry);
    }
}
