//! Police chase dispatch sharing (`pop6` and `pop8m`): the wanted player's game
//! shares the police vehicles pursuing it (ground vehicles and helicopters),
//! their officers, and vacated police cars even where it is a population
//! follower, without deleting its own chase entities or touching unrelated
//! mission/script/player entities.
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, Vector3, game};
use larp_net::{PlayerState, View, flags, world::{POLICE_DISPATCH, SHARED_WANTED}};

use crate::{objects, puppets, world};

/// Population type assigned by the title to ambient chase traffic.
const AMBIENT_DISPATCH_POPULATION: i32 = 6;
/// Population type assigned by the title to scripted dispatch patrol entities.
pub(crate) const DISPATCH_POPULATION: i32 = 8;
/// Extra traffic slots above `MAX_TRAFFIC` (still within `MAX_ALL`) so a busy
/// street cannot starve pursuing police cars.
pub(crate) const DISPATCH_TRAFFIC_RESERVE: usize = 8;
/// Max in-flight replacement headroom above `parked::MOST` while an evicted
/// ordinary parked share awaits server `Removed` confirmation.
pub(crate) const DISPATCH_PARKED_RESERVE: usize = 8;
/// Max occupants + cars retired across one whole scan (parked + foot + moving)
/// when duplicate removal is active.
pub(crate) const CLEAR_DISPATCH_MOST: usize = 6;

const SEEN_TTL: Duration = Duration::from_secs(300);
const SEEN_MAX: usize = 256;
const DEFAULT_ENABLED: bool = false;

/// Compile-time ASCII-lowercasing Jenkins one-at-a-time hash matching the
/// title's relationship group hashes.
const fn joaat(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut h: u32 = 0;
    let mut i = 0;
    while i < bytes.len() {
        h = h.wrapping_add(bytes[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

const REL_GROUP_COP: u32 = joaat("COP");
const REL_GROUP_LAW: u32 = joaat("LAW");
const REL_GROUP_ARMY: u32 = joaat("ARMY");

/// Whether wanted-chase police dispatch sharing is active (`policedispatch [on|off]`
/// in F9). Off by default until live-tested.
static ENABLED: AtomicBool = AtomicBool::new(DEFAULT_ENABLED);

pub fn set_enabled(on: bool) -> String {
    ENABLED.store(on, Ordering::Relaxed);
    format!("sharing wanted-chase police dispatch: {on}")
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Shared per-scan retirement budget across parked, foot, and driving scans so
/// duplicate removal can never overrun [`CLEAR_DISPATCH_MOST`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DispatchBudget {
    remaining: usize,
}

impl DispatchBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self { remaining: limit }
    }

    #[cfg(test)]
    pub(crate) fn remaining(&self) -> usize {
        self.remaining
    }

    pub(crate) fn can_spend(&self, cost: usize) -> bool {
        cost > 0 && cost <= self.remaining
    }

    pub(crate) fn spend(&mut self, cost: usize) -> bool {
        if !self.can_spend(cost) {
            return false;
        }
        self.remaining -= cost;
        true
    }
}

/// Whether the ped's readable live relationship group is a police dispatch
/// group (`COP`, `LAW`, or `ARMY`).
///
/// Fail-closed: an unread live group (`None`) returns `false`, and a readable
/// live non-law group (for example a friendly or script ped whose default group
/// happens to be `COP`) is NEVER overridden by `default_group`.
pub(crate) fn is_dispatch_rel_group(live_group: Option<u32>, _default_group: Option<u32>) -> bool {
    live_group.is_some_and(|h| matches!(h, REL_GROUP_COP | REL_GROUP_LAW | REL_GROUP_ARMY))
}

/// All `Protagonists|` entries from `peds.txt` (beyond the two checked by
/// `ride::is_story_protagonist`).
fn is_protagonist_list_model(model: u64) -> bool {
    static MODELS: std::sync::LazyLock<Vec<u64>> = std::sync::LazyLock::new(|| {
        include_str!("../../../../apps/sixm-server/resources/peds/peds.txt")
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("Protagonists|")?;
                let (_, value) = rest.split_once('|')?;
                u64::from_str_radix(value, 16).ok()
            })
            .collect()
    });
    MODELS.contains(&model)
}

/// Models that must never be treated as engine-dispatched police even if their
/// relationship group were changed by a script: empty, story protagonists, and
/// named story/cutscene/dirty-cop entries from `peds.txt`.
pub(crate) fn is_excluded_ped_model(model: u64) -> bool {
    model == 0
        || crate::ride::is_story_protagonist(model)
        || is_protagonist_list_model(model)
        || larp_net::world::story_police_model(model)
}

/// Whether the entity's read provenance is either ambient chase traffic
/// (`pop6`, non-mission) or a scripted `pop8m` patrol (mission + population 8).
/// Rejects mission/script entities such as pop 7 and any unreadable values.
pub(crate) fn is_dispatch_entity_class(mission: Option<bool>, population: Option<i32>) -> bool {
    matches!(
        (mission, population),
        (Some(false), Some(AMBIENT_DISPATCH_POPULATION)) | (Some(true), Some(DISPATCH_POPULATION))
    )
}

/// Inputs for recognizing an occupied pursuing/dispatched police vehicle
/// (ground vehicle or helicopter, whether `pop6` or `pop8m`).
/// Every native field is fail-closed: `None` (unread) always returns `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DispatchedCarReads {
    pub free_roam: bool,
    pub car_unclaimed: bool,
    pub car_not_boat: Option<bool>,
    pub car_model: Option<u64>,
    pub car_mission: Option<bool>,
    pub car_population: Option<i32>,
    pub driver_unclaimed: bool,
    pub driver_is_player: Option<bool>,
    pub driver_rel_group: Option<u32>,
    pub driver_default_rel_group: Option<u32>,
    pub driver_model: Option<u64>,
}

/// Recognizes a driven police vehicle (ground or helicopter, `pop6` chase car
/// or `pop8m` patrol) narrowly enough that story/mission, player, save-game,
/// server-script, mod-menu, civilian and direct-spawn vehicles are never caught.
/// Client and server agree on driver models via `larp_net::world::police_service_model`.
pub(crate) fn is_dispatched_police_car(r: &DispatchedCarReads) -> bool {
    r.free_roam
        && r.car_unclaimed
        && r.car_not_boat == Some(true)
        && r.car_model.is_some_and(larp_net::world::police_vehicle_model)
        && is_dispatch_entity_class(r.car_mission, r.car_population)
        && r.driver_unclaimed
        && r.driver_is_player == Some(false)
        && is_dispatch_rel_group(r.driver_rel_group, r.driver_default_rel_group)
        && r.driver_model
            .is_some_and(|m| larp_net::world::police_service_model(m) && !is_excluded_ped_model(m))
}

/// Inputs for recognizing an empty, stationary police vehicle (whether `pop6`
/// or `pop8m`) that was previously observed with a verified law-enforcement
/// driver.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VacatedDispatchCarReads {
    pub free_roam: bool,
    pub car_unclaimed: bool,
    pub car_not_boat: Option<bool>,
    pub car_model: Option<u64>,
    pub car_mission: Option<bool>,
    pub car_population: Option<i32>,
    pub seen_as_dispatch: bool,
    pub stationary_and_empty: bool,
}

pub(crate) fn is_vacated_dispatched_police_car(r: &VacatedDispatchCarReads) -> bool {
    r.free_roam
        && r.car_unclaimed
        && r.car_not_boat == Some(true)
        && r.car_model.is_some_and(larp_net::world::police_vehicle_model)
        && is_dispatch_entity_class(r.car_mission, r.car_population)
        && r.seen_as_dispatch
        && r.stationary_and_empty
}

/// Inputs for recognizing an on-foot pursuing/dispatched police officer
/// (`pop6` or `pop8m`, e.g., a passenger officer who stepped out of a chase car).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DispatchedPedReads {
    pub free_roam: bool,
    pub ped_unclaimed: bool,
    pub in_vehicle: Option<bool>,
    pub is_player: Option<bool>,
    pub mission: Option<bool>,
    pub population: Option<i32>,
    pub rel_group: Option<u32>,
    pub default_rel_group: Option<u32>,
    pub model: Option<u64>,
}

pub(crate) fn is_dispatched_police_ped(r: &DispatchedPedReads) -> bool {
    r.free_roam
        && r.ped_unclaimed
        && r.in_vehicle == Some(false)
        && r.is_player == Some(false)
        && is_dispatch_entity_class(r.mission, r.population)
        && is_dispatch_rel_group(r.rel_group, r.default_rel_group)
        && r.model
            .is_some_and(|m| larp_net::world::police_service_model(m) && !is_excluded_ped_model(m))
}

/// Safety gate before retiring an occupied local dispatched police car on a
/// non-owner game: car must be unclaimed and clear of the player (including
/// entry), every seat must be read (`Some`), at least one occupant present,
/// and every occupant confirmed to be an unclaimed non-player law officer (`true`).
pub(crate) fn can_retire_dispatched_car(
    car_unclaimed: bool,
    seats: Option<&[Option<bool>]>,
) -> bool {
    car_unclaimed
        && seats.is_some_and(|s| {
            s.iter().any(|o| o.is_some())
                && s.iter().all(|o| o.is_none_or(|law_only| law_only))
        })
}

/// True when a ped occupying a seat is a confirmed non-player, non-puppet NPC.
pub(crate) fn reboarded_by_npc(
    driver_is_local_player: bool,
    driver_is_player: Option<bool>,
    driver_is_puppet: bool,
) -> bool {
    !driver_is_local_player && driver_is_player == Some(false) && !driver_is_puppet
}

/// True when a vacated dispatched police car shared via `PARKED_TAG` has been
/// re-boarded by an NPC driver in seat `-1` and every passenger seat `0..count`
/// is confirmed clear of local/remote players (empty or confirmed non-player,
/// non-puppet NPC). Fails closed on unreadable passenger count or any unread seat.
pub(crate) fn reboarded_by_npc_only(
    passengers: Option<i32>,
    mut seat_is_npc: impl FnMut(i32) -> Option<Option<bool>>,
) -> bool {
    let Some(count) = passengers.and_then(crate::world::capped_passengers) else {
        return false;
    };
    if seat_is_npc(-1) != Some(Some(true)) {
        return false;
    }
    (0..count).all(|seat| matches!(seat_is_npc(seat), Some(None) | Some(Some(true))))
}

/// Whether the local player is a passenger in a vehicle, or whether that state
/// could not be read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SharedRideState {
    #[default]
    NotPassenger,
    /// Seated in any passenger seat (`>= 0`) without a confirmed live remote
    /// `SHARED_WANTED` driver: matches the server's passenger rule (do not
    /// share) and never suppresses.
    Passenger,
    /// Seated in seat `>= 0` of a `SHARED_WANTED` vehicle driven by a live
    /// remote player: that driver owns the chase's police dispatch.
    PassengerWithRemoteDriver,
    /// Native check failed (e.g. `in_any_vehicle`, `vehicle_of`, or `seat_of`
    /// could not be read): fail closed to [`DispatchRole::Leave`].
    Unknown,
}

/// True when the local player is a passenger in a shared vehicle driven by
/// another live player while `SHARED_WANTED` is active: that driver owns the
/// shared-vehicle chase's police dispatch.
pub(crate) fn shared_ride_has_remote_driver(
    me: u32,
    object: u32,
    my_seat: i32,
    shared_wanted: bool,
    states: impl IntoIterator<Item = (u32, PlayerState, Duration)>,
) -> bool {
    if !shared_wanted || object == 0 || object == u32::MAX || my_seat < 0 {
        return false;
    }
    states.into_iter().any(|(id, s, age)| {
        id != me
            && age < Duration::from_secs(2)
            && s.seat_parent == object
            && s.seat == -1
            && s.vehicle != 0
            && s.health > 0
            && s.flags & (flags::IN_VEHICLE | flags::DRIVER | flags::DEAD)
                == (flags::IN_VEHICLE | flags::DRIVER)
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DispatchContext {
    pub enabled: bool,
    pub free_roam: bool,
    pub together: bool,
    pub quiet: bool,
    pub cops_enabled: bool,
    pub clearing_enabled: bool,
    /// Server and this client negotiated [`POLICE_DISPATCH`].
    pub server_supports_dispatch: bool,
    /// Negotiated proof that the owning game itself actively shares police
    /// dispatch. Duplicate removal is strictly off unless BOTH this and
    /// `server_supports_dispatch` are true.
    pub owner_shares_dispatch: bool,
    /// `None` when `GET_PLAYER_WANTED_LEVEL` could not be read: fail closed.
    pub local_wanted: Option<u8>,
    pub shared_ride: SharedRideState,
    pub spot_is_ours: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchRole {
    /// Leave local dispatch untouched (off, alone, story, quiet, `cops = false`,
    /// calm `local_wanted == Some(0)`, unread wanted/seat state, seated
    /// passenger, or non-owner without owner-sharing capability).
    Leave,
    /// This game owns these police entities here: share them to nearby players.
    Share,
    /// Another game confirmed to share police dispatch owns them here: clean up
    /// our engine's duplicate local dispatch.
    Suppress,
}

/// Ownership decision for a recognized police vehicle or officer during a local
/// wanted chase:
/// - Fail-closed on calm (`Some(0)`), unread wanted level (`None`), or unread
///   shared-ride state (`SharedRideState::Unknown`).
/// - Any passenger (`seat >= 0`) does not share, matching the server's passenger
///   rule; in a `SHARED_WANTED` vehicle driven by a live remote player, a
///   passenger suppresses duplicates ONLY when both server and owner share
///   police dispatch (`server_supports_dispatch && owner_shares_dispatch`).
/// - Otherwise a wanted player owns its own chase and shares it (including as
///   a population follower when `server_supports_dispatch` is negotiated).
pub(crate) fn dispatch_role(ctx: DispatchContext) -> DispatchRole {
    if !ctx.enabled || !ctx.free_roam || !ctx.together || ctx.quiet || !ctx.cops_enabled {
        return DispatchRole::Leave;
    }
    if !ctx.local_wanted.is_some_and(|w| w > 0) {
        return DispatchRole::Leave;
    }
    let may_suppress =
        ctx.clearing_enabled && ctx.server_supports_dispatch && ctx.owner_shares_dispatch;
    match ctx.shared_ride {
        SharedRideState::Unknown | SharedRideState::Passenger => DispatchRole::Leave,
        SharedRideState::PassengerWithRemoteDriver => {
            if may_suppress {
                DispatchRole::Suppress
            } else {
                DispatchRole::Leave
            }
        }
        SharedRideState::NotPassenger => {
            if ctx.spot_is_ours || ctx.server_supports_dispatch {
                DispatchRole::Share
            } else {
                DispatchRole::Leave
            }
        }
    }
}

/// Client-side token bucket matching [`larp_net::server::DISPATCH_SHARE_LIMIT`]
/// so a wanted follower does not fire shares the server would silently drop
/// (which would stall `pending` for 5 s).
struct DispatchRateLimiter {
    tokens: f64,
    at: Option<Instant>,
}

impl DispatchRateLimiter {
    const fn new() -> Self {
        Self {
            tokens: larp_net::server::DISPATCH_SHARE_LIMIT.burst as f64,
            at: None,
        }
    }

    fn reset(&mut self) {
        self.tokens = larp_net::server::DISPATCH_SHARE_LIMIT.burst as f64;
        self.at = None;
    }

    fn take(&mut self, now: Instant) -> bool {
        let limit = larp_net::server::DISPATCH_SHARE_LIMIT;
        if let Some(last) = self.at {
            let gained =
                now.saturating_duration_since(last).as_secs_f64() / limit.every.as_secs_f64();
            self.tokens = (self.tokens + gained).min(f64::from(limit.burst));
        }
        self.at = Some(now);
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

static FOLLOWER_LIMIT: Mutex<DispatchRateLimiter> = Mutex::new(DispatchRateLimiter::new());

pub(crate) fn follower_in_range(distance: f32) -> bool {
    distance.is_finite() && distance <= larp_net::server::DISPATCH_SHARE_RANGE
}

pub(crate) fn take_follower_share_token(now: Instant) -> bool {
    FOLLOWER_LIMIT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take(now)
}

/// Remembers `(Guid, model)` of vehicles positively observed with a dispatched
/// law-enforcement driver so they can be re-shared as parked vehicles once
/// officers step out.
#[derive(Default)]
struct SeenDispatchCars {
    by_guid: HashMap<Guid, (u64, Instant)>,
}

impl SeenDispatchCars {
    fn prune(&mut self, now: Instant) {
        self.by_guid
            .retain(|_, (_, at)| now.saturating_duration_since(*at) <= SEEN_TTL);
    }

    fn record(&mut self, car: Guid, model: u64, now: Instant) {
        if model == 0 {
            return;
        }
        self.prune(now);
        if !self.by_guid.contains_key(&car) && self.by_guid.len() >= SEEN_MAX {
            if let Some(oldest) = self
                .by_guid
                .iter()
                .min_by_key(|(_, (_, at))| *at)
                .map(|(g, _)| *g)
            {
                self.by_guid.remove(&oldest);
            }
        }
        self.by_guid.insert(car, (model, now));
    }

    fn matches(&self, car: Guid, model: u64, now: Instant) -> bool {
        model != 0
            && self.by_guid.get(&car).is_some_and(|&(seen_model, at)| {
                seen_model == model && now.saturating_duration_since(at) <= SEEN_TTL
            })
    }

    fn refresh(&mut self, car: Guid, model: u64, now: Instant) -> bool {
        if model == 0 {
            return false;
        }
        if let Some((seen_model, at)) = self.by_guid.get_mut(&car)
            && *seen_model == model
        {
            *at = now;
            return true;
        }
        false
    }

    fn is_empty(&self) -> bool {
        self.by_guid.is_empty()
    }

    fn forget(&mut self, car: Guid) {
        self.by_guid.remove(&car);
    }

    fn clear(&mut self) {
        self.by_guid.clear();
    }
}

static SEEN_CARS: Mutex<Option<SeenDispatchCars>> = Mutex::new(None);

fn with_seen<R>(f: impl FnOnce(&mut SeenDispatchCars) -> R) -> R {
    let mut g = SEEN_CARS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(SeenDispatchCars::default))
}

pub(crate) fn clear() {
    with_seen(|s| s.clear());
    FOLLOWER_LIMIT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .reset();
}

pub(crate) fn forget_car(car: Guid) {
    with_seen(|s| s.forget(car));
}

pub(crate) fn refresh_seen_car(car: Guid, model: u64) {
    with_seen(|s| {
        s.refresh(car, model, Instant::now());
    });
}

pub(crate) fn has_seen_dispatch_cars() -> bool {
    with_seen(|s| {
        s.prune(Instant::now());
        !s.is_empty()
    })
}

pub(crate) fn is_seen_dispatch_car(car: Guid, model: u64) -> bool {
    with_seen(|s| s.matches(car, model, Instant::now()))
}

fn read_bool(m: &Mod, native: u64, g: Guid) -> Option<bool> {
    m.call(native, &Args::new().guid(g)).map(|r| r.bool())
}

fn read_int(m: &Mod, native: u64, g: Guid) -> Option<i32> {
    m.call(native, &Args::new().guid(g)).map(|r| r.int())
}

fn read_rel_group(m: &Mod, ped: Guid) -> Option<u32> {
    m.call(n::GET_PED_RELATIONSHIP_GROUP_HASH, &Args::new().guid(ped))
        .map(|r| r.0[0] as u32)
}

fn read_not_boat(m: &Mod, model: u64) -> Option<bool> {
    m.call(n::IS_THIS_MODEL_A_BOAT, &Args::new().u64(model))
        .map(|r| !r.bool())
}

/// Local player's currently occupied and entering vehicles, read once per scan
/// rather than once per car. Fail-closed: `None` means unreadable so no car is
/// considered clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlayerCarProximity {
    pub occupied: Option<Option<Guid>>,
    pub entering: Option<Option<Guid>>,
}

impl PlayerCarProximity {
    pub(crate) fn read(m: &Mod, player: Guid) -> Self {
        let occupied = match game::in_any_vehicle(m, player) {
            Some(false) => Some(None),
            Some(true) => world::vehicle_of(m, player).map(Some),
            None => None,
        };
        let entering = match read_bool(m, n::IS_PED_GETTING_INTO_A_VEHICLE, player) {
            Some(false) => Some(None),
            Some(true) => m
                .call(n::GET_VEHICLE_PED_IS_ENTERING, &Args::new().guid(player).int(0))
                .map(|r| Some(r.guid())),
            None => None,
        };
        Self { occupied, entering }
    }

    pub(crate) fn car_is_clear(&self, car: Guid) -> bool {
        self.occupied.is_some_and(|v| v != Some(car))
            && self.entering.is_some_and(|v| v != Some(car))
    }
}

/// Pure in-memory claim check for a vehicle (0 native calls).
fn car_claimed_in_memory(car: Guid) -> bool {
    puppets::is_puppet(car)
        || puppets::retired(car)
        || puppets::verifying_car(car)
        || objects::is_claimed(car)
        || crate::is_ours(car)
        || crate::direct_car::is_ours(car)
        || crate::parked::protected_car(car)
}

/// Full fail-closed unclaimed check for a vehicle: in-memory claims first, then
/// pending spawns/copies, then hoisted player occupancy and entry reads.
fn car_unclaimed(
    car: Guid,
    car_model: u64,
    at: Vector3,
    player_cars: &PlayerCarProximity,
) -> bool {
    !car_claimed_in_memory(car)
        && !crate::is_ours_or_pending_vehicle(car, car_model, at)
        && !puppets::possible_copy(car, car_model, at)
        && !puppets::on_its_way(car_model, at)
        && player_cars.car_is_clear(car)
}

/// Pure in-memory claim check for a ped (0 native calls).
fn ped_claimed_in_memory(ped: Guid, player: Guid) -> bool {
    ped == player
        || puppets::is_puppet(ped)
        || puppets::retired(ped)
        || crate::skin::is_own(ped)
        || objects::is_claimed(ped)
        || crate::is_ours(ped)
}

/// Full fail-closed unclaimed check for a ped, including unbound incoming copies
/// (`Slot::Asked`), placed/pending peds (`race_organizers`, `peds.place`),
/// console spawns, and skin swaps.
fn ped_unclaimed(m: &Mod, ped: Guid, player: Guid, model: u64, at: Option<Vector3>) -> bool {
    if ped_claimed_in_memory(ped, player) {
        return false;
    }
    if crate::skin::is_skin_ped_or_pending(ped, model) {
        return false;
    }
    let Some(at) = at.or_else(|| game::coords(m, ped)) else {
        return false;
    };
    !puppets::pending_ped(ped, model, at)
        && !crate::is_ours_or_pending_ped(ped, model, at)
        && !crate::resources::is_placed_ped(ped, model, at)
}

fn is_retirable_law_occupant(m: &Mod, ped: Guid, player: Guid) -> bool {
    if ped_claimed_in_memory(ped, player) || super::is_shared(ped) {
        return false;
    }
    let Some(model) = world::model_of(m, ped) else {
        return false;
    };
    if !larp_net::world::police_service_model(model) || is_excluded_ped_model(model) {
        return false;
    }
    if !ped_unclaimed(m, ped, player, model, None) {
        return false;
    }
    if read_bool(m, n::IS_PED_A_PLAYER, ped) != Some(false) {
        return false;
    }
    is_dispatch_rel_group(read_rel_group(m, ped), None)
}

/// Recognized driven police vehicle returned by [`dispatched_police_driver`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DispatchedDriver {
    pub driver: Guid,
    pub driver_model: u64,
    pub car_model: u64,
}

/// If `car` is a driven police vehicle (ground or helicopter, `pop6` or `pop8m`),
/// records `(car, car_model)` for vacated-car re-sharing and returns its driver
/// details. Checks in-memory claims before calling natives.
pub(crate) fn dispatched_police_driver(
    m: &Mod,
    car: Guid,
    car_pos: Vector3,
    player: Guid,
    free_roam: bool,
    player_cars: &PlayerCarProximity,
) -> Option<DispatchedDriver> {
    if !free_roam || !enabled() || car_claimed_in_memory(car) {
        return None;
    }
    let car_model = world::model_of(m, car)?;
    if !larp_net::world::police_vehicle_model(car_model) {
        return None;
    }
    if !car_unclaimed(car, car_model, car_pos, player_cars) {
        return None;
    }
    let Some(Some(driver)) = world::seat_occupant(m, car, -1) else {
        return None;
    };
    if super::is_shared(driver) {
        // Keep the seen-car TTL alive across long chases while the driver is shared.
        refresh_seen_car(car, car_model);
        return None;
    }
    if ped_claimed_in_memory(driver, player) {
        return None;
    }
    let driver_model = world::model_of(m, driver)?;
    if !larp_net::world::police_service_model(driver_model) || is_excluded_ped_model(driver_model) {
        return None;
    }
    if !ped_unclaimed(m, driver, player, driver_model, Some(car_pos)) {
        return None;
    }
    let car_mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, car);
    let car_population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, car);
    if !is_dispatch_entity_class(car_mission, car_population) {
        return None;
    }
    let car_not_boat = read_not_boat(m, car_model);
    if car_not_boat != Some(true) {
        return None;
    }
    let driver_is_player = read_bool(m, n::IS_PED_A_PLAYER, driver);
    if driver_is_player != Some(false) {
        return None;
    }
    let driver_rel_group = read_rel_group(m, driver);
    let reads = DispatchedCarReads {
        free_roam,
        car_unclaimed: true,
        car_not_boat,
        car_model: Some(car_model),
        car_mission,
        car_population,
        driver_unclaimed: true,
        driver_is_player,
        driver_rel_group,
        driver_default_rel_group: None,
        driver_model: Some(driver_model),
    };
    if !is_dispatched_police_car(&reads) {
        return None;
    }
    with_seen(|s| s.record(car, car_model, Instant::now()));
    Some(DispatchedDriver {
        driver,
        driver_model,
        car_model,
    })
}

/// Checks whether an on-foot `ped` is an unclaimed pursuing/dispatched police
/// officer (`pop6` or `pop8m`). Checks in-memory claims and `in_any_vehicle`
/// before calling any other natives.
pub(crate) fn recognize_dispatched_ped(
    m: &Mod,
    ped: Guid,
    player: Guid,
    free_roam: bool,
) -> bool {
    if !free_roam || !enabled() || ped_claimed_in_memory(ped, player) || super::is_shared(ped) {
        return false;
    }
    // Most nearby officers at high wanted levels are seated in vehicles: check
    // this first to avoid model/coords/population/rel-group natives per ped.
    let in_vehicle = game::in_any_vehicle(m, ped);
    if in_vehicle != Some(false) {
        return false;
    }
    let Some(model) = world::model_of(m, ped) else {
        return false;
    };
    if !larp_net::world::police_service_model(model) || is_excluded_ped_model(model) {
        return false;
    }
    let mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, ped);
    let population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, ped);
    if !is_dispatch_entity_class(mission, population) {
        return false;
    }
    let is_player = read_bool(m, n::IS_PED_A_PLAYER, ped);
    if is_player != Some(false) {
        return false;
    }
    let rel_group = read_rel_group(m, ped);
    if !is_dispatch_rel_group(rel_group, None) {
        return false;
    }
    if !ped_unclaimed(m, ped, player, model, None) {
        return false;
    }
    let reads = DispatchedPedReads {
        free_roam,
        ped_unclaimed: true,
        in_vehicle,
        is_player,
        mission,
        population,
        rel_group,
        default_rel_group: None,
        model: Some(model),
    };
    is_dispatched_police_ped(&reads)
}

/// Checks whether `car` is a vacated, stationary police vehicle (`pop6` or
/// `pop8m`) that was previously observed with a verified law driver.
pub(crate) fn recognize_vacated_dispatch_car(
    m: &Mod,
    car: Guid,
    car_model: u64,
    car_pos: Vector3,
    free_roam: bool,
    stationary_and_empty: bool,
    player_cars: &PlayerCarProximity,
) -> bool {
    if !free_roam || !enabled() || !stationary_and_empty || car_claimed_in_memory(car) {
        return false;
    }
    if !larp_net::world::police_vehicle_model(car_model) || !is_seen_dispatch_car(car, car_model) {
        return false;
    }
    if !car_unclaimed(car, car_model, car_pos, player_cars) {
        return false;
    }
    let car_mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, car);
    let car_population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, car);
    if !is_dispatch_entity_class(car_mission, car_population) {
        return false;
    }
    let reads = VacatedDispatchCarReads {
        free_roam,
        car_unclaimed: true,
        car_not_boat: read_not_boat(m, car_model),
        car_model: Some(car_model),
        car_mission,
        car_population,
        seen_as_dispatch: true,
        stationary_and_empty,
    };
    is_vacated_dispatched_police_car(&reads)
}

/// Safely retires a non-owner game's locally spawned dispatched police car and
/// its law occupants after confirming every seat is readable, contains only
/// unclaimed non-player law officers, and fits within `budget`.
/// Returns the budget cost spent (occupants + car).
pub(crate) fn retire_dispatched_car(
    m: &Mod,
    car: Guid,
    car_pos: Vector3,
    player: Guid,
    budget: &mut DispatchBudget,
) -> Option<usize> {
    if car_claimed_in_memory(car) {
        return None;
    }
    let car_model = world::model_of(m, car)?;
    let player_cars = PlayerCarProximity::read(m, player);
    if !car_unclaimed(car, car_model, car_pos, &player_cars) {
        return None;
    }
    let seated = super::seats_of(m, car);
    let law_seats: Option<Vec<Option<bool>>> = seated.as_ref().map(|s| {
        s.iter()
            .map(|o| o.map(|p| is_retirable_law_occupant(m, p, player)))
            .collect()
    });
    if !can_retire_dispatched_car(true, law_seats.as_deref()) {
        return None;
    }
    let seated = seated?;
    let cost = seated.iter().flatten().count() + 1;
    if !budget.spend(cost) {
        return None;
    }
    for p in seated.into_iter().flatten() {
        super::delete_ambient(m, p);
    }
    super::delete_car(m, car);
    forget_car(car);
    Some(cost)
}

/// Live fail-closed check matching the server's passenger rule and
/// [`shared_ride_has_remote_driver`]. Any passenger seat (`>= 0`) yields
/// [`SharedRideState::Passenger`] or [`SharedRideState::PassengerWithRemoteDriver`];
/// any unreadable vehicle/seat native returns [`SharedRideState::Unknown`].
pub(crate) fn shared_ride_state(m: &Mod, view: &View, player: Guid) -> SharedRideState {
    let Some(me) = view.id else {
        return SharedRideState::Unknown;
    };
    let Some(in_car) = game::in_any_vehicle(m, player) else {
        return SharedRideState::Unknown;
    };
    if !in_car {
        return SharedRideState::NotPassenger;
    }
    let Some(car) = world::vehicle_of(m, player) else {
        return SharedRideState::Unknown;
    };
    let Some(seat) = world::seat_of(m, player, car) else {
        return SharedRideState::Unknown;
    };
    if seat < 0 {
        return SharedRideState::NotPassenger;
    }
    let shared_wanted = view.mod_bits & SHARED_WANTED != 0
        && crate::combat::police_allowed_for(view, crate::race::current_lock().is_some());
    if shared_wanted
        && let Some(object) = objects::object_id_for_vehicle(car)
        && shared_ride_has_remote_driver(
            me,
            object,
            i32::from(seat),
            shared_wanted,
            view.states
                .iter()
                .map(|(&id, (s, at))| (id, *s, at.elapsed())),
        )
    {
        SharedRideState::PassengerWithRemoteDriver
    } else {
        SharedRideState::Passenger
    }
}

/// True when the server and this client negotiated [`POLICE_DISPATCH`].
pub(crate) fn server_supports_dispatch(view: &View) -> bool {
    view.mod_bits & POLICE_DISPATCH != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const DISPATCH_COP_MODEL: u64 = 0xe0d2_27a4_4387_b3e9; // s_f_x_ab_policedispatch_00
    const TACTICAL_COP_MODEL: u64 = 0x805b_0bb8_d215_893f; // Workers|s_m_x_vc_tacticallight_00
    const HELI_COP_MODEL: u64 = 0x7d20_4229_0c62_83ef; // s_m_x_vc_policehelicopter_00
    const SWAT_MODEL: u64 = 0xe309_3586_4a8f_db5a; // s_m_x_aa_armoredswat_00
    const STORY_DEPUTY_MODEL: u64 = 0x3544_d53f_5e91_b166; // cs_deputy_giordano
    const DIRTY_COP_MODEL: u64 = 0x1790_f600_f07b_321b; // s_f_m_dirtycops_00
    const PROTAGONIST_MODEL: u64 = 0x682f_7549_0eda_43fb; // ag_beu_player01_m_00
    const CIVILIAN_MODEL: u64 = 0x32ed_cfd0_1740_03e8;

    const POLICE_LOWLINE: u64 = 0xe72c_8698_3fef_4c16;
    const POLICE_MONTAGNE: u64 = 0xab8a_9425_d879_b1c4;
    const POLICE_BUZZARD: u64 = 0x964e_35f7_7d2e_6f77;
    const POLICE_BOAT: u64 = 0x4788_466d_317a_c90c;
    const CIVILIAN_CAR: u64 = 0x910b_1f81_91b0_be04;

    // Protect global ENABLED & SEEN_CARS across parallel tests in this module.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    struct EnabledGuard(bool);
    impl EnabledGuard {
        fn set(on: bool) -> Self {
            let saved = enabled();
            set_enabled(on);
            Self(saved)
        }
    }
    impl Drop for EnabledGuard {
        fn drop(&mut self) {
            set_enabled(self.0);
        }
    }

    fn clear_player_cars() -> PlayerCarProximity {
        PlayerCarProximity {
            occupied: Some(None),
            entering: Some(None),
        }
    }

    fn valid_pop6_chase_car() -> DispatchedCarReads {
        DispatchedCarReads {
            free_roam: true,
            car_unclaimed: true,
            car_not_boat: Some(true),
            car_model: Some(POLICE_LOWLINE),
            car_mission: Some(false),
            car_population: Some(6),
            driver_unclaimed: true,
            driver_is_player: Some(false),
            driver_rel_group: Some(REL_GROUP_COP),
            driver_default_rel_group: Some(REL_GROUP_COP),
            driver_model: Some(DISPATCH_COP_MODEL),
        }
    }

    #[test]
    fn default_switch_is_off() {
        // Test the actual initial default without mutating ENABLED before asserting.
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(!DEFAULT_ENABLED);
        assert!(!enabled(), "policedispatch must default to off");
    }

    #[test]
    fn dispatch_rel_groups_require_readable_live_law_group_and_never_override_non_law() {
        assert_eq!(REL_GROUP_COP, 0xA49E_591C);
        assert!(is_dispatch_rel_group(Some(REL_GROUP_COP), None));
        assert!(is_dispatch_rel_group(Some(REL_GROUP_LAW), None));
        assert!(is_dispatch_rel_group(Some(REL_GROUP_ARMY), None));
        // Critical review fix: a readable live non-law group MUST NOT be overridden
        // by a law default group (e.g. a friendly/script police NPC).
        assert!(!is_dispatch_rel_group(Some(world::REL_GROUP_FRIEND), Some(REL_GROUP_COP)));
        assert!(!is_dispatch_rel_group(Some(world::REL_GROUP_PLAYER), Some(REL_GROUP_LAW)));
        assert!(!is_dispatch_rel_group(Some(joaat("SECURITY_GUARD")), Some(REL_GROUP_COP)));
        assert!(!is_dispatch_rel_group(Some(0), Some(REL_GROUP_COP)));
        // Fail-closed: unread live group never qualifies.
        assert!(!is_dispatch_rel_group(None, Some(REL_GROUP_COP)));
        assert!(!is_dispatch_rel_group(None, Some(REL_GROUP_LAW)));
        assert!(!is_dispatch_rel_group(None, None));
    }

    #[test]
    fn dispatched_police_car_recognition_table() {
        let base = valid_pop6_chase_car();
        let cases: &[(&str, DispatchedCarReads, bool)] = &[
            ("real pop6 chasing police cruiser", base, true),
            (
                "real pop6 Police Montagne with Workers tactical officer",
                DispatchedCarReads {
                    car_model: Some(POLICE_MONTAGNE),
                    driver_model: Some(TACTICAL_COP_MODEL),
                    ..base
                },
                true,
            ),
            (
                "real pop6 Police Buzzard helicopter with heli cop",
                DispatchedCarReads {
                    car_model: Some(POLICE_BUZZARD),
                    driver_model: Some(HELI_COP_MODEL),
                    ..base
                },
                true,
            ),
            (
                "pop8m ambient patrol car",
                DispatchedCarReads {
                    car_mission: Some(true),
                    car_population: Some(DISPATCH_POPULATION),
                    ..base
                },
                true,
            ),
            (
                "SWAT / ARMY group dispatch car",
                DispatchedCarReads {
                    driver_rel_group: Some(REL_GROUP_ARMY),
                    driver_model: Some(SWAT_MODEL),
                    ..base
                },
                true,
            ),
            (
                "story mode excluded",
                DispatchedCarReads { free_roam: false, ..base },
                false,
            ),
            (
                "claimed car (puppet, object, VerifyVehicle, direct_car, player, entering) excluded",
                DispatchedCarReads { car_unclaimed: false, ..base },
                false,
            ),
            (
                "boat excluded",
                DispatchedCarReads { car_not_boat: Some(false), ..base },
                false,
            ),
            (
                "unread boat check fails closed",
                DispatchedCarReads { car_not_boat: None, ..base },
                false,
            ),
            (
                "police boat model excluded",
                DispatchedCarReads { car_model: Some(POLICE_BOAT), ..base },
                false,
            ),
            (
                "non-police civilian car model excluded",
                DispatchedCarReads { car_model: Some(CIVILIAN_CAR), ..base },
                false,
            ),
            (
                "unread car model fails closed",
                DispatchedCarReads { car_model: None, ..base },
                false,
            ),
            (
                "unread car mission flag fails closed",
                DispatchedCarReads { car_mission: None, ..base },
                false,
            ),
            (
                "unread car population fails closed",
                DispatchedCarReads { car_population: None, ..base },
                false,
            ),
            (
                "zero car population fails closed",
                DispatchedCarReads { car_population: Some(0), ..base },
                false,
            ),
            (
                "mission script entity (mission=true, pop=7) excluded",
                DispatchedCarReads {
                    car_mission: Some(true),
                    car_population: Some(7),
                    ..base
                },
                false,
            ),
            (
                "mission entity with pop=6 excluded",
                DispatchedCarReads {
                    car_mission: Some(true),
                    car_population: Some(6),
                    ..base
                },
                false,
            ),
            (
                "non-mission entity with pop=8 excluded",
                DispatchedCarReads {
                    car_mission: Some(false),
                    car_population: Some(DISPATCH_POPULATION),
                    ..base
                },
                false,
            ),
            (
                "non-mission entity with pop=4 excluded",
                DispatchedCarReads {
                    car_mission: Some(false),
                    car_population: Some(4),
                    ..base
                },
                false,
            ),
            (
                "claimed driver (Slot::Asked, placed ped, skin swap, console spawn) excluded",
                DispatchedCarReads { driver_unclaimed: false, ..base },
                false,
            ),
            (
                "player driver excluded",
                DispatchedCarReads { driver_is_player: Some(true), ..base },
                false,
            ),
            (
                "unread IS_PED_A_PLAYER fails closed",
                DispatchedCarReads { driver_is_player: None, ..base },
                false,
            ),
            (
                "friendly script police NPC (live FRIEND, default COP) excluded",
                DispatchedCarReads {
                    driver_rel_group: Some(world::REL_GROUP_FRIEND),
                    driver_default_rel_group: Some(REL_GROUP_COP),
                    ..base
                },
                false,
            ),
            (
                "unread live rel group fails closed even with law default",
                DispatchedCarReads {
                    driver_rel_group: None,
                    driver_default_rel_group: Some(REL_GROUP_COP),
                    ..base
                },
                false,
            ),
            (
                "security guard group excluded",
                DispatchedCarReads {
                    driver_rel_group: Some(joaat("SECURITY_GUARD")),
                    ..base
                },
                false,
            ),
            (
                "civilian model in COP group excluded (client/server model agreement)",
                DispatchedCarReads { driver_model: Some(CIVILIAN_MODEL), ..base },
                false,
            ),
            (
                "story deputy model excluded",
                DispatchedCarReads { driver_model: Some(STORY_DEPUTY_MODEL), ..base },
                false,
            ),
            (
                "dirty cop model excluded",
                DispatchedCarReads { driver_model: Some(DIRTY_COP_MODEL), ..base },
                false,
            ),
            (
                "story protagonist model excluded",
                DispatchedCarReads { driver_model: Some(PROTAGONIST_MODEL), ..base },
                false,
            ),
            (
                "unread driver model fails closed",
                DispatchedCarReads { driver_model: None, ..base },
                false,
            ),
        ];
        for (label, reads, want) in cases {
            assert_eq!(is_dispatched_police_car(reads), *want, "{label}");
        }
    }

    #[test]
    fn vacated_dispatched_car_supports_pop6_and_pop8m_and_fails_closed() {
        let base = VacatedDispatchCarReads {
            free_roam: true,
            car_unclaimed: true,
            car_not_boat: Some(true),
            car_model: Some(POLICE_LOWLINE),
            car_mission: Some(false),
            car_population: Some(6),
            seen_as_dispatch: true,
            stationary_and_empty: true,
        };
        assert!(is_vacated_dispatched_police_car(&base));
        assert!(is_vacated_dispatched_police_car(&VacatedDispatchCarReads {
            car_mission: Some(true),
            car_population: Some(DISPATCH_POPULATION),
            ..base
        }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { seen_as_dispatch: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { stationary_and_empty: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_unclaimed: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: None, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_population: None, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_not_boat: Some(false), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_not_boat: None, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_model: Some(CIVILIAN_CAR), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { free_roam: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: Some(true), car_population: Some(7), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: Some(true), car_population: Some(6), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: Some(false), car_population: Some(8), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: Some(false), car_population: Some(4), ..base }));
    }

    #[test]
    fn on_foot_dispatched_ped_supports_pop6_and_pop8m_and_fails_closed() {
        let base = DispatchedPedReads {
            free_roam: true,
            ped_unclaimed: true,
            in_vehicle: Some(false),
            is_player: Some(false),
            mission: Some(false),
            population: Some(6),
            rel_group: Some(REL_GROUP_COP),
            default_rel_group: Some(REL_GROUP_COP),
            model: Some(DISPATCH_COP_MODEL),
        };
        assert!(is_dispatched_police_ped(&base));
        assert!(is_dispatched_police_ped(&DispatchedPedReads { model: Some(TACTICAL_COP_MODEL), ..base }));
        assert!(is_dispatched_police_ped(&DispatchedPedReads { model: Some(SWAT_MODEL), mission: Some(true), population: Some(8), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { model: Some(CIVILIAN_MODEL), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { model: Some(STORY_DEPUTY_MODEL), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { rel_group: Some(world::REL_GROUP_FRIEND), default_rel_group: Some(REL_GROUP_COP), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { rel_group: None, default_rel_group: Some(REL_GROUP_COP), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { in_vehicle: Some(true), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { in_vehicle: None, ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { mission: None, ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { population: None, ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { mission: Some(true), population: Some(7), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { mission: Some(false), population: Some(8), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { mission: Some(false), population: Some(4), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { ped_unclaimed: false, ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { is_player: Some(true), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { is_player: None, ..base }));
    }

    #[test]
    fn ownership_table_covers_follower_sharing_old_servers_fail_closed_and_safe_suppression() {
        let base = DispatchContext {
            enabled: true,
            free_roam: true,
            together: true,
            quiet: false,
            cops_enabled: true,
            clearing_enabled: true,
            server_supports_dispatch: true,
            owner_shares_dispatch: false,
            local_wanted: Some(3),
            shared_ride: SharedRideState::NotPassenger,
            spot_is_ours: false,
        };
        // Wanted follower on a capable server shares its own pop6 chase!
        assert_eq!(dispatch_role(base), DispatchRole::Share);
        // Wanted owner always shares.
        assert_eq!(dispatch_role(DispatchContext { spot_is_ours: true, server_supports_dispatch: false, ..base }), DispatchRole::Share);
        // Wanted follower on an old server without POLICE_DISPATCH leaves its chase alone (neither spams nor deletes).
        assert_eq!(dispatch_role(DispatchContext { server_supports_dispatch: false, ..base }), DispatchRole::Leave);
        // Switch off -> Leave.
        assert_eq!(dispatch_role(DispatchContext { enabled: false, ..base }), DispatchRole::Leave);
        // Story / alone / quiet / cops=false -> Leave.
        assert_eq!(dispatch_role(DispatchContext { free_roam: false, ..base }), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { together: false, ..base }), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { quiet: true, ..base }), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { cops_enabled: false, ..base }), DispatchRole::Leave);
        // Fail-closed on unread wanted level or unread shared-ride state!
        assert_eq!(dispatch_role(DispatchContext { local_wanted: None, owner_shares_dispatch: true, ..base }), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { shared_ride: SharedRideState::Unknown, owner_shares_dispatch: true, ..base }), DispatchRole::Leave);
        // Seated passenger in any non-shared/NPC car: never shares and never suppresses (matches server passenger rule).
        assert_eq!(
            dispatch_role(DispatchContext { shared_ride: SharedRideState::Passenger, owner_shares_dispatch: true, ..base }),
            DispatchRole::Leave
        );
        assert_eq!(
            dispatch_role(DispatchContext { shared_ride: SharedRideState::Passenger, spot_is_ours: true, ..base }),
            DispatchRole::Leave
        );
        // SHARED_WANTED passenger: NEVER suppresses when owner_shares_dispatch or server_supports_dispatch is false!
        assert_eq!(
            dispatch_role(DispatchContext { shared_ride: SharedRideState::PassengerWithRemoteDriver, owner_shares_dispatch: false, ..base }),
            DispatchRole::Leave
        );
        assert_eq!(
            dispatch_role(DispatchContext { shared_ride: SharedRideState::PassengerWithRemoteDriver, owner_shares_dispatch: true, server_supports_dispatch: false, ..base }),
            DispatchRole::Leave
        );
        assert_eq!(
            dispatch_role(DispatchContext { shared_ride: SharedRideState::PassengerWithRemoteDriver, owner_shares_dispatch: true, clearing_enabled: false, ..base }),
            DispatchRole::Leave
        );
        assert_eq!(
            dispatch_role(DispatchContext { shared_ride: SharedRideState::PassengerWithRemoteDriver, owner_shares_dispatch: true, ..base }),
            DispatchRole::Suppress
        );
        // Calm (local_wanted == Some(0)) always returns Leave (dispatch path only runs for wanted chases).
        let calm = DispatchContext { local_wanted: Some(0), owner_shares_dispatch: true, ..base };
        assert_eq!(dispatch_role(calm), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { spot_is_ours: true, ..calm }), DispatchRole::Leave);
    }

    #[test]
    fn shared_budget_never_overruns_across_retirements() {
        let mut budget = DispatchBudget::new(CLEAR_DISPATCH_MOST);
        assert!(budget.spend(3));
        assert_eq!(budget.remaining(), 3);
        assert!(!budget.can_spend(4));
        assert!(!budget.spend(4));
        assert_eq!(budget.remaining(), 3);
        assert!(budget.spend(3));
        assert_eq!(budget.remaining(), 0);
        assert!(!budget.spend(1));
    }

    #[test]
    fn retire_gate_and_reboard_checks() {
        assert!(can_retire_dispatched_car(true, Some(&[Some(true), None])));
        assert!(!can_retire_dispatched_car(false, Some(&[Some(true)])));
        assert!(!can_retire_dispatched_car(true, Some(&[Some(true), Some(false)])));
        assert!(!can_retire_dispatched_car(true, None));
        assert!(!can_retire_dispatched_car(true, Some(&[None, None])));
        assert!(reboarded_by_npc(false, Some(false), false));
        assert!(!reboarded_by_npc(true, Some(false), false));
        assert!(!reboarded_by_npc(false, Some(true), false));
        assert!(!reboarded_by_npc(false, None, false));
        assert!(!reboarded_by_npc(false, Some(false), true));

        // Multi-seat reboard check requires NPC driver and all passenger seats clear of players/unread.
        assert!(reboarded_by_npc_only(Some(3), |seat| match seat {
            -1 => Some(Some(true)),
            0 => Some(Some(true)),
            _ => Some(None),
        }));
        assert!(!reboarded_by_npc_only(Some(3), |seat| match seat {
            -1 => Some(Some(true)),
            1 => Some(Some(false)), // player or puppet in passenger seat
            _ => Some(None),
        }), "player in passenger seat must block reboard removal");
        assert!(!reboarded_by_npc_only(Some(3), |seat| match seat {
            -1 => Some(Some(true)),
            2 => None, // unreadable passenger seat
            _ => Some(None),
        }), "unreadable seat must fail closed");
        assert!(!reboarded_by_npc_only(None, |_| Some(Some(true))), "unreadable passenger count must fail closed");
        assert!(!reboarded_by_npc_only(Some(3), |_| Some(None)), "empty driver seat is not reboarded");
    }

    #[test]
    fn seen_dispatch_cars_expires_refreshes_prunes_and_caps_at_seen_max() {
        let now = Instant::now();
        let mut seen = SeenDispatchCars::default();
        let g = Guid { low: 99, high: 1 };
        seen.record(g, POLICE_LOWLINE, now);
        assert!(seen.matches(g, POLICE_LOWLINE, now));
        assert!(!seen.matches(g, POLICE_MONTAGNE, now));
        assert!(!seen.matches(g, POLICE_LOWLINE, now + SEEN_TTL + Duration::from_secs(1)));

        // Refreshing while driver stays shared keeps the car eligible past original TTL.
        let mid = now + SEEN_TTL - Duration::from_secs(10);
        assert!(seen.refresh(g, POLICE_LOWLINE, mid));
        assert!(!seen.refresh(g, POLICE_MONTAGNE, mid), "wrong model must not refresh");
        assert!(seen.matches(g, POLICE_LOWLINE, now + SEEN_TTL + Duration::from_secs(30)));

        // Pruning after expiry empties the map so calm sessions stop locking per car.
        seen.prune(mid + SEEN_TTL + Duration::from_secs(1));
        assert!(seen.is_empty());

        // Cap at SEEN_MAX evicts oldest entries.
        let base = Instant::now();
        for i in 0..(SEEN_MAX + 15) {
            let car = Guid { low: 1000 + i as u64, high: 1 };
            seen.record(car, POLICE_LOWLINE, base + Duration::from_millis(i as u64));
        }
        assert_eq!(seen.by_guid.len(), SEEN_MAX);
        assert!(!seen.matches(Guid { low: 1000, high: 1 }, POLICE_LOWLINE, base + Duration::from_secs(1)), "oldest must be evicted");
        assert!(seen.matches(Guid { low: 1000 + (SEEN_MAX + 14) as u64, high: 1 }, POLICE_LOWLINE, base + Duration::from_secs(1)));
    }

    #[test]
    fn follower_rate_limiter_matches_server_burst_and_refill() {
        let mut lim = DispatchRateLimiter::new();
        let t0 = Instant::now();
        let burst = larp_net::server::DISPATCH_SHARE_LIMIT.burst as usize;
        for i in 0..burst {
            assert!(lim.take(t0), "token #{i} within burst");
        }
        assert!(!lim.take(t0), "burst exhausted");
        assert!(!lim.take(t0 + larp_net::server::DISPATCH_SHARE_LIMIT.every - Duration::from_millis(1)));
        assert!(lim.take(t0 + larp_net::server::DISPATCH_SHARE_LIMIT.every), "1 token refilled");
        assert!(!lim.take(t0 + larp_net::server::DISPATCH_SHARE_LIMIT.every));
        assert!(follower_in_range(0.0));
        assert!(follower_in_range(larp_net::server::DISPATCH_SHARE_RANGE));
        assert!(!follower_in_range(larp_net::server::DISPATCH_SHARE_RANGE + 0.1));
        assert!(!follower_in_range(f32::NAN));
    }

    // ---- Live-read glue tests using bare_host::API & a controllable mock host ----

    mod bare_host {
        use larp_mod_api::{Api, CommandFn, RawPad, RawRow, ScriptStartFn, TickFn, VERSION};
        use std::ffi::{c_char, c_void};

        extern "C" fn invoke(_: u64, _: *const u64, _: u32, _: *mut u64) -> bool {
            false
        }
        extern "C" fn log(_: *const c_char, _: *const c_char) {}
        extern "C" fn register(_: TickFn, _: *mut c_void) {}
        extern "C" fn key(_: u32) -> bool { false }
        extern "C" fn exists(_: u64) -> bool { false }
        extern "C" fn ticks() -> u64 { 0 }
        extern "C" fn command(_: *const c_char, _: CommandFn, _: *mut c_void) {}
        extern "C" fn reply(_: *const c_char) {}
        extern "C" fn panel(_: u32, _: u16, _: *const RawRow, _: u32) -> bool { false }
        extern "C" fn hide(_: u32) {}
        extern "C" fn notify(_: *const c_char, _: u32) {}
        extern "C" fn toggle(_: bool) {}
        extern "C" fn pad(_: *mut RawPad) -> bool { false }
        extern "C" fn data() -> *const c_char { c"".as_ptr() }
        extern "C" fn seconds() -> f64 { 0.0 }
        extern "C" fn script(_: ScriptStartFn, _: *mut c_void) {}
        extern "C" fn typed(_: *mut u32, _: u32) -> u32 { 0 }

        pub static API: Api = Api {
            size: std::mem::size_of::<Api>() as u32,
            version: VERSION,
            log,
            on_tick: register,
            invoke,
            key_pressed: key,
            key_down: key,
            native_exists: exists,
            tick_count: ticks,
            on_command: command,
            reply,
            show_panel: panel,
            hide_panel: hide,
            notify,
            capture_input: toggle,
            pad,
            pad_pressed: key,
            data_dir: data,
            on_unload: register,
            seconds,
            on_script_start: script,
            bare_content: toggle,
            want_text: toggle,
            typed,
        };
    }

    type NativeHandler = Box<dyn FnMut(u64, &[u64]) -> Option<[u64; 3]>>;

    thread_local! {
        static MOCK_HANDLER: RefCell<Option<NativeHandler>> = const { RefCell::new(None) };
        static MOCK_CALLS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    mod mock_host {
        use super::{MOCK_CALLS, MOCK_HANDLER};
        use larp_mod_api::{Api, CommandFn, RawPad, RawRow, ScriptStartFn, TickFn, VERSION};
        use std::ffi::{c_char, c_void};

        extern "C" fn invoke(hash: u64, args: *const u64, argc: u32, out: *mut u64) -> bool {
            MOCK_CALLS.with(|c| c.borrow_mut().push(hash));
            let slice = if args.is_null() || argc == 0 {
                &[]
            } else {
                unsafe { std::slice::from_raw_parts(args, argc as usize) }
            };
            let res = MOCK_HANDLER.with(|h| h.borrow_mut().as_mut().and_then(|f| f(hash, slice)));
            match res {
                Some(vals) => {
                    if !out.is_null() {
                        unsafe {
                            *out.add(0) = vals[0];
                            *out.add(1) = vals[1];
                            *out.add(2) = vals[2];
                        }
                    }
                    true
                }
                None => false,
            }
        }
        extern "C" fn log(_: *const c_char, _: *const c_char) {}
        extern "C" fn register(_: TickFn, _: *mut c_void) {}
        extern "C" fn key(_: u32) -> bool { false }
        extern "C" fn exists(_: u64) -> bool { true }
        extern "C" fn ticks() -> u64 { 0 }
        extern "C" fn command(_: *const c_char, _: CommandFn, _: *mut c_void) {}
        extern "C" fn reply(_: *const c_char) {}
        extern "C" fn panel(_: u32, _: u16, _: *const RawRow, _: u32) -> bool { false }
        extern "C" fn hide(_: u32) {}
        extern "C" fn notify(_: *const c_char, _: u32) {}
        extern "C" fn toggle(_: bool) {}
        extern "C" fn pad(_: *mut RawPad) -> bool { false }
        extern "C" fn data() -> *const c_char { c"".as_ptr() }
        extern "C" fn seconds() -> f64 { 0.0 }
        extern "C" fn script(_: ScriptStartFn, _: *mut c_void) {}
        extern "C" fn typed(_: *mut u32, _: u32) -> u32 { 0 }

        pub static API: Api = Api {
            size: std::mem::size_of::<Api>() as u32,
            version: VERSION,
            log,
            on_tick: register,
            invoke,
            key_pressed: key,
            key_down: key,
            native_exists: exists,
            tick_count: ticks,
            on_command: command,
            reply,
            show_panel: panel,
            hide_panel: hide,
            notify,
            capture_input: toggle,
            pad,
            pad_pressed: key,
            data_dir: data,
            on_unload: register,
            seconds,
            on_script_start: script,
            bare_content: toggle,
            want_text: toggle,
            typed,
        };
    }

    fn with_mock<R>(handler: impl FnMut(u64, &[u64]) -> Option<[u64; 3]> + 'static, f: impl FnOnce(&Mod) -> R) -> (R, Vec<u64>) {
        MOCK_CALLS.with(|c| c.borrow_mut().clear());
        MOCK_HANDLER.with(|h| *h.borrow_mut() = Some(Box::new(handler)));
        let m = Mod::new(&mock_host::API, "dispatch-mock-test").unwrap();
        let out = f(&m);
        MOCK_HANDLER.with(|h| *h.borrow_mut() = None);
        let calls = MOCK_CALLS.with(|c| std::mem::take(&mut *c.borrow_mut()));
        (out, calls)
    }

    #[test]
    fn bare_host_all_unreadable_natives_fail_closed() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _on = EnabledGuard::set(true);
        let m = Mod::new(&bare_host::API, "dispatch-bare-test").unwrap();
        let player = Guid { low: 1, high: 1 };
        let car = Guid { low: 2, high: 1 };
        let ped = Guid { low: 3, high: 1 };
        let at = Vector3::new(10.0, 20.0, 3.0);

        // Record car as seen so vacated-car check reaches the native reads.
        with_seen(|s| s.record(car, POLICE_LOWLINE, Instant::now()));
        let prox = PlayerCarProximity::read(&m, player);
        assert!(!prox.car_is_clear(car));

        assert!(dispatched_police_driver(&m, car, at, player, true, &prox).is_none());
        assert!(!recognize_dispatched_ped(&m, ped, player, true));
        assert!(!recognize_vacated_dispatch_car(&m, car, POLICE_LOWLINE, at, true, true, &prox));

        let mut budget = DispatchBudget::new(CLEAR_DISPATCH_MOST);
        assert!(retire_dispatched_car(&m, car, at, player, &mut budget).is_none());
        assert_eq!(budget.remaining(), CLEAR_DISPATCH_MOST);

        let mut view = View::default();
        view.id = Some(2);
        view.mod_bits = SHARED_WANTED;
        assert_eq!(shared_ride_state(&m, &view, player), SharedRideState::Unknown);

        clear();
    }

    #[test]
    fn switch_off_calls_zero_natives() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _off = EnabledGuard::set(false);
        let player = Guid { low: 10, high: 1 };
        let car = Guid { low: 11, high: 1 };
        let ped = Guid { low: 12, high: 1 };
        let at = Vector3::new(1.0, 2.0, 3.0);
        let prox = clear_player_cars();

        let (_, calls) = with_mock(|_, _| Some([1, 0, 0]), |m| {
            assert!(dispatched_police_driver(m, car, at, player, true, &prox).is_none());
            assert!(!recognize_dispatched_ped(m, ped, player, true));
            assert!(!recognize_vacated_dispatch_car(m, car, POLICE_LOWLINE, at, true, true, &prox));
        });
        assert!(calls.is_empty(), "expected 0 native calls when switch is off, got {calls:?}");
    }

    #[test]
    fn player_car_proximity_hoisted_checks_occupied_entering_and_unread() {
        let player = Guid { low: 20, high: 1 };
        let car = Guid { low: 21, high: 1 };
        let other = Guid { low: 22, high: 1 };

        // Entering this exact car -> false.
        let (prox, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([1, 0, 0]),
                x if x == n::GET_VEHICLE_PED_IS_ENTERING => Some([car.low, car.high, 0]),
                _ => None,
            },
            |m| PlayerCarProximity::read(m, player),
        );
        assert!(!prox.car_is_clear(car), "must refuse car player is entering");
        assert!(prox.car_is_clear(other), "other car is clear");

        // Entering is true, but target vehicle native fails -> fail closed (false).
        let (prox, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([1, 0, 0]),
                _ => None,
            },
            |m| PlayerCarProximity::read(m, player),
        );
        assert!(!prox.car_is_clear(car), "unread entering target must fail closed");

        // Occupied in this car -> false; other car -> true.
        let (prox, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([1, 0, 0]),
                x if x == n::GET_VEHICLE_PED_IS_USING => Some([car.low, car.high, 0]),
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([0, 0, 0]),
                _ => None,
            },
            |m| PlayerCarProximity::read(m, player),
        );
        assert!(!prox.car_is_clear(car));
        assert!(prox.car_is_clear(other));

        // Not in any car, not entering any car -> true.
        let (prox, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([0, 0, 0]),
                _ => None,
            },
            |m| PlayerCarProximity::read(m, player),
        );
        assert!(prox.car_is_clear(car));
    }

    #[test]
    fn positive_mock_host_dispatched_driver_ped_and_vacated_car() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _on = EnabledGuard::set(true);
        clear();

        let player = Guid { low: 70, high: 1 };
        let car = Guid { low: 71, high: 1 };
        let driver = Guid { low: 72, high: 1 };
        let foot_cop = Guid { low: 73, high: 1 };
        let seated_ped = Guid { low: 74, high: 1 };
        let at = Vector3::new(10.0, 20.0, 3.0);
        let prox = clear_player_cars();

        // 1. Positive path: dispatched_police_driver recognizes pop6 police cruiser and records it in SEEN_CARS.
        let (found, _) = with_mock(
            move |h, args| match h {
                x if x == n::GET_ENTITY_MODEL && args.first() == Some(&car.low) => Some([POLICE_LOWLINE, 0, 0]),
                x if x == n::GET_ENTITY_MODEL && args.first() == Some(&driver.low) => Some([DISPATCH_COP_MODEL, 0, 0]),
                x if x == n::GET_PED_IN_VEHICLE_SEAT => Some([driver.low, driver.high, 0]),
                x if x == n::IS_ENTITY_A_MISSION_ENTITY => Some([0, 0, 0]),
                x if x == n::GET_ENTITY_POPULATION_TYPE => Some([6, 0, 0]),
                x if x == n::IS_THIS_MODEL_A_BOAT => Some([0, 0, 0]),
                x if x == n::IS_PED_A_PLAYER => Some([0, 0, 0]),
                x if x == n::GET_PED_RELATIONSHIP_GROUP_HASH => Some([REL_GROUP_COP as u64, 0, 0]),
                _ => None,
            },
            |m| dispatched_police_driver(m, car, at, player, true, &prox),
        );
        assert_eq!(
            found,
            Some(DispatchedDriver {
                driver,
                driver_model: DISPATCH_COP_MODEL,
                car_model: POLICE_LOWLINE,
            })
        );
        assert!(has_seen_dispatch_cars());
        assert!(is_seen_dispatch_car(car, POLICE_LOWLINE));

        // 2. Positive path: recognize_vacated_dispatch_car recognizes the seen car once vacated.
        let (vacated, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_ENTITY_A_MISSION_ENTITY => Some([0, 0, 0]),
                x if x == n::GET_ENTITY_POPULATION_TYPE => Some([6, 0, 0]),
                x if x == n::IS_THIS_MODEL_A_BOAT => Some([0, 0, 0]),
                _ => None,
            },
            |m| recognize_vacated_dispatch_car(m, car, POLICE_LOWLINE, at, true, true, &prox),
        );
        assert!(vacated, "seen vacated police car must be recognized");

        // 3. Positive path: recognize_dispatched_ped recognizes an on-foot officer.
        let (on_foot, calls) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                x if x == n::GET_ENTITY_MODEL => Some([TACTICAL_COP_MODEL, 0, 0]),
                x if x == n::IS_ENTITY_A_MISSION_ENTITY => Some([0, 0, 0]),
                x if x == n::GET_ENTITY_POPULATION_TYPE => Some([6, 0, 0]),
                x if x == n::IS_PED_A_PLAYER => Some([0, 0, 0]),
                x if x == n::GET_PED_RELATIONSHIP_GROUP_HASH => Some([REL_GROUP_COP as u64, 0, 0]),
                x if x == n::GET_ENTITY_COORDS => Some([
                    10.0f32.to_bits() as u64,
                    20.0f32.to_bits() as u64,
                    3.0f32.to_bits() as u64,
                ]),
                _ => None,
            },
            |m| recognize_dispatched_ped(m, foot_cop, player, true),
        );
        assert!(on_foot, "on-foot tactical officer must be recognized");
        assert_eq!(calls.first().copied(), Some(n::IS_PED_IN_ANY_VEHICLE), "in_any_vehicle must run first");

        // 4. Short-circuit cost check: ped inside a vehicle calls ONLY IS_PED_IN_ANY_VEHICLE.
        let (seated, seated_calls) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([1, 0, 0]),
                _ => Some([1, 0, 0]),
            },
            |m| recognize_dispatched_ped(m, seated_ped, player, true),
        );
        assert!(!seated);
        assert_eq!(seated_calls, vec![n::IS_PED_IN_ANY_VEHICLE]);

        clear();
    }

    #[test]
    fn live_non_law_rel_group_is_refused_even_for_service_police_model() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _on = EnabledGuard::set(true);
        let player = Guid { low: 30, high: 1 };
        let ped = Guid { low: 31, high: 1 };
        let (recognized, _) = with_mock(
            move |h, _| match h {
                x if x == n::GET_ENTITY_MODEL => Some([DISPATCH_COP_MODEL, 0, 0]),
                x if x == n::GET_ENTITY_COORDS => Some([10.0f32.to_bits() as u64, 20.0f32.to_bits() as u64, 3.0f32.to_bits() as u64]),
                x if x == n::IS_ENTITY_A_MISSION_ENTITY => Some([0, 0, 0]),
                x if x == n::GET_ENTITY_POPULATION_TYPE => Some([6, 0, 0]),
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                x if x == n::IS_PED_A_PLAYER => Some([0, 0, 0]),
                x if x == n::GET_PED_RELATIONSHIP_GROUP_HASH => Some([world::REL_GROUP_FRIEND as u64, 0, 0]),
                x if x == n::GET_PED_RELATIONSHIP_GROUP_DEFAULT_HASH => Some([REL_GROUP_COP as u64, 0, 0]),
                _ => None,
            },
            |m| recognize_dispatched_ped(m, ped, player, true),
        );
        assert!(!recognized, "friendly/script police ped must never match");
    }

    #[test]
    fn shared_ride_state_matches_server_passenger_rule_and_fails_closed() {
        let player = Guid { low: 40, high: 1 };
        let car = Guid { low: 41, high: 1 };
        let mut view = View::default();
        view.id = Some(2);
        // Even WITHOUT SHARED_WANTED, any passenger seat (>= 0) must return Passenger.
        view.mod_bits = 0;

        // in_any_vehicle == true, but GET_VEHICLE_PED_IS_USING fails -> Unknown.
        let (state, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([1, 0, 0]),
                _ => None,
            },
            |m| shared_ride_state(m, &view, player),
        );
        assert_eq!(state, SharedRideState::Unknown);

        // in_any_vehicle == false -> NotPassenger.
        let (state, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                _ => None,
            },
            |m| shared_ride_state(m, &view, player),
        );
        assert_eq!(state, SharedRideState::NotPassenger);

        // Driver seat (-1) -> NotPassenger.
        let (state, _) = with_mock(
            move |h, args| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([1, 0, 0]),
                x if x == n::GET_VEHICLE_PED_IS_USING => Some([car.low, car.high, 0]),
                x if x == n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS => Some([3, 0, 0]),
                x if x == n::GET_PED_IN_VEHICLE_SEAT && args.get(2) == Some(&((-1i32) as u32 as u64)) => {
                    Some([player.low, player.high, 0])
                }
                x if x == n::GET_PED_IN_VEHICLE_SEAT => Some([0, 0, 0]),
                _ => None,
            },
            |m| shared_ride_state(m, &view, player),
        );
        assert_eq!(state, SharedRideState::NotPassenger);

        // Passenger seat (0) in unshared/NPC car -> Passenger (matches server rule: do not share).
        let (state, _) = with_mock(
            move |h, args| match h {
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([1, 0, 0]),
                x if x == n::GET_VEHICLE_PED_IS_USING => Some([car.low, car.high, 0]),
                x if x == n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS => Some([3, 0, 0]),
                x if x == n::GET_PED_IN_VEHICLE_SEAT && args.get(2) == Some(&0u64) => {
                    Some([player.low, player.high, 0])
                }
                x if x == n::GET_PED_IN_VEHICLE_SEAT => Some([0, 0, 0]),
                _ => None,
            },
            |m| shared_ride_state(m, &view, player),
        );
        assert_eq!(state, SharedRideState::Passenger);
    }

    #[test]
    fn retire_dispatched_car_refuses_when_any_seat_is_unread_and_keeps_budget() {
        let player = Guid { low: 50, high: 1 };
        let car = Guid { low: 51, high: 1 };
        let at = Vector3::new(10.0, 20.0, 3.0);
        let mut budget = DispatchBudget::new(CLEAR_DISPATCH_MOST);
        let (spent, calls) = with_mock(
            move |h, _| match h {
                x if x == n::GET_ENTITY_MODEL => Some([POLICE_LOWLINE, 0, 0]),
                x if x == n::IS_PED_IN_ANY_VEHICLE => Some([0, 0, 0]),
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([0, 0, 0]),
                x if x == n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS => Some([3, 0, 0]),
                // Seat queries fail (None) -> seats_of returns None -> must refuse!
                _ => None,
            },
            |m| retire_dispatched_car(m, car, at, player, &mut budget),
        );
        assert_eq!(spent, None);
        assert_eq!(budget.remaining(), CLEAR_DISPATCH_MOST);
        assert!(
            !calls.contains(&n::SET_ENTITY_AS_MISSION_ENTITY),
            "must not retire or mutate any entity when a seat is unread"
        );
    }
}
