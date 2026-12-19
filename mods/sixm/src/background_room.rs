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

use larp_mod_api::{Guid, Mod, Vector3};

use crate::direct_car::BACKGROUND_ROOM;
use crate::puppets::VehicleKey;

/// Places of the 80 only moving copies may use. From the test logs: within
/// 160 m of the receiving player about 5 NPC-driven and 10-15 driverless
/// moving cars at a time; 20 covers them with a little to spare. The
/// remaining threshold of 60 (`BACKGROUND_ROOM - MOVING_RESERVE`) is a
/// ceiling on **all** script cars (`direct_car::script_cars()` — players'
/// cars, moving traffic copies, NPC-driven cars, and parked copies
/// combined), not a count of parked copies alone.
pub(crate) const MOVING_RESERVE: u32 = 20;
/// Moving reserve when `copybudget on` is active (design 4: raised from 20 to 24
/// to cover busy arterial spikes). Switch OFF keeps [`MOVING_RESERVE`] (20).
pub(crate) const MOVING_RESERVE_BUDGET: u32 = 24;
/// Parked copies farther than this (m) give way first: what a player sees
/// of a street is mostly nearer.
pub(crate) const CORE: f32 = 100.0;
/// A copy is taken away only for a car at least this much (m) nearer.
pub(crate) const MARGIN: f32 = 40.0;
/// A copy within this (m) of the local player is never taken away.
pub(crate) const PROTECT_NEAR: f32 = 20.0;
/// A moving copy counts as waiting for room this long after it last asked.
const WAIT_FRESH: Duration = Duration::from_millis(1500);
/// Grace after a retired copy leaves `puppets::RETIRED` so the 100 ms
/// `script_cars()` cache and engine destroy queue settle before we evict more.
const DESTROY_SETTLE: Duration = Duration::from_millis(500);
/// Hard upper bound on keeping an in-flight eviction record, so a handle that
/// stays in `RETIRED` (e.g. restored when occupied) cannot wedge eviction.
const IN_FLIGHT_MAX: Duration = Duration::from_secs(10);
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
    /// Last pass: retired copies still waiting for deletion / settle.
    pub in_flight: u64,
    /// Last pass: live `copy_budget` aggregate headroom (additional cars).
    pub budget_free: Option<u32>,
    /// Last pass: tightest enforced `PerCar` pool name.
    pub tightest: Option<&'static str>,
    /// Last pass: `pop_counts[6]` (converted background copies).
    pub pop6: Option<u32>,
    /// Last pass: `pop_counts[7]` (counted script cars).
    pub pop7: Option<u32>,
}

/// Which eviction caller is asking for scan/budget allowance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvictCaller {
    Traffic,
    Moving,
}

/// Result of checking a caller's eviction allowance without consuming budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Allowance {
    Count(usize),
    /// Caller's own per-window scan cooldown has not elapsed.
    Cooldown,
    /// Scan cooldown elapsed, but the shared eviction budget is exhausted.
    BudgetExhausted,
}

/// Per-interval refusal and special-eviction counts since the last logged line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RefusalCounters {
    /// Refused because at least one seat read as occupied.
    pub seats_occ: u64,
    /// Refused because seat occupancy read as unreadable.
    pub seats_unread: u64,
    /// Refused because the copy read as attached (or towing a trailer).
    pub attach: u64,
    /// Refused because attachment status read as unreadable.
    pub attach_unread: u64,
    /// Refused because a remote occupant was inside or in the protection window.
    pub remote_occ: u64,
    /// Refused because the shared eviction budget was exhausted.
    pub budget: u64,
    /// Skipped because `in_flight` covered all waiting moving cars.
    pub inflight: u64,
    /// Evictions allowed through the unreadable parked-copy fallback rule.
    pub unread_ok: u64,
    /// Evictions performed by `make_traffic_room` (separate from `make_moving_room`).
    pub traf_evict: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    SeatsOcc,
    SeatsUnread,
    Attach,
    AttachUnread,
    RemoteOcc,
    UnreadOk,
}

/// Shared rolling per-window eviction budget across `make_traffic_room` and
/// `make_moving_room` (leaving `make_room` separate for players' own cars).
#[derive(Default)]
struct EvictBudget {
    used: Vec<Instant>,
}

impl EvictBudget {
    fn remaining(&mut self, now: Instant, max_per_window: usize, window: Duration) -> usize {
        self.used.retain(|t| now.saturating_duration_since(*t) < window);
        max_per_window.saturating_sub(self.used.len())
    }

    fn spend(&mut self, count: usize, now: Instant) {
        self.used.extend(std::iter::repeat_n(now, count));
    }
}

/// An evicted copy whose script-car slot may not yet have been freed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlight {
    guid: Guid,
    evicted_at: Instant,
    left_retired_at: Option<Instant>,
}

fn prune_in_flight(
    in_flight: &mut Vec<InFlight>,
    now: Instant,
    is_retired: impl Fn(Guid) -> bool,
) -> usize {
    in_flight.retain_mut(|entry| {
        if now.saturating_duration_since(entry.evicted_at) >= IN_FLIGHT_MAX {
            return false;
        }
        if is_retired(entry.guid) {
            entry.left_retired_at = None;
            return true;
        }
        let gone_at = *entry.left_retired_at.get_or_insert(now);
        now.saturating_duration_since(gone_at) < DESTROY_SETTLE
    });
    in_flight.len()
}

/// Returns the waiting moving cars (nearest-first slice) not already covered
/// by in-flight retirements.
pub(crate) fn waiting_after_in_flight(waiting: &[f32], in_flight: usize) -> &[f32] {
    waiting.get(in_flight..).unwrap_or(&[])
}

#[derive(Default)]
struct State {
    active: bool,
    parked: std::collections::HashSet<u32>,
    traffic: std::collections::HashSet<u32>,
    waiting: Vec<(VehicleKey, Vector3, Instant)>,
    in_flight: Vec<InFlight>,
    evict_budget: EvictBudget,
    traffic_last_scan: Option<Instant>,
    moving_last_scan: Option<Instant>,
    moving_inflight_noted: Option<Instant>,
    moving_budget_noted: Option<Instant>,
    traffic_budget_noted: Option<Instant>,
    script_cars_cache: Option<(Instant, Option<u32>)>,
    counters: Counters,
    last_logged: Counters,
    refusals: RefusalCounters,
    traffic_room_evicted: u64,
    last_log_at: Option<Instant>,
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    static STATE: std::sync::Mutex<Option<State>> = std::sync::Mutex::new(None);
    let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(s.get_or_insert_with(State::default))
}

/// Clears all session state (disconnect / story transition).
pub(crate) fn clear() {
    with(|s| *s = State::default());
}

fn evict_allowance_in(s: &mut State, now: Instant, caller: EvictCaller, max_per_window: usize, window: Duration) -> Allowance {
    let last = match caller {
        EvictCaller::Traffic => s.traffic_last_scan,
        EvictCaller::Moving => s.moving_last_scan,
    };
    if last.is_some_and(|t| now.saturating_duration_since(t) < window) {
        return Allowance::Cooldown;
    }
    let n = s.evict_budget.remaining(now, max_per_window, window);
    if n == 0 {
        Allowance::BudgetExhausted
    } else {
        Allowance::Count(n)
    }
}

/// How many evictions `caller` may perform right now under the shared
/// per-window budget and its own scan cooldown, distinguishing cooldown from
/// an exhausted shared budget. Does not consume either.
pub(crate) fn evict_allowance_detail(now: Instant, caller: EvictCaller, max_per_window: usize, window: Duration) -> Allowance {
    with(|s| evict_allowance_in(s, now, caller, max_per_window, window))
}

fn take_log_lines(s: &mut State, now: Instant) -> Option<(String, String)> {
    let changed = s.counters != s.last_logged || s.refusals != RefusalCounters::default();
    if !s.active || !changed || s.last_log_at.is_some_and(|t| now.saturating_duration_since(t) < LOG_EVERY) {
        return None;
    }
    s.last_log_at = Some(now);
    s.last_logged = s.counters;
    let main = summary(&s.counters);
    let refusals = refusals_summary(&s.refusals);
    s.refusals = RefusalCounters::default();
    Some((main, refusals))
}

fn note_inflight_once_in(s: &mut State, now: Instant, window: Duration) {
    if s.moving_inflight_noted.is_some_and(|t| now.saturating_duration_since(t) < window) {
        return;
    }
    s.moving_inflight_noted = Some(now);
    s.refusals.inflight += 1;
}

fn note_budget_once_in(s: &mut State, caller: EvictCaller, now: Instant, window: Duration) {
    let slot = match caller {
        EvictCaller::Traffic => &mut s.traffic_budget_noted,
        EvictCaller::Moving => &mut s.moving_budget_noted,
    };
    if slot.is_some_and(|t| now.saturating_duration_since(t) < window) {
        return;
    }
    *slot = Some(now);
    s.refusals.budget += 1;
}

/// Records an `in_flight` skip at most once per `window` for `make_moving_room`.
pub(crate) fn note_inflight_once(now: Instant, window: Duration) {
    with(|s| note_inflight_once_in(s, now, window));
}

/// Records an exhausted shared-budget refusal at most once per `window` per caller.
pub(crate) fn note_budget_once(caller: EvictCaller, now: Instant, window: Duration) {
    with(|s| note_budget_once_in(s, caller, now, window));
}

/// Counts one eviction refusal or fallback-allowed event for the current log interval.
pub(crate) fn note_refusal(kind: Refusal) {
    with(|s| match kind {
        Refusal::SeatsOcc => s.refusals.seats_occ += 1,
        Refusal::SeatsUnread => s.refusals.seats_unread += 1,
        Refusal::Attach => s.refusals.attach += 1,
        Refusal::AttachUnread => s.refusals.attach_unread += 1,
        Refusal::RemoteOcc => s.refusals.remote_occ += 1,
        Refusal::UnreadOk => s.refusals.unread_ok += 1,
    });
}

fn note_traffic_room_evictions_in(s: &mut State, count: u64) {
    if count == 0 {
        return;
    }
    s.traffic_room_evicted += count;
    s.refusals.traf_evict += count;
}

/// Records evictions performed by `make_traffic_room`, counted separately from
/// `make_moving_room`'s `evicted_traffic`.
pub(crate) fn note_traffic_room_evictions(count: u64) {
    if count == 0 {
        return;
    }
    with(|s| note_traffic_room_evictions_in(s, count));
}

/// Marks that `caller` completed its entering-vehicle guard and scanned at `now`.
pub(crate) fn note_evict_scan(now: Instant, caller: EvictCaller) {
    with(|s| match caller {
        EvictCaller::Traffic => s.traffic_last_scan = Some(now),
        EvictCaller::Moving => s.moving_last_scan = Some(now),
    });
}

/// Records `guids` actually evicted and queued for retirement at `now`:
/// spends from the shared eviction budget and tracks them as in flight.
pub(crate) fn record_evictions(guids: &[Guid], now: Instant) {
    if guids.is_empty() {
        return;
    }
    with(|s| {
        s.evict_budget.spend(guids.len(), now);
        for &guid in guids {
            s.in_flight.push(InFlight { guid, evicted_at: now, left_retired_at: None });
        }
    });
}

/// Number of evicted copies still waiting for deletion or destroy settle.
pub(crate) fn in_flight_count(now: Instant) -> usize {
    with(|s| prune_in_flight(&mut s.in_flight, now, crate::puppets::retired))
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

/// Whether a new parked copy may be asked for: only while total script cars
/// (all script vehicles, not just parked copies) are below 60, and never
/// while a moving copy waits for room. When the count is unreadable while
/// `directcars` is available, fail closed; when `directcars` is off, keep the
/// existing fail-open fallback to the title's own refusal.
pub(crate) fn parked_may_ask(script_cars: Option<u32>, moving_waiting: bool, direct_cars_available: bool) -> bool {
    if moving_waiting {
        return false;
    }
    match script_cars {
        Some(n) => n < BACKGROUND_ROOM - MOVING_RESERVE,
        None => !direct_cars_available,
    }
}

/// Whether a new parked copy may be asked for when `copybudget on` is active:
/// requires `budget_free > MOVING_RESERVE_BUDGET` (24), no moving copy waiting,
/// every enforced pool admitting, backstop admitting, and circuit breaker open.
pub(crate) fn parked_may_ask_budget(
    budget_free: u32,
    admitting: bool,
    moving_waiting: bool,
    breaker_paused: bool,
    backstop_admitting: bool,
) -> bool {
    !moving_waiting
        && !breaker_paused
        && admitting
        && backstop_admitting
        && budget_free > MOVING_RESERVE_BUDGET
}

/// [`parked_may_ask`] (or [`parked_may_ask_budget`] when `copybudget on`) for
/// now; a refusal is counted.
pub(crate) fn parked_room_open() -> bool {
    let now = Instant::now();
    let waiting = with(|s| s.waiting.iter().any(|(.., at)| now.saturating_duration_since(*at) < WAIT_FRESH));
    let open = if crate::copy_budget::active() {
        match crate::copy_budget::parked_budget_inputs() {
            Some((budget_free, admitting, breaker_paused, backstop_admitting)) => {
                parked_may_ask_budget(budget_free, admitting, waiting, breaker_paused, backstop_admitting)
            }
            None => false,
        }
    } else {
        parked_may_ask(script_cars_now(), waiting, crate::direct_car::available())
    };
    if !open {
        with(|s| s.counters.parked_held += 1);
    }
    open
}

/// The title's script-car count, read at most every 100 ms: every waiting
/// parked copy asks every tick (as for `direct_car::room_for_street_cars`).
pub(crate) fn script_cars_now() -> Option<u32> {
    let cached = with(|s| match s.script_cars_cache {
        Some((at, n)) if at.elapsed() < Duration::from_millis(100) => Some(n),
        _ => None,
    });
    if let Some(n) = cached {
        return n;
    }
    let n = crate::direct_car::script_cars();
    with(|s| s.script_cars_cache = Some((Instant::now(), n)));
    n
}

/// Places of the reserve in use with `script_cars` made.
pub(crate) fn reserve_used(script_cars: Option<u32>) -> u32 {
    script_cars.map_or(0, |n| n.saturating_sub(BACKGROUND_ROOM - MOVING_RESERVE).min(MOVING_RESERVE))
}

/// Count of fresh moving copies waiting for room, without allocating.
pub(crate) fn waiting_count(now: Instant) -> usize {
    with(|s| {
        s.waiting.retain(|(.., at)| now.saturating_duration_since(*at) < WAIT_FRESH);
        s.waiting.len()
    })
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
pub(crate) fn note_pass(waiting_now: usize, script_cars: Option<u32>, in_flight: usize) {
    let bf = crate::copy_budget::last_summary_fields();
    with(|s| {
        s.counters.waiting_now = waiting_now as u64;
        s.counters.script_cars = script_cars;
        s.counters.reserve_used = u64::from(reserve_used(script_cars));
        s.counters.in_flight = in_flight as u64;
        s.counters.budget_free = bf.budget_free;
        s.counters.tightest = bf.tightest;
        s.counters.pop6 = bf.pop6;
        s.counters.pop7 = bf.pop7;
    });
}

pub(crate) fn summary(c: &Counters) -> String {
    let opt = |v: Option<u32>| v.map_or_else(|| "na".to_owned(), |n| n.to_string());
    format!(
        "ev=background_room script_cars={} reserve_used={} moving_waiting={} moving_waited={} parked_held={} evicted_parked={} evicted_traffic={} budget_free={} tightest={} pop6={} pop7={} in_flight={}",
        c.script_cars.map_or_else(|| "unread".to_owned(), |n| n.to_string()),
        c.reserve_used,
        c.waiting_now,
        c.moving_waited,
        c.parked_held,
        c.evicted_parked,
        c.evicted_traffic,
        opt(c.budget_free),
        c.tightest.unwrap_or("none"),
        opt(c.pop6),
        opt(c.pop7),
        c.in_flight,
    )
}

/// Delta counts since the last logged `ev=background_room_refusals` line.
///
/// Field units:
/// - `seats_occ`, `seats_unread`, `attach`, `attach_unread`, `remote_occ`:
///   per candidate per `ROOM_EVERY` (1 s) scan.
/// - `budget`: per `ROOM_EVERY` (1 s) window per caller (`make_traffic_room` /
///   `make_moving_room`) when the shared eviction budget is exhausted (excludes
///   scan cooldown).
/// - `inflight`: per `ROOM_EVERY` (1 s) window in `make_moving_room` when
///   `in_flight` covers all waiting moving cars.
/// - `unread_ok`: per eviction allowed through the unreadable parked-copy fallback.
/// - `traf_evict`: per eviction performed by `make_traffic_room`.
pub(crate) fn refusals_summary(r: &RefusalCounters) -> String {
    format!(
        "ev=background_room_refusals seats_occ={} seats_unread={} attach={} attach_unread={} remote_occ={} budget={} inflight={} unread_ok={} traf_evict={}",
        r.seats_occ,
        r.seats_unread,
        r.attach,
        r.attach_unread,
        r.remote_occ,
        r.budget,
        r.inflight,
        r.unread_ok,
        r.traf_evict,
    )
}

/// One line pair every 15 s at most while the rule applies and something changed.
/// Refusal counters are deltas since the last logged line and reset after logging.
pub(crate) fn maybe_log(m: &Mod, now: Instant) {
    let lines = with(|s| take_log_lines(s, now));
    if let Some((main, refusals)) = lines {
        m.log(&main);
        crate::stats::event(main);
        m.log(&refusals);
        crate::stats::event(refusals);
    }
}

/// The console's view (`trafficcars` with no argument).
pub(crate) fn report() -> String {
    with(|s| {
        format!(
            "{} active={} traffic_room_evicted={}; {}",
            summary(&s.counters),
            u8::from(s.active),
            s.traffic_room_evicted,
            refusals_summary(&s.refusals),
        )
    })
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
        assert!(parked_may_ask(Some(limit - 1), false, true));
        assert!(!parked_may_ask(Some(limit), false, true));
        assert!(!parked_may_ask(Some(BACKGROUND_ROOM), false, true));
        // Nor while a moving copy waits for room, reserve or not.
        assert!(!parked_may_ask(Some(10), true, true));
        // Unread with directcars available: fail closed for parked copies.
        assert!(!parked_may_ask(None, false, true));
        // Unread with directcars off: keep fail-open fallback to the title.
        assert!(parked_may_ask(None, false, false));
        assert!(!parked_may_ask(None, true, false));
        assert_eq!(reserve_used(Some(limit - 5)), 0);
        assert_eq!(reserve_used(Some(limit + 7)), 7);
        assert_eq!(reserve_used(Some(100)), MOVING_RESERVE);
        assert_eq!(reserve_used(None), 0);
    }

    #[test]
    fn switch_off_matches_legacy_fixed_80_table_exactly() {
        // Table of (script_cars, moving_waiting, direct_cars_available, expected)
        // matching main's fixed 80 / MOVING_RESERVE=20 / parked<60 rule.
        let cases: [(Option<u32>, bool, bool, bool); 9] = [
            (Some(0), false, true, true),
            (Some(59), false, true, true),
            (Some(60), false, true, false),
            (Some(79), false, true, false),
            (Some(80), false, true, false),
            (Some(100), false, true, false),
            (Some(10), true, true, false),
            (None, false, true, false),
            (None, false, false, true),
        ];
        assert_eq!(BACKGROUND_ROOM, 80);
        assert_eq!(MOVING_RESERVE, 20);
        for (sc, waiting, direct_ok, expected) in cases {
            assert_eq!(
                parked_may_ask(sc, waiting, direct_ok),
                expected,
                "case ({sc:?}, {waiting}, {direct_ok})"
            );
        }
    }

    #[test]
    fn parked_may_ask_budget_respects_reserve_24_boundary_and_guards() {
        assert_eq!(MOVING_RESERVE_BUDGET, 24);
        // Boundary: 24 is held, 25 is allowed.
        assert!(!parked_may_ask_budget(24, true, false, false, true));
        assert!(parked_may_ask_budget(25, true, false, false, true));
        // Any guard false holds parked copies even with high budget_free.
        assert!(!parked_may_ask_budget(100, false, false, false, true));
        assert!(!parked_may_ask_budget(100, true, true, false, true));
        assert!(!parked_may_ask_budget(100, true, false, true, true));
        assert!(!parked_may_ask_budget(100, true, false, false, false));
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
            in_flight: u64::MAX,
            budget_free: Some(u32::MAX),
            tightest: Some("aadb8"),
            pop6: Some(u32::MAX),
            pop7: Some(u32::MAX),
        };
        let line = summary(&c);
        assert!(line.len() < 400, "len={} {line}", line.len());
        assert!(line.chars().all(|ch| ch.is_ascii_alphanumeric() || "_=. -".contains(ch)), "{line}");
        assert!(line.contains("budget_free="));
        assert!(line.contains("tightest="));
        assert!(line.contains("pop6="));
        assert!(line.contains("pop7="));
        assert!(line.contains("in_flight="));
        assert!(summary(&Counters::default()).contains("script_cars=unread"));

        let r = RefusalCounters {
            seats_occ: u64::MAX,
            seats_unread: u64::MAX,
            attach: u64::MAX,
            attach_unread: u64::MAX,
            remote_occ: u64::MAX,
            budget: u64::MAX,
            inflight: u64::MAX,
            unread_ok: u64::MAX,
            traf_evict: u64::MAX,
        };
        let rline = refusals_summary(&r);
        assert!(rline.len() < 400, "len={} {rline}", rline.len());
        assert!(rline.chars().all(|ch| ch.is_ascii_alphanumeric() || "_=. -".contains(ch)), "{rline}");
    }

    #[test]
    fn evict_allowance_distinguishes_cooldown_from_exhausted_budget() {
        let mut s = State::default();
        let t0 = Instant::now();
        let window = Duration::from_secs(1);
        assert_eq!(evict_allowance_in(&mut s, t0, EvictCaller::Moving, 4, window), Allowance::Count(4));
        s.moving_last_scan = Some(t0);
        // Inside Moving's own window -> Cooldown (not BudgetExhausted).
        assert_eq!(
            evict_allowance_in(&mut s, t0 + Duration::from_millis(500), EvictCaller::Moving, 4, window),
            Allowance::Cooldown
        );
        // Exhaust shared budget via Traffic at t0 + 100 ms.
        s.evict_budget.spend(4, t0 + Duration::from_millis(100));
        // After Moving's cooldown expires at t0 + 1 s, budget is still exhausted for 100 ms.
        assert_eq!(
            evict_allowance_in(&mut s, t0 + window, EvictCaller::Moving, 4, window),
            Allowance::BudgetExhausted
        );
        // After the spent slots expire at t0 + 1.1 s, budget is available again.
        assert_eq!(
            evict_allowance_in(&mut s, t0 + Duration::from_millis(1100), EvictCaller::Moving, 4, window),
            Allowance::Count(4)
        );
    }

    #[test]
    fn refusal_counters_track_deltas_and_reset_after_logging() {
        let t0 = Instant::now();
        let mut s = State { active: true, ..State::default() };
        s.refusals = RefusalCounters {
            seats_occ: 1,
            seats_unread: 2,
            attach: 3,
            attach_unread: 4,
            remote_occ: 5,
            budget: 6,
            inflight: 7,
            unread_ok: 8,
            traf_evict: 9,
        };
        s.traffic_room_evicted = 9;
        let (main, refusals) = take_log_lines(&mut s, t0).expect("should emit lines");
        assert!(main.contains("evicted_traffic=0"), "{main}");
        assert_eq!(
            refusals,
            "ev=background_room_refusals seats_occ=1 seats_unread=2 attach=3 attach_unread=4 remote_occ=5 budget=6 inflight=7 unread_ok=8 traf_evict=9"
        );
        assert_eq!(s.refusals, RefusalCounters::default(), "deltas reset after logging");
        assert_eq!(s.traffic_room_evicted, 9, "cumulative count preserved");
        assert!(take_log_lines(&mut s, t0 + LOG_EVERY).is_none(), "no change -> no repeat");
    }

    #[test]
    fn inflight_and_budget_notes_rate_limit_once_per_window_and_zero_traffic_is_noop() {
        let t0 = Instant::now();
        let w = Duration::from_secs(1);
        let mut s = State::default();
        note_inflight_once_in(&mut s, t0, w);
        note_inflight_once_in(&mut s, t0 + Duration::from_millis(500), w);
        assert_eq!(s.refusals.inflight, 1);
        note_inflight_once_in(&mut s, t0 + w, w);
        assert_eq!(s.refusals.inflight, 2);

        note_budget_once_in(&mut s, EvictCaller::Moving, t0, w);
        note_budget_once_in(&mut s, EvictCaller::Moving, t0 + Duration::from_millis(200), w);
        note_budget_once_in(&mut s, EvictCaller::Traffic, t0 + Duration::from_millis(200), w);
        assert_eq!(s.refusals.budget, 2, "once per caller per window");
        note_budget_once_in(&mut s, EvictCaller::Moving, t0 + w, w);
        assert_eq!(s.refusals.budget, 3);

        note_traffic_room_evictions_in(&mut s, 0);
        assert_eq!(s.refusals.traf_evict, 0);
        assert_eq!(s.traffic_room_evicted, 0);
        note_traffic_room_evictions(0);
        let rep = report();
        assert!(rep.contains("traf_evict=0"), "{rep}");
        assert!(rep.contains("traffic_room_evicted=0"), "{rep}");
    }

    #[test]
    fn shared_eviction_budget_caps_combined_rate_and_expires_after_window() {
        let t0 = Instant::now();
        let window = Duration::from_secs(1);
        let mut budget = EvictBudget::default();
        assert_eq!(budget.remaining(t0, 4, window), 4);
        // Traffic evicts 3 at t0: moving sees only 1 left in the same tick.
        budget.spend(3, t0);
        assert_eq!(budget.remaining(t0, 4, window), 1);
        // Moving evicts 1 at t0 + 400 ms: nothing left for either caller.
        let t1 = t0 + Duration::from_millis(400);
        budget.spend(1, t1);
        assert_eq!(budget.remaining(t1, 4, window), 0);
        // At t0 + 1 s, the 3 from t0 expire while the 1 from t0 + 400 ms stays.
        let t2 = t0 + window;
        assert_eq!(budget.remaining(t2, 4, window), 3);
        // At t1 + 1 s, all 4 have expired.
        assert_eq!(budget.remaining(t1 + window, 4, window), 4);
    }

    #[test]
    fn in_flight_evictions_prevent_over_eviction_during_retire_and_settle() {
        let g1 = Guid { low: 1, high: 0 };
        let g2 = Guid { low: 2, high: 0 };
        let t0 = Instant::now();
        let mut in_flight = vec![
            InFlight { guid: g1, evicted_at: t0, left_retired_at: None },
            InFlight { guid: g2, evicted_at: t0, left_retired_at: None },
        ];
        // Both still in RETIRED at t = 1 s: both count as in flight.
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(prune_in_flight(&mut in_flight, t1, |_| true), 2);
        // g1 leaves RETIRED at t = 2 s while g2 stays: g1 stays counted for DESTROY_SETTLE.
        let t2 = t0 + Duration::from_secs(2);
        assert_eq!(prune_in_flight(&mut in_flight, t2, |g| g == g2), 2);
        assert_eq!(in_flight[0].left_retired_at, Some(t2));
        // Before DESTROY_SETTLE elapses, g1 still counts.
        assert_eq!(prune_in_flight(&mut in_flight, t2 + Duration::from_millis(400), |g| g == g2), 2);
        // Once DESTROY_SETTLE elapses, g1 drops and only g2 remains.
        assert_eq!(prune_in_flight(&mut in_flight, t2 + DESTROY_SETTLE, |g| g == g2), 1);
        assert_eq!(in_flight[0].guid, g2);
        // Even a stuck entry drops after IN_FLIGHT_MAX.
        assert_eq!(prune_in_flight(&mut in_flight, t0 + IN_FLIGHT_MAX, |_| true), 0);
    }

    #[test]
    fn waiting_after_in_flight_skips_nearest_waiting_cars() {
        let waiting = [20.0, 30.0, 120.0];
        assert_eq!(waiting_after_in_flight(&waiting, 0), &[20.0, 30.0, 120.0]);
        assert_eq!(waiting_after_in_flight(&waiting, 2), &[120.0]);
        assert!(waiting_after_in_flight(&waiting, 3).is_empty());
        assert!(waiting_after_in_flight(&waiting, 5).is_empty());
    }

    #[test]
    fn state_default_clears_session_fields() {
        let t0 = Instant::now();
        let mut s = State { active: true, ..State::default() };
        s.parked.insert(1);
        s.traffic.insert(2);
        s.waiting.push((VehicleKey::Npc(3), Vector3::default(), t0));
        s.in_flight.push(InFlight { guid: Guid { low: 4, high: 0 }, evicted_at: t0, left_retired_at: None });
        s.evict_budget.spend(3, t0);
        s.traffic_last_scan = Some(t0);
        s.moving_last_scan = Some(t0);
        s.moving_inflight_noted = Some(t0);
        s.moving_budget_noted = Some(t0);
        s.traffic_budget_noted = Some(t0);
        s.script_cars_cache = Some((t0, Some(80)));
        s.counters.evicted_parked = 5;
        s.refusals.seats_unread = 3;
        s.traffic_room_evicted = 7;
        s = State::default();
        assert!(!s.active);
        assert!(s.parked.is_empty() && s.traffic.is_empty() && s.waiting.is_empty());
        assert!(s.in_flight.is_empty());
        assert_eq!(s.evict_budget.remaining(t0, 4, Duration::from_secs(1)), 4);
        assert!(s.traffic_last_scan.is_none() && s.moving_last_scan.is_none());
        assert!(s.moving_inflight_noted.is_none() && s.moving_budget_noted.is_none() && s.traffic_budget_noted.is_none());
        assert!(s.script_cars_cache.is_none());
        assert_eq!(s.counters, Counters::default());
        assert_eq!(s.refusals, RefusalCounters::default());
        assert_eq!(s.traffic_room_evicted, 0);
    }
}
