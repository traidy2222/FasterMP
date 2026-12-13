//! How a copy of someone else's car follows it: step 1 of
//! `docs/vehicle-replication-system.md` (measure before changing anything).
//!
//! Each tick a copy is steered, what it showed is kept with the moment of its
//! owner's run it stood for (the sampler's cursor, on the owner's clock). Once
//! the owner's samples on both sides of that moment have arrived, it is scored
//! against where the owner's car really was then: the *same-tick* error, which
//! no amount of delay hides. Kept apart from it:
//!
//! - `tgt`: the sampler's own error (its target against the truth), so a bad
//!   target and a body that does not follow a good one are told apart;
//! - `behind`: how far the cursor runs behind the newest sample (negative:
//!   extrapolating past it), the display age that the buffer adds;
//! - arrival gaps of the owner's samples for this car (not a player's);
//! - actual travel of the copy against the owner's speed;
//! - `away`: how far the copy is from our player (the game treats far cars
//!   differently).
//!
//! One `ev=veh_trace` line a car about every five seconds, the rider's car
//! first, at most one line a second in all. Nothing here writes to the game.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_mod_api::Vector3;
use larp_net::PlayerState;

/// A player's puppet car: its key is this bit with the player's id (shared
/// cars use their object id).
pub const PLAYER_CAR: u32 = 1 << 31;

/// A car's report window.
const WINDOW: Duration = Duration::from_secs(5);
/// What is kept unscored at most (at 60 fps, two seconds).
const KEEP: usize = 120;
/// A copy not steered for this long is forgotten.
const FORGET: Duration = Duration::from_secs(15);

/// How a copy relates to us.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    /// We ride in it.
    Rider,
    /// A player's car we watch.
    Watch,
    /// Shared traffic without a driver of its own here (a street car).
    Traffic,
    /// Shared traffic with its driver: a copied person's car.
    Npc,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Rider => "rider",
            Role::Watch => "watch",
            Role::Traffic => "traffic",
            Role::Npc => "npc",
        }
    }
}

struct Shown {
    /// The owner's time it stood for (s).
    cursor: f64,
    /// Where the copy was.
    at: [f32; 3],
    /// Where it was told to be.
    target: [f32; 3],
}

#[derive(Default)]
struct Window {
    ticks: u32,
    err: Vec<f32>,
    tgt: Vec<f32>,
    behind_ms: Vec<f32>,
    extrapolated: u32,
    gaps_ms: Vec<f32>,
    unscored: u32,
    travel_m: f32,
    travel_s: f32,
    owner_mps: f32,
    rtt_ms: f32,
    away_m: f32,
}

struct Trace {
    role: Role,
    shown: VecDeque<Shown>,
    newest_arrival: Option<Instant>,
    newest_time: u32,
    last_at: Option<([f32; 3], Instant)>,
    window: Window,
    since: Instant,
    seen: Instant,
}

#[derive(Default)]
struct Traces {
    by_car: HashMap<u32, Trace>,
    emitted: Option<Instant>,
}

static TRACES: Mutex<Option<Traces>> = Mutex::new(None);

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2])
}

/// Where the owner's car was at `t` (its clock, s), if samples on both sides
/// of it are known.
fn truth(history: &VecDeque<(PlayerState, Instant)>, t: f64) -> Option<[f32; 3]> {
    let time = |s: &PlayerState| f64::from(s.time) / 1000.0;
    let i = history.iter().position(|(s, _)| time(s) >= t)?;
    if i == 0 {
        return (time(&history[0].0) == t).then_some(history[0].0.pos);
    }
    let (a, b) = (&history[i - 1].0, &history[i].0);
    let span = time(b) - time(a);
    // Across a long hole the straight line between is no truth.
    if span <= 0.0 || span > 0.5 {
        return None;
    }
    let k = ((t - time(a)) / span) as f32;
    Some([0, 1, 2].map(|j| a.pos[j] + (b.pos[j] - a.pos[j]) * k))
}

fn pct(v: &mut [f32], q: f32) -> f32 {
    if v.is_empty() {
        return -1.0;
    }
    v.sort_by(f32::total_cmp);
    v[((v.len() - 1) as f32 * q).round() as usize]
}

/// Called each tick a copy of car `car` is steered: `history` is the run of
/// its owner's samples the sampler used, `cursor` the owner's time it showed
/// (s), `at` where the copy is, `target` where it was told to be, `here`
/// where our player is.
#[allow(clippy::too_many_arguments)]
pub fn note(car: u32, role: Role, history: &VecDeque<(PlayerState, Instant)>, cursor: f64, at: Option<Vector3>, target: [f32; 3], rtt: Option<Duration>, here: Option<Vector3>) {
    let now = Instant::now();
    let Some((newest, arrived)) = history.back() else { return };
    let mut all = TRACES.lock().unwrap_or_else(|e| e.into_inner());
    let all = all.get_or_insert_with(Traces::default);
    all.by_car.retain(|_, t| now.saturating_duration_since(t.seen) < FORGET);
    let t = all.by_car.entry(car).or_insert_with(|| Trace {
        role,
        shown: VecDeque::new(),
        newest_arrival: None,
        newest_time: newest.time,
        last_at: None,
        window: Window::default(),
        since: now,
        seen: now,
    });
    t.seen = now;
    t.role = t.role.min(role);
    // Arrivals of new samples for this car.
    if t.newest_arrival.is_some_and(|a| a != *arrived) && newest.time != t.newest_time {
        if let Some(before) = t.newest_arrival {
            t.window.gaps_ms.push(arrived.saturating_duration_since(before).as_secs_f32() * 1000.0);
        }
    }
    if t.newest_arrival != Some(*arrived) {
        t.newest_arrival = Some(*arrived);
        t.newest_time = newest.time;
    }
    let w = &mut t.window;
    w.ticks += 1;
    let behind = f64::from(newest.time) / 1000.0 - cursor;
    w.behind_ms.push((behind * 1000.0) as f32);
    if behind < 0.0 {
        w.extrapolated += 1;
    }
    w.owner_mps = newest.speed;
    w.rtt_ms = rtt.map_or(-1.0, |d| d.as_secs_f32() * 1000.0);
    w.away_m = here.zip(at).map_or(-1.0, |(here, at)| here.distance(at));
    if let Some(at) = at {
        let at = [at.x, at.y, at.z];
        if let Some((last, when)) = t.last_at {
            let dt = now.saturating_duration_since(when).as_secs_f32();
            if dt > 0.0 && dt < 0.5 {
                w.travel_m += dist(at, last);
                w.travel_s += dt;
            }
        }
        t.last_at = Some((at, now));
        t.shown.push_back(Shown { cursor, at, target });
        while t.shown.len() > KEEP {
            t.shown.pop_front();
            w.unscored += 1;
        }
    }
    // Score what the owner's samples now cover.
    let oldest = history.front().map_or(0.0, |(s, _)| f64::from(s.time) / 1000.0);
    let newest_t = f64::from(newest.time) / 1000.0;
    while let Some(s) = t.shown.front() {
        if s.cursor > newest_t {
            break;
        }
        let s = t.shown.pop_front().expect("front");
        match (s.cursor >= oldest).then(|| truth(history, s.cursor)).flatten() {
            Some(real) => {
                w.err.push(dist(s.at, real));
                w.tgt.push(dist(s.target, real));
            }
            None => w.unscored += 1,
        }
    }
}

/// The car's line, when its window is over: the rider's car first, then the
/// one that waited longest, one line a second in all. Also the registry audit, when it finds anything.
pub fn report() {
    let now = Instant::now();
    {
        static AUDITED: Mutex<Option<Instant>> = Mutex::new(None);
        let mut at = AUDITED.lock().unwrap_or_else(|e| e.into_inner());
        if at.is_none_or(|t| now.saturating_duration_since(t) >= WINDOW) {
            *at = Some(now);
            let (twice, both) = crate::objects::binding_audit();
            if twice + both > 0 {
                crate::stats::event(format!("ev=veh_registry bound_twice={twice} object_and_player_car={both}"));
            }
        }
    }
    let line = {
        let mut all = TRACES.lock().unwrap_or_else(|e| e.into_inner());
        let Some(all) = all.as_mut() else { return };
        if all.emitted.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1)) {
            return;
        }
        let Some((&car, _)) = all
            .by_car
            .iter()
            .filter(|(_, t)| now.saturating_duration_since(t.since) >= WINDOW && t.window.ticks > 0)
            .min_by_key(|(_, t)| (t.role != Role::Rider, t.since))
        else {
            return;
        };
        let t = all.by_car.get_mut(&car).expect("car");
        let mut w = std::mem::take(&mut t.window);
        let secs = now.saturating_duration_since(t.since).as_secs_f32();
        t.since = now;
        all.emitted = Some(now);
        let scored = w.err.len();
        let car = if car & PLAYER_CAR != 0 { format!("p{}", car & !PLAYER_CAR) } else { car.to_string() };
        format!(
            "ev=veh_trace car={car} role={} secs={secs:.1} ticks={} scored={scored} unscored={} err_p50={:.2} err_p95={:.2} err_max={:.2} tgt_p50={:.2} tgt_p95={:.2} behind_ms_p50={:.0} behind_ms_min={:.0} extrap_pct={:.0} gaps={} gap_ms_p50={:.0} gap_ms_p95={:.0} gap_ms_max={:.0} actual_mps={:.1} owner_mps={:.1} rtt_ms={:.0} away_m={:.0}",
            t.role.name(),
            w.ticks,
            w.unscored,
            pct(&mut w.err, 0.5),
            pct(&mut w.err, 0.95),
            pct(&mut w.err, 1.0),
            pct(&mut w.tgt, 0.5),
            pct(&mut w.tgt, 0.95),
            pct(&mut w.behind_ms, 0.5),
            pct(&mut w.behind_ms, 0.0),
            100.0 * w.extrapolated as f32 / w.ticks.max(1) as f32,
            w.gaps_ms.len(),
            pct(&mut w.gaps_ms, 0.5),
            pct(&mut w.gaps_ms, 0.95),
            pct(&mut w.gaps_ms, 1.0),
            if w.travel_s > 0.0 { w.travel_m / w.travel_s } else { -1.0 },
            w.owner_mps,
            w.rtt_ms,
            w.away_m,
        )
    };
    crate::stats::event(line);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(ms: u32, x: f32) -> PlayerState {
        PlayerState { time: ms, pos: [x, 0.0, 0.0], speed: 10.0, ..PlayerState::default() }
    }

    #[test]
    fn scores_what_was_shown_against_the_owner_at_the_same_moment() {
        let start = Instant::now();
        let mut history = VecDeque::new();
        // The owner drives at 10 m/s, a sample every 50 ms.
        for i in 0..4u32 {
            history.push_back((state(i * 50, i as f32 * 0.5), start));
        }
        // We showed its 75 ms moment 0.3 m short of where it was (0.75 m).
        note(7, Role::Rider, &history, 0.075, Some(Vector3::new(0.45, 0.0, 0.0)), [0.75, 0.0, 0.0], None, None);
        let all = TRACES.lock().unwrap();
        let w = &all.as_ref().unwrap().by_car[&7].window;
        assert_eq!(w.err.len(), 1);
        assert!((w.err[0] - 0.3).abs() < 1e-4, "{}", w.err[0]);
        assert!(w.tgt[0] < 1e-4);
        // 150 ms newest - 75 ms shown: 75 ms behind.
        assert!((w.behind_ms[0] - 75.0).abs() < 0.5);
    }

    #[test]
    fn no_truth_across_a_long_hole() {
        let start = Instant::now();
        let history: VecDeque<_> = [(state(0, 0.0), start), (state(900, 9.0), start)].into();
        assert!(truth(&history, 0.4).is_none());
    }
}
