//! Dispatched police cars and officers (`pop8m`): share from one owner per
//! chase, and clean up duplicate local dispatch on non-owner games while
//! keeping every other mission entity untouched.
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, game};
use larp_net::{PlayerState, View, flags, world::SHARED_WANTED};

use crate::{objects, puppets, world};

/// Population type assigned by the title to script/dispatch entities.
pub(crate) const DISPATCH_POPULATION: i32 = 8;
/// Extra traffic slots above `MAX_TRAFFIC` (still within `MAX_ALL`) so a busy
/// street cannot starve pursuing police cars.
pub(crate) const DISPATCH_TRAFFIC_RESERVE: usize = 8;
/// Max occupants + cars retired per scan on a non-owner game (matches
/// `COP_SWEEP_MOST`).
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

/// Whether dispatched police cars and officers are shared and deduplicated
/// (`policedispatch [off]` in F9). On by default.
static ENABLED: AtomicBool = AtomicBool::new(true);

pub fn set_enabled(on: bool) -> String {
    ENABLED.store(on, Ordering::Relaxed);
    format!("sharing and deduplicating dispatched police cars: {on}")
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Whether either the ped's current or default relationship group is a police
/// dispatch group (`COP`, `LAW`, or `ARMY`). Excludes `SECURITY_GUARD`,
/// `PLAYER`, `CRIMINAL`, `REL_GROUP_FRIEND` and unread (`None`).
pub(crate) fn is_dispatch_rel_group(group: Option<u32>, default_group: Option<u32>) -> bool {
    let matches = |h: u32| matches!(h, REL_GROUP_COP | REL_GROUP_LAW | REL_GROUP_ARMY);
    group.is_some_and(matches) || default_group.is_some_and(matches)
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

/// Inputs for recognizing an occupied, engine-dispatched police car.
/// Every native field is fail-closed: `None` (unread) always returns `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DispatchedCarReads {
    pub free_roam: bool,
    pub car_unclaimed: bool,
    pub car_not_boat: bool,
    pub car_mission: Option<bool>,
    pub car_population: Option<i32>,
    pub driver_unclaimed: bool,
    pub driver_is_player: Option<bool>,
    pub driver_mission: Option<bool>,
    pub driver_population: Option<i32>,
    pub driver_rel_group: Option<u32>,
    pub driver_default_rel_group: Option<u32>,
    pub driver_model: Option<u64>,
}

/// Recognizes a driven engine-dispatched police car narrowly enough that
/// story/mission, player, save-game, server-script, mod-menu and direct-spawn
/// vehicles are never caught.
pub(crate) fn is_dispatched_police_car(r: &DispatchedCarReads) -> bool {
    r.free_roam
        && r.car_unclaimed
        && r.car_not_boat
        && r.car_mission == Some(true)
        && r.car_population == Some(DISPATCH_POPULATION)
        && r.driver_unclaimed
        && r.driver_is_player == Some(false)
        && r.driver_mission.is_some()
        && r.driver_population == Some(DISPATCH_POPULATION)
        && is_dispatch_rel_group(r.driver_rel_group, r.driver_default_rel_group)
        && r.driver_model.is_some_and(|m| !is_excluded_ped_model(m))
}

/// Inputs for recognizing an empty, stationary dispatched police car that was
/// previously observed with a verified law-enforcement driver.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VacatedDispatchCarReads {
    pub free_roam: bool,
    pub car_unclaimed: bool,
    pub car_not_boat: bool,
    pub car_mission: Option<bool>,
    pub car_population: Option<i32>,
    pub seen_as_dispatch: bool,
    pub stationary_and_empty: bool,
}

pub(crate) fn is_vacated_dispatched_police_car(r: &VacatedDispatchCarReads) -> bool {
    r.free_roam
        && r.car_unclaimed
        && r.car_not_boat
        && r.car_mission == Some(true)
        && r.car_population == Some(DISPATCH_POPULATION)
        && r.seen_as_dispatch
        && r.stationary_and_empty
}

/// Inputs for recognizing an on-foot dispatched police officer (e.g., a
/// passenger officer who stepped out of a dispatched police car).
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
        && r.mission == Some(true)
        && r.population == Some(DISPATCH_POPULATION)
        && is_dispatch_rel_group(r.rel_group, r.default_rel_group)
        && r.model.is_some_and(larp_net::world::police_service_model)
}

/// Safety gate before retiring an occupied local dispatched police car on a
/// non-owner game: every seat must be read (`Some`), at least one occupant
/// present, and every occupant confirmed to be an unclaimed non-player law
/// officer (`true`).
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
    pub local_wanted: u8,
    pub passenger_in_shared_vehicle_with_driver: bool,
    pub spot_is_ours: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchRole {
    /// Leave local dispatch untouched (off, alone, story, quiet, or `cops = false`).
    Leave,
    /// This game owns dispatched police here: share them to nearby players.
    Share,
    /// Another game owns dispatch here: clean up our engine's duplicate local dispatch.
    Suppress,
}

/// Ownership decision for a dispatched police car or officer at a spot:
/// - In a shared-vehicle chase (`SHARED_WANTED`), the driver owns dispatch and
///   passengers suppress their own engine's duplicate dispatch.
/// - Otherwise a wanted player owns the dispatch for their own chase.
/// - When nobody here is wanted locally (`local_wanted == 0`), the street
///   population owner shares ambient `pop8m` patrols and followers suppress theirs.
pub(crate) fn dispatch_role(ctx: DispatchContext) -> DispatchRole {
    if !ctx.enabled || !ctx.free_roam || !ctx.together || ctx.quiet || !ctx.cops_enabled {
        return DispatchRole::Leave;
    }
    if ctx.local_wanted > 0 {
        if ctx.passenger_in_shared_vehicle_with_driver {
            return if ctx.clearing_enabled {
                DispatchRole::Suppress
            } else {
                DispatchRole::Leave
            };
        }
        return DispatchRole::Share;
    }
    if ctx.spot_is_ours {
        DispatchRole::Share
    } else if ctx.clearing_enabled {
        DispatchRole::Suppress
    } else {
        DispatchRole::Leave
    }
}

/// Vacated `PARKED_TAG` vehicles cannot carry a dispatch flag on the existing
/// wire format, so the server only admits them from the street population owner.
/// A wanted follower leaves its vacated police car alone instead of sending a
/// share the server would drop as follower overlap.
pub(crate) fn vacated_dispatch_action(role: DispatchRole, spot_is_ours: bool) -> DispatchRole {
    match role {
        DispatchRole::Share if spot_is_ours => DispatchRole::Share,
        DispatchRole::Share => DispatchRole::Leave,
        other => other,
    }
}

/// Remembers `(Guid, model)` of vehicles positively observed with a dispatched
/// law-enforcement driver so they can still be recognized once officers step out.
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

fn car_unclaimed(m: &Mod, car: Guid, player: Guid, car_model: u64) -> bool {
    !puppets::is_puppet(car)
        && !puppets::retired(car)
        && !objects::is_object(car)
        && !crate::is_ours(car)
        && !crate::direct_car::is_ours(car)
        && !crate::parked::protected_car(car)
        && world::vehicle_of(m, player) != Some(car)
        && game::coords(m, car).is_some_and(|at| !puppets::on_its_way(car_model, at))
}

fn ped_unclaimed(ped: Guid, player: Guid) -> bool {
    ped != player
        && !puppets::is_puppet(ped)
        && !puppets::retired(ped)
        && !crate::skin::is_own(ped)
        && !objects::is_object(ped)
        && !crate::is_ours(ped)
        && !crate::resources::is_placed_ped(ped)
}

fn is_retirable_law_occupant(m: &Mod, ped: Guid, player: Guid) -> bool {
    if !ped_unclaimed(ped, player) {
        return false;
    }
    if read_bool(m, n::IS_PED_A_PLAYER, ped) != Some(false) {
        return false;
    }
    let Some(model) = world::model_of(m, ped) else {
        return false;
    };
    if is_excluded_ped_model(model) {
        return false;
    }
    is_dispatch_rel_group(read_rel_group(m, ped), world::rel_group_default(m, ped))
}

/// If `car` is a driven engine-dispatched police car, records `(car, car_model)`
/// and returns `(driver, driver_model, car_model)`.
pub(crate) fn dispatched_police_driver(
    m: &Mod,
    car: Guid,
    player: Guid,
    free_roam: bool,
) -> Option<(Guid, u64, u64)> {
    if !free_roam || !enabled() {
        return None;
    }
    // Cheap early exit: ordinary ambient traffic is non-mission.
    let car_mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, car);
    if car_mission != Some(true) {
        return None;
    }
    let car_population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, car);
    if car_population != Some(DISPATCH_POPULATION) {
        return None;
    }
    let car_model = world::model_of(m, car)?;
    let car_not_boat = !crate::flight::floats(m, car_model);
    if !car_not_boat || !car_unclaimed(m, car, player, car_model) {
        return None;
    }
    let Some(Some(driver)) = world::seat_occupant(m, car, -1) else {
        return None;
    };
    let driver_model = world::model_of(m, driver);
    let reads = DispatchedCarReads {
        free_roam,
        car_unclaimed: true,
        car_not_boat,
        car_mission,
        car_population,
        driver_unclaimed: ped_unclaimed(driver, player),
        driver_is_player: read_bool(m, n::IS_PED_A_PLAYER, driver),
        driver_mission: read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, driver),
        driver_population: read_int(m, n::GET_ENTITY_POPULATION_TYPE, driver),
        driver_rel_group: read_rel_group(m, driver),
        driver_default_rel_group: world::rel_group_default(m, driver),
        driver_model,
    };
    if !is_dispatched_police_car(&reads) {
        return None;
    }
    let driver_model = driver_model?;
    with_seen(|s| s.record(car, car_model, Instant::now()));
    Some((driver, driver_model, car_model))
}

/// Checks whether an on-foot `ped` is an unclaimed engine-dispatched police
/// officer (such as a passenger officer who stepped out of a patrol car).
pub(crate) fn is_dispatched_ped(m: &Mod, ped: Guid, player: Guid, free_roam: bool) -> bool {
    if !free_roam || !enabled() || !ped_unclaimed(ped, player) || super::is_shared(ped) {
        return false;
    }
    let mission = read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, ped);
    if mission != Some(true) {
        return false;
    }
    let population = read_int(m, n::GET_ENTITY_POPULATION_TYPE, ped);
    if population != Some(DISPATCH_POPULATION) {
        return false;
    }
    let reads = DispatchedPedReads {
        free_roam,
        ped_unclaimed: true,
        in_vehicle: game::in_any_vehicle(m, ped),
        is_player: read_bool(m, n::IS_PED_A_PLAYER, ped),
        mission,
        population,
        rel_group: read_rel_group(m, ped),
        default_rel_group: world::rel_group_default(m, ped),
        model: world::model_of(m, ped),
    };
    is_dispatched_police_ped(&reads)
}

/// Checks whether `car` is a vacated, stationary dispatched police car that was
/// previously observed with a verified law driver.
pub(crate) fn is_vacated_dispatch_car(
    m: &Mod,
    car: Guid,
    car_model: u64,
    player: Guid,
    free_roam: bool,
    stationary_and_empty: bool,
) -> bool {
    if !free_roam || !enabled() || !stationary_and_empty {
        return false;
    }
    let seen = is_seen_dispatch_car(car, car_model);
    if !seen {
        return false;
    }
    let reads = VacatedDispatchCarReads {
        free_roam,
        car_unclaimed: car_unclaimed(m, car, player, car_model),
        car_not_boat: !crate::flight::floats(m, car_model),
        car_mission: read_bool(m, n::IS_ENTITY_A_MISSION_ENTITY, car),
        car_population: read_int(m, n::GET_ENTITY_POPULATION_TYPE, car),
        seen_as_dispatch: seen,
        stationary_and_empty,
    };
    is_vacated_dispatched_police_car(&reads)
}

/// Safely retires a non-owner game's locally spawned dispatched police car and
/// its law occupants after confirming every seat is readable and contains only
/// unclaimed non-player law officers. Returns the budget cost (occupants + car).
pub(crate) fn retire_dispatched_car(m: &Mod, car: Guid, player: Guid) -> Option<usize> {
    let car_model = world::model_of(m, car)?;
    let unclaimed = car_unclaimed(m, car, player, car_model);
    let seated = super::seats_of(m, car);
    let law_seats: Option<Vec<Option<bool>>> = seated.as_ref().map(|s| {
        s.iter()
            .map(|o| o.map(|p| is_retirable_law_occupant(m, p, player)))
            .collect()
    });
    if !can_retire_dispatched_car(unclaimed, law_seats.as_deref()) {
        return None;
    }
    let seated = seated?;
    let mut cost = 1usize;
    for p in seated.into_iter().flatten() {
        super::delete_ambient(m, p);
        cost += 1;
    }
    super::delete_car(m, car);
    forget_car(car);
    Some(cost)
}

/// Live check matching [`shared_ride_has_remote_driver`].
pub(crate) fn passenger_with_remote_driver(m: &Mod, view: &View, player: Guid) -> bool {
    let Some(me) = view.id else { return false };
    let shared_wanted = view.mod_bits & SHARED_WANTED != 0
        && crate::combat::police_allowed_for(view, crate::race::current_lock().is_some());
    if !shared_wanted {
        return false;
    }
    let Some(car) = world::vehicle_of(m, player) else {
        return false;
    };
    let Some(object) = objects::object_id_for_vehicle(car) else {
        return false;
    };
    let Some(seat) = world::seat_of(m, player, car) else {
        return false;
    };
    shared_ride_has_remote_driver(
        me,
        object,
        i32::from(seat),
        shared_wanted,
        view.states
            .iter()
            .map(|(&id, (s, at))| (id, *s, at.elapsed())),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const DISPATCH_COP_MODEL: u64 = 0xe0d2_27a4_4387_b3e9; // s_f_x_ab_policedispatch_00
    const SWAT_MODEL: u64 = 0xe309_3586_4a8f_db5a; // s_m_x_aa_armoredswat_00
    const STORY_DEPUTY_MODEL: u64 = 0x3544_d53f_5e91_b166; // cs_deputy_giordano
    const DIRTY_COP_MODEL: u64 = 0x1790_f600_f07b_321b; // s_f_m_dirtycops_00
    const PROTAGONIST_MODEL: u64 = 0x682f_7549_0eda_43fb; // ag_beu_player01_m_00
    const CIVILIAN_MODEL: u64 = 0x32ed_cfd0_1740_03e8;

    fn valid_dispatch_car() -> DispatchedCarReads {
        DispatchedCarReads {
            free_roam: true,
            car_unclaimed: true,
            car_not_boat: true,
            car_mission: Some(true),
            car_population: Some(DISPATCH_POPULATION),
            driver_unclaimed: true,
            driver_is_player: Some(false),
            driver_mission: Some(true),
            driver_population: Some(DISPATCH_POPULATION),
            driver_rel_group: Some(REL_GROUP_COP),
            driver_default_rel_group: Some(REL_GROUP_COP),
            driver_model: Some(DISPATCH_COP_MODEL),
        }
    }

    #[test]
    fn dispatch_rel_groups_match_police_only() {
        assert_eq!(REL_GROUP_COP, 0xA49E_591C);
        assert!(is_dispatch_rel_group(Some(REL_GROUP_COP), None));
        assert!(is_dispatch_rel_group(None, Some(REL_GROUP_LAW)));
        assert!(is_dispatch_rel_group(Some(REL_GROUP_ARMY), None));
        assert!(!is_dispatch_rel_group(Some(joaat("SECURITY_GUARD")), None));
        assert!(!is_dispatch_rel_group(Some(world::REL_GROUP_PLAYER), None));
        assert!(!is_dispatch_rel_group(Some(world::REL_GROUP_FRIEND), None));
        assert!(!is_dispatch_rel_group(Some(0), Some(0)));
        assert!(!is_dispatch_rel_group(None, None));
    }

    #[test]
    fn dispatched_police_car_recognition_table() {
        let base = valid_dispatch_car();
        let cases: &[(&str, DispatchedCarReads, bool)] = &[
            ("standard pop8m dispatch police car", base, true),
            (
                "SWAT / ARMY group dispatch car",
                DispatchedCarReads {
                    driver_rel_group: Some(REL_GROUP_ARMY),
                    driver_default_rel_group: None,
                    driver_model: Some(SWAT_MODEL),
                    ..base
                },
                true,
            ),
            (
                "default rel group is LAW when live group unread",
                DispatchedCarReads {
                    driver_rel_group: None,
                    driver_default_rel_group: Some(REL_GROUP_LAW),
                    ..base
                },
                true,
            ),
            (
                "pop8m car with pop8 non-mission law driver still qualifies",
                DispatchedCarReads {
                    driver_mission: Some(false),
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
                "claimed car (puppet, object, direct_car, player, console) excluded",
                DispatchedCarReads { car_unclaimed: false, ..base },
                false,
            ),
            (
                "boat excluded",
                DispatchedCarReads { car_not_boat: false, ..base },
                false,
            ),
            (
                "ambient non-mission traffic car excluded (handled by traffic_driver)",
                DispatchedCarReads {
                    car_mission: Some(false),
                    car_population: Some(4),
                    ..base
                },
                false,
            ),
            (
                "unread car mission flag fails closed",
                DispatchedCarReads { car_mission: None, ..base },
                false,
            ),
            (
                "non-pop8 mission car (pop 6) excluded",
                DispatchedCarReads { car_population: Some(6), ..base },
                false,
            ),
            (
                "unread car population fails closed",
                DispatchedCarReads { car_population: None, ..base },
                false,
            ),
            (
                "claimed driver excluded",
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
                "unread driver mission flag fails closed",
                DispatchedCarReads { driver_mission: None, ..base },
                false,
            ),
            (
                "non-pop8 driver excluded",
                DispatchedCarReads { driver_population: Some(4), ..base },
                false,
            ),
            (
                "civilian/mission script driver (non-law group) excluded",
                DispatchedCarReads {
                    driver_rel_group: Some(world::REL_GROUP_FRIEND),
                    driver_default_rel_group: Some(0x7669_4550),
                    driver_model: Some(CIVILIAN_MODEL),
                    ..base
                },
                false,
            ),
            (
                "security guard group excluded",
                DispatchedCarReads {
                    driver_rel_group: Some(joaat("SECURITY_GUARD")),
                    driver_default_rel_group: Some(joaat("SECURITY_GUARD")),
                    ..base
                },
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
                "unread or zero driver model excluded",
                DispatchedCarReads { driver_model: None, ..base },
                false,
            ),
        ];
        for (label, reads, want) in cases {
            assert_eq!(is_dispatched_police_car(reads), *want, "{label}");
        }
    }

    #[test]
    fn vacated_dispatched_car_requires_prior_observation_and_empty_pop8m() {
        let base = VacatedDispatchCarReads {
            free_roam: true,
            car_unclaimed: true,
            car_not_boat: true,
            car_mission: Some(true),
            car_population: Some(DISPATCH_POPULATION),
            seen_as_dispatch: true,
            stationary_and_empty: true,
        };
        assert!(is_vacated_dispatched_police_car(&base));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { seen_as_dispatch: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { stationary_and_empty: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_unclaimed: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: Some(false), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_mission: None, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_population: Some(6), ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { car_not_boat: false, ..base }));
        assert!(!is_vacated_dispatched_police_car(&VacatedDispatchCarReads { free_roam: false, ..base }));
    }

    #[test]
    fn on_foot_dispatched_ped_requires_service_police_model_and_pop8m() {
        let base = DispatchedPedReads {
            free_roam: true,
            ped_unclaimed: true,
            in_vehicle: Some(false),
            is_player: Some(false),
            mission: Some(true),
            population: Some(DISPATCH_POPULATION),
            rel_group: Some(REL_GROUP_COP),
            default_rel_group: Some(REL_GROUP_COP),
            model: Some(DISPATCH_COP_MODEL),
        };
        assert!(is_dispatched_police_ped(&base));
        assert!(is_dispatched_police_ped(&DispatchedPedReads { model: Some(SWAT_MODEL), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { model: Some(CIVILIAN_MODEL), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { model: Some(STORY_DEPUTY_MODEL), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { in_vehicle: Some(true), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { in_vehicle: None, ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { mission: Some(false), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { population: Some(4), ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { ped_unclaimed: false, ..base }));
        assert!(!is_dispatched_police_ped(&DispatchedPedReads { is_player: Some(true), ..base }));
    }

    #[test]
    fn ownership_decision_table_gives_one_owner_per_chase() {
        let base = DispatchContext {
            enabled: true,
            free_roam: true,
            together: true,
            quiet: false,
            cops_enabled: true,
            clearing_enabled: true,
            local_wanted: 0,
            passenger_in_shared_vehicle_with_driver: false,
            spot_is_ours: true,
        };
        let cases: &[(&str, DispatchContext, DispatchRole)] = &[
            // Gates off -> Leave
            ("disabled via switch", DispatchContext { enabled: false, ..base }, DispatchRole::Leave),
            ("story mode", DispatchContext { free_roam: false, ..base }, DispatchRole::Leave),
            ("alone (no nearby peers)", DispatchContext { together: false, ..base }, DispatchRole::Leave),
            ("quiet / race without traffic", DispatchContext { quiet: true, ..base }, DispatchRole::Leave),
            ("cops = false (sweep_cops owns removal)", DispatchContext { cops_enabled: false, ..base }, DispatchRole::Leave),
            // Wanted owner cases
            (
                "wanted street source shares dispatch",
                DispatchContext { local_wanted: 3, spot_is_ours: true, ..base },
                DispatchRole::Share,
            ),
            (
                "wanted non-passenger follower owns its own chase",
                DispatchContext { local_wanted: 3, spot_is_ours: false, ..base },
                DispatchRole::Share,
            ),
            (
                "wanted passenger in shared car suppresses local dispatch (driver owns chase)",
                DispatchContext {
                    local_wanted: 3,
                    passenger_in_shared_vehicle_with_driver: true,
                    spot_is_ours: false,
                    ..base
                },
                DispatchRole::Suppress,
            ),
            (
                "wanted passenger with clearing off leaves local dispatch alone",
                DispatchContext {
                    local_wanted: 3,
                    passenger_in_shared_vehicle_with_driver: true,
                    clearing_enabled: false,
                    ..base
                },
                DispatchRole::Leave,
            ),
            // Unwanted cases (PR #711 follower vs street source)
            (
                "unwanted street source shares ambient pop8m patrols",
                DispatchContext { local_wanted: 0, spot_is_ours: true, ..base },
                DispatchRole::Share,
            ),
            (
                "unwanted follower suppresses duplicate local pop8m patrols",
                DispatchContext { local_wanted: 0, spot_is_ours: false, ..base },
                DispatchRole::Suppress,
            ),
            (
                "unwanted follower with clearing off leaves local patrols alone",
                DispatchContext { local_wanted: 0, spot_is_ours: false, clearing_enabled: false, ..base },
                DispatchRole::Leave,
            ),
        ];
        for (label, ctx, want) in cases {
            assert_eq!(dispatch_role(*ctx), *want, "{label}");
        }
        // Vacated PARKED_TAG vehicles can only be shared by the street owner on the current wire format.
        assert_eq!(vacated_dispatch_action(DispatchRole::Share, true), DispatchRole::Share);
        assert_eq!(vacated_dispatch_action(DispatchRole::Share, false), DispatchRole::Leave);
        assert_eq!(vacated_dispatch_action(DispatchRole::Suppress, false), DispatchRole::Suppress);
        assert_eq!(vacated_dispatch_action(DispatchRole::Leave, true), DispatchRole::Leave);
    }

    #[test]
    fn retire_gate_requires_all_seats_read_and_law_only() {
        assert!(can_retire_dispatched_car(true, Some(&[Some(true), Some(true), None, None])));
        assert!(can_retire_dispatched_car(true, Some(&[Some(true)])));
        assert!(!can_retire_dispatched_car(false, Some(&[Some(true)])), "claimed car");
        assert!(!can_retire_dispatched_car(true, None), "unread seats");
        assert!(!can_retire_dispatched_car(true, Some(&[None, None])), "no occupant");
        assert!(!can_retire_dispatched_car(true, Some(&[Some(true), Some(false)])), "non-law passenger");
    }

    #[test]
    fn shared_ride_detects_live_remote_driver_only_for_passengers() {
        let driver = PlayerState {
            vehicle: 0xbf0a_70c5_2349_c98f,
            seat_parent: 42,
            seat: -1,
            health: 100,
            flags: flags::IN_VEHICLE | flags::DRIVER,
            ..Default::default()
        };
        let fresh = Duration::from_millis(100);
        // Passenger in car 42 with live driver #2: true.
        assert!(shared_ride_has_remote_driver(1, 42, 0, true, [(2, driver, fresh)]));
        // Driver themselves (-1): false.
        assert!(!shared_ride_has_remote_driver(1, 42, -1, true, [(2, driver, fresh)]));
        // Same player ID: false.
        assert!(!shared_ride_has_remote_driver(2, 42, 0, true, [(2, driver, fresh)]));
        // SHARED_WANTED off: false.
        assert!(!shared_ride_has_remote_driver(1, 42, 0, false, [(2, driver, fresh)]));
        // Different car: false.
        assert!(!shared_ride_has_remote_driver(1, 99, 0, true, [(2, driver, fresh)]));
        // Stale driver: false.
        assert!(!shared_ride_has_remote_driver(1, 42, 0, true, [(2, driver, Duration::from_secs(2))]));
        // Dead driver: false.
        let mut dead = driver;
        dead.flags |= flags::DEAD;
        assert!(!shared_ride_has_remote_driver(1, 42, 0, true, [(2, dead, fresh)]));
        // Remote occupant is another passenger, not driver: false.
        let mut other_pass = driver;
        other_pass.seat = 1;
        other_pass.flags = flags::IN_VEHICLE;
        assert!(!shared_ride_has_remote_driver(1, 42, 0, true, [(2, other_pass, fresh)]));
    }

    #[test]
    fn reboarded_by_npc_distinguishes_npc_from_players() {
        assert!(reboarded_by_npc(false, Some(false), false));
        assert!(!reboarded_by_npc(true, Some(false), false));
        assert!(!reboarded_by_npc(false, Some(true), false));
        assert!(!reboarded_by_npc(false, None, false));
        assert!(!reboarded_by_npc(false, Some(false), true));
    }

    #[test]
    fn seen_dispatch_cars_enforces_model_match_ttl_and_bound() {
        let now = Instant::now();
        let mut seen = SeenDispatchCars::default();
        let car = Guid { low: 7, high: 1 };
        seen.record(car, 0x1234, now);
        assert!(seen.matches(car, 0x1234, now));
        assert!(!seen.matches(car, 0x5678, now), "reused guid with different model");
        assert!(!seen.matches(car, 0, now));
        assert!(!seen.matches(car, 0x1234, now + SEEN_TTL + Duration::from_secs(1)));
        seen.forget(car);
        assert!(!seen.matches(car, 0x1234, now));
        for i in 0..=(SEEN_MAX as u64 + 5) {
            seen.record(
                Guid { low: i + 100, high: 1 },
                0x1234,
                now + Duration::from_millis(i),
            );
        }
        assert!(seen.by_guid.len() <= SEEN_MAX);
    }
}
