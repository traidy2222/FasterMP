//! Driverless moving traffic shared as first-class vehicle objects (`TRAFFIC_TAG`).
//!
//! Distant ambient traffic moves without a driver ped until it comes within
//! roughly 70-100 m of a player. When both client and server negotiate
//! [`larp_net::world::SHARED_TRAFFIC_VEHICLES`] and the local `trafficcars`
//! switch is on (off by default until verified in a two-game test), the
//! street's population owner shares those moving empty road cars as
//! `ObjectKind::Vehicle` objects tagged with `PARKED_TAG | TRAFFIC_TAG | seq`,
//! updates their pose through [`crate::objects`], and hands off cleanly to the
//! existing driver-ped path ([`crate::npcs`]) if an ambient NPC driver later
//! appears in the driver seat (removing the vehicle object first so two shared
//! representations never exist at once). Followers steer the driverless copies
//! through `objects::steer_copy` and retire matching local ambient driverless
//! duplicates under narrow, fail-closed checks.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, Vector3, game};
use larp_net::{
    AMBIENT_TAG_SEQ_MASK, Client, ObjectKind, PARKED_TAG, TRAFFIC_TAG, View,
};

use crate::{objects, parked, puppets, world};

/// Most driverless moving traffic vehicles this client shares at once
/// (bounded below the server's `MAX_TRAFFIC_EACH = 64`).
pub(crate) const MAX_SHARED_TRAFFIC: usize = 32;
/// Most local duplicate driverless moving cars removed in one scan.
const CLEAR_MOST: usize = 10;
/// Minimum speed (m/s) across two consecutive scans before a driverless car
/// qualifies, so bumped or rolling parked cars stay with `parked.rs`.
pub(crate) const MOVING_MIN_SPEED: f32 = 1.5;
/// Shared within this radius (m) of our player.
pub(crate) const SHARE_RADIUS: f32 = 250.0;
/// Wait for a reliable `Share` grant before forgetting a pending handle.
const PENDING_WAIT: Duration = Duration::from_secs(5);
/// Coalesce duplicate `Remove` requests across the transport retry window.
const REMOVE_RETRY: Duration = Duration::from_secs(6);
/// Do not re-share the same vehicle as a traffic object right after handing it
/// off to an NPC driver, preventing pop/flapping.
pub(crate) const HANDOFF_COOLDOWN: Duration = Duration::from_secs(5);
/// Rate-limit periodic summary logs.
const LOG_EVERY: Duration = Duration::from_secs(15);
/// Default state of the `trafficcars` console toggle (off until two-game tested).
pub(crate) const DEFAULT_ENABLED: bool = false;

/// Console toggle (`trafficcars on/off`). Active only when also negotiated with the server.
static ENABLED: AtomicBool = AtomicBool::new(DEFAULT_ENABLED);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn active(view: &View) -> bool {
    active_with(enabled(), view.mod_bits)
}

pub(crate) fn active_with(switch_on: bool, mod_bits: u32) -> bool {
    switch_on && mod_bits & larp_net::world::SHARED_TRAFFIC_VEHICLES != 0
}

pub fn set_enabled(on: bool) -> String {
    ENABLED.store(on, Ordering::Relaxed);
    format!("sharing driverless moving traffic vehicles: {}", if on { "on" } else { "off" })
}

pub fn command(arg: Option<&str>, view: Option<&View>) -> String {
    match arg {
        Some("off") => set_enabled(false),
        Some("on") => set_enabled(true),
        _ => report(view),
    }
}

pub fn report(view: Option<&View>) -> String {
    let on = enabled();
    let (neg, owned) = match view {
        Some(v) => (
            if v.mod_bits & larp_net::world::SHARED_TRAFFIC_VEHICLES != 0 { "yes" } else { "no" },
            v.objects.values().filter(|o| o.is_traffic_vehicle() && Some(o.owner) == v.id).count(),
        ),
        None => ("disconnected", 0),
    };
    with(|s| {
        let c = &s.counters;
        format!(
            "trafficcars: switch={} negotiated={neg} owned={owned} pending={} shared={} copies={} dups_removed={} {}",
            if on { "on" } else { "off" },
            s.pending.len(),
            c.driverless_shared,
            c.copies_created,
            c.duplicates_removed,
            c.refusals.summary(),
        )
    })
}

/// Reasons a candidate share or duplicate removal was refused (fail-closed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusalReason {
    Disabled,
    Cap,
    ScanLimit,
    Mission,
    Player,
    Entering,
    Occupied,
    Protected,
    Binding,
    Unreadable,
    Unmatched,
    Excluded,
    NotMoving,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Refusals {
    pub disabled: u64,
    pub cap: u64,
    pub scan_limit: u64,
    pub mission: u64,
    pub player: u64,
    pub entering: u64,
    pub occupied: u64,
    pub protected: u64,
    pub binding: u64,
    pub unreadable: u64,
    pub unmatched: u64,
    pub excluded: u64,
}

impl Refusals {
    pub(crate) fn bump(&mut self, reason: RefusalReason) {
        match reason {
            RefusalReason::Disabled => self.disabled += 1,
            RefusalReason::Cap => self.cap += 1,
            RefusalReason::ScanLimit => self.scan_limit += 1,
            RefusalReason::Mission => self.mission += 1,
            RefusalReason::Player => self.player += 1,
            RefusalReason::Entering => self.entering += 1,
            RefusalReason::Occupied => self.occupied += 1,
            RefusalReason::Protected => self.protected += 1,
            RefusalReason::Binding => self.binding += 1,
            RefusalReason::Unreadable => self.unreadable += 1,
            RefusalReason::Unmatched => self.unmatched += 1,
            RefusalReason::Excluded => self.excluded += 1,
            RefusalReason::NotMoving => {}
        }
    }

    pub(crate) fn summary(&self) -> String {
        format!(
            "refused_disabled={} refused_cap={} refused_scan={} refused_mission={} refused_player={} refused_entering={} refused_occupied={} refused_protected={} refused_binding={} refused_unreadable={} refused_unmatched={} refused_excluded={}",
            self.disabled,
            self.cap,
            self.scan_limit,
            self.mission,
            self.player,
            self.entering,
            self.occupied,
            self.protected,
            self.binding,
            self.unreadable,
            self.unmatched,
            self.excluded,
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counters {
    driverless_shared: u64,
    copies_created: u64,
    duplicates_removed: u64,
    refusals: Refusals,
}

/// Tracks vehicles confirmed moving above [`MOVING_MIN_SPEED`] across
/// consecutive scans so a briefly bumped parked car does not qualify.
#[derive(Default)]
pub(crate) struct MovingTracker {
    prev: HashSet<Guid>,
    curr: HashSet<Guid>,
}

impl MovingTracker {
    /// Records `car` as moving this scan; returns `true` only if it was also
    /// recorded on the immediately preceding scan.
    pub(crate) fn observe(&mut self, car: Guid) -> bool {
        self.curr.insert(car);
        self.prev.contains(&car)
    }

    /// Advances the scan window so only cars seen moving this scan remain in `prev`.
    pub(crate) fn end_scan(&mut self) {
        self.prev = std::mem::take(&mut self.curr);
    }

    pub(crate) fn clear(&mut self) {
        self.prev.clear();
        self.curr.clear();
    }
}

/// Returns true while a post-handoff cooldown is still active for a vehicle.
pub(crate) fn handoff_cooldown_active(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|t| t > now)
}

#[derive(Default)]
struct State {
    next_tag: u32,
    pending: HashMap<u32, (Guid, Instant, u64, [f32; 3])>,
    remove_requested: HashMap<u32, Instant>,
    handoff_cooldown: HashMap<Guid, Instant>,
    moving: MovingTracker,
    counters: Counters,
    last_logged: Counters,
    last_log_at: Option<Instant>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static CAR_MODELS: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);
static TRAIN_MODELS: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(State::default))
}

/// Caches only confirmed `Some(bool)` results without holding the lock across
/// the native query; never caches `None` or model `0`.
pub(crate) fn cached_bool_query(
    slot: &Mutex<Option<HashMap<u64, bool>>>,
    model: u64,
    ask: impl FnOnce(u64) -> Option<bool>,
) -> Option<bool> {
    if model == 0 {
        return None;
    }
    if let Some(&v) = slot.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|c| c.get(&model)) {
        return Some(v);
    }
    let v = ask(model)?;
    slot.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(model, v);
    Some(v)
}

/// Fail-closed cached `IS_THIS_MODEL_A_CAR` check.
pub(crate) fn is_car(m: &Mod, model: u64) -> Option<bool> {
    cached_bool_query(&CAR_MODELS, model, |md| {
        m.call(n::IS_THIS_MODEL_A_CAR, &Args::new().u64(md)).map(|r| r.bool())
    })
}

/// Fail-closed cached `IS_THIS_MODEL_A_TRAIN` check.
pub(crate) fn is_train(m: &Mod, model: u64) -> Option<bool> {
    cached_bool_query(&TRAIN_MODELS, model, |md| {
        m.call(n::IS_THIS_MODEL_A_TRAIN, &Args::new().u64(md)).map(|r| r.bool())
    })
}

/// Fail-closed attachment check: returns `Some(true)` if attached to anything
/// (trailer, towed car, transporter cargo), `Some(false)` only when all checks
/// confirm unattached, and `None` when any native read fails.
fn is_attached(m: &Mod, car: Guid) -> Option<bool> {
    let args = Args::new().guid(car);
    if m.call(n::IS_ENTITY_ATTACHED, &args).map(|r| r.bool())? {
        return Some(true);
    }
    if m.call(n::IS_ENTITY_ATTACHED_TO_ANY_VEHICLE, &args).map(|r| r.bool())? {
        return Some(true);
    }
    let parent = m.call(n::GET_ENTITY_ATTACHED_TO, &args).map(|r| r.guid())?;
    Some(parent != Guid::NONE)
}

/// Drop connection-scoped pending handle claims. Preserve tag sequence across reconnects.
pub fn clear() {
    with(|s| {
        s.pending.clear();
        s.remove_requested.clear();
        s.handoff_cooldown.clear();
        s.moving.clear();
    });
}

pub fn pending_car(g: Guid) -> bool {
    with(|s| s.pending.values().any(|(car, ..)| *car == g))
}

pub(crate) fn note_copy_created() {
    with(|s| s.counters.copies_created += 1);
}

/// Advances the 30-bit local sequence counter and pairs it with `PARKED_TAG | TRAFFIC_TAG`.
pub(crate) fn next_traffic_tag(seq: u32) -> (u32, u32) {
    let next = seq.wrapping_add(1) & AMBIENT_TAG_SEQ_MASK;
    let next = if next == 0 { 1 } else { next };
    (next, next | PARKED_TAG | TRAFFIC_TAG)
}

fn matches_request(model: u64, pos: [f32; 3], grant_model: u64, grant_pos: [f32; 3]) -> bool {
    model != 0 && model == grant_model && pos == grant_pos
}

/// Redeems an owner's local vehicle handle for a `TRAFFIC_TAG` grant.
pub fn claim(m: &Mod, tag: u32, model: u64, pos: [f32; 3]) -> parked::Claim {
    let Some((g, _, asked, at)) = with(|s| s.pending.get(&tag).copied()) else {
        return parked::Claim::Reject;
    };
    if tag & TRAFFIC_TAG == 0 || !matches_request(asked, at, model, pos) {
        return parked::Claim::Reject;
    }
    match world::existence(m, g) {
        Some(false) => {
            with(|s| s.pending.remove(&tag));
            return parked::Claim::Reject;
        }
        None => return parked::Claim::Defer,
        Some(true) => {}
    }
    match world::model_of(m, g) {
        None | Some(0) => parked::Claim::Defer,
        Some(actual) if actual == model => {
            // If an ambient NPC driver already appeared before the grant arrived,
            // reject the driverless vehicle grant so legacy `npcs.rs` shares the
            // driver without two simultaneous shared representations.
            let player = game::player_ped(m);
            if let Some(Some(driver)) = world::seat_occupant(m, g, -1)
                && !is_player_or_puppet(m, driver, player)
            {
                with(|s| s.pending.remove(&tag));
                return parked::Claim::Reject;
            }
            with(|s| s.pending.remove(&tag));
            parked::Claim::Bound(g)
        }
        _ => {
            with(|s| s.pending.remove(&tag));
            parked::Claim::Reject
        }
    }
}

/// Pure observations for evaluating whether a local vehicle is an eligible
/// driverless moving traffic car (used for both owner sharing and receiver
/// duplicate removal).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CandidateReads {
    pub claimed_or_tracked: bool,
    pub protected_or_used: bool,
    pub player_vehicle: bool,
    /// `Some(true)` if the local player is entering this car, `Some(false)` if not,
    /// `None` if entry state could not be read (fail-closed).
    pub entering: Option<bool>,
    /// True if a remote copy of the same model is still being spawned/bound here.
    pub binding_copy: bool,
    pub exists: Option<bool>,
    pub model: Option<u64>,
    /// Fail-closed boat check (`None` = unreadable).
    pub floats: Option<bool>,
    /// Fail-closed heli/plane check (`None` = unreadable).
    pub flies: Option<bool>,
    /// Fail-closed train check (`None` = unreadable).
    pub train: Option<bool>,
    /// Fail-closed car-class check (`IS_THIS_MODEL_A_CAR == Some(true)` required).
    pub is_car: Option<bool>,
    pub mission: Option<bool>,
    pub speed: Option<f32>,
    /// `GET_ENTITY_POPULATION_TYPE`: must be ambient traffic (`4` or `6`).
    pub population_type: Option<i32>,
    /// Fail-closed attachment check (`Some(true)` = trailer/towed/loaded, `None` = unreadable).
    pub attached: Option<bool>,
    /// Driver seat confirmed free via `IS_VEHICLE_SEAT_FREE(car, -1)`.
    pub driver_free: Option<bool>,
    /// Each seat (`-1..count`): `Some(true)` empty, `Some(false)` occupied, `None` unread.
    pub seats: Option<Vec<Option<bool>>>,
}

/// Pure fail-closed check: only a confirmed non-mission, ambient (pop 4/6),
/// unattached, non-player, unentered, unbound, moving road car with every seat
/// empty qualifies.
pub(crate) fn qualifies_driverless_moving(r: &CandidateReads) -> Result<(), RefusalReason> {
    if r.claimed_or_tracked || r.binding_copy {
        return Err(RefusalReason::Binding);
    }
    if r.player_vehicle {
        return Err(RefusalReason::Player);
    }
    if r.protected_or_used {
        return Err(RefusalReason::Protected);
    }
    match r.entering {
        Some(true) => return Err(RefusalReason::Entering),
        None => return Err(RefusalReason::Unreadable),
        Some(false) => {}
    }
    if r.exists != Some(true) || r.model.is_none_or(|v| v == 0) {
        return Err(RefusalReason::Unreadable);
    }
    match r.floats {
        Some(true) => return Err(RefusalReason::Excluded),
        None => return Err(RefusalReason::Unreadable),
        Some(false) => {}
    }
    match r.flies {
        Some(true) => return Err(RefusalReason::Excluded),
        None => return Err(RefusalReason::Unreadable),
        Some(false) => {}
    }
    match r.train {
        Some(true) => return Err(RefusalReason::Excluded),
        None => return Err(RefusalReason::Unreadable),
        Some(false) => {}
    }
    match r.is_car {
        Some(true) => {}
        Some(false) => return Err(RefusalReason::Excluded),
        None => return Err(RefusalReason::Unreadable),
    }
    match r.mission {
        Some(true) => return Err(RefusalReason::Mission),
        None => return Err(RefusalReason::Unreadable),
        Some(false) => {}
    }
    match r.speed {
        Some(v) if v.is_finite() && v > MOVING_MIN_SPEED => {}
        Some(v) if v.is_finite() => return Err(RefusalReason::NotMoving),
        _ => return Err(RefusalReason::Unreadable),
    }
    match r.population_type {
        Some(4 | 6) => {}
        Some(_) => return Err(RefusalReason::Excluded),
        None => return Err(RefusalReason::Unreadable),
    }
    match r.attached {
        Some(true) => return Err(RefusalReason::Excluded),
        None => return Err(RefusalReason::Unreadable),
        Some(false) => {}
    }
    match r.driver_free {
        Some(true) => {}
        Some(false) => return Err(RefusalReason::Occupied),
        None => return Err(RefusalReason::Unreadable),
    }
    let Some(seats) = r.seats.as_ref().filter(|s| !s.is_empty()) else {
        return Err(RefusalReason::Unreadable);
    };
    for &empty in seats {
        match empty {
            Some(true) => {}
            Some(false) => return Err(RefusalReason::Occupied),
            None => return Err(RefusalReason::Unreadable),
        }
    }
    Ok(())
}

/// Pure cap accounting for sharing a new driverless traffic vehicle.
pub(crate) fn owner_cap_allows(
    owned: usize,
    pending: usize,
    added_this_scan: usize,
    max_new_this_scan: usize,
) -> Result<(), RefusalReason> {
    if owned.saturating_add(pending) >= MAX_SHARED_TRAFFIC {
        return Err(RefusalReason::Cap);
    }
    if added_this_scan >= max_new_this_scan {
        return Err(RefusalReason::ScanLimit);
    }
    Ok(())
}

/// What a seat read found on an owned `TRAFFIC_TAG` vehicle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeatRead {
    Empty,
    Npc,
    PlayerOrPuppet,
    Unreadable,
}

/// What the owner should do with an owned `TRAFFIC_TAG` vehicle during maintenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DriverTransition {
    /// Keep the shared vehicle object alive.
    Keep,
    /// An ambient NPC driver appeared and no player is aboard: remove this
    /// `TRAFFIC_TAG` object so legacy `npcs.rs` shares the driver+car once the
    /// server removes the vehicle ID (never two shared representations at once).
    HandOffToNpcDriver,
    /// Feature off, quiet mode, or no observer left while confirmed empty.
    DropUnwatched,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnedDriverReads {
    pub active: bool,
    pub quiet: bool,
    pub seen: bool,
    pub protected_or_used: bool,
    /// `Some(true)` if the local player is entering this car, `Some(false)` if not,
    /// `None` if entry state could not be read (fail-closed to `Keep`).
    pub entering: Option<bool>,
    pub driver_seat: SeatRead,
    /// `Some(true)` if any seat holds a player or puppet, `Some(false)` if none,
    /// `None` if any seat or passenger count could not be read.
    pub any_player_aboard: Option<bool>,
}

/// Pure decision for what happens when an owned driverless traffic vehicle gains
/// a driver or loses all observers.
pub(crate) fn driver_appeared_action(r: &OwnedDriverReads) -> DriverTransition {
    if r.protected_or_used
        || r.entering != Some(false)
        || r.driver_seat == SeatRead::PlayerOrPuppet
        || r.any_player_aboard == Some(true)
    {
        return DriverTransition::Keep;
    }
    if r.driver_seat == SeatRead::Unreadable || r.any_player_aboard.is_none() {
        return DriverTransition::Keep;
    }
    match r.driver_seat {
        SeatRead::Npc => DriverTransition::HandOffToNpcDriver,
        SeatRead::Empty if !r.active || r.quiet || !r.seen => DriverTransition::DropUnwatched,
        SeatRead::Empty => DriverTransition::Keep,
        SeatRead::PlayerOrPuppet | SeatRead::Unreadable => DriverTransition::Keep,
    }
}

/// Pure inputs for receiver-side duplicate removal of a local driverless moving car.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct DuplicateReads {
    pub clearing_on: bool,
    pub strict_follower: bool,
    pub ours: bool,
    pub matched_replica: bool,
    pub cleared_this_scan: usize,
    pub candidate: CandidateReads,
}

/// Pure fail-closed decision for removing a follower's duplicate driverless car.
pub(crate) fn duplicate_removal_decision(r: &DuplicateReads) -> Result<(), RefusalReason> {
    if !r.clearing_on {
        return Err(RefusalReason::Disabled);
    }
    if !crate::npcs::can_retire_duplicate(r.strict_follower, r.ours, r.matched_replica) {
        return Err(RefusalReason::Unmatched);
    }
    if r.cleared_this_scan >= CLEAR_MOST {
        return Err(RefusalReason::ScanLimit);
    }
    qualifies_driverless_moving(&r.candidate)
}

fn is_player_or_puppet(m: &Mod, ped: Guid, player: Option<Guid>) -> bool {
    player == Some(ped)
        || puppets::is_puppet(ped)
        || crate::is_ours(ped)
        || m.call(n::IS_PED_A_PLAYER, &Args::new().guid(ped)).map_or(true, |r| r.bool())
}

/// Reads which vehicle (if any) the local player is currently entering.
/// Returns `None` if any native read fails (fail-closed).
fn player_entering_vehicle(m: &Mod, player: Guid) -> Option<Option<Guid>> {
    let getting_in = m.call(n::IS_PED_GETTING_INTO_A_VEHICLE, &Args::new().guid(player)).map(|r| r.bool())?;
    let try_seat = m.call(n::GET_SEAT_PED_IS_TRYING_TO_ENTER, &Args::new().guid(player)).map(|r| r.int())?;
    let trying = getting_in || (-1..world::MAX_PASSENGERS).contains(&try_seat);
    if !trying {
        return Some(None);
    }
    let car = m.call(n::GET_VEHICLE_PED_IS_ENTERING, &Args::new().guid(player).int(0)).map(|r| r.guid())?;
    if car.low == 0 && car.high == 0 {
        return None;
    }
    Some(Some(car))
}

/// Pure in-memory check for entities already tracked, pending, verifying, or retired.
fn is_in_memory_claimed(car: Guid) -> bool {
    objects::is_bound_or_verifying(car)
        || puppets::is_puppet(car)
        || puppets::verifying_car(car)
        || puppets::retired(car)
        || crate::is_ours(car)
        || pending_car(car)
}

fn read_candidate(
    m: &Mod,
    car: Guid,
    pos: Vector3,
    player_car: Option<Option<Guid>>,
    entering_car: Option<Option<Guid>>,
    known_model: Option<u64>,
) -> CandidateReads {
    // Pure in-memory guards first: skip all native calls whenever possible.
    let claimed_or_tracked = is_in_memory_claimed(car);
    let protected_or_used = parked::protected_car(car);
    let player_vehicle = match player_car {
        Some(Some(v)) => v == car,
        Some(None) => false,
        None => true,
    };
    let entering = entering_car.map(|v| v == Some(car));
    let mut r = CandidateReads {
        claimed_or_tracked,
        protected_or_used,
        player_vehicle,
        entering,
        binding_copy: false,
        exists: None,
        model: None,
        floats: None,
        flies: None,
        train: None,
        is_car: None,
        mission: None,
        speed: None,
        population_type: None,
        attached: None,
        driver_free: None,
        seats: None,
    };
    if claimed_or_tracked || protected_or_used || player_vehicle || entering != Some(false) {
        return r;
    }

    r.exists = world::existence(m, car);
    if r.exists != Some(true) {
        return r;
    }
    r.model = known_model.or_else(|| world::model_of(m, car));
    let Some(md) = r.model.filter(|&md| md != 0) else {
        return r;
    };
    r.binding_copy = puppets::on_its_way(md, pos);
    if r.binding_copy {
        return r;
    }

    // Cached model-class checks (fail-closed; only confirmed results are cached).
    r.floats = crate::flight::try_floats(m, md);
    if r.floats != Some(false) {
        return r;
    }
    r.flies = crate::flight::try_flies(m, md);
    if r.flies != Some(false) {
        return r;
    }
    r.train = is_train(m, md);
    if r.train != Some(false) {
        return r;
    }
    r.is_car = is_car(m, md);
    if r.is_car != Some(true) {
        return r;
    }

    r.mission = m.call(n::IS_ENTITY_A_MISSION_ENTITY, &Args::new().guid(car)).map(|v| v.bool());
    if r.mission != Some(false) {
        return r;
    }
    r.speed = m.call(n::GET_ENTITY_SPEED, &Args::new().guid(car)).map(|v| v.float());
    if !r.speed.is_some_and(|v| v.is_finite() && v > MOVING_MIN_SPEED) {
        return r;
    }
    r.population_type = m.call(n::GET_ENTITY_POPULATION_TYPE, &Args::new().guid(car)).map(|v| v.int());
    if !matches!(r.population_type, Some(4 | 6)) {
        return r;
    }
    r.attached = is_attached(m, car);
    if r.attached != Some(false) {
        return r;
    }

    // Check driver seat free first; skip passenger count and seat loop if occupied/unreadable.
    r.driver_free = m.call(n::IS_VEHICLE_SEAT_FREE, &Args::new().guid(car).int(-1)).map(|v| v.bool());
    if r.driver_free != Some(true) {
        return r;
    }
    r.seats = m
        .call(n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS, &Args::new().guid(car))
        .and_then(|v| world::capped_passengers(v.int()))
        .map(|count| {
            let mut out = Vec::with_capacity((count + 1) as usize);
            for seat in -1..count {
                let empty = world::seat_occupant(m, car, seat).map(|who| who.is_none());
                out.push(empty);
                if empty != Some(true) {
                    break;
                }
            }
            out
        });
    r
}

fn read_owned_driver(
    m: &Mod,
    car: Guid,
    player: Option<Guid>,
    entering: Option<bool>,
    active: bool,
    quiet: bool,
    seen: bool,
) -> OwnedDriverReads {
    let protected_or_used = parked::protected_car(car);
    if protected_or_used || entering != Some(false) {
        return OwnedDriverReads {
            active,
            quiet,
            seen,
            protected_or_used,
            entering,
            driver_seat: SeatRead::Empty,
            any_player_aboard: Some(false),
        };
    }
    let Some(count) = m
        .call(n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS, &Args::new().guid(car))
        .and_then(|r| world::capped_passengers(r.int()))
    else {
        return OwnedDriverReads {
            active,
            quiet,
            seen,
            protected_or_used,
            entering,
            driver_seat: SeatRead::Unreadable,
            any_player_aboard: None,
        };
    };
    let mut driver_seat = SeatRead::Empty;
    let mut any_player = false;
    for seat in -1..count {
        match world::seat_occupant(m, car, seat) {
            None => {
                return OwnedDriverReads {
                    active,
                    quiet,
                    seen,
                    protected_or_used,
                    entering,
                    driver_seat: if seat == -1 { SeatRead::Unreadable } else { driver_seat },
                    any_player_aboard: None,
                };
            }
            Some(None) => {}
            Some(Some(ped)) => {
                let player_like = is_player_or_puppet(m, ped, player);
                if player_like {
                    any_player = true;
                }
                if seat == -1 {
                    driver_seat = if player_like { SeatRead::PlayerOrPuppet } else { SeatRead::Npc };
                }
            }
        }
    }
    OwnedDriverReads {
        active,
        quiet,
        seen,
        protected_or_used,
        entering,
        driver_seat,
        any_player_aboard: Some(any_player),
    }
}

fn maybe_log(m: &Mod, now: Instant) {
    let line = with(|s| {
        if s.counters == s.last_logged {
            return None;
        }
        if s.last_log_at.is_some_and(|t| now.saturating_duration_since(t) < LOG_EVERY) {
            return None;
        }
        s.last_log_at = Some(now);
        s.last_logged = s.counters;
        let c = s.counters;
        Some(format!(
            "ev=traffic_vehicles shared={} copies={} dups_removed={} {}",
            c.driverless_shared,
            c.copies_created,
            c.duplicates_removed,
            c.refusals.summary(),
        ))
    });
    if let Some(line) = line {
        m.log(&line);
        crate::stats::event(line);
    }
}

/// Maintains owned `TRAFFIC_TAG` vehicles on every population scan (even when
/// alone, quiet, or switched off): hands off to legacy `npcs.rs` if an ambient
/// NPC driver appears, and drops confirmed-empty unwatched/disabled cars.
pub fn maintain_owned(
    m: &Mod,
    client: &Client,
    view: &View,
    player: Guid,
    quiet: bool,
    traffic_on: bool,
    seen: &dyn Fn(Vector3) -> bool,
) {
    let now = Instant::now();
    with(|s| {
        s.pending.retain(|_, (_, at, ..)| at.elapsed() < PENDING_WAIT);
        s.remove_requested.retain(|id, at| view.objects.contains_key(id) && now.saturating_duration_since(*at) < REMOVE_RETRY);
        s.handoff_cooldown.retain(|_, until| *until > now);
    });

    let is_active = active(view) && traffic_on;
    let mine: Vec<_> = view
        .objects
        .values()
        .filter(|o| o.is_traffic_vehicle() && Some(o.owner) == view.id)
        .collect();
    if mine.is_empty() {
        if !is_active || quiet {
            maybe_log(m, now);
        }
        return;
    }

    let entering_car = player_entering_vehicle(m, player);
    for &o in &mine {
        let Some(g) = objects::seat_vehicle(o.id) else { continue };
        if world::existence(m, g) != Some(true) {
            continue;
        }
        let Some(pos) = game::coords(m, g).filter(|c| c.x.is_finite() && c.y.is_finite() && c.z.is_finite()) else {
            continue;
        };
        let entering = entering_car.map(|v| v == Some(g));
        let reads = read_owned_driver(m, g, Some(player), entering, is_active, quiet, seen(pos));
        match driver_appeared_action(&reads) {
            DriverTransition::Keep => {}
            transition @ (DriverTransition::HandOffToNpcDriver | DriverTransition::DropUnwatched) => {
                let ask = with(|s| {
                    if transition == DriverTransition::HandOffToNpcDriver {
                        s.handoff_cooldown.insert(g, now + HANDOFF_COOLDOWN);
                    }
                    if s.remove_requested.get(&o.id).is_some_and(|at| now.saturating_duration_since(*at) < REMOVE_RETRY) {
                        false
                    } else {
                        s.remove_requested.insert(o.id, now);
                        true
                    }
                });
                if ask {
                    client.remove_object(o.id);
                }
            }
        }
    }

    if !is_active || quiet {
        maybe_log(m, now);
    }
}

/// Scans nearby vehicles once per population tick (after driven traffic),
/// reusing the distance-sorted vehicle snapshot from `npcs::tick`:
/// - On the street's population owner, shares eligible driverless moving cars
///   within the remaining `max_new_moving` per-scan budget.
/// - On followers, retires local ambient driverless cars duplicating a realized
///   remote vehicle copy under fail-closed checks.
#[allow(clippy::too_many_arguments)]
pub fn scan_candidates(
    m: &Mod,
    client: &Client,
    view: &View,
    player: Guid,
    cars: &[(f32, Guid, Vector3)],
    max_new_moving: usize,
    ours_at: &dyn Fn(Vector3) -> bool,
    seen: &dyn Fn(Vector3) -> bool,
    covered: &dyn Fn(u64, Vector3) -> bool,
    shared_vehicle_spot: &dyn Fn(Vector3) -> bool,
) -> usize {
    let now = Instant::now();
    if !active(view) {
        with(|s| s.moving.clear());
        maybe_log(m, now);
        return 0;
    }

    let player_car = match game::in_any_vehicle(m, player) {
        Some(false) => Some(None),
        Some(true) => world::vehicle_of(m, player).map(Some),
        None => None,
    };
    let entering_car = player_entering_vehicle(m, player);
    let owned_count = view
        .objects
        .values()
        .filter(|o| o.is_traffic_vehicle() && Some(o.owner) == view.id)
        .count();
    let mut pending_count = with(|s| s.pending.len());
    let mut added = 0usize;
    let mut cleared = 0usize;
    let mut cap_refused_logged = false;

    let clearing_on = crate::npcs::clearing();
    for &(far, g, c) in cars {
        if !far.is_finite() {
            continue;
        }
        if far > SHARE_RADIUS {
            // `cars` is sorted ascending by distance from the player.
            break;
        }
        if !c.x.is_finite() || !c.y.is_finite() || !c.z.is_finite() {
            continue;
        }
        let strict_follower = shared_vehicle_spot(c);
        let ours = ours_at(c);

        if strict_follower || !ours {
            if is_in_memory_claimed(g) {
                continue;
            }
            let model = world::model_of(m, g);
            let matched_replica = model.is_some_and(|md| md != 0 && covered(md, c));
            if !matched_replica {
                // Only inspect and count refusals when a matching remote replica exists at this spot.
                continue;
            }
            let candidate = read_candidate(m, g, c, player_car, entering_car, model);
            let dup = DuplicateReads {
                clearing_on,
                strict_follower,
                ours,
                matched_replica,
                cleared_this_scan: cleared,
                candidate,
            };
            match duplicate_removal_decision(&dup) {
                Ok(()) => {
                    crate::npcs::delete_car(m, g);
                    cleared += 1;
                    with(|s| s.counters.duplicates_removed += 1);
                }
                Err(RefusalReason::NotMoving) => {}
                Err(reason) => with(|s| s.counters.refusals.bump(reason)),
            }
            continue;
        }

        if !seen(c) {
            continue;
        }
        // Check in-memory claims, cooldown, and owner/scan caps before any native call.
        if is_in_memory_claimed(g) || with(|s| handoff_cooldown_active(s.handoff_cooldown.get(&g).copied(), now)) {
            continue;
        }
        if let Err(reason) = owner_cap_allows(owned_count, pending_count, added, max_new_moving) {
            if !cap_refused_logged {
                with(|s| s.counters.refusals.bump(reason));
                cap_refused_logged = true;
            }
            continue;
        }

        let candidate = read_candidate(m, g, c, player_car, entering_car, None);
        match qualifies_driverless_moving(&candidate) {
            Ok(()) => {}
            Err(RefusalReason::NotMoving) | Err(RefusalReason::Binding) | Err(RefusalReason::Occupied) => {
                // Ordinary parked, already-tracked, or driver-occupied cars belong to other paths.
                continue;
            }
            Err(reason) => {
                with(|s| s.counters.refusals.bump(reason));
                continue;
            }
        }
        // Require moving above MOVING_MIN_SPEED on two consecutive scans so a
        // bumped or rolling parked car stays with parked.rs.
        if !with(|s| s.moving.observe(g)) {
            continue;
        }
        let Some(model) = candidate.model else { continue };
        let Some(heading) = world::heading(m, g).filter(|h| h.is_finite()) else {
            with(|s| s.counters.refusals.bump(RefusalReason::Unreadable));
            continue;
        };
        let tag = with(|s| {
            let (next, tag) = next_traffic_tag(s.next_tag);
            s.next_tag = next;
            s.pending.insert(tag, (g, now, model, [c.x, c.y, c.z]));
            s.counters.driverless_shared += 1;
            tag
        });
        client.share(
            ObjectKind::Vehicle,
            model,
            [c.x, c.y, c.z],
            heading,
            tag,
        );
        pending_count += 1;
        added += 1;
    }

    with(|s| s.moving.end_scan());
    maybe_log(m, now);
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eligible_candidate() -> CandidateReads {
        CandidateReads {
            claimed_or_tracked: false,
            protected_or_used: false,
            player_vehicle: false,
            entering: Some(false),
            binding_copy: false,
            exists: Some(true),
            model: Some(0x1234),
            floats: Some(false),
            flies: Some(false),
            train: Some(false),
            is_car: Some(true),
            mission: Some(false),
            speed: Some(12.0),
            population_type: Some(4),
            attached: Some(false),
            driver_free: Some(true),
            seats: Some(vec![Some(true); 4]),
        }
    }

    #[test]
    fn qualifies_only_verified_driverless_moving_road_vehicles() {
        assert_eq!(qualifies_driverless_moving(&eligible_candidate()), Ok(()));
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { population_type: Some(6), ..eligible_candidate() }),
            Ok(()),
        );

        // Speed threshold: strictly above 1.5 m/s.
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { speed: Some(1.5), ..eligible_candidate() }),
            Err(RefusalReason::NotMoving),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { speed: Some(1.51), ..eligible_candidate() }),
            Ok(()),
        );
        for bad_speed in [None, Some(f32::NAN), Some(f32::INFINITY)] {
            assert_eq!(
                qualifies_driverless_moving(&CandidateReads { speed: bad_speed, ..eligible_candidate() }),
                Err(RefusalReason::Unreadable),
            );
        }

        // Existence and model checks (fail-closed).
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { exists: Some(false), ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { exists: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { model: Some(0), ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { model: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );

        // Model-class checks: cars only; reject boats, aircraft, trains, bikes, and unreadable.
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { floats: Some(true), ..eligible_candidate() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { floats: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { flies: Some(true), ..eligible_candidate() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { flies: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { train: Some(true), ..eligible_candidate() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { train: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { is_car: Some(false), ..eligible_candidate() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { is_car: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );

        // Population type must be ambient traffic (4 or 6).
        for bad_pop in [0, 1, 5, 7, 8] {
            assert_eq!(
                qualifies_driverless_moving(&CandidateReads { population_type: Some(bad_pop), ..eligible_candidate() }),
                Err(RefusalReason::Excluded),
            );
        }
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { population_type: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );

        // Attachment checks: trailers, towed cars, and cars on transporters refused.
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { attached: Some(true), ..eligible_candidate() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { attached: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );

        // Mission, player, entering, protected, binding, seats, driver_free.
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { mission: Some(true), ..eligible_candidate() }),
            Err(RefusalReason::Mission),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { mission: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { player_vehicle: true, ..eligible_candidate() }),
            Err(RefusalReason::Player),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { entering: Some(true), ..eligible_candidate() }),
            Err(RefusalReason::Entering),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { entering: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { protected_or_used: true, ..eligible_candidate() }),
            Err(RefusalReason::Protected),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { claimed_or_tracked: true, ..eligible_candidate() }),
            Err(RefusalReason::Binding),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { binding_copy: true, ..eligible_candidate() }),
            Err(RefusalReason::Binding),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { driver_free: Some(false), seats: None, ..eligible_candidate() }),
            Err(RefusalReason::Occupied),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { driver_free: None, seats: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { seats: None, ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { seats: Some(vec![]), ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { seats: Some(vec![Some(false), Some(true)]), ..eligible_candidate() }),
            Err(RefusalReason::Occupied),
        );
        assert_eq!(
            qualifies_driverless_moving(&CandidateReads { seats: Some(vec![Some(true), None]), ..eligible_candidate() }),
            Err(RefusalReason::Unreadable),
        );
    }

    #[test]
    fn cap_accounting_and_tag_sequence_wrapping() {
        assert_eq!(MAX_SHARED_TRAFFIC, 32);
        assert_eq!(SHARE_RADIUS, 250.0);
        assert_eq!(owner_cap_allows(0, 0, 0, 10), Ok(()));
        assert_eq!(owner_cap_allows(31, 0, 9, 10), Ok(()));
        assert_eq!(owner_cap_allows(31, 1, 0, 10), Err(RefusalReason::Cap));
        assert_eq!(owner_cap_allows(32, 0, 0, 10), Err(RefusalReason::Cap));
        assert_eq!(owner_cap_allows(10, 0, 10, 10), Err(RefusalReason::ScanLimit));
        assert_eq!(owner_cap_allows(10, 0, 0, 0), Err(RefusalReason::ScanLimit));

        let (s1, t1) = next_traffic_tag(0);
        assert_eq!(s1, 1);
        assert_eq!(t1, PARKED_TAG | TRAFFIC_TAG | 1);
        let (s_wrap, t_wrap) = next_traffic_tag(AMBIENT_TAG_SEQ_MASK);
        assert_eq!(s_wrap, 1);
        assert_eq!(t_wrap, PARKED_TAG | TRAFFIC_TAG | 1);
    }

    #[test]
    fn driver_appeared_hands_off_npc_drivers_without_dropping_player_cars() {
        let base = OwnedDriverReads {
            active: true,
            quiet: false,
            seen: true,
            protected_or_used: false,
            entering: Some(false),
            driver_seat: SeatRead::Empty,
            any_player_aboard: Some(false),
        };
        assert_eq!(driver_appeared_action(&base), DriverTransition::Keep);

        // Ambient NPC driver appears -> hand off to legacy npcs.rs by retiring vehicle ID first.
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Npc, ..base }),
            DriverTransition::HandOffToNpcDriver,
        );

        // Player at the wheel, player passenger, entering, unreadable entering, or locally used car -> NEVER retire.
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::PlayerOrPuppet, ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Npc, any_player_aboard: Some(true), ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Npc, protected_or_used: true, ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Npc, entering: Some(true), ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { seen: false, entering: Some(true), ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Npc, entering: None, ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { seen: false, entering: None, ..base }),
            DriverTransition::Keep,
        );

        // Unreadable seats fail closed to Keep.
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Unreadable, ..base }),
            DriverTransition::Keep,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { driver_seat: SeatRead::Npc, any_player_aboard: None, ..base }),
            DriverTransition::Keep,
        );

        // Confirmed empty car drops when unwatched, quiet, or switched off.
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { seen: false, ..base }),
            DriverTransition::DropUnwatched,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { quiet: true, ..base }),
            DriverTransition::DropUnwatched,
        );
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { active: false, ..base }),
            DriverTransition::DropUnwatched,
        );
        // Even when unwatched/disabled, a car with a player inside stays shared.
        assert_eq!(
            driver_appeared_action(&OwnedDriverReads { active: false, seen: false, any_player_aboard: Some(true), ..base }),
            DriverTransition::Keep,
        );
    }

    #[test]
    fn duplicate_removal_refuses_every_protected_or_unverified_case() {
        let ok = DuplicateReads {
            clearing_on: true,
            strict_follower: true,
            ours: false,
            matched_replica: true,
            cleared_this_scan: 0,
            candidate: eligible_candidate(),
        };
        assert_eq!(duplicate_removal_decision(&ok), Ok(()));

        // Never delete when clearing is off, unmatched, owner-owned, or over per-scan budget.
        assert_eq!(duplicate_removal_decision(&DuplicateReads { clearing_on: false, ..ok.clone() }), Err(RefusalReason::Disabled));
        assert_eq!(duplicate_removal_decision(&DuplicateReads { matched_replica: false, ..ok.clone() }), Err(RefusalReason::Unmatched));
        assert_eq!(duplicate_removal_decision(&DuplicateReads { strict_follower: false, ours: true, ..ok.clone() }), Err(RefusalReason::Unmatched));
        assert_eq!(duplicate_removal_decision(&DuplicateReads { cleared_this_scan: CLEAR_MOST, ..ok.clone() }), Err(RefusalReason::ScanLimit));

        // Never delete a player's car, mission/unreadable car, car being entered, occupied,
        // driver-not-free, boat/aircraft/train/non-car, attached trailer, or copy still being bound.
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { player_vehicle: true, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Player),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { mission: Some(true), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Mission),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { mission: None, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { entering: Some(true), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Entering),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { entering: None, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { binding_copy: true, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Binding),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { claimed_or_tracked: true, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Binding),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { protected_or_used: true, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Protected),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { seats: Some(vec![Some(false), Some(true)]), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Occupied),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { driver_free: Some(false), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Occupied),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { floats: Some(true), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { floats: None, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { attached: Some(true), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { attached: None, ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Unreadable),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { train: Some(true), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Excluded),
        );
        assert_eq!(
            duplicate_removal_decision(&DuplicateReads { candidate: CandidateReads { is_car: Some(false), ..eligible_candidate() }, ..ok.clone() }),
            Err(RefusalReason::Excluded),
        );
    }

    #[test]
    fn moving_tracker_requires_two_consecutive_scans_and_resets_on_gap() {
        let mut tracker = MovingTracker::default();
        let car = Guid { low: 7, high: 1 };
        // First scan moving: recorded, not yet qualified.
        assert!(!tracker.observe(car));
        tracker.end_scan();
        // Second consecutive scan moving: qualifies.
        assert!(tracker.observe(car));
        tracker.end_scan();
        // Third scan car stopped (not observed): streak resets.
        tracker.end_scan();
        // Fourth scan moving again: needs another consecutive scan.
        assert!(!tracker.observe(car));
        tracker.end_scan();
        assert!(tracker.observe(car));
    }

    #[test]
    fn handoff_cooldown_blocks_reshare_until_expiry() {
        let now = Instant::now();
        assert!(!handoff_cooldown_active(None, now));
        assert!(handoff_cooldown_active(Some(now + HANDOFF_COOLDOWN), now));
        assert!(!handoff_cooldown_active(Some(now), now));
        assert!(!handoff_cooldown_active(Some(now - Duration::from_secs(1)), now));
    }

    #[test]
    fn model_bool_cache_stores_only_confirmed_results() {
        let cache = Mutex::new(None);
        assert_eq!(cached_bool_query(&cache, 0, |_| Some(true)), None);
        assert!(cache.lock().unwrap().is_none());

        let mut calls = 0;
        assert_eq!(cached_bool_query(&cache, 0x42, |_| { calls += 1; None }), None);
        assert_eq!(calls, 1);
        assert!(cache.lock().unwrap().as_ref().is_none_or(|c| !c.contains_key(&0x42)));

        assert_eq!(cached_bool_query(&cache, 0x42, |_| { calls += 1; Some(true) }), Some(true));
        assert_eq!(calls, 2);
        assert_eq!(cached_bool_query(&cache, 0x42, |_| { calls += 1; Some(false) }), Some(true));
        assert_eq!(calls, 2, "confirmed result must be served from cache");
    }

    #[test]
    fn active_requires_both_switch_and_negotiated_capability_and_defaults_off() {
        let bit = larp_net::world::SHARED_TRAFFIC_VEHICLES;
        assert!(!DEFAULT_ENABLED, "trafficcars must default to off until two-game verified");
        assert!(!active_with(DEFAULT_ENABLED, bit));
        assert!(!active_with(true, 0), "unnegotiated server must never activate driverless traffic sharing");
        assert!(!active_with(false, bit), "console switch off must disable feature even when negotiated");
        assert!(active_with(true, bit));
    }
}
