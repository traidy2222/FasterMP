//! One budget for the copies of other games' street cars: the title makes at
//! most 100 cars for scripts and [`crate::direct_car`] keeps 20 of them for
//! players' cars, so copies of parked cars, traffic cars and the cars of
//! shared NPC drivers share the other 80.
//!
//! In the first two-game test of shared traffic cars (2026-12-18) the
//! receiving game held about 66 parked copies and made only 39 traffic copies
//! in 13 minutes: every moving car waited for room the parked ones held. Near
//! moving cars matter more than far parked ones, so while another game shares
//! traffic cars with us:
//! - parked copies may not take the last [`MOVING_RESERVE`] places, which
//!   only moving copies (traffic cars and NPC drivers' cars) may use, and no
//!   new parked copy is asked for while a moving one waits for room;
//! - a moving copy that waits for room has the farthest ambient copy that is
//!   clearly farther away ([`MARGIN`]) taken away for it, parked copies
//!   beyond [`CORE`] first (`objects::make_moving_room`).
//!
//! Players' cars keep their own 20 places and priority, untouched. With no
//! traffic cars shared to us nothing here changes what is made.

use std::time::{Duration, Instant};

use larp_mod_api::{Mod, Vector3};

use crate::direct_car::BACKGROUND_ROOM;
use crate::puppets::VehicleKey;

/// Places of the 80 only moving copies may use. From the test logs: within
/// 160 m of the receiving player about 5 NPC-driven and 10-15 driverless
/// moving cars at a time; 20 covers them with a little to spare and still
/// leaves parked copies 60 places (the test street had about 66 within
/// 150 m: 6 under 55 m, 40 at 55-100 m, 20 at 100-150 m).
pub(crate) const MOVING_RESERVE: u32 = 20;
/// Parked copies farther than this (m) give way first: what a player sees
/// of a street is mostly nearer.
pub(crate) const CORE: f32 = 100.0;
/// A copy is taken away only for a car at least this much (m) nearer.
pub(crate) const MARGIN: f32 = 40.0;
/// A copy within this (m) of the local player is never taken away.
pub(crate) const PROTECT_NEAR: f32 = 20.0;
/// A moving copy counts as waiting for room this long after it last asked.
const WAIT_FRESH: Duration = Duration::from_millis(1500);
const LOG_EVERY: Duration = Duration::from_secs(15);

/// What kind of background copy a car request is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Parked,
    Moving,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    /// Parked copies taken away for a nearer moving one.
    pub evicted_parked: u64,
    /// Traffic copies taken away for a nearer moving one.
    pub evicted_traffic: u64,
    /// Times a moving copy was turned away for want of room.
    pub moving_waited: u64,
    /// Times a parked copy was held back by the reserve or a waiting moving
    /// one (asked up to twice a tick per copy, so a rate, not a car count).
    pub parked_held: u64,
    /// Last pass: moving copies waiting for room.
    pub waiting_now: u64,
    /// Last pass: places of the reserve in use.
    pub reserve_used: u64,
    /// Last pass: cars the title counts for scripts (`None` unread).
    pub script_cars: Option<u32>,
}

#[derive(Default)]
struct State {
    active: bool,
    parked: std::collections::HashSet<u32>,
    traffic: std::collections::HashSet<u32>,
    waiting: Vec<(VehicleKey, Vector3, Instant)>,
    counters: Counters,
    last_logged: Counters,
    last_log_at: Option<Instant>,
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    static STATE: std::sync::Mutex<Option<State>> = std::sync::Mutex::new(None);
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(s.get_or_insert_with(State::default))
}

/// Set by each full pass of `objects::run`: whether the rule applies (we take
/// shared traffic cars and another game shares some with us), and which
/// shared objects are parked and which are traffic copies.
pub(crate) fn set_pass(active: bool, parked: std::collections::HashSet<u32>, traffic: std::collections::HashSet<u32>) {
    with(|s| {
        s.active = active;
        s.parked = parked;
        s.traffic = traffic;
        if !active {
            s.waiting.clear();
        }
    });
}

pub(crate) fn active() -> bool {
    with(|s| s.active)
}

fn class_in(active: bool, parked: &std::collections::HashSet<u32>, traffic: &std::collections::HashSet<u32>, key: VehicleKey) -> Option<Class> {
    if !active {
        return None;
    }
    match key {
        VehicleKey::Npc(_) => Some(Class::Moving),
        VehicleKey::Shared(id) if traffic.contains(&id) => Some(Class::Moving),
        VehicleKey::Shared(id) if parked.contains(&id) => Some(Class::Parked),
        _ => None,
    }
}

/// The class of a background car request, `None` when the rule is off or
/// the car is not a copy of an ambient car (a player's car, a driven one).
pub(crate) fn class_of(key: VehicleKey) -> Option<Class> {
    with(|s| class_in(s.active, &s.parked, &s.traffic, key))
}

/// A moving copy at `at` was turned away for want of room.
pub(crate) fn note_room_wait(key: VehicleKey, at: Vector3) {
    if class_of(key) != Some(Class::Moving) || !(at.x.is_finite() && at.y.is_finite() && at.z.is_finite()) {
        return;
    }
    let now = Instant::now();
    with(|s| {
        s.counters.moving_waited += 1;
        match s.waiting.iter_mut().find(|(k, ..)| *k == key) {
            Some(w) => (w.1, w.2) = (at, now),
            None => s.waiting.push((key, at, now)),
        }
    });
}

/// Whether a new parked copy may be asked for: never into the reserve, nor
/// while a moving copy waits for room. An unread count leaves it to the
/// title's own refusal, as [`crate::direct_car::room_for_street_cars`] does.
pub(crate) fn parked_may_ask(script_cars: Option<u32>, moving_waiting: bool) -> bool {
    !moving_waiting && script_cars.is_none_or(|n| n < BACKGROUND_ROOM - MOVING_RESERVE)
}

/// [`parked_may_ask`] for now; a refusal is counted.
pub(crate) fn parked_room_open() -> bool {
    let now = Instant::now();
    let waiting = with(|s| s.waiting.iter().any(|(.., at)| now.saturating_duration_since(*at) < WAIT_FRESH));
    let open = parked_may_ask(script_cars_now(), waiting);
    if !open {
        with(|s| s.counters.parked_held += 1);
    }
    open
}

/// The title's script-car count, read at most every 100 ms: every waiting
/// parked copy asks every tick (as for `direct_car::room_for_street_cars`).
fn script_cars_now() -> Option<u32> {
    static LAST: std::sync::Mutex<Option<(Instant, Option<u32>)>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    match *last {
        Some((at, n)) if at.elapsed() < Duration::from_millis(100) => n,
        _ => {
            let n = crate::direct_car::script_cars();
            *last = Some((Instant::now(), n));
            n
        }
    }
}

/// Places of the reserve in use with `script_cars` made.
pub(crate) fn reserve_used(script_cars: Option<u32>) -> u32 {
    script_cars.map_or(0, |n| n.saturating_sub(BACKGROUND_ROOM - MOVING_RESERVE).min(MOVING_RESERVE))
}

/// Distances from `here` of the moving copies waiting for room, nearest
/// first; stale entries are dropped.
pub(crate) fn waiting_distances(here: Vector3, now: Instant) -> Vec<f32> {
    with(|s| {
        s.waiting.retain(|(.., at)| now.saturating_duration_since(*at) < WAIT_FRESH);
        let mut d: Vec<f32> = s.waiting.iter().map(|(_, at, _)| here.distance(*at)).filter(|d| d.is_finite()).collect();
        d.sort_by(f32::total_cmp);
        d
    })
}

/// Room was made: the waiting cars ask again (and are noted again if still
/// turned away), so none is counted twice for one place.
pub(crate) fn room_made(parked: u64, traffic: u64) {
    with(|s| {
        s.counters.evicted_parked += parked;
        s.counters.evicted_traffic += traffic;
        s.waiting.clear();
    });
}

/// A copy that might be taken away to make room.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub id: u32,
    /// From the local player, already checked readable and protected.
    pub distance: f32,
    pub parked: bool,
}

/// Which copies give way to the moving copies waiting at `waiting`
/// (distances, any order): for each, nearest first, the first copy in
/// order (parked beyond [`CORE`] farthest first, then any other farthest
/// first) at least `margin` farther away, at most `max` in all. Copies with
/// an unread distance or within [`PROTECT_NEAR`] are never chosen.
pub(crate) fn evictions(waiting: &[f32], candidates: &[Candidate], margin: f32, max: usize) -> Vec<u32> {
    let mut need: Vec<f32> = waiting.iter().copied().filter(|d| d.is_finite()).collect();
    need.sort_by(f32::total_cmp);
    let mut order: Vec<Candidate> = candidates
        .iter()
        .copied()
        .filter(|c| c.distance.is_finite() && c.distance >= PROTECT_NEAR)
        .collect();
    let first = |c: &Candidate| !(c.parked && c.distance > CORE);
    order.sort_by(|a, b| first(a).cmp(&first(b)).then(b.distance.total_cmp(&a.distance)).then(a.id.cmp(&b.id)));
    let mut out = Vec::new();
    for n in need {
        if out.len() >= max {
            break;
        }
        let Some(c) = order.iter().find(|c| !out.contains(&c.id) && c.distance > n + margin) else {
            // Farther waiting cars need farther copies still.
            break;
        };
        out.push(c.id);
    }
    out
}

/// Last pass's gauges.
pub(crate) fn note_pass(waiting_now: usize, script_cars: Option<u32>) {
    with(|s| {
        s.counters.waiting_now = waiting_now as u64;
        s.counters.script_cars = script_cars;
        s.counters.reserve_used = u64::from(reserve_used(script_cars));
    });
}

pub(crate) fn summary(c: &Counters) -> String {
    format!(
        "ev=background_room script_cars={} reserve_used={} moving_waiting={} moving_waited={} parked_held={} evicted_parked={} evicted_traffic={}",
        c.script_cars.map_or_else(|| "unread".to_owned(), |n| n.to_string()),
        c.reserve_used,
        c.waiting_now,
        c.moving_waited,
        c.parked_held,
        c.evicted_parked,
        c.evicted_traffic,
    )
}

/// One line every 15 s at most while the rule applies and something changed.
pub(crate) fn maybe_log(m: &Mod, now: Instant) {
    let line = with(|s| {
        if !s.active || s.counters == s.last_logged || s.last_log_at.is_some_and(|t| now.saturating_duration_since(t) < LOG_EVERY) {
            return None;
        }
        s.last_log_at = Some(now);
        s.last_logged = s.counters;
        Some(summary(&s.counters))
    });
    if let Some(line) = line {
        m.log(&line);
        crate::stats::event(line);
    }
}

/// The console's view (`trafficcars` with no argument).
pub(crate) fn report() -> String {
    with(|s| format!("{} active={}", summary(&s.counters), u8::from(s.active)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn parked(id: u32, distance: f32) -> Candidate {
        Candidate { id, distance, parked: true }
    }
    fn traffic(id: u32, distance: f32) -> Candidate {
        Candidate { id, distance, parked: false }
    }

    #[test]
    fn parked_copies_never_take_the_moving_reserve() {
        let limit = BACKGROUND_ROOM - MOVING_RESERVE;
        assert_eq!(limit, 60);
        assert!(parked_may_ask(Some(limit - 1), false));
        assert!(!parked_may_ask(Some(limit), false));
        assert!(!parked_may_ask(Some(BACKGROUND_ROOM), false));
        // Nor while a moving copy waits for room, reserve or not.
        assert!(!parked_may_ask(Some(10), true));
        // Unread: left to the title's own refusal.
        assert!(parked_may_ask(None, false));
        assert_eq!(reserve_used(Some(limit - 5)), 0);
        assert_eq!(reserve_used(Some(limit + 7)), 7);
        assert_eq!(reserve_used(Some(100)), MOVING_RESERVE);
        assert_eq!(reserve_used(None), 0);
    }

    #[test]
    fn only_copies_of_ambient_cars_are_classed_and_only_while_active() {
        let p: HashSet<u32> = [1].into();
        let t: HashSet<u32> = [2].into();
        assert_eq!(class_in(true, &p, &t, VehicleKey::Shared(1)), Some(Class::Parked));
        assert_eq!(class_in(true, &p, &t, VehicleKey::Shared(2)), Some(Class::Moving));
        assert_eq!(class_in(true, &p, &t, VehicleKey::Npc(9)), Some(Class::Moving));
        // Players' cars and shared cars someone drives keep their own rules.
        assert_eq!(class_in(true, &p, &t, VehicleKey::Shared(3)), None);
        assert_eq!(class_in(true, &p, &t, VehicleKey::Player(1)), None);
        assert_eq!(class_in(true, &p, &t, VehicleKey::Manual(1)), None);
        // Off: nothing changes for anyone.
        assert_eq!(class_in(false, &p, &t, VehicleKey::Npc(9)), None);
        assert_eq!(class_in(false, &p, &t, VehicleKey::Shared(1)), None);
    }

    #[test]
    fn far_parked_copies_beyond_the_core_give_way_first_then_the_farthest() {
        let cands = [parked(1, 90.0), parked(2, 140.0), traffic(3, 240.0), parked(4, 120.0), traffic(5, 60.0)];
        // A moving car at 30 m: the far parked copies beyond 100 m first, farthest first,
        // before a farther traffic copy.
        assert_eq!(evictions(&[30.0], &cands, MARGIN, 4), vec![2]);
        assert_eq!(evictions(&[30.0, 35.0, 40.0], &cands, MARGIN, 4), vec![2, 4, 3]);
        // Then the rest, farthest first, while each is 40 m farther than its car.
        assert_eq!(evictions(&[30.0, 35.0, 40.0, 45.0], &cands, MARGIN, 4), vec![2, 4, 3, 1]);
        // At most `max`.
        assert_eq!(evictions(&[30.0, 35.0, 40.0, 45.0], &cands, MARGIN, 2), vec![2, 4]);
    }

    #[test]
    fn nothing_gives_way_to_a_car_not_clearly_nearer() {
        let cands = [parked(1, 120.0), traffic(2, 150.0)];
        // Needs 40 m: a car at 85 m frees the copy at 150 m only.
        assert_eq!(evictions(&[85.0], &cands, MARGIN, 4), vec![2]);
        assert!(evictions(&[111.0], &cands, MARGIN, 4).is_empty());
        // Waiting cars are served nearest first; a farther one gets nothing once none is left.
        assert_eq!(evictions(&[110.0, 20.0], &cands, MARGIN, 4), vec![1]);
        assert!(evictions(&[], &cands, MARGIN, 4).is_empty());
        assert!(evictions(&[f32::NAN], &cands, MARGIN, 4).is_empty());
    }

    #[test]
    fn near_and_unread_copies_are_never_chosen() {
        let cands = [parked(1, 19.9), traffic(2, f32::NAN), parked(3, f32::INFINITY), traffic(4, -5.0)];
        assert!(evictions(&[0.0], &cands, 0.0, 4).is_empty());
        assert_eq!(evictions(&[0.0], &[parked(5, PROTECT_NEAR)], 0.0, 4), vec![5]);
    }

    #[test]
    fn the_log_line_fits_the_servers_stats_filter() {
        let c = Counters {
            evicted_parked: u64::MAX,
            evicted_traffic: u64::MAX,
            moving_waited: u64::MAX,
            parked_held: u64::MAX,
            waiting_now: u64::MAX,
            reserve_used: u64::MAX,
            script_cars: Some(u32::MAX),
        };
        let line = summary(&c);
        assert!(line.len() < 400, "{line}");
        assert!(line.chars().all(|ch| ch.is_ascii_alphanumeric() || "_=. -".contains(ch)), "{line}");
        assert!(summary(&Counters::default()).contains("script_cars=unread"));
    }
}
