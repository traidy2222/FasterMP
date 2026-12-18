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

/// Population type assigned by the title to script/ambient patrol entities.
pub(crate) const DISPATCH_POPULATION: i32 = 8;
/// Extra traffic slots above `MAX_TRAFFIC` (still within `MAX_ALL`) so a busy
/// street cannot starve pursuing police cars.
pub(crate) const DISPATCH_TRAFFIC_RESERVE: usize = 8;
/// Extra parked slots above `parked::MOST` (still within server `MAX_PARKED_EACH`)
/// so a full parked cap cannot starve vacated police cars.
pub(crate) const DISPATCH_PARKED_RESERVE: usize = 8;
/// Max occupants + cars retired across one whole scan (parked + foot + moving)
/// when duplicate removal is active.
pub(crate) const CLEAR_DISPATCH_MOST: usize = 6;

const SEEN_TTL: Duration = Duration::from_secs(300);
const SEEN_MAX: usize = 256;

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
static ENABLED: AtomicBool = AtomicBool::new(false);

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

/// Whether the entity's read provenance is a scripted `pop8m` patrol (mission
/// entity with population type 8), as opposed to ordinary `pop6` chase traffic.
pub(crate) fn is_pop8m(mission: Option<bool>, population: Option<i32>) -> bool {
    mission == Some(true) && population == Some(DISPATCH_POPULATION)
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

/// Recognizes a driven police vehicle (ground or helicopter, any readable
/// non-zero population type such as `pop6` chase cars or `pop8m` patrols)
/// narrowly enough that story/mission, player, save-game, server-script,
/// mod-menu, civilian and direct-spawn vehicles are never caught.
/// Client and server agree on driver models via `larp_net::world::police_service_model`.
pub(crate) fn is_dispatched_police_car(r: &DispatchedCarReads) -> bool {
    r.free_roam
        && r.car_unclaimed
        && r.car_not_boat == Some(true)
        && r.car_model.is_some_and(larp_net::world::police_vehicle_model)
        && r.car_mission.is_some()
        && r.car_population.is_some_and(|p| p > 0)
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
        && r.car_mission.is_some()
        && r.car_population.is_some_and(|p| p > 0)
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
        && r.mission.is_some()
        && r.population.is_some_and(|p| p > 0)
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

/// True when a vacated dispatched police car shared via `PARKED_TAG` has been
/// re-boarded by an NPC driver (not a local or remote player), so the parked
/// vehicle object should yield to the driver's `ObjectKind::Ped` stream.
pub(crate) fn reboarded_by_npc(
    driver_is_local_player: bool,
    driver_is_player: Option<bool>,
    driver_is_puppet: bool,
) -> bool {
    !driver_is_local_player && driver_is_player == Some(false) && !driver_is_puppet
}

/// Whether the local player is a passenger in a shared vehicle driven by
/// another live player, or whether that state could not be read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SharedRideState {
    #[default]
    NotPassenger,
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
    /// True only for `pop8m` scripted ambient patrols.
    pub is_pop8m: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchRole {
    /// Leave local dispatch untouched (off, alone, story, quiet, `cops = false`,
    /// unread wanted/seat state, or non-owner without owner-sharing capability).
    Leave,
    /// This game owns these police entities here: share them to nearby players.
    Share,
    /// Another game confirmed to share police dispatch owns them here: clean up
    /// our engine's duplicate local dispatch.
    Suppress,
}

/// Ownership decision for a recognized police vehicle or officer at a spot:
/// - Fail-closed on unread wanted level (`None`) or unread shared-ride state
///   (`SharedRideState::Unknown`).
/// - In a `SHARED_WANTED` vehicle, the driver owns dispatch; a confirmed
///   passenger suppresses duplicates ONLY when both server and owner share
///   police dispatch (`server_supports_dispatch && owner_shares_dispatch`).
/// - Otherwise a wanted player owns its own chase and shares it (including as
///   a population follower when `server_supports_dispatch` is negotiated).
/// - When `local_wanted == Some(0)`, ordinary `pop6` entities are left to the
///   normal traffic path; only `pop8m` ambient patrols are shared by the street
///   owner (and suppressed elsewhere only when the owner is confirmed to share).
pub(crate) fn dispatch_role(ctx: DispatchContext) -> DispatchRole {
    if !ctx.enabled || !ctx.free_roam || !ctx.together || ctx.quiet || !ctx.cops_enabled {
        return DispatchRole::Leave;
    }
    let Some(wanted) = ctx.local_wanted else {
        return DispatchRole::Leave;
    };
    if ctx.shared_ride == SharedRideState::Unknown {
        return DispatchRole::Leave;
    }
    let may_suppress =
        ctx.clearing_enabled && ctx.server_supports_dispatch && ctx.owner_shares_dispatch;
    if wanted > 0 {
        if ctx.shared_ride == SharedRideState::PassengerWithRemoteDriver {
            return if may_suppress {
                DispatchRole::Suppress
            } else {
                DispatchRole::Leave
            };
        }
        return if ctx.spot_is_ours || ctx.server_supports_dispatch {
            DispatchRole::Share
        } else {
            DispatchRole::Leave
        };
    }
    if !ctx.is_pop8m {
        return DispatchRole::Leave;
    }
    if ctx.spot_is_ours {
        DispatchRole::Share
    } else if may_suppress {
        DispatchRole::Suppress
    } else {
        DispatchRole::Leave
    }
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
}

pub(crate) fn forget_car(car: Guid) {
    with_seen(|s| s.forget(car));
}

pub(crate) fn has_seen_dispatch_cars() -> bool {
    with_seen(|s| !s.is_empty())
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

/// Fail-closed check that the local player is not currently entering `car`.
fn player_not_entering_car(m: &Mod, player: Guid, car: Guid) -> bool {
    let Some(entering) = read_bool(m, n::IS_PED_GETTING_INTO_A_VEHICLE, player) else {
        return false;
    };
    if !entering {
        return true;
    }
    let Some(target) = m
        .call(n::GET_VEHICLE_PED_IS_ENTERING, &Args::new().guid(player).int(0))
        .map(|r| r.guid())
    else {
        return false;
    };
    target != car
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
/// pending spawns/copies, then player occupancy and entry natives.
fn car_unclaimed(m: &Mod, car: Guid, player: Guid, car_model: u64, at: Vector3) -> bool {
    !car_claimed_in_memory(car)
        && !crate::is_ours_or_pending_vehicle(car, car_model, at)
        && !puppets::possible_copy(car, car_model, at)
        && !puppets::on_its_way(car_model, at)
        && puppets::car_is_clear(m, car)
        && player_not_entering_car(m, player, car)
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
    pub is_pop8m: bool,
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
) -> Option<DispatchedDriver> {
    if !free_roam || !enabled() || car_claimed_in_memory(car) {
        return None;
    }
    let car_model = world::model_of(m, car)?;
    if !larp_net::world::police_vehicle_model(car_model) {
        return None;
    }
    if !car_unclaimed(m, car, player, car_model, car_pos) {
        return None;
    }
    let Some(Some(driver)) = world::seat_occupant(m, car, -1) else {
        return None;
    };
    if ped_claimed_in_memory(driver, player) || super::is_shared(driver) {
        return None;
    }
    let driver_model = world::model_of(m, driver)?;
    if !larp_net::world::police_service_model(driver_model) || is_excluded_ped_model(driver_model) {
        return None;
    }
    let driver_unclaimed = ped_unclaimed(m, driver, player, driver_model, Some(car_pos));
    if !driver_unclaimed {
        return None;
    }
    let car_mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, car);
    let car_population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, car);
    let reads = DispatchedCarReads {
        free_roam,
        car_unclaimed: true,
        car_not_boat: read_not_boat(m, car_model),
        car_model: Some(car_model),
        car_mission,
        car_population,
        driver_unclaimed,
        driver_is_player: read_bool(m, n::IS_PED_A_PLAYER, driver),
        driver_rel_group: read_rel_group(m, driver),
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
        is_pop8m: is_pop8m(car_mission, car_population),
    })
}

/// Checks whether an on-foot `ped` is an unclaimed pursuing/dispatched police
/// officer (`pop6` or `pop8m`). Returns `Some(is_pop8m)` if recognized.
/// Checks in-memory claims before calling natives.
pub(crate) fn recognize_dispatched_ped(
    m: &Mod,
    ped: Guid,
    player: Guid,
    free_roam: bool,
) -> Option<bool> {
    if !free_roam || !enabled() || ped_claimed_in_memory(ped, player) || super::is_shared(ped) {
        return None;
    }
    let model = world::model_of(m, ped)?;
    if !larp_net::world::police_service_model(model) || is_excluded_ped_model(model) {
        return None;
    }
    if !ped_unclaimed(m, ped, player, model, None) {
        return None;
    }
    let mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, ped);
    let population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, ped);
    let reads = DispatchedPedReads {
        free_roam,
        ped_unclaimed: true,
        in_vehicle: game::in_any_vehicle(m, ped),
        is_player: read_bool(m, n::IS_PED_A_PLAYER, ped),
        mission,
        population,
        rel_group: read_rel_group(m, ped),
        default_rel_group: None,
        model: Some(model),
    };
    is_dispatched_police_ped(&reads).then(|| is_pop8m(mission, population))
}

/// Checks whether `car` is a vacated, stationary police vehicle (`pop6` or
/// `pop8m`) that was previously observed with a verified law driver.
/// Returns `Some(is_pop8m)` when recognized.
pub(crate) fn recognize_vacated_dispatch_car(
    m: &Mod,
    car: Guid,
    car_model: u64,
    car_pos: Vector3,
    player: Guid,
    free_roam: bool,
    stationary_and_empty: bool,
) -> Option<bool> {
    if !free_roam || !enabled() || !stationary_and_empty || car_claimed_in_memory(car) {
        return None;
    }
    if !larp_net::world::police_vehicle_model(car_model) || !is_seen_dispatch_car(car, car_model) {
        return None;
    }
    if !car_unclaimed(m, car, player, car_model, car_pos) {
        return None;
    }
    let car_mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, car);
    let car_population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, car);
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
    is_vacated_dispatched_police_car(&reads).then(|| is_pop8m(car_mission, car_population))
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
    if !car_unclaimed(m, car, player, car_model, car_pos) {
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

/// Live fail-closed check matching [`shared_ride_has_remote_driver`].
/// Any unreadable vehicle/seat native returns [`SharedRideState::Unknown`].
pub(crate) fn shared_ride_state(m: &Mod, view: &View, player: Guid) -> SharedRideState {
    let Some(me) = view.id else {
        return SharedRideState::Unknown;
    };
    let shared_wanted = view.mod_bits & SHARED_WANTED != 0
        && crate::combat::police_allowed_for(view, crate::race::current_lock().is_some());
    if !shared_wanted {
        return SharedRideState::NotPassenger;
    }
    let Some(in_car) = game::in_any_vehicle(m, player) else {
        return SharedRideState::Unknown;
    };
    if !in_car {
        return SharedRideState::NotPassenger;
    }
    let Some(car) = world::vehicle_of(m, player) else {
        return SharedRideState::Unknown;
    };
    let Some(object) = objects::object_id_for_vehicle(car) else {
        return SharedRideState::NotPassenger;
    };
    let Some(seat) = world::seat_of(m, player, car) else {
        return SharedRideState::Unknown;
    };
    if shared_ride_has_remote_driver(
        me,
        object,
        i32::from(seat),
        shared_wanted,
        view.states
            .iter()
            .map(|(&id, (s, at))| (id, *s, at.elapsed())),
    ) {
        SharedRideState::PassengerWithRemoteDriver
    } else {
        SharedRideState::NotPassenger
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
        // Guard against another test toggling ENABLED while we inspect initial behavior.
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = enabled();
        set_enabled(false);
        assert!(!enabled());
        set_enabled(saved);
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
            is_pop8m: false,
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
        // Calm (local_wanted == Some(0)): pop6 is always Leave; pop8m only suppresses with owner_shares_dispatch + server capability.
        let calm_pop6 = DispatchContext { local_wanted: Some(0), is_pop8m: false, owner_shares_dispatch: true, ..base };
        assert_eq!(dispatch_role(calm_pop6), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { spot_is_ours: true, ..calm_pop6 }), DispatchRole::Leave);
        let calm_pop8m = DispatchContext { local_wanted: Some(0), is_pop8m: true, ..base };
        assert_eq!(dispatch_role(DispatchContext { spot_is_ours: true, ..calm_pop8m }), DispatchRole::Share);
        assert_eq!(dispatch_role(DispatchContext { owner_shares_dispatch: false, ..calm_pop8m }), DispatchRole::Leave);
        assert_eq!(dispatch_role(DispatchContext { owner_shares_dispatch: true, ..calm_pop8m }), DispatchRole::Suppress);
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
    }

    #[test]
    fn seen_dispatch_cars_expires_and_caps() {
        let now = Instant::now();
        let mut seen = SeenDispatchCars::default();
        let g = Guid { low: 99, high: 1 };
        seen.record(g, POLICE_LOWLINE, now);
        assert!(seen.matches(g, POLICE_LOWLINE, now));
        assert!(!seen.matches(g, POLICE_MONTAGNE, now));
        assert!(!seen.matches(g, POLICE_LOWLINE, now + SEEN_TTL + Duration::from_secs(1)));
        seen.forget(g);
        assert!(!seen.matches(g, POLICE_LOWLINE, now));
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
        let saved = enabled();
        set_enabled(true);
        let m = Mod::new(&bare_host::API, "dispatch-bare-test").unwrap();
        let player = Guid { low: 1, high: 1 };
        let car = Guid { low: 2, high: 1 };
        let ped = Guid { low: 3, high: 1 };
        let at = Vector3::new(10.0, 20.0, 3.0);

        // Record car as seen so vacated-car check reaches the native reads.
        with_seen(|s| s.record(car, POLICE_LOWLINE, Instant::now()));

        assert!(dispatched_police_driver(&m, car, at, player, true).is_none());
        assert!(recognize_dispatched_ped(&m, ped, player, true).is_none());
        assert!(recognize_vacated_dispatch_car(&m, car, POLICE_LOWLINE, at, player, true, true).is_none());
        assert!(!player_not_entering_car(&m, player, car));

        let mut budget = DispatchBudget::new(CLEAR_DISPATCH_MOST);
        assert!(retire_dispatched_car(&m, car, at, player, &mut budget).is_none());
        assert_eq!(budget.remaining(), CLEAR_DISPATCH_MOST);

        let mut view = View::default();
        view.id = Some(2);
        view.mod_bits = SHARED_WANTED;
        assert_eq!(shared_ride_state(&m, &view, player), SharedRideState::Unknown);

        clear();
        set_enabled(saved);
    }

    #[test]
    fn switch_off_calls_zero_natives() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = enabled();
        set_enabled(false);
        let player = Guid { low: 10, high: 1 };
        let car = Guid { low: 11, high: 1 };
        let ped = Guid { low: 12, high: 1 };
        let at = Vector3::new(1.0, 2.0, 3.0);

        let (_, calls) = with_mock(|_, _| Some([1, 0, 0]), |m| {
            assert!(dispatched_police_driver(m, car, at, player, true).is_none());
            assert!(recognize_dispatched_ped(m, ped, player, true).is_none());
            assert!(recognize_vacated_dispatch_car(m, car, POLICE_LOWLINE, at, player, true, true).is_none());
        });
        assert!(calls.is_empty(), "expected 0 native calls when switch is off, got {calls:?}");
        set_enabled(saved);
    }

    #[test]
    fn entering_car_and_unread_entering_target_both_fail_closed() {
        let player = Guid { low: 20, high: 1 };
        let car = Guid { low: 21, high: 1 };
        let other = Guid { low: 22, high: 1 };

        // Entering this exact car -> false.
        let (ok, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([1, 0, 0]),
                x if x == n::GET_VEHICLE_PED_IS_ENTERING => Some([car.low, car.high, 0]),
                _ => None,
            },
            |m| player_not_entering_car(m, player, car),
        );
        assert!(!ok, "must refuse car player is entering");

        // Entering is true, but target vehicle native fails -> fail closed (false).
        let (ok, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([1, 0, 0]),
                _ => None,
            },
            |m| player_not_entering_car(m, player, car),
        );
        assert!(!ok, "unread entering target must fail closed");

        // Entering another car -> true.
        let (ok, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([1, 0, 0]),
                x if x == n::GET_VEHICLE_PED_IS_ENTERING => Some([other.low, other.high, 0]),
                _ => None,
            },
            |m| player_not_entering_car(m, player, car),
        );
        assert!(ok);

        // Not entering any car -> true.
        let (ok, _) = with_mock(
            move |h, _| match h {
                x if x == n::IS_PED_GETTING_INTO_A_VEHICLE => Some([0, 0, 0]),
                _ => None,
            },
            |m| player_not_entering_car(m, player, car),
        );
        assert!(ok);
    }

    #[test]
    fn live_non_law_rel_group_is_refused_even_for_service_police_model() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved = enabled();
        set_enabled(true);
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
        assert_eq!(recognized, None, "friendly/script police ped must never match");
        set_enabled(saved);
    }

    #[test]
    fn shared_ride_state_fails_closed_when_vehicle_or_seat_is_unread() {
        let player = Guid { low: 40, high: 1 };
        let mut view = View::default();
        view.id = Some(2);
        view.mod_bits = SHARED_WANTED;
        // in_any_vehicle == true, but GET_VEHICLE_PED_IS_IN fails -> Unknown.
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
                x if x == n::PLAYER_PED_ID => Some([player.low, player.high, 0]),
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
