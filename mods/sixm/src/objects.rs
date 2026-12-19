//! Phase 3: shared objects (cars players spawn), on the game's side.
//!
//! The server keeps the list and who owns each ([`larp_net::NetObject`]).
//! Every game has a vehicle for each. The owner's game leaves its vehicle to
//! the game's physics (and whoever drives it) and sends its state 20 times
//! a second; every other game pushes its copy along those states the way a
//! puppet's car is pushed. Sitting in a copy's driver's seat asks the server
//! for it; the server also hands an object on when its owner leaves or goes
//! far from it. A new owner's game already has the vehicle, so nothing is
//! made again: it just starts sending.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, Vector3, game};
use larp_net::{Client, EntityRef, Impact, ImpactKind, PlayerState, View};

use crate::puppets::{self, Slot};
use crate::world;

mod spawn_place;

const SEND_EVERY: Duration = Duration::from_millis(50);

/// When a car's state sent at `now` counts as sent, for the next to be due
/// [`SEND_EVERY`] later: on time, `every` after the one before, so twenty a
/// second stay twenty whatever the frames. Counted from `now`, the next was
/// due a frame late each time: a game at 60 frames sent every fourth frame,
/// fifteen a second, of which the server passes on half or a third to
/// those farther off (as players' own states are sent, `takeoff`'s
/// `SenderThrottle`). From `now` after a gap of two turns or more.
fn sent_at(last: Option<Instant>, now: Instant, every: Duration) -> Instant {
    match last {
        Some(last) if now.saturating_duration_since(last) < every * 2 => last + every,
        _ => now,
    }
}
const TAKE_EVERY: Duration = Duration::from_secs(1);
const SPAWN_NOTICE: Duration = Duration::from_secs(8);
const PARKED_INNER: f32 = 160.0;
const PARKED_OUTER_SLOTS: usize = 8;
/// Receiver-side cap on remote driverless traffic vehicle copies (total and beyond `PARKED_INNER`).
const TRAFFIC_COPIES_MAX: usize = 32;
const TRAFFIC_OUTER_SLOTS: usize = 8;
/// A waiting traffic car must be at least this much nearer (m) than the farthest
/// active traffic copy before the farthest copy gives way.
const TRAFFIC_EVICT_MARGIN: f32 = 40.0;
/// Never evict a traffic copy within this distance (m) of the local player
/// (covers standing on or walking up to it).
const TRAFFIC_EVICT_PROTECT_NEAR: f32 = 20.0;
/// Send intervals for owned driverless traffic cars: 10 Hz watched, 5 Hz unwatched.
const SEND_TRAFFIC_WATCHED: Duration = Duration::from_millis(100);
const SEND_TRAFFIC_UNWATCHED: Duration = Duration::from_millis(200);

/// Whether a slot currently holds or is actively creating/verifying a vehicle
/// (excludes `None`, `Failed`, `NotQueued`, and `HeldVehicle` so non-existent
/// slots cannot consume phantom receiver budget).
fn slot_uses_traffic_budget(slot: Slot) -> bool {
    matches!(slot, Slot::Have { .. } | Slot::Asked { .. } | Slot::VerifyVehicle { .. })
}

/// Whether a new traffic copy must wait: it holds no budget slot yet and the
/// 32 total (or 8 beyond [`PARKED_INNER`]) are taken.
fn traffic_budget_full(slot: Slot, outer: bool, total_traffic: usize, outer_traffic: usize) -> bool {
    !slot_uses_traffic_budget(slot)
        && (total_traffic >= TRAFFIC_COPIES_MAX || (outer && outer_traffic >= TRAFFIC_OUTER_SLOTS))
}

/// What a copy adds to the receiver's (total, outer) traffic counts, the same
/// rule `run` counts with, so a copy `make_room` takes away is subtracted once.
fn counted_traffic(qk: QueueKind, remote: bool, slot: Slot) -> (usize, usize) {
    if qk.traffic && remote && slot_uses_traffic_budget(slot) {
        (1, usize::from(qk.outer_traffic))
    } else {
        (0, 0)
    }
}

/// Network distance from `here` to `net` (using its latest relayed state if any).
/// Used consistently for both outer-ring classification and eviction ranking.
fn network_distance(view: &View, id: u32, net: &larp_net::NetObject, here: Option<Vector3>) -> Option<f32> {
    let pos = view.object_states.get(&id).map_or(net.pos, |(s, _)| s.pos);
    let d = here?.distance(Vector3::new(pos[0], pos[1], pos[2]));
    d.is_finite().then_some(d)
}

/// Whether any remote player's state within [`puppets::PLAYER_STALE_RETIRE`]
/// places them in `id` in any seat. Keeps a copy protected for as long as a
/// seated remote player's puppet may still be alive on screen, not just 2 s.
fn remote_occupant_alive(view: &View, id: u32) -> bool {
    view.states.values().any(|(s, seen)| remote_occupant_in(s, seen.elapsed(), id))
}

fn remote_occupant_in(s: &PlayerState, age: Duration, id: u32) -> bool {
    age <= puppets::PLAYER_STALE_RETIRE
        && s.seat_parent == id
        && (s.flags & (larp_net::flags::IN_VEHICLE | larp_net::flags::DRIVER) != 0 || s.seat != larp_net::NO_SEAT)
}

/// How long a far, parked, non-police, unoccupied copy must read as
/// continuously unreadable (with no successful/occupied/attached read and no
/// observation gap larger than [`UNREADABLE_MAX_GAP`]) before eviction may
/// treat it as clear.
const UNREADABLE_EVICT_AFTER: Duration = Duration::from_secs(30);
/// Maximum allowed gap between consecutive unreadable scans (3 x `ROOM_EVERY`).
/// Any longer pause restarts the streak so a stale timestamp cannot evict on
/// one fresh unreadable read.
const UNREADABLE_MAX_GAP: Duration = Duration::from_secs(3);

/// Tracks a continuous unreadable-read streak (start and most recent observation).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnreadableStreak {
    since: Instant,
    last: Instant,
}

/// Result of checking a copy's eviction safety guards.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EvictCheck {
    Clear,
    /// Allowed only because an eligible far parked copy stayed continuously
    /// unreadable for at least [`UNREADABLE_EVICT_AFTER`] with no definite
    /// occupied or attached read.
    ClearUnreadable {
        seats_unreadable: bool,
        attach_unreadable: bool,
        unreadable_for: Duration,
    },
    RefusedLocal,
    RefusedSeatsOccupied,
    RefusedSeatsUnreadable,
    RefusedAttached,
    RefusedAttachUnreadable,
}

/// Pure eviction safety decision:
/// - Definite local occupant, occupied seat, attached entity, or towed trailer
///   ALWAYS blocks eviction and clears `unreadable_streak`.
/// - Clean empty + unattached allows eviction and clears `unreadable_streak`.
/// - Truly unreadable reads (`None`) block unless `unreadable_fallback_ok()` is
///   true (evaluated lazily; parked copy, not traffic, not
///   player's/manual/street/owned, not in `POLICE_BASES`, siren confirmed off,
///   no owner driver, no remote occupant / protection window, not being entered,
///   farther than [`background_room::CORE`]) AND `unreadable_streak` has stayed
///   continuously observed (gaps `<= UNREADABLE_MAX_GAP`) for at least
///   [`UNREADABLE_EVICT_AFTER`].
fn eviction_guard_decision(
    local_clear: bool,
    seats_empty: Option<bool>,
    attached: Option<bool>,
    has_trailer: Option<bool>,
    unreadable_fallback_ok: impl FnOnce() -> bool,
    unreadable_streak: &mut Option<UnreadableStreak>,
    now: Instant,
) -> EvictCheck {
    if !local_clear {
        *unreadable_streak = None;
        return EvictCheck::RefusedLocal;
    }
    if seats_empty == Some(false) {
        *unreadable_streak = None;
        return EvictCheck::RefusedSeatsOccupied;
    }
    if attached == Some(true) || has_trailer == Some(true) {
        *unreadable_streak = None;
        return EvictCheck::RefusedAttached;
    }
    if seats_empty == Some(true) && attached == Some(false) {
        *unreadable_streak = None;
        return EvictCheck::Clear;
    }
    let seats_unreadable = seats_empty.is_none();
    let attach_unreadable = attached.is_none();
    if unreadable_fallback_ok() {
        let streak = match *unreadable_streak {
            Some(st) if now.saturating_duration_since(st.last) <= UNREADABLE_MAX_GAP => {
                UnreadableStreak { since: st.since, last: now }
            }
            _ => UnreadableStreak { since: now, last: now },
        };
        *unreadable_streak = Some(streak);
        let unreadable_for = now.saturating_duration_since(streak.since);
        if unreadable_for >= UNREADABLE_EVICT_AFTER {
            return EvictCheck::ClearUnreadable {
                seats_unreadable,
                attach_unreadable,
                unreadable_for,
            };
        }
    } else {
        *unreadable_streak = None;
    }
    if seats_unreadable {
        EvictCheck::RefusedSeatsUnreadable
    } else {
        EvictCheck::RefusedAttachUnreadable
    }
}

/// Fail-closed eviction safety check: local player not inside, every seat
/// confirmed empty, confirmed unattached, and not confirmed towing a trailer.
/// (`GET_VEHICLE_TRAILER_VEHICLE` is not yet verified in-game, so an unread
/// trailer answer `None` does not deadlock eviction.)
#[cfg(test)]
fn eviction_guard_allows(
    local_clear: bool,
    seats_empty: Option<bool>,
    attached: Option<bool>,
    has_trailer: Option<bool>,
) -> bool {
    let mut streak = None;
    matches!(
        eviction_guard_decision(local_clear, seats_empty, attached, has_trailer, || false, &mut streak, Instant::now()),
        EvictCheck::Clear
    )
}

fn note_evict_refusal(check: EvictCheck) {
    use crate::background_room::{Refusal, note_refusal};
    match check {
        EvictCheck::Clear | EvictCheck::ClearUnreadable { .. } | EvictCheck::RefusedLocal => {}
        EvictCheck::RefusedSeatsOccupied => note_refusal(Refusal::SeatsOcc),
        EvictCheck::RefusedSeatsUnreadable => note_refusal(Refusal::SeatsUnread),
        EvictCheck::RefusedAttached => note_refusal(Refusal::Attach),
        EvictCheck::RefusedAttachUnreadable => note_refusal(Refusal::AttachUnread),
    }
}

fn car_clear_for_eviction(
    m: &Mod,
    g: Guid,
    unreadable_fallback_ok: impl FnOnce() -> bool,
    unreadable_streak: &mut Option<UnreadableStreak>,
    now: Instant,
) -> EvictCheck {
    if !puppets::car_is_clear(m, g) {
        *unreadable_streak = None;
        return EvictCheck::RefusedLocal;
    }
    let seats_empty = world::all_seats_empty(m, g);
    if seats_empty == Some(false) {
        *unreadable_streak = None;
        return EvictCheck::RefusedSeatsOccupied;
    }
    // Always read attachment even when seats are unreadable so a definite
    // attached answer blocks eviction instead of entering the fallback clock.
    let attached = crate::traffic_vehicles::is_attached(m, g);
    if attached == Some(true) {
        *unreadable_streak = None;
        return EvictCheck::RefusedAttached;
    }
    let has_trailer = crate::traffic_vehicles::has_trailer(m, g);
    eviction_guard_decision(
        true,
        seats_empty,
        attached,
        has_trailer,
        unreadable_fallback_ok,
        unreadable_streak,
        now,
    )
}

/// Whether a copy may enter the timed unreadable-read eviction fallback:
/// parked ambient copy only (never traffic, never in `POLICE_BASES`, siren
/// confirmed off — `None` fails closed — never driven by owner, never
/// remote-occupied/protected, never being entered), and both local and network
/// distances strictly beyond [`background_room::CORE`] (100 m).
#[allow(clippy::too_many_arguments)]
fn unreadable_fallback_eligible(
    is_parked: bool,
    is_police: bool,
    siren_on: Option<bool>,
    owner_driving: bool,
    remote_occupied: bool,
    entering_this: bool,
    local_d: Option<f32>,
    net_d: Option<f32>,
) -> bool {
    is_parked
        && !is_police
        && siren_on == Some(false)
        && !owner_driving
        && !remote_occupied
        && !entering_this
        && local_d.is_some_and(|d| d.is_finite() && d > crate::background_room::CORE)
        && net_d.is_some_and(|d| d.is_finite() && d > crate::background_room::CORE)
}

/// Returns `Some(true)` if the siren is on, `Some(false)` if confirmed off, and
/// `None` if the native is missing or the call failed (fail closed for fallback).
fn is_siren_on(m: &Mod, g: Guid) -> Option<bool> {
    if !m.native_exists(larp_mod_api::natives::IS_VEHICLE_SIREN_ON) {
        return None;
    }
    m.call(larp_mod_api::natives::IS_VEHICLE_SIREN_ON, &larp_mod_api::Args::new().guid(g))
        .map(|r| r.bool())
}

/// Whether the 30 s `room_until` hold still blocks recreating a copy.
/// Only applies to unboarded background copies; once a player boards, drives,
/// or claims it (`!hold_applies`), recreation proceeds immediately.
fn room_hold_active(slot: Slot, room_until: Option<Instant>, now: Instant, hold_applies: bool) -> bool {
    hold_applies && matches!(slot, Slot::None) && room_until.is_some_and(|until| now < until)
}

/// Pure eligibility filter for evicting an active remote traffic copy:
/// excludes cars with an owner driver, any remote occupant, local occupant or
/// unreadable/occupied seat/attachment, local player entering, unreadable
/// position, or within [`TRAFFIC_EVICT_PROTECT_NEAR`].
/// Returns the nearer of local and network distance when evictable.
fn evictable_traffic_copy(
    owner_driving: bool,
    remote_occupied: bool,
    car_clear: bool,
    entering_this: bool,
    local_dist: Option<f32>,
    net_dist: Option<f32>,
) -> Option<f32> {
    if owner_driving || remote_occupied || !car_clear || entering_this {
        return None;
    }
    let local_d = local_dist.filter(|d| d.is_finite())?;
    let net_d = net_dist.filter(|d| d.is_finite())?;
    if local_d < TRAFFIC_EVICT_PROTECT_NEAR || net_d < TRAFFIC_EVICT_PROTECT_NEAR {
        return None;
    }
    Some(local_d.min(net_d))
}

fn parked_spawn_near(distance: Option<f32>) -> bool {
    distance.is_some_and(|d| (0.0..=larp_net::server::RELEVANT).contains(&d))
}

/// Queue classification for a shared vehicle:
/// - `priority`: `0 = manual`, `1 = player/driven/street`, `2 = ambient (parked or traffic)`
/// - `ambient`: subject to relevance/boat/train guards
/// - `traffic`: ambient moving traffic (`TRAFFIC_TAG`), subject to receiver traffic caps
/// - `outer_parked`: remote parked vehicle beyond [`PARKED_INNER`] (160 m)
/// - `outer_traffic`: remote traffic vehicle beyond [`PARKED_INNER`] (160 m)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueueKind {
    priority: u8,
    ambient: bool,
    traffic: bool,
    outer_parked: bool,
    outer_traffic: bool,
}

fn queue_kind(net: &larp_net::NetObject, owner_driving: bool, remote: bool, distance: Option<f32>) -> QueueKind {
    if manual(net) {
        return QueueKind { priority: 0, ambient: false, traffic: false, outer_parked: false, outer_traffic: false };
    }
    let ambient = net.is_ambient_vehicle() && net.street.is_none() && !owner_driving;
    if !ambient {
        return QueueKind { priority: 1, ambient: false, traffic: false, outer_parked: false, outer_traffic: false };
    }
    let far = remote && distance.is_some_and(|d| d > PARKED_INNER);
    if net.is_traffic_vehicle() {
        return QueueKind { priority: 2, ambient: true, traffic: true, outer_parked: false, outer_traffic: far };
    }
    QueueKind { priority: 2, ambient: true, traffic: false, outer_parked: far, outer_traffic: false }
}

/// Owner state send interval for a shared vehicle:
/// - Locally driven cars always send at 20 Hz ([`SEND_EVERY`]).
/// - Stopped ambient cars send at 1 Hz.
/// - Moving traffic cars send at 10 Hz when watched (<= 100 m), 5 Hz beyond 100 m.
fn send_interval(parked: bool, traffic: bool, driving_here: bool, watched: bool, speed: f32) -> Duration {
    if driving_here {
        SEND_EVERY
    } else if parked && speed < 0.3 {
        Duration::from_secs(1)
    } else if traffic {
        if watched { SEND_TRAFFIC_WATCHED } else { SEND_TRAFFIC_UNWATCHED }
    } else {
        SEND_EVERY
    }
}

#[test]
fn new_parked_replicas_require_a_known_near_position() {
    assert!(parked_spawn_near(Some(160.0)));
    assert!(parked_spawn_near(Some(400.0)));
    assert!(!parked_spawn_near(Some(400.1)));
    assert!(!parked_spawn_near(Some(f32::NAN)));
    assert!(!parked_spawn_near(None));
}

// Slow polling is only for an actually settled copy, not a stopped owner
// whose replica still needs to catch up. Failed reads keep normal playback.
fn parked_copy_settled(speed: f32, local_gap: Option<f32>, local_speed: Option<f32>) -> bool {
    (0.0..0.3).contains(&speed)
        && local_gap.is_some_and(|d| (0.0..=0.35).contains(&d))
        && local_speed.is_some_and(|v| (0.0..0.3).contains(&v))
}

#[test]
fn parked_copy_only_slows_when_both_ends_are_stopped_at_the_same_place() {
    assert!(parked_copy_settled(0.0, Some(0.15), Some(0.1)));
    assert!(!parked_copy_settled(0.0, Some(160.0), Some(0.1)));
    assert!(!parked_copy_settled(0.0, Some(0.15), Some(3.0)));
    assert!(!parked_copy_settled(5.0, Some(0.15), Some(0.1)));
    assert!(!parked_copy_settled(0.0, None, Some(0.1)));
    assert!(!parked_copy_settled(0.0, Some(0.15), None));
}

// A tight center test avoids blocking normal adjacent parking spaces.
fn spawn_overlap(a: Vector3, b: Vector3) -> bool {
    (a.x - b.x).hypot(a.y - b.y) <= 1.8 && (a.z - b.z).abs() <= 1.5
}

fn manual(n: &larp_net::NetObject) -> bool {
    n.kind == larp_net::ObjectKind::Vehicle && n.tag == 0
}

fn tick_vehicles(objects: &larp_net::sharded::ShardedMap<larp_net::NetObject>, only: Option<u32>)
    -> impl Iterator<Item = (&u32, &larp_net::NetObject)>
{
    // While travelling only one key is eligible. Keep both passes for normal ticks.
    let one = only.and_then(|id| objects.get_key_value(&id))
        .filter(|(_, obj)| obj.kind == larp_net::ObjectKind::Vehicle);
    one.into_iter().chain(only.is_none().then(|| ordered_vehicles(objects)).into_iter().flatten())
}

fn ordered_vehicles(objects: &larp_net::sharded::ShardedMap<larp_net::NetObject>) -> impl Iterator<Item = (&u32, &larp_net::NetObject)> {
    // Parked cars and owner-driven replicas can share the same native
    // creation throttle. Give explicit spawn requests first use of it.
    objects.iter().filter(|(_, n)| manual(n)).chain(objects.iter().filter(|(_, n)| {
        n.kind == larp_net::ObjectKind::Vehicle && !manual(n)
    }))
}

// The current grant may be inherited. It is not the player's /car record.
fn queue_notice(id: u32, slot: Slot, mine: bool, warned: &mut bool) -> Option<String> {
    if !mine || *warned || !matches!(slot, Slot::NotQueued { .. }) { return None; }
    *warned = true;
    Some(format!("FasterMP: the game did not queue car #{id} for local creation."))
}

/// Whether our car's arrival is said: only after a notice that it was held
/// up. A car that simply appears is its own answer, and a script that brings
/// one has its own words for it. The log has every arrival (`spawn_event`).
fn says_ready(mine: bool, held_up: bool) -> bool {
    mine && held_up
}

#[test]
fn a_car_is_called_ready_only_after_it_was_held_up() {
    assert!(!says_ready(true, false), "it just appeared");
    assert!(says_ready(true, true), "the wait is over");
    assert!(!says_ready(false, true), "another player's");
}

#[test]
fn local_queue_warnings_follow_the_grant_not_the_command() {
    let since = Instant::now();
    let refused = Slot::NotQueued { since };
    let (mut a, mut b) = (false, false);
    assert!(queue_notice(7, Slot::Failed { since }, true, &mut a).is_none());
    assert!(queue_notice(7, Slot::None, true, &mut a).is_none());
    assert!(queue_notice(7, refused, true, &mut a).unwrap().contains("#7 "));
    // Grant for the second car changes during the cooldown.
    assert!(queue_notice(8, refused, false, &mut b).is_none());
    assert_eq!(queue_notice(8, refused, true, &mut b).as_deref(),
        Some("FasterMP: the game did not queue car #8 for local creation."));
    assert!(queue_notice(8, refused, false, &mut b).is_none());
    assert!(queue_notice(8, refused, true, &mut b).is_none());
    assert!(queue_notice(7, refused, true, &mut a).is_none());
}

fn slot_name(slot: puppets::Slot) -> &'static str {
    match slot {
        puppets::Slot::None => "none",
        puppets::Slot::Failed { .. } => "failed",
        puppets::Slot::NotQueued { .. } => "not_queued",
        puppets::Slot::HeldVehicle { .. } => "held",
        _ => "asked",
    }
}

fn spawn_event(m: &Mod, id: u32, mine: bool, phase: u8, model: u64) {
    let event = match phase { 0 => "received", 1 => "ready", 2 => "waiting", 4 => "blocked", _ => "unconfirmed" };
    let data = format!("ev=carspawn_{event} id={id} own={} model={model:016x}", u8::from(mine));
    m.log(&data);
    crate::stats::event(data);
}

const SETTLE_LIMIT: Duration = Duration::from_secs(3);
const SETTLE_STEP: Duration = Duration::from_millis(150);

struct Settle {
    car: Guid,
    start: Instant,
    next: Instant,
    initial: Vector3,
    waking: bool,
}

#[derive(Debug, PartialEq)]
enum Placement { Stop, Wait, Try, Wake }

fn placement(age: Duration, safe: bool, due: bool, height: Option<f32>) -> Placement {
    if !safe { return Placement::Stop; }
    // Never snap on timeout or from a deliberately elevated spawn.
    if age >= SETTLE_LIMIT { return Placement::Wake; }
    if !due { return Placement::Wait; }
    match height {
        Some(h) if h.is_finite() && h > 3.0 => Placement::Wake,
        Some(h) if h.is_finite() && h >= 0.0 => Placement::Try,
        _ => Placement::Wait,
    }
}

#[test]
fn boarding_only_wakes_the_original_car() {
    use Placement::*;
    for due in [false, true] {
        assert_eq!(handoff(false, true, true, Duration::ZERO, due, Some(1.)), Stop);
        assert_eq!(handoff(true, true, false, Duration::ZERO, due, Some(1.)), Wake);
        assert_eq!(handoff(true, false, true, Duration::ZERO, due, Some(1.)), Stop);
        assert_eq!(handoff(true, false, false, Duration::ZERO, due, Some(1.)), Wake);
    }
    assert_eq!(handoff(true, true, true, Duration::ZERO, true, Some(1.)), Try);
}

#[test]
fn placement_never_owns_a_freeze() {
    assert!(!can_wake(Some(true)));
    assert!(!can_wake(None));
    assert!(can_wake(Some(false)));
}

// This placement job never froze the car. A readback alone cannot
// authorise releasing a freeze held by another system.
fn can_wake(frozen: Option<bool>) -> bool { frozen == Some(false) }

#[test]
fn an_empty_car_waits_out_a_temporary_freeze_without_losing_placement() {
    use Placement::*;
    for frozen in [Some(true), None] {
        assert_eq!(handoff(true, true, true, Duration::ZERO, true, can_wake(frozen).then_some(1.)), Wait);
        assert_eq!(handoff(true, true, true, SETTLE_STEP, true, can_wake(Some(false)).then_some(1.)), Try);
        assert_eq!(handoff(true, true, true, SETTLE_LIMIT, true, None), Wake);
        assert_eq!(handoff(true, true, false, SETTLE_STEP, true, None), Wake);
    }
}

fn handoff(same: bool, still: bool, empty: bool, age: Duration, due: bool, height: Option<f32>) -> Placement {
    if !same { return Placement::Stop; }
    // No placement writes after boarding, movement or an uncertain seat read.
    if !empty { return Placement::Wake; }
    placement(age, still, due, height)
}

fn first_owner(ours: bool, epoch: u32, prior_pose: bool) -> bool {
    ours && epoch == 0 && !prior_pose
}

/// Someone else's car, new here and not moving: its copy is set down on the
/// ground once, as its owner's own car was. Made at the spawn height, an
/// empty copy that nobody drives was otherwise left hanging above the
/// ground on every screen but its owner's (#387): steering corrects only
/// large gaps, and a resting body isn't moved by the game.
fn copy_settles(ours: bool, owner_speed: Option<f32>) -> bool {
    !ours && owner_speed.is_none_or(|v| v.is_finite() && v.abs() < 0.3)
}

// Keep the first pose back only while ground placement is pending.
// Safety checks run every tick, including between native attempts.
fn settling(m: &Mod, veh: Guid, model: u64, remote: bool, pending: &mut Option<Settle>, now: Instant) -> bool {
    use larp_mod_api::{Args, natives as n};
    let Some(mut job) = pending.take() else { return false };
    let args = Args::new().guid(veh);
    let same = job.car == veh && !puppets::retired(veh) && world::model_of(m, veh) == Some(model);
    let still = same && !job.waking
        && game::coords(m, veh).is_some_and(|p| p.distance(job.initial) < 0.05)
        && m.call(n::GET_ENTITY_SPEED, &args).is_some_and(|v| (0.0..0.01).contains(&v.float()));
    let empty = same && !job.waking && !remote
        && m.call(n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS, &args).is_some_and(|r| {
            world::capped_passengers(r.int()).is_some_and(|count|
                (-1..count).all(|i| world::seat_occupant(m, veh, i) == Some(None)))
        });
    let age = now.duration_since(job.start);
    let due = now >= job.next;
    if same && job.waking && !due && age < SETTLE_LIMIT {
        *pending = Some(job);
        return true;
    }
    let free = same && can_wake(m.call(n::_IS_ENTITY_FROZEN, &args).map(|r| r.bool()));
    let height = if free && still && empty && due && age < SETTLE_LIMIT {
        job.next = now + SETTLE_STEP;
        m.call(n::HAS_COLLISION_LOADED_AROUND_ENTITY, &args).filter(|r| r.bool())
            .and_then(|_| m.call(n::GET_ENTITY_HEIGHT_ABOVE_GROUND, &Args::new().guid(veh).bool(false)))
            .map(|r| r.float())
    } else { None };
    // A frozen or unreadable body yielded no height, not an occupied
    // cabin. Keep normal placement pending for an empty, still car until
    // the original deadline; real boarding still hands off immediately.
    match handoff(same, still, empty, age, due, height) {
        Placement::Stop => return false,
        Placement::Try if world::on_ground(m, veh) => {}
        Placement::Try | Placement::Wait => { *pending = Some(job); return true; }
        Placement::Wake => {}
    }
    // Hand off an occupied or uncertain cabin without changing static or
    // halt state. The old empty-car placement path still owns its set-down.
    if free && empty {
        if m.call(n::IS_ENTITY_STATIC, &args).is_some_and(|r| r.bool()) {
            m.call(n::SET_ENTITY_DYNAMIC, &Args::new().guid(veh).bool(true));
        }
        if m.call(n::_IS_VEHICLE_BROUGHT_TO_HALT, &args).is_some_and(|r| r.bool()) {
            m.call(n::STOP_BRINGING_VEHICLE_TO_HALT, &args);
        }
    }
    let activated = free && m.call(n::ACTIVATE_PHYSICS, &args).is_some();
    let awake = activated && [n::_IS_ENTITY_FROZEN, n::IS_ENTITY_STATIC, n::_IS_VEHICLE_BROUGHT_TO_HALT]
        .iter().all(|&q| m.call(q, &args).is_some_and(|r| !r.bool()));
    if !awake {
        if age < SETTLE_LIMIT {
            job.waking = true;
            job.next = now + SETTLE_STEP;
            *pending = Some(job);
            return true;
        }
        m.log("car: could not confirm wake after placement");
        crate::ui::notify(m, "Car not ready. Wait for it to settle before driving or using /tp.", 5000);
    }
    false
}

#[test]
fn a_new_still_copy_of_someone_elses_car_is_set_down_once() {
    assert!(copy_settles(false, None));
    assert!(copy_settles(false, Some(0.1)));
    assert!(!copy_settles(false, Some(5.0)));
    assert!(!copy_settles(false, Some(f32::NAN)));
    assert!(!copy_settles(true, None), "the owner's own car has first_owner");
}

#[test]
fn only_fresh_owners_place_still_empty_cars_within_a_bounded_window() {
    use Placement::*;
    assert!(first_owner(true, 0, false));
    assert!(!first_owner(false, 0, false));
    assert!(!first_owner(true, 1, false));
    assert!(!first_owner(true, 0, true));
    let zero = Duration::ZERO;
    assert_eq!(placement(zero, true, true, None), Wait);
    assert_eq!(placement(zero, true, true, Some(1.21)), Try);
    assert_eq!(placement(SETTLE_STEP / 2, true, false, Some(1.21)), Wait);
    assert_eq!(placement(SETTLE_STEP, true, true, Some(2.07)), Try);
    assert_eq!(placement(SETTLE_STEP, true, true, Some(3.01)), Wake);
    assert_eq!(placement(SETTLE_LIMIT, true, false, None), Wake);
    assert_eq!(placement(zero, false, false, None), Stop);
    assert_eq!(placement(SETTLE_LIMIT, false, true, Some(1.0)), Stop);
}

struct Local {
    settle: Option<Settle>,
    slot: Slot,
    last_sent: Option<Instant>,
    asked_take: Option<Instant>,
    /// Whose it was last tick, to log a change of hands.
    owner: u32,
    doing: &'static str,
    /// A parked car (`crate::parked`): ours stays when the object goes.
    parked: bool,
    // True only when we bound our own source native (not an inherited clone).
    parked_native: bool,
    /// Exact street vehicle originally belonging to this game (not a disposable clone).
    street_native:bool,
    /// Its driver took it far off ([`gone_far`]): our copy was taken away.
    away: bool,
    /// Our copy was taken away to make room for a player's car
    /// ([`make_room`]): not made again until then.
    room_until: Option<Instant>,
    /// Continuous unreadable-read streak for an eligible far parked copy.
    unreadable_streak: Option<UnreadableStreak>,
    /// Vanished-copy staggered existence checks and 5 s -> 30 s respawn cooldown.
    vanish: crate::copy_budget::VanishState,
    /// True once retroactive mid-session `7 -> 6` conversion was attempted.
    retro_tried: bool,
    owner_epoch: u32,
    // Samples before a handover belong to a different clock and pose.
    granted_at: Option<Instant>,
    steered: Option<Instant>,
    /// For steering another's (see [`puppets::steer_copy`]).
    copied: puppets::Copied,
    received: Instant,
    waited: bool,
    unconfirmed: bool,
    queue_notice: bool,
    spot_notice: bool,
    bound: bool,
    // A blocked spawn retries without scanning every frame.
    blocked_until: Option<Instant>,
    next_paint_read: Instant,
    paint_playback: crate::vehicle_paint::Playback,
    looks_sender: crate::vehicle_looks::LocalVehicleLooksTracker,
    looks_receiver: crate::vehicle_looks::RemoteVehicleLooksState,
    local_sync: crate::vehicle_lights::LocalOwnerSync,
}

struct Objects {
    by_id: BTreeMap<u32, Local>,
    seq: u32,
    start: Option<Instant>,
}

static OBJECTS: Mutex<Objects> = Mutex::new(Objects { by_id: BTreeMap::new(), seq: 0, start: None });

#[derive(Default)]
struct StreetBook {
    session:Option<u64>,
    serial:u32,
    active:Option<(u32,Guid,u64)>,
    abandoned:Option<(u32,Instant)>,
}
fn street_book()->impl std::ops::DerefMut<Target=StreetBook>{
    // OnceLock avoids returning a reference into a temporary mutex guard.
    static BOOK:std::sync::OnceLock<Mutex<StreetBook>>=std::sync::OnceLock::new();
    BOOK.get_or_init(Default::default).lock().unwrap_or_else(|e|e.into_inner())
}
impl StreetBook {
    fn request(&mut self,session:u64,car:Guid,model:u64)->Option<(u32,bool)>{
        if self.session!=Some(session){*self=Self{session:Some(session),..Default::default()};}
        if let Some((n,g,m))=self.active && (g,m)==(car,model){return Some((n,false));}
        self.serial=self.serial.checked_add(1)?;
        self.active=Some((self.serial,car,model));
        Some((self.serial,true))
    }
    fn claim(&self,session:u64,n:u32,model:u64)->Option<Guid>{
        self.active.filter(|(nr,_,m)|self.session==Some(session)&&*nr==n&&*m==model).map(|(_,g,_)|g)
    }
}

/// A missing exact binding need not mean a private car. Multiple bindings,
/// a handle under verification, and unacknowledged tickets all have to wait.
/// No enrollment capability or a denied request leaves a private car private.
pub(crate) fn private_car(view: &View, car: Guid) -> bool {
    if objects().by_id.values().any(|l| matches!(l.slot,
        Slot::Have { guid, .. } | Slot::VerifyVehicle { guid, .. } if guid == car))
        || crate::parked::pending_car(car) || crate::traffic_vehicles::pending_car(car) { return false; }
    !street_book().pending(view, car)
}

impl StreetBook {
    fn pending(&self, view: &View, car: Guid) -> bool {
        self.active.is_some_and(|(ticket, g, _)|
            g == car && self.session.is_some() && self.session == view.street_session && view.street_denied != Some(ticket))
    }
}

#[test]
fn legacy_and_denied_street_cars_are_not_pending_grants() {
    let mut book = StreetBook::default();
    let mut view = View::default();
    let car = Guid { low: 31, high: 1 };
    let (ticket, _) = book.request(12, car, 40).unwrap();
    assert!(!book.pending(&view, car));
    view.street_session = Some(12);
    assert!(book.pending(&view, car));
    view.street_denied = Some(ticket);
    assert!(!book.pending(&view, car));
}

pub fn left_street_driver(){street_book().active=None;}
pub fn enroll_driver(m:&Mod,c:&Client,ped:Guid,car:Guid,s:&larp_net::PlayerState)->bool {
    if !crate::story::free(m) { return false; }
    let Some(session)=c.enrollment_session() else {return false};
    if s.seat!=-1 || s.vehicle==0 || world::seat_occupant(m,car,-1)!=Some(Some(ped)) {return false}
    // No claim against mission/script cars, existing parking grants, or locally generated replicas.
    if crate::parked::pending_car(car) || crate::traffic_vehicles::pending_car(car) {return true}
    if crate::is_ours(car)||crate::puppets::is_puppet(car)||crate::npcs::is_shared(car) {return false}
    match m.call(larp_mod_api::natives::IS_ENTITY_A_MISSION_ENTITY,&larp_mod_api::Args::new().guid(car)).map(|r|r.bool()) {Some(true)=>return false,None=>return true,_=>{}}
    let Some((request,new))=street_book().request(session,car,s.vehicle) else{return true};
    if c.street_denied(request){return false}
    if new {
        c.enroll_street(session,request,s.vehicle,s.pos,s.heading);
        crate::stats::event(format!("ev=street_request ticket={request}"));
    }
    true
}

fn objects() -> std::sync::MutexGuard<'static, Objects> {
    OBJECTS.lock().unwrap_or_else(|e| e.into_inner())
}

/// For tests elsewhere: this game's `car` is the shared car `net`, granted.
#[cfg(test)]
pub(crate) fn bind_for_test(net: &larp_net::NetObject, car: Guid) {
    let slot = Slot::Have { guid: car, model: net.model };
    objects().by_id.insert(net.id, Local { settle: None, slot, last_sent: None, asked_take: None, owner: net.owner, doing: "test", parked: false, parked_native: false, street_native: false, away: false, room_until: None, unreadable_streak: None, vanish: Default::default(), retro_tried: false, owner_epoch: net.owner_epoch, granted_at: None, steered: None, copied: Default::default(),
        received: Instant::now(), waited: false, unconfirmed: false, queue_notice: false, spot_notice: false, bound: true, blocked_until: None, next_paint_read: Instant::now(), paint_playback: Default::default(),
        looks_sender: Default::default(), looks_receiver: Default::default(), local_sync: Default::default() });
}

#[cfg(test)]
pub(crate) fn unbind_for_test(id: u32) {
    objects().by_id.remove(&id);
}

/// Registry audit (vehicle design step 2): game cars bound to two shared
/// objects here, and shared cars that are also a player's puppet car (two
/// identities, one body). Both should stay 0.
pub(crate) fn binding_audit() -> (usize, usize) {
    let bound: Vec<Guid> = objects().by_id.values().filter_map(|l| l.slot.guid()).collect();
    let twice = bound.iter().enumerate().filter(|(i, g)| bound[..*i].contains(g)).count();
    let players = crate::puppets::player_cars();
    (twice, bound.iter().filter(|g| players.contains(g)).count())
}

/// Whether `g` is a shared object's vehicle here.
/// The game's vehicle bound to each shared object here.
pub fn bound_vehicles() -> Vec<Guid> {
    objects().by_id.values().filter_map(|l| l.slot.guid()).collect()
}

pub fn is_object(g: Guid) -> bool {
    objects().by_id.values().any(|l| l.slot.guid() == Some(g))
}

/// Whether `g` is bound to or being verified for any shared object here.
pub(crate) fn is_bound_or_verifying(g: Guid) -> bool {
    objects().by_id.values().any(|l| matches!(
        l.slot,
        Slot::Have { guid, .. } | Slot::VerifyVehicle { guid, .. } if guid == g
    ))
}

/// Never bind a relay-rejected seat claim even if a lookup key could collide.
pub(crate) fn cabin_track(id: u32, veh: Guid) -> Option<(f32, bool)> {
    let state = objects();
    let local = state.by_id.get(&id)?;
    (local.slot.guid() == Some(veh)).then_some(())?;
    local.copied.cabin_track(veh, Instant::now())
}

pub fn seat_vehicle(id:u32)->Option<Guid>{
    if id == u32::MAX { return None; }
    objects().by_id.get(&id)?.slot.guid()
}

/// Resolve only a locally bound handle, never a nearby same-model car.
pub fn object_id_for_vehicle(g: Guid) -> Option<u32> {
    let o=objects();
    let mut ids=o.by_id.iter().filter(|(_, l)| l.slot.guid()==Some(g)).map(|(id,_)| *id);
    let id=ids.next()?;
    ids.next().is_none().then_some(id)
}

/// A bound shared car by exact server object ID, never by proximity or model alone.
pub fn paint_vehicle(view: &View, id: u32) -> Option<(Guid, u64)> {
    let n = view.objects.get(&id)?;
    if n.kind != larp_net::ObjectKind::Vehicle { return None; }
    let local = objects();
    let l = local.by_id.get(&id)?;
    if !l.bound { return None; }
    Some((l.slot.guid()?, n.model))
}

/// Shared objects' vehicles here with their owners and models, for puppets
/// to sit in.
/// Each shared car here: its object id and the game's car.
pub fn vehicle_ids(view: &View) -> Vec<(u32, Guid)> {
    let o = objects();
    view.objects.values().filter_map(|n| o.by_id.get(&n.id).and_then(|l| l.slot.guid()).map(|g| (n.id, g))).collect()
}

pub fn vehicles(view: &View) -> Vec<(u32, Guid, u64)> {
    let o = objects();
    view.objects.values().filter_map(|n| o.by_id.get(&n.id).and_then(|l| l.slot.guid()).map(|g| (n.owner, g, n.model))).collect()
}

/// One lookup per snapshot, not one sweep of all shared cars per puppet. p11
/// has no exact player->vehicle ID: use this only to defer a redundant create,
/// never to attach a ped or transfer authority. Parked cars are not evidence.
pub fn unbound_cars(view: &View) -> BTreeMap<u32, Vec<(u64, Vector3)>> {
    let local=objects();
    let mut out=BTreeMap::<u32,Vec<(u64,Vector3)>>::new();
    for n in view.objects.values().filter(|n| n.kind==larp_net::ObjectKind::Vehicle && n.tag & larp_net::PARKED_TAG==0) {
        if local.by_id.get(&n.id).and_then(|l|l.slot.guid()).is_some(){continue}
        let pos=view.object_states.get(&n.id).map_or(n.pos,|(s,_)|s.pos);
        out.entry(n.owner).or_default().push((n.model,Vector3::new(pos[0],pos[1],pos[2])));
    }
    out
}

/// Deletes every object's vehicle here (disconnected, or the mod going).
pub(crate) fn forget_session() {
    objects().by_id.clear();
    *street_book() = StreetBook::default();
    crate::parked::clear();
    crate::traffic_vehicles::clear();
    crate::background_room::clear();
    crate::copy_budget::forget_session();
}

pub fn clear(m: &Mod) {
    *street_book()=StreetBook::default(); crate::parked::clear(); crate::traffic_vehicles::clear(); crate::background_room::clear();
    let all: Vec<Local> = std::mem::take(&mut objects().by_id).into_values().collect();
    for mut l in all {
        // A parked car we run is the game's own: it stays.
        let (veh, expected_model) = match l.slot {
            Slot::Have { guid, .. } => (Some(guid), None),
            Slot::VerifyVehicle { guid, model, .. } => (Some(guid), Some(model)),
            _ => (None, None),
        };
        if let Some(g) = veh {
            if !crate::story::free(m) && !puppets::story_car(m,g) { continue; }
            if let Some(had) = expected_model && world::model_of(m, g) != Some(had) {
                continue;
            }
            if world::existence(m, g) == Some(true) {
                l.copied.stop_horn_and_reset_lights(m, g);
            }
            crate::vehicle_lights::forget_vehicle(g);
            if !l.street_native && !(l.parked_native && l.parked && l.doing == "ours") {
                crate::puppets::retire_car(m, g);
            }
        }
    }
}

/// Asks for a shared car `ahead` m in front of the player.
pub fn spawn_car(m: &Mod, client: &Client, model: u64, ahead: f32) -> Result<String, String> {
    let player = game::player_ped(m).ok_or("no player")?;
    let at = game::coords(m, player).ok_or("no position")?;
    let heading = world::heading(m, player).unwrap_or(0.0);
    let r = heading.to_radians();
    let pos = [at.x - r.sin() * ahead, at.y + r.cos() * ahead, at.z];
    client.spawn_car_ahead(model, pos, heading);
    Ok(format!("asked the server for a shared car ({model:x}) at ({:.1}, {:.1}, {:.1})", pos[0], pos[1], pos[2]))
}

/// Every tick while connected: makes, moves and sends the objects.
/// One car's share of a tick, kept when the tick runs slow (`Lap`).
struct Lap<'a> { at: Instant, id: u32, laps: &'a std::cell::RefCell<Vec<(Duration, u32)>> }
impl Drop for Lap<'_> {
    fn drop(&mut self) { self.laps.borrow_mut().push((self.at.elapsed(), self.id)); }
}

/// A tick this slow says where its time went (2026-12-12: 550 ms a tick
/// for 25 s, 1 fps, and nothing said which part).
const SLOW_TICK: Duration = Duration::from_millis(60);

pub fn tick(m: &Mod, client: &Client, view: &View) {
    run(m, client, view, None);
}

/// Share the ground pose, on the normal object sequence and clock. The
/// player and object streams are distinct; never copy ped/seat flags across.
pub(crate) fn hold_car(client: &Client, id: u32, driver: PlayerState) {
    let (seq, time) = {
        let mut o = objects();
        o.seq = o.seq.wrapping_add(1);
        (o.seq, o.start.get_or_insert_with(Instant::now).elapsed().as_millis() as u32)
    };
    client.send_object_state(id, parked_state(driver, seq, time));
}

fn parked_state(s: PlayerState, seq: u32, time: u32) -> PlayerState {
    PlayerState {
        seq, time, pos: s.pos, heading: s.heading, pitch: s.pitch, roll: s.roll,
        vehicle: s.vehicle, doors: s.doors, lights: s.lights, aim: s.aim,
        flags: s.flags & larp_net::flags::ENGINE, ..Default::default()
    }
}

/// A retained replica cannot speak for the new owner until the grant's
/// pose has been applied. This guards both ordinary and teleport publication.
pub(crate) fn grant_ready(n: &larp_net::NetObject, car: Guid) -> bool {
    same_grant(n.id, n.owner, n.owner_epoch, car)
}

pub(crate) fn same_grant(id: u32, owner: u32, epoch: u32, car: Guid) -> bool {
    objects().by_id.get(&id).is_some_and(|l|
        l.slot.guid() == Some(car) && (l.owner, l.owner_epoch) == (owner, epoch)
        && l.granted_at.is_none())
}

fn grant_matches(pos: Option<Vector3>, yaw: Option<f32>, at: Vector3, heading: f32) -> bool {
    pos.is_some_and(|p| p.distance(at) <= 0.75)
        && yaw.is_some_and(|y| ((y - heading + 180.).rem_euclid(360.) - 180.).abs() <= 2.)
}

fn reconcile(m: &Mod, car: Guid, model: u64, at: Vector3, heading: f32) -> bool {
    if !heading.is_finite() || ![at.x, at.y, at.z].iter().all(|v| v.is_finite() && v.abs() < 100_000.)
        || world::model_of(m, car) != Some(model) { return false; }
    let pos = game::coords(m, car);
    if grant_matches(pos, world::heading(m, car), at, heading) { return true; }
    // Never carry a local occupant across the map to fix a stale replica.
    if !puppets::car_is_clear(m, car) && pos.is_none_or(|p| p.distance(at) > 15.) { return false; }
    world::set_velocity(m, car, Vector3::default());
    world::set_coords_heading_no_offset(m, car, at, heading).is_some()
        && grant_matches(game::coords(m, car), world::heading(m, car), at, heading)
}

#[test]
fn a_grant_needs_both_pose_readbacks_before_a_retained_copy_can_publish() {
    let at = Vector3::new(4000., 0., 50.);
    assert!(!grant_matches(Some(Vector3::default()), Some(0.), at, 0.));
    assert!(!grant_matches(None, Some(0.), at, 0.));
    assert!(!grant_matches(Some(at), None, at, 0.));
    assert!(!grant_matches(Some(at), Some(90.), at, 0.));
    assert!(grant_matches(Some(at), Some(359.), at, 0.));
}

fn use_motion(ours: bool, granted_at: Option<Instant>, received: Instant) -> bool {
    !ours && granted_at.is_none_or(|grant| received > grant)
}

/// The net tick watches before objects::tick sees a handover. A cached
/// motion packet must not seed the baseline for the new owner.
pub(crate) fn current_motion(id: u32, owner: u32, epoch: u32, received: Instant) -> bool {
    objects().by_id.get(&id).is_some_and(|l| {
        (l.owner, l.owner_epoch) == (owner, epoch) && use_motion(false, l.granted_at, received)
    })
}

fn suppress_spawn(away: bool, far: bool, age: Option<Duration>) -> bool {
    far || (away && age.is_none_or(|t| t >= Duration::from_secs(1)))
}

#[test]
fn holding_a_car_refreshes_its_own_clock_without_inheriting_motion_or_seat() {
    let driver = PlayerState {
        pos: [3., 4., 5.], vehicle: 17, flags: larp_net::flags::DRIVER | larp_net::flags::ENGINE,
        seat: -1, seat_parent: 8, speed: 55., velocity: [55., 0., 0.], ..Default::default()
    };
    let car = parked_state(driver, 91, 2300);
    assert_eq!((car.seq, car.time, car.pos, car.vehicle), (91, 2300, driver.pos, 17));
    assert_eq!((car.flags, car.seat_parent), (larp_net::flags::ENGINE, 0));
    assert_eq!((car.speed, car.velocity), (0., [0.; 3]));
}

#[test]
fn an_empty_slot_stays_away_until_fresh_motion_or_a_grant() {
    let old = Some(Duration::from_secs(3));
    assert!(suppress_spawn(false, true, old));
    assert!(suppress_spawn(true, false, None));
    assert!(!suppress_spawn(true, false, Some(Duration::ZERO)));
    let t = Instant::now();
    assert!(!use_motion(true, None, t));
    assert!(!use_motion(true, Some(t), t + Duration::from_secs(2)));
    assert!(!use_motion(false, Some(t), t));
    assert!(use_motion(false, Some(t), t + Duration::from_millis(1)));
}

/// The same for one car alone: the one we travel in (`crate::tp`), while
/// nothing else is made or moved.
/// How near a car of our own that a script asked for (spawned for us, not
/// shared by us) must be to be made while a teleport settles.
pub(crate) const OWN_NEAR: f32 = 30.0;

/// Our own cars a script asked the server for, near `at`: a race's car on
/// its grid spot, made while the move there settles rather than 6 s later.
pub(crate) fn own_requested<'a>(objects: impl IntoIterator<Item = (&'a u32, &'a larp_net::NetObject)>,
    me: u32, at: Vector3) -> Vec<u32>
{
    objects.into_iter()
        .filter(|(_, n)| manual(n) && n.owner == me && n.street.is_none()
            && Vector3::new(n.pos[0], n.pos[1], n.pos[2]).distance(at) <= OWN_NEAR)
        .map(|(id, _)| *id).collect()
}

/// Makes (or goes on with) that one car, as an ordinary tick would.
pub(crate) fn tick_own(m: &Mod, client: &Client, view: &View, id: u32) {
    run(m, client, view, Some(id));
}

#[test]
fn only_our_own_asked_for_cars_near_us_are_made_mid_teleport() {
    use larp_net::{NetObject, ObjectKind};
    let car = |id, owner, tag, x| NetObject { auto_place: false, id, kind: ObjectKind::Vehicle, tag, owner, model: 1,
        pos: [x, 0.0, 0.0], heading: 0.0, parked_source: None, street: None, paint_epoch: None, paint: None, owner_epoch: 0, looks: None };
    let mut ped = car(5, 1, 0, 0.0);
    ped.kind = ObjectKind::Ped;
    let objects = BTreeMap::from([
        (1, car(1, 1, 0, 3.0)),
        (2, car(2, 2, 0, 3.0)),
        (3, car(3, 1, 7, 3.0)),
        (4, car(4, 1, 0, 80.0)),
        (5, ped),
    ]);
    assert_eq!(own_requested(&objects, 1, Vector3::new(0.0, 0.0, 0.0)), vec![1],
        "not another's, not one we shared, not one far off, not a person");
}

pub(crate) fn tick_one(m: &Mod, client: &Client, view: &View, id: u32) {
    if seat_vehicle(id).is_some_and(|g| world::exists(m, g)) {
        run(m, client, view, Some(id));
    }
}

/// Whether the player in charge of a car drives it now. The mark for a parked
/// car doesn't tell: the server takes it off only when the car changes hands,
/// so it stays on one that its own sharer gets into and drives away.
fn driven_by_owner(view: &View, id: u32, owner: u32) -> bool {
    view.states.get(&owner).is_some_and(|(s, seen)| at_the_wheel(s, seen.elapsed(), id))
}

fn at_the_wheel(s: &PlayerState, age: Duration, id: u32) -> bool {
    age <= Duration::from_secs(2) && s.seat_parent == id && s.seat == -1
        && s.flags & larp_net::flags::DRIVER != 0
}

#[test]
fn only_the_owner_at_the_wheel_makes_a_parked_car_a_driven_one() {
    let driver = PlayerState { seat_parent: 7, seat: -1, flags: larp_net::flags::DRIVER, ..Default::default() };
    let now = Duration::from_millis(50);
    assert!(at_the_wheel(&driver, now, 7));
    assert!(!at_the_wheel(&driver, now, 8), "another car");
    assert!(!at_the_wheel(&driver, Duration::from_secs(3), 7), "not heard of for a while");
    assert!(!at_the_wheel(&PlayerState { seat: 0, flags: 0, ..driver }, now, 7), "a passenger");
    assert!(!at_the_wheel(&PlayerState::default(), now, 0), "on foot beside it");
}

/// Whether a car's copy here is of one that is elsewhere by now: nobody has
/// told us of the car for a while, and the states its driver sends everyone
/// now and then have it past where others' things are shown.
///
/// `past` is how far that is: [`puppets::SHOWN`] for a copy not made yet,
/// [`puppets::SHOWN_KEEP`] for one that is here.
fn gone_far(unheard: Option<Duration>, driver_off: Option<f32>, past: f32) -> bool {
    unheard.is_none_or(|t| t >= Duration::from_secs(2)) && driver_off.is_some_and(|d| d > past)
}

/// A copy this long without a state of its own may be far off rather than
/// late: within reach they come every 60 to 135 ms.
const FAR_UNHEARD: Duration = Duration::from_millis(600);
/// Its driver's own state is used no older than this: they come once a
/// second out there ([`larp_net::server::FAR_EVERY`]).
const FAR_DRIVER_AGE: Duration = Duration::from_millis(1500);
/// And only for a driver this far from us (m): short of where the server
/// stops sending the car, which it measures from where it last had us both.
const FAR_FROM: f32 = larp_net::server::RELEVANT - 100.0;

/// Where a car past the server's reach is, by its driver's own state.
///
/// Past [`larp_net::server::RELEVANT`] the server sends a car's states to
/// nobody, and its driver's own once a second: that one has the car's
/// place, turn and velocity too. A copy kept that far (to
/// [`puppets::SHOWN_KEEP`]) had nothing to go by and stood on the road where
/// it last was heard, its driver 350 m on, until we drove up to it
/// (2026-12-14). `unheard` is how long since the car's own state, `driver`
/// its owner's newest state and that one's age. The answer is that state
/// moved on by its age, or none when the car is to be steered as usual.
fn far_place(id: u32, unheard: Option<Duration>, driver: Option<(&PlayerState, Duration)>, here: Option<Vector3>) -> Option<PlayerState> {
    let ((s, age), unheard) = (driver?, unheard?);
    if unheard < FAR_UNHEARD || age >= unheard || age > FAR_DRIVER_AGE || !at_the_wheel(s, age, id) {
        return None;
    }
    let at = puppets::by_now(s, age);
    let off = here?.distance(at);
    (off.is_finite() && off >= FAR_FROM).then_some(PlayerState { pos: [at.x, at.y, at.z], ..*s })
}

#[test]
fn a_car_past_the_servers_reach_goes_by_its_drivers_own_state() {
    let ms = Duration::from_millis;
    let here = Some(Vector3::new(0.0, 0.0, 0.0));
    let driver = PlayerState {
        pos: [450.0, 0.0, 10.0], velocity: [50.0, 0.0, 0.0], speed: 50.0, heading: 270.0,
        seat_parent: 7, seat: -1, flags: larp_net::flags::DRIVER, ..Default::default()
    };
    // Unheard for two seconds, its driver heard 400 ms ago: where they are by now.
    let far = far_place(7, Some(ms(2000)), Some((&driver, ms(400))), here).expect("moved by its driver's state");
    assert_eq!(far.pos, [470.0, 0.0, 10.0]);
    assert_eq!((far.heading, far.velocity), (270.0, [50.0, 0.0, 0.0]));
    // Heard a moment ago: steered by its own states as ever.
    assert!(far_place(7, Some(ms(100)), Some((&driver, ms(40))), here).is_none());
    // Its own state is the newer of the two.
    assert!(far_place(7, Some(ms(700)), Some((&driver, ms(900))), here).is_none());
    // The driver's state too old to go by, or not there, or of another car.
    assert!(far_place(7, Some(ms(5000)), Some((&driver, ms(1600))), here).is_none());
    assert!(far_place(7, Some(ms(5000)), None, here).is_none());
    assert!(far_place(8, Some(ms(2000)), Some((&driver, ms(400))), here).is_none());
    // A passenger's state is not the car's.
    let passenger = PlayerState { seat: 0, flags: 0, ..driver };
    assert!(far_place(7, Some(ms(2000)), Some((&passenger, ms(400))), here).is_none());
    // Within the server's reach a silence is the network's, not the distance's.
    let near = PlayerState { pos: [200.0, 0.0, 10.0], ..driver };
    assert!(far_place(7, Some(ms(2000)), Some((&near, ms(400))), here).is_none());
    // Never heard at all, or we are nowhere: nothing to say.
    assert!(far_place(7, None, Some((&driver, ms(400))), here).is_none());
    assert!(far_place(7, Some(ms(2000)), Some((&driver, ms(400))), None).is_none());
}

#[test]
fn a_copy_goes_only_when_its_driver_is_known_to_be_far() {
    let (old, new) = (Some(Duration::from_secs(3)), Some(Duration::from_millis(60)));
    let (shown, kept) = (puppets::SHOWN, puppets::SHOWN_KEEP);
    assert!(gone_far(old, Some(600.0), shown));
    assert!(gone_far(None, Some(600.0), shown));
    assert!(!gone_far(new, Some(600.0), shown));
    assert!(!gone_far(old, Some(300.0), shown));
    // Not made past 450 m, and one that is here kept a little past that:
    // not made and taken away by turns as its driver crosses the one line.
    assert!(gone_far(old, Some(shown + 1.0), shown));
    assert!(!gone_far(old, Some(shown + 1.0), kept));
    assert!(!gone_far(old, Some(kept), kept));
    assert!(gone_far(old, Some(kept + 1.0), kept));
    // Nobody drives it, or the driver was not heard: it stays.
    assert!(!gone_far(old, None, shown));
    assert!(!gone_far(old, Some(f32::NAN), shown));
}

/// Copies taken away at a time to make room for a player's car, how often,
/// and how long one so taken away is not made again.
const ROOM_AT_ONCE: usize = 4;
const ROOM_EVERY: Duration = Duration::from_secs(1);
const ROOM_HOLD: Duration = Duration::from_secs(30);

/// Which copies make room: the farthest first, at most [`ROOM_AT_ONCE`].
fn room_order(mut copies: Vec<(f32, u32)>) -> Vec<u32> {
    copies.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    copies.into_iter().take(ROOM_AT_ONCE).map(|(_, id)| id).collect()
}

/// The title makes at most 100 cars for scripts, and every copy of another
/// game's car is one. With the copies of a busy server's street and parked
/// cars there was no room left: a racer's own car was refused for minutes
/// and never came (2026-12-14). When a player's car is refused for want of
/// room, the farthest copies of other games' street and parked cars that no
/// one drives and we are not in are taken away, a few at a time, and not made
/// again for [`ROOM_HOLD`]. Players' cars, ours, and what we shared stay.
pub(crate) fn make_room_needed(room_wanted: bool, direct_full: bool, players_short: bool) -> bool {
    room_wanted && (direct_full || players_short)
}

fn make_room(m: &Mod, view: &View, me: u32, here: Option<Vector3>, now: Instant) -> (usize, usize) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    if !make_room_needed(puppets::room_wanted(), crate::direct_car::full(), crate::copy_budget::players_short()) { return (0, 0); }
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < ROOM_EVERY) { return (0, 0); }
        *last = Some(now);
    }
    let mut o = objects();
    let copies: Vec<(f32, u32)> = o.by_id.iter().filter_map(|(id, l)| {
        let net = view.objects.get(id)?;
        if manual(net) || net.owner == me || l.street_native || l.parked_native || driven_by_owner(view, *id, net.owner) {
            return None;
        }
        let g = l.slot.guid()?;
        if !puppets::car_is_clear(m, g) { return None; }
        let d = here.zip(game::coords(m, g)).map_or(f32::INFINITY, |(a, b)| a.distance(b));
        Some((d, *id))
    }).collect();
    let mut taken = Vec::new();
    let mut traffic_freed = 0usize;
    let mut traffic_outer_freed = 0usize;
    for id in room_order(copies) {
        let Some(l) = o.by_id.get_mut(&id) else { continue };
        let Some(g) = l.slot.guid() else { continue };
        if let Some(net) = view.objects.get(&id) {
            let qk = queue_kind(net, driven_by_owner(view, id, net.owner), net.owner != me,
                network_distance(view, id, net, here));
            let (total, outer) = counted_traffic(qk, net.owner != me, l.slot);
            traffic_freed += total;
            traffic_outer_freed += outer;
        }
        l.copied.stop_horn_and_reset_lights(m, g);
        l.slot = Slot::None;
        l.copied = Default::default();
        l.looks_receiver = Default::default();
        l.paint_playback = Default::default();
        l.room_until = Some(now + ROOM_HOLD);
        l.unreadable_streak = None;
        taken.push(g);
    }
    // Taken away outside the list's lock, as a car gone from the server is.
    drop(o);
    for &g in &taken {
        crate::vehicle_lights::forget_vehicle(g);
        puppets::retire_car(m, g);
    }
    if !taken.is_empty() {
        m.log(&format!("objects: {} copies of street and parked cars taken away to make room for a player's car", taken.len()));
    }
    (traffic_freed, traffic_outer_freed)
}

/// Selects farthest evictable active traffic copies to retire when a traffic
/// copy budget (`cap`) is full and much nearer waiting cars (`need + margin < far`)
/// need slots. Never evicts unreadable/non-finite distances or copies within
/// [`TRAFFIC_EVICT_PROTECT_NEAR`].
fn traffic_budget_evictions(
    active_total: usize,
    mut evictable: Vec<(f32, u32)>,
    mut waiting_near: Vec<f32>,
    cap: usize,
    margin: f32,
    max_evict: usize,
) -> Vec<u32> {
    if max_evict == 0 {
        return Vec::new();
    }
    waiting_near.retain(|d| d.is_finite());
    waiting_near.sort_by(f32::total_cmp);
    let free = cap.saturating_sub(active_total);
    if waiting_near.len() <= free {
        return Vec::new();
    }
    evictable.retain(|(d, _)| d.is_finite() && *d >= TRAFFIC_EVICT_PROTECT_NEAR);
    evictable.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    let mut out = Vec::new();
    for (need, (far, id)) in waiting_near.into_iter().skip(free).zip(evictable) {
        if out.len() >= max_evict {
            break;
        }
        if need + margin < far {
            out.push(id);
        } else {
            break;
        }
    }
    out
}

/// When the receiver traffic copy budget (total or outer-ring) is full and a
/// much nearer traffic car needs a slot, retires the farthest clear traffic
/// copies with [`ROOM_HOLD`] so they do not thrash. Returns `(total_freed, outer_freed)`.
#[allow(clippy::too_many_arguments)]
fn make_traffic_room(
    m: &Mod,
    view: &View,
    me: u32,
    player: Option<Guid>,
    here: Option<Vector3>,
    now: Instant,
    total_traffic: usize,
    outer_traffic: usize,
    waiting_inner: &[f32],
    waiting_outer: &[f32],
) -> (usize, usize) {
    let need_total = total_traffic >= TRAFFIC_COPIES_MAX && (!waiting_inner.is_empty() || (!waiting_outer.is_empty() && outer_traffic < TRAFFIC_OUTER_SLOTS));
    let need_outer = outer_traffic >= TRAFFIC_OUTER_SLOTS && !waiting_outer.is_empty();
    if !need_total && !need_outer {
        return (0, 0);
    }
    let Some(here_pos) = here.filter(|c| c.x.is_finite() && c.y.is_finite() && c.z.is_finite()) else {
        crate::traffic_vehicles::note_recv_unreadable(crate::traffic_vehicles::RecvUnreadable::Coords);
        return (0, 0);
    };
    let allowance = match crate::background_room::evict_allowance_detail(
        now,
        crate::background_room::EvictCaller::Traffic,
        ROOM_AT_ONCE,
        ROOM_EVERY,
    ) {
        crate::background_room::Allowance::Count(n) => n,
        crate::background_room::Allowance::Cooldown => return (0, 0),
        crate::background_room::Allowance::BudgetExhausted => {
            crate::background_room::note_budget_once(crate::background_room::EvictCaller::Traffic, now, ROOM_EVERY);
            return (0, 0);
        }
    };
    let entering_car = match player {
        Some(p) => match crate::traffic_vehicles::player_entering_vehicle(m, p) {
            Some(car) => car,
            None => {
                crate::traffic_vehicles::note_recv_unreadable(crate::traffic_vehicles::RecvUnreadable::Entering);
                return (0, 0);
            }
        },
        None => return (0, 0),
    };
    crate::background_room::note_evict_scan(now, crate::background_room::EvictCaller::Traffic);
    let mut o = objects();
    let copies: Vec<(f32, u32)> = o.by_id.iter_mut().filter_map(|(id, l)| {
        let net = view.objects.get(id)?;
        if !net.is_traffic_vehicle() || net.owner == me || net.street.is_some()
            || l.street_native || l.parked_native
        {
            return None;
        }
        let g = l.slot.guid()?;
        let owner_driving = driven_by_owner(view, *id, net.owner);
        let remote_occupied = remote_occupant_alive(view, *id);
        let entering_this = entering_car == Some(g);
        if remote_occupied {
            l.unreadable_streak = None;
            crate::background_room::note_refusal(crate::background_room::Refusal::RemoteOcc);
            return None;
        }
        if owner_driving || entering_this {
            l.unreadable_streak = None;
            return None;
        }
        let Some(local_pos) = game::coords(m, g).filter(|c| c.x.is_finite() && c.y.is_finite() && c.z.is_finite()) else {
            crate::traffic_vehicles::note_recv_unreadable(crate::traffic_vehicles::RecvUnreadable::Coords);
            return None;
        };
        let local_d = Some(here_pos.distance(local_pos));
        let net_d = network_distance(view, *id, net, Some(here_pos));
        // Check distance before native seat/attachment queries.
        let _ = evictable_traffic_copy(false, false, true, false, local_d, net_d)?;
        // Traffic copies are never eligible for the unreadable parked-copy fallback.
        let check = car_clear_for_eviction(m, g, || false, &mut l.unreadable_streak, now);
        let clear = matches!(check, EvictCheck::Clear);
        if !clear {
            note_evict_refusal(check);
        }
        let d = evictable_traffic_copy(
            owner_driving,
            remote_occupied,
            clear,
            entering_this,
            local_d,
            net_d,
        )?;
        Some((d, *id))
    }).collect();
    let mut evict = Vec::new();
    if need_total {
        let mut waiting: Vec<f32> = waiting_inner.to_vec();
        if outer_traffic < TRAFFIC_OUTER_SLOTS {
            waiting.extend_from_slice(waiting_outer);
        }
        evict.extend(traffic_budget_evictions(
            total_traffic,
            copies.clone(),
            waiting,
            TRAFFIC_COPIES_MAX,
            TRAFFIC_EVICT_MARGIN,
            allowance,
        ));
    }
    if need_outer && evict.len() < allowance {
        let outer_copies: Vec<(f32, u32)> = copies.iter().copied()
            .filter(|(d, id)| *d > PARKED_INNER && !evict.contains(id))
            .collect();
        let outer_already = copies.iter().filter(|(d, id)| *d > PARKED_INNER && evict.contains(id)).count();
        evict.extend(traffic_budget_evictions(
            outer_traffic.saturating_sub(outer_already),
            outer_copies,
            waiting_outer.to_vec(),
            TRAFFIC_OUTER_SLOTS,
            TRAFFIC_EVICT_MARGIN,
            allowance - evict.len(),
        ));
    }
    let mut taken = Vec::new();
    let mut outer_freed = 0usize;
    for id in evict {
        let Some(g) = take_for_room(m, &mut o, id, now) else { continue };
        if copies.iter().find(|(_, cid)| *cid == id).is_some_and(|(d, _)| *d > PARKED_INNER) {
            outer_freed += 1;
        }
        taken.push(g);
    }
    drop(o);
    if !taken.is_empty() {
        crate::background_room::record_evictions(&taken, now);
        crate::background_room::note_traffic_room_evictions(taken.len() as u64);
        m.log(&format!("objects: {} traffic copies ({outer_freed} outer) taken away by make_traffic_room", taken.len()));
    }
    retire_taken(m, &taken);
    (taken.len(), outer_freed)
}

/// Takes copy `id`'s car off its slot, not to be made again for
/// [`ROOM_HOLD`]; the car itself goes in [`retire_taken`], outside the lock.
fn take_for_room(m: &Mod, o: &mut Objects, id: u32, now: Instant) -> Option<Guid> {
    let l = o.by_id.get_mut(&id)?;
    let g = l.slot.guid()?;
    l.copied.stop_horn_and_reset_lights(m, g);
    l.slot = Slot::None;
    l.copied = Default::default();
    l.looks_receiver = Default::default();
    l.paint_playback = Default::default();
    l.room_until = Some(now + ROOM_HOLD);
    l.unreadable_streak = None;
    Some(g)
}

fn retire_taken(m: &Mod, taken: &[Guid]) {
    for &g in taken {
        crate::vehicle_lights::forget_vehicle(g);
        puppets::retire_car(m, g);
    }
}

/// When moving copies (traffic cars, NPC drivers' cars) wait for room in the
/// background budget, the farthest ambient copies clearly farther away give
/// way, parked ones beyond the core first (`background_room::evictions`).
/// Never a copy someone sits in (any seat) or its owner drives, the car we
/// are getting into, one within 20 m or one whose place does not read; at
/// most [`ROOM_AT_ONCE`] a second, each held off for [`ROOM_HOLD`]. Returns
/// the traffic copies taken, (total, beyond [`PARKED_INNER`]), as `run`
/// counts them.
fn make_moving_room(m: &Mod, view: &View, me: u32, player: Option<Guid>, here: Option<Vector3>, now: Instant) -> (usize, usize) {
    if !crate::background_room::active() || crate::direct_car::room_for_street_cars() {
        return (0, 0);
    }
    let Some(here_pos) = here.filter(|c| c.x.is_finite() && c.y.is_finite() && c.z.is_finite()) else { return (0, 0) };
    let waiting = crate::background_room::waiting_distances(here_pos, now);
    if waiting.is_empty() {
        return (0, 0);
    }
    let in_flight = crate::background_room::in_flight_count(now);
    let need = crate::background_room::waiting_after_in_flight(&waiting, in_flight);
    if need.is_empty() {
        crate::background_room::note_inflight_once(now, ROOM_EVERY);
        return (0, 0);
    }
    let allowance = match crate::background_room::evict_allowance_detail(
        now,
        crate::background_room::EvictCaller::Moving,
        ROOM_AT_ONCE,
        ROOM_EVERY,
    ) {
        crate::background_room::Allowance::Count(n) => n,
        crate::background_room::Allowance::Cooldown => return (0, 0),
        crate::background_room::Allowance::BudgetExhausted => {
            crate::background_room::note_budget_once(crate::background_room::EvictCaller::Moving, now, ROOM_EVERY);
            return (0, 0);
        }
    };
    let Some(entering_car) = player.and_then(|p| crate::traffic_vehicles::player_entering_vehicle(m, p)) else {
        return (0, 0);
    };
    crate::background_room::note_evict_scan(now, crate::background_room::EvictCaller::Moving);
    let mut o = objects();
    let mut kinds = std::collections::HashMap::new();
    let mut unread_allowed: std::collections::HashMap<u32, (u64, bool, bool, Duration)> = std::collections::HashMap::new();
    let candidates: Vec<crate::background_room::Candidate> = o.by_id.iter_mut().filter_map(|(id, l)| {
        let net = view.objects.get(id)?;
        if !net.is_ambient_vehicle() || net.owner == me || net.street.is_some() || l.street_native || l.parked_native {
            l.unreadable_streak = None;
            return None;
        }
        let g = l.slot.guid()?;
        let owner_driving = driven_by_owner(view, *id, net.owner);
        let remote_occupied = remote_occupant_alive(view, *id);
        let entering_this = entering_car == Some(g);
        if remote_occupied {
            l.unreadable_streak = None;
            crate::background_room::note_refusal(crate::background_room::Refusal::RemoteOcc);
            return None;
        }
        if owner_driving || entering_this {
            l.unreadable_streak = None;
            return None;
        }
        let Some(local_pos) = game::coords(m, g).filter(|c| c.x.is_finite() && c.y.is_finite() && c.z.is_finite()) else {
            l.unreadable_streak = None;
            return None;
        };
        let local_d = Some(here_pos.distance(local_pos));
        let net_d = network_distance(view, *id, net, Some(here_pos));
        // Check distance before native seat/attachment queries.
        if evictable_traffic_copy(false, false, true, false, local_d, net_d).is_none() {
            l.unreadable_streak = None;
            return None;
        }
        let is_parked = !net.is_traffic_vehicle();
        let base_fallback_ok = is_parked
            && local_d.is_some_and(|d| d.is_finite() && d > crate::background_room::CORE)
            && net_d.is_some_and(|d| d.is_finite() && d > crate::background_room::CORE);
        let check = car_clear_for_eviction(
            m,
            g,
            || {
                if !base_fallback_ok {
                    return false;
                }
                // Only the 4 observed models in vehicle_looks::POLICE_BASES are
                // excluded here; IS_VEHICLE_SIREN_ON is checked lazily and fails
                // closed on None.
                let is_police = crate::vehicle_looks::is_police_model(net.model);
                let siren_on = if is_police { None } else { is_siren_on(m, g) };
                unreadable_fallback_eligible(
                    is_parked,
                    is_police,
                    siren_on,
                    owner_driving,
                    remote_occupied,
                    entering_this,
                    local_d,
                    net_d,
                )
            },
            &mut l.unreadable_streak,
            now,
        );
        let clear = matches!(check, EvictCheck::Clear | EvictCheck::ClearUnreadable { .. });
        if !clear {
            note_evict_refusal(check);
        }
        let distance = evictable_traffic_copy(
            owner_driving,
            remote_occupied,
            clear,
            entering_this,
            local_d,
            net_d,
        )?;
        if let EvictCheck::ClearUnreadable { seats_unreadable, attach_unreadable, unreadable_for } = check {
            unread_allowed.insert(*id, (net.model, seats_unreadable, attach_unreadable, unreadable_for));
        }
        kinds.insert(*id, queue_kind(net, owner_driving, true, net_d));
        Some(crate::background_room::Candidate { id: *id, distance, parked: is_parked })
    }).collect();
    let evict = crate::background_room::evictions(need, &candidates, crate::background_room::MARGIN, allowance);
    let (mut taken, mut freed, mut parked) = (Vec::new(), (0usize, 0usize), 0u64);
    for id in evict {
        let slot = o.by_id.get(&id).map(|l| l.slot);
        let Some(g) = take_for_room(m, &mut o, id, now) else { continue };
        if let Some((model, seats_unread, attach_unread, unreadable_for)) = unread_allowed.get(&id) {
            crate::background_room::note_refusal(crate::background_room::Refusal::UnreadOk);
            m.log(&format!(
                "objects: evicting parked copy {id} (model={model:016x}) after unreadable read for {}s (seats_unread={} attach_unread={})",
                unreadable_for.as_secs(),
                u8::from(*seats_unread),
                u8::from(*attach_unread),
            ));
        }
        if let (Some(qk), Some(slot)) = (kinds.get(&id), slot) {
            let (t, outer) = counted_traffic(*qk, true, slot);
            freed = (freed.0 + t, freed.1 + outer);
        }
        if candidates.iter().any(|c| c.id == id && c.parked) { parked += 1; }
        taken.push(g);
    }
    drop(o);
    if !taken.is_empty() {
        crate::background_room::record_evictions(&taken, now);
        crate::background_room::room_made(parked, taken.len() as u64 - parked);
        m.log(&format!("objects: {} copies ({parked} parked) taken away to make room for nearer moving cars", taken.len()));
    }
    retire_taken(m, &taken);
    freed
}

#[test]
fn room_is_made_by_the_farthest_copies_first() {
    assert_eq!(room_order(vec![(10.0, 1), (500.0, 2), (f32::INFINITY, 3), (80.0, 4), (300.0, 5), (5.0, 6)]), vec![3, 2, 5, 4]);
    assert_eq!(room_order(vec![(10.0, 1)]), vec![1]);
    assert!(room_order(Vec::new()).is_empty());
}

fn run(m: &Mod, client: &Client, view: &View, only: Option<u32>) {
    let Some(me) = view.id else { return };
    if !world::screen_faded_in(m) {
        return;
    }
    crate::vehicle_looks::begin_frame();
    let began = Instant::now();
    let laps = std::cell::RefCell::new(Vec::new());
    let mut phases = [Duration::ZERO; 3];
    // Gone from the server: gone here.
    let gone: Vec<Local> = {
        let mut o = objects();
        if only.is_some() { Vec::new() } else {
            let ids: Vec<u32> = o.by_id.keys().copied().filter(|id| !view.objects.contains_key(id)).collect();
            ids.iter().filter_map(|id| o.by_id.remove(id)).collect()
        }
    };
    let gone_n = gone.len();
    for mut l in gone {
        if let Some(g) = l.slot.guid() {
            if !crate::story::free(m) && !puppets::story_car(m,g) { continue; }
            if world::existence(m, g) == Some(true) {
                l.copied.stop_horn_and_reset_lights(m, g);
            }
            crate::vehicle_lights::forget_vehicle(g);
            if !l.street_native && !(l.parked_native && l.parked && l.owner == me) {
                crate::puppets::retire_car(m, g);
            }
        }
    }
    phases[0] = began.elapsed();
    let player = game::player_ped(m);
    let here = player.and_then(|p| game::coords(m, p));
    let motion = crate::arrival::observer(here, Instant::now());
    let start = *objects().start.get_or_insert_with(Instant::now);
    let now = Instant::now();
    let mut queue = Vec::new();
    let mut outer_parked = 0usize;
    let mut total_traffic = 0usize;
    let mut outer_traffic = 0usize;
    let mut waiting_traffic_inner = Vec::new();
    let mut parked_ids = std::collections::HashSet::new();
    let mut traffic_ids = std::collections::HashSet::new();
    let mut waiting_traffic_outer = Vec::new();
    {
        let locals = objects();
        for (id, net) in tick_vehicles(&view.objects, only) {
            // No native street/parked claims, even from older peers.
            if !crate::story::free(m) && (!manual(net) || net.street.is_some() || net.claims_local_parked(me,view.street_session)) { continue; }
            let pos = view.object_states.get(id).map_or(net.pos, |(s, _)| s.pos);
            let distance = network_distance(view, *id, net, here);
            let owner_driving = driven_by_owner(view, *id, net.owner);
            let qk = queue_kind(net, owner_driving, net.owner != me, distance);
            if qk.ambient && net.owner != me {
                if qk.traffic { traffic_ids.insert(*id); } else { parked_ids.insert(*id); }
            }
            let local = locals.by_id.get(id);
            let continuing = local.is_some_and(|l| !matches!(l.slot, Slot::None));
            let has_budget_slot = local.is_some_and(|l| slot_uses_traffic_budget(l.slot));
            // Honor existing handle proofs and ownership first. A distant new
            // ambient replica must not compete with requested and occupied cars.
            if qk.ambient && net.owner != me && !continuing && !parked_spawn_near(distance) {
                if net.is_traffic_vehicle() && distance.is_none() {
                    crate::traffic_vehicles::note_recv_unreadable(crate::traffic_vehicles::RecvUnreadable::Coords);
                }
                continue;
            }
            // Moored boats stay each game's own (parked.rs): an older
            // client's share of one is not copied here.
            if qk.ambient && net.owner != me && !continuing && crate::flight::floats(m, net.model) { continue; }
            // Never create a train, boat, aircraft, or unreadable model as a traffic copy.
            if net.is_traffic_vehicle() && net.owner != me && !continuing {
                match crate::traffic_vehicles::is_train(m, net.model) {
                    Some(false) => {}
                    Some(true) => {
                        crate::traffic_vehicles::note_recv_refused_class();
                        continue;
                    }
                    None => {
                        crate::traffic_vehicles::note_recv_unreadable(crate::traffic_vehicles::RecvUnreadable::Train);
                        continue;
                    }
                }
                match crate::flight::try_kind(m, net.model) {
                    Some(crate::flight::Kind::Ground) => {}
                    Some(_) => {
                        crate::traffic_vehicles::note_recv_refused_class();
                        continue;
                    }
                    None => {
                        crate::traffic_vehicles::note_recv_unreadable(crate::traffic_vehicles::RecvUnreadable::ModelClass);
                        continue;
                    }
                }
            }
            if qk.outer_parked && continuing { outer_parked += 1; }
            let traffic_remote = qk.traffic && net.owner != me;
            if let Some(l) = local {
                let (total, outer) = counted_traffic(qk, net.owner != me, l.slot);
                total_traffic += total;
                outer_traffic += outer;
            }
            let hold_applies = qk.ambient && !remote_occupant_alive(view, *id);
            let held_or_away = local.is_some_and(|l| {
                l.away || room_hold_active(l.slot, l.room_until, now, hold_applies)
            });
            let waiting = qk.priority == 2 && net.owner != me && !continuing;
            if traffic_remote && !has_budget_slot && !held_or_away
                && let Some(d) = distance
            {
                if d > PARKED_INNER {
                    waiting_traffic_outer.push(d);
                } else {
                    waiting_traffic_inner.push(d);
                }
            }
            // Order ambient creation by distance (arrival::score <= distance for parked,
            // raw distance for traffic) so a distant traffic copy never jumps ahead of
            // a nearer parked or moving copy.
            let rank = if waiting && !qk.traffic {
                here.zip(distance).map(|(at, d)| crate::arrival::score(at, motion, pos, [0.; 3], d))
            } else {
                distance
            };
            queue.push((
                qk.priority,
                waiting,
                rank.unwrap_or(f32::INFINITY),
                id,
                net,
                qk.outer_parked && !continuing,
                traffic_remote,
                qk.outer_traffic,
            ));
        }
    }
    queue.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1))
        .then_with(|| a.2.total_cmp(&b.2)).then(a.3.cmp(b.3)));
    if only.is_none() {
        let (room_traffic_total, room_traffic_outer) = make_room(m, view, me, here, now);
        total_traffic = total_traffic.saturating_sub(room_traffic_total);
        outer_traffic = outer_traffic.saturating_sub(room_traffic_outer);
        let (freed_total, freed_outer) = make_traffic_room(
            m, view, me, player, here, now, total_traffic, outer_traffic, &waiting_traffic_inner, &waiting_traffic_outer,
        );
        total_traffic = total_traffic.saturating_sub(freed_total);
        outer_traffic = outer_traffic.saturating_sub(freed_outer);
        // One background budget: copies of ambient cars only take the
        // moving reserve, and make room for moving ones, while another game
        // shares traffic cars with us (background_room).
        let rule = view.mod_bits & larp_net::world::SHARED_TRAFFIC_VEHICLES != 0 && !traffic_ids.is_empty();
        crate::background_room::set_pass(rule, parked_ids, traffic_ids);
        let (freed_total, freed_outer) = make_moving_room(m, view, me, player, here, now);
        total_traffic = total_traffic.saturating_sub(freed_total);
        outer_traffic = outer_traffic.saturating_sub(freed_outer);
    }
    phases[1] = began.elapsed();
    let queued = queue.len();
    let (mut traffic_wait_budget, mut traffic_wait_create) = (0u64, 0u64);
    let mut retro_ready = crate::copy_budget::active()
        && crate::copy_budget::retro_slot_ready(Instant::now());
    let mut retro_stats = crate::copy_budget::RetroTickStats::default();
    let retro_gate = if crate::copy_budget::active() {
        crate::copy_budget::retro_gate_ok()
    } else {
        Ok(())
    };
    for (_, _, _, id, net, outer_parked_new, traffic_remote, outer_traffic_flag) in queue {
        let _lap = Lap { at: Instant::now(), id: *id, laps: &laps };
        if outer_parked_new {
            if outer_parked >= PARKED_OUTER_SLOTS { continue; }
            outer_parked += 1;
        }
        let kept = objects().by_id.remove(id);
        if !crate::story::free(m) && kept.as_ref().and_then(|l| l.slot.guid())
            .is_some_and(|g| !crate::direct_car::for_slot(g,puppets::VehicleKey::Manual(*id))
                || !puppets::story_car(m,g)) { continue; }
        // An empty car we shared and no longer know (answered too late): taken
        // off the list. Making it would put a second one on top of the first.
        let mut original=None;
        let mut parked_original=None;
        if kept.is_none() && net.claims_local_parked(me,view.street_session) {
            let claimed = if net.is_traffic_vehicle() {
                crate::traffic_vehicles::claim(m, net.tag, net.model, net.pos)
            } else {
                crate::parked::claim(m, net.tag, net.model, net.pos)
            };
            match claimed {
                crate::parked::Claim::Bound(g)=>parked_original=Some(g),
                crate::parked::Claim::Defer=>continue,
                crate::parked::Claim::Reject=>{client.remove_object(*id);continue;}
            }
        }
        let mut promoted=None;
        if let Some((origin,session,ticket))=net.street && kept.is_none() {
            if net.owner==me && origin==me {
                if view.street_session==Some(session) {
                    original=street_book().claim(session,ticket,net.model).filter(|g|
                        world::model_of(m,*g)==Some(net.model) && player.is_some_and(|p|
                            world::vehicle_of(m,p)==Some(*g) && world::seat_occupant(m,*g,-1)==Some(Some(p))));
                }
                if original.is_none(){
                    // A late grant, reconnect or reused same-model handle must never create a copy.
                    let mut b=street_book();
                    if b.abandoned.is_none_or(|(n,t)|n!=*id || t.elapsed()>Duration::from_secs(2)){
                        b.abandoned=Some((*id,Instant::now())); client.remove_object(*id);
                    }
                    continue;
                }
            } else {
                if !view.object_states.contains_key(id){continue}
                let declared=view.states.get(&origin).is_some_and(|(s,t)|t.elapsed()<Duration::from_secs(2)
                    && s.seat_parent==*id && s.vehicle==net.model && s.seat==-1
                    && s.flags & (larp_net::flags::IN_VEHICLE|larp_net::flags::DRIVER)==(larp_net::flags::IN_VEHICLE|larp_net::flags::DRIVER));
                // Transfer the explicit driver's confirmed occupied private handle, or its one
                // outstanding creation ticket. Never issue a parallel create or eject a local rider.
                match puppets::promote_driver_car(m,origin,*id,net.model,declared) {
                    Ok(slot)=>promoted=slot,Err(())=>continue
                }
            }
        }
        let mut l = kept.unwrap_or_else(|| {
            // One we shared ourselves is already here.
            let own = original.or(parked_original);
            let slot = promoted.unwrap_or_else(||own.map_or(Slot::None, |guid| Slot::Have { guid, model: net.model }));
            if manual(net) { spawn_event(m, *id, net.owner == me, 0, net.model); }
            Local { settle: None, slot, last_sent: None, asked_take: None, owner: net.owner, doing: "new", parked: false, parked_native:parked_original.is_some(), street_native:original.is_some(), away: false, room_until: None, unreadable_streak: None, vanish: Default::default(), retro_tried: false, owner_epoch: net.owner_epoch, granted_at: None, steered: None, copied: Default::default(),
                received: Instant::now(), waited: false, unconfirmed: false, queue_notice: false, spot_notice: false, bound: false, blocked_until: None, next_paint_read: Instant::now(), paint_playback: Default::default(),
                looks_sender: Default::default(), looks_receiver: Default::default(), local_sync: Default::default() }
        });
        // Taken by a driver, it is parked no more.
        l.parked = net.tag & larp_net::PARKED_TAG != 0;
        if (l.owner, l.owner_epoch) != (net.owner, net.owner_epoch) {
            l.owner_epoch = net.owner_epoch;
            l.granted_at = Some(Instant::now());
            l.last_sent = None;
            l.steered = None;
            l.settle = None;
            l.unreadable_streak = None;
            m.log(&format!("objects: {id} now #{}'s{}", net.owner, if net.owner == me { " (ours)" } else { "" }));
            if let Some(g) = l.slot.guid() {
                l.copied.stop_horn_and_reset_lights(m, g);
            }
            l.owner = net.owner;
            l.copied = Default::default();
            if net.owner != me {
                l.looks_sender.on_leave_driver_seat();
            }
            l.local_sync.reset();
        }
        // Where it is: the owner's latest state, else where the server last had it.
        let motion = view.object_states.get(id)
            .filter(|(_, at)| use_motion(net.owner == me, l.granted_at, *at));
        let state = motion.map(|(s, _)| *s);
        let (pos, heading) = state.map_or((net.pos, net.heading), |s| (s.pos, s.heading));
        let at = Vector3::new(pos[0], pos[1], pos[2]);
        // Ours that the game itself took away is gone, not to be made again.
        if net.owner == me && (net.street.is_some() || (l.parked && l.parked_native))
            && let Some(g) = l.slot.guid()
            && world::existence(m, g) == Some(false)
        {
            crate::vehicle_lights::forget_vehicle(g);
            client.remove_object(*id);
            continue;
        }
        // Do not put a new network car inside an existing native car. A
        // pre-existing vehicle is not proof of network identity: never bind,
        // delete, or relocate it here. Bound and outstanding requests must
        // continue normally, even with a car at the request position.
        let key = if manual(net) { puppets::VehicleKey::Manual(*id) } else { puppets::VehicleKey::Shared(*id) };
        let owner_driving = driven_by_owner(view, *id, net.owner);
        // A driver who went far in one go (a teleport) left our copy where
        // they set off, empty: a second car for whoever stood there. It goes
        // as their puppet does, and is made again when the car is heard of.
        if net.owner == me {
            l.away = false;
        } else {
            let unheard = motion.map(|(_, at)| at.elapsed());
            let driver_off = here.filter(|_| owner_driving).and_then(|here| view.states.get(&net.owner)
                .map(|(s, at)| here.distance(puppets::by_now(s, at.elapsed()))));
            // Do not admit a new spawn at the last-known departure. A
            // creation already in flight keeps its ticket until resolved.
            if l.away || matches!(l.slot, Slot::None) {
                l.away = suppress_spawn(l.away, gone_far(unheard, driver_off, puppets::SHOWN), unheard);
            } else if gone_far(unheard, driver_off, puppets::SHOWN_KEEP)
                && let Some(g) = l.slot.guid()
                && puppets::car_is_clear(m, g)
            {
                if world::existence(m, g) == Some(true) {
                    l.copied.stop_horn_and_reset_lights(m, g);
                }
                puppets::retire_car(m, g);
                l.slot = Slot::None;
                // The next one is a new car, made for us: nothing is on it yet.
                l.copied = Default::default();
                l.looks_receiver = Default::default();
                l.paint_playback = Default::default();
                (l.street_native, l.parked_native) = (false, false);
                l.away = true;
                m.log(&format!("objects: {id} went far with #{}: our copy is taken away", net.owner));
            }
            if l.away {
                l.doing = "far off with its driver";
                objects().by_id.insert(*id, l);
                continue;
            }
        }
        let background = !manual(net) && net.street.is_none() && !owner_driving;
        let hold_applies = background && !remote_occupant_alive(view, *id);
        if !hold_applies {
            l.room_until = None;
        } else if room_hold_active(l.slot, l.room_until, now, hold_applies) {
            l.doing = "taken away to make room for a player's car";
            objects().by_id.insert(*id, l);
            continue;
        }
        // Remote background copy vanish recovery (design 2.3): staggered
        // existence check (~1 round/s, or at once after 2 coords read failures)
        // plus 5 s -> 30 s per-object respawn cooldown. Never sends remove_object.
        let remote_bg = net.owner != me && background && !l.street_native && !l.parked_native;
        let bg_kind = if net.is_traffic_vehicle() {
            "traffic"
        } else if l.parked {
            "parked"
        } else {
            "shared"
        };
        if remote_bg && matches!(l.slot, Slot::None) && l.vanish.on_cooldown(now) {
            l.doing = "vanish cooldown";
            objects().by_id.insert(*id, l);
            continue;
        }
        if remote_bg && let Some(g) = l.slot.guid()
            && (crate::copy_budget::active() || crate::copy_budget::is_converted(g))
        {
            if l.vanish.coords_read_due(now) {
                l.vanish.note_coords(game::coords(m, g));
            }
            if l.vanish.check_due(*id, now) && world::existence(m, g) == Some(false) {
                let raw_pop = if crate::copy_budget::is_converted(g) {
                    Some(6)
                } else {
                    None
                };
                let dist = here.zip(l.vanish.last_pos).map(|(a, b)| a.distance(b));
                if traffic_remote && slot_uses_traffic_budget(l.slot) {
                    total_traffic = total_traffic.saturating_sub(1);
                    if outer_traffic_flag { outer_traffic = outer_traffic.saturating_sub(1); }
                }
                crate::vehicle_lights::forget_vehicle(g);
                crate::far_cars::forget(m, g);
                let _ = crate::copy_budget::release_converted(
                    m,
                    g,
                    "vanished",
                    crate::copy_budget::ReleaseAction::AlreadyGone,
                );
                l.slot = Slot::None;
                l.copied = Default::default();
                l.looks_receiver = Default::default();
                l.paint_playback = Default::default();
                l.vanish.record_vanish(now);
                crate::copy_budget::note_vanished(m, bg_kind, dist, raw_pop);
                l.doing = "vanished (cooldown)";
                objects().by_id.insert(*id, l);
                continue;
            }
        }
        // Only a fresh, relative request. Explicit race grids, transfers,
        // issued tickets and existing cars must never be repositioned.
        let at = if net.auto_place && manual(net) && net.owner_epoch == 0 && !l.bound
            && l.granted_at.is_none() && state.is_none() && matches!(l.slot, Slot::None)
        {
            if net.owner != me || l.blocked_until.is_some_and(|t| Instant::now() < t)
                || !puppets::vehicle_turn_open(key, background) || !world::load_model(m, net.model)
            {
                l.doing = "waiting for initial vehicle placement";
                objects().by_id.insert(*id, l);
                continue;
            }
            let Some(spot) = player.and_then(|p| spawn_place::place(m, p, net.model, at, heading)) else {
                l.blocked_until = Some(Instant::now() + Duration::from_millis(300));
                l.doing = "waiting for model bounds or ground";
                if !l.waited && l.received.elapsed() >= SPAWN_NOTICE {
                    crate::ui::notify(m, &format!("FasterMP: waiting for safe ground for car #{id}."), 5400);
                    l.waited = true;
                }
                objects().by_id.insert(*id, l);
                continue;
            };
            spot
        } else { at };
        // Its spot is searched only when it may be asked for now
        // (puppets::vehicle_turn_open): drive_slot turns it away otherwise.
        if matches!(l.slot, Slot::None) && crate::low_fps::span("car_gate", || puppets::vehicle_turn_open(key, background)) {
            let now = Instant::now();
            let waiting = l.blocked_until.is_some_and(|until| now < until);
            if waiting || world::closest_vehicle(m, at, 2.5, 0).is_some_and(|g| {
                game::coords(m, g).is_some_and(|c| spawn_overlap(c, at))
            }) {
                if !waiting { l.blocked_until = Some(now + Duration::from_millis(350)); }
                l.doing = "waiting for occupied spawn position";
                if manual(net) && !l.bound && !l.spot_notice && l.received.elapsed() >= SPAWN_NOTICE {
                    spawn_event(m, *id, net.owner == me, 4, net.model);
                    l.spot_notice = true;
                    if net.owner == me {
                        crate::ui::notify(m, &format!("FasterMP: the local spawn spot for car #{id} is occupied."), 5400);
                    }
                    l.waited = true;
                }
                objects().by_id.insert(*id, l);
                continue;
            }
            l.blocked_until = None;
        }
        l.copied.far_tier = (net.owner != me && !l.street_native && !l.parked_native
            && view.players.contains_key(&net.owner)).then_some((net.owner,
            if owner_driving { crate::far_cars::Tier::Driven } else { crate::far_cars::Tier::Traffic }));
        if l.copied.far_tier.is_none() && let Some(car) = l.slot.guid() {
            crate::far_cars::forget(m, car);
        }
        // Apply receiver traffic copy caps AFTER hold, away, and blocked/overlap
        // checks so blocked/held/failed slots cannot waste or bypass the 32/8 budget.
        let had_budget_slot = slot_uses_traffic_budget(l.slot);
        if traffic_remote && traffic_budget_full(l.slot, outer_traffic_flag, total_traffic, outer_traffic) {
            l.doing = "waiting for traffic copy budget";
            traffic_wait_budget += 1;
            objects().by_id.insert(*id, l);
            continue;
        }
        let had_guid = l.slot.guid().is_some();
        let prior_pop = match l.slot {
            Slot::Have { guid, .. } | Slot::VerifyVehicle { guid, .. }
                if crate::copy_budget::is_converted(guid) => Some(6),
            _ => None,
        };
        let outcome = crate::low_fps::span("car_slot", || puppets::drive_slot_checked(m, &mut l.slot, Some(key), net.model, at, heading, None, background));
        if traffic_remote {
            let has_budget_slot = slot_uses_traffic_budget(l.slot);
            if !had_budget_slot && has_budget_slot {
                total_traffic += 1;
                if outer_traffic_flag { outer_traffic += 1; }
            } else if had_budget_slot && !has_budget_slot {
                total_traffic = total_traffic.saturating_sub(1);
                if outer_traffic_flag { outer_traffic = outer_traffic.saturating_sub(1); }
            }
            if l.slot.guid().is_none() { traffic_wait_create += 1; }
        }
        if remote_bg && let puppets::DriveOutcome::ConfirmedGone(old_g) = outcome
            && (crate::copy_budget::active() || prior_pop.is_some())
        {
            let dist = here.zip(l.vanish.last_pos).map(|(a, b)| a.distance(b));
            crate::vehicle_lights::forget_vehicle(old_g);
            crate::far_cars::forget(m, old_g);
            let _ = crate::copy_budget::release_converted(
                m,
                old_g,
                "vanished",
                crate::copy_budget::ReleaseAction::AlreadyGone,
            );
            l.copied = Default::default();
            l.looks_receiver = Default::default();
            l.paint_playback = Default::default();
            l.vanish.record_vanish(now);
            crate::copy_budget::note_vanished(m, bg_kind, dist, prior_pop);
            l.doing = "vanished (cooldown)";
            objects().by_id.insert(*id, l);
            continue;
        }
        if !had_guid && l.slot.guid().is_some() {
            l.vanish.clear_after_recreate();
            l.retro_tried = false;
        }
        let Some(veh) = l.slot.guid() else {
            l.settle = None;
            if manual(net) && !l.bound
                && let Some(text) = queue_notice(*id, l.slot, net.owner == me, &mut l.queue_notice)
            {
                crate::ui::notify(m, &text, 6500);
            }
            let held = matches!(l.slot, Slot::HeldVehicle { .. });
            l.doing = if held { "creation could not be confirmed" } else { "waiting for local creation" };
            if manual(net) && !l.bound && ((held && !l.unconfirmed)
                || (!held && !l.queue_notice && !l.waited && l.received.elapsed() >= SPAWN_NOTICE)) {
                spawn_event(m, *id, net.owner == me, if held { 3 } else { 2 }, net.model);
                // Why it waits, to tell the budget from the game (counts only).
                crate::stats::event(format!("ev=carspawn_why id={id} own={} slot={} turn={}", u8::from(net.owner == me),
                    slot_name(l.slot), puppets::vehicle_turn_why(key, background)));
                if net.owner == me {
                    crate::ui::notify(m, &if held { format!("FasterMP: local creation of car #{id} could not be confirmed.") }
                        else { format!("FasterMP: waiting for car #{id} to appear locally.") }, 5400);
                }
                if held { l.unconfirmed = true; } else { l.waited = true; }
            }
            objects().by_id.insert(*id, l);
            continue;
        };
        if !had_guid && net.owner != me && net.is_traffic_vehicle() {
            crate::traffic_vehicles::note_copy_created();
        }
        if manual(net) && !l.bound {
            spawn_event(m, *id, net.owner == me, 1, net.model);
            if says_ready(net.owner == me, l.waited || l.unconfirmed || l.queue_notice || l.spot_notice) {
                crate::ui::notify(m, &format!("FasterMP: car #{id} is ready locally."), 3000);
            }
            // flight::kind falls back to Ground on an unanswered query.
            // Require all three negatives before touching a newly bound model.
            use larp_mod_api::{Args, natives as n};
            if (first_owner(net.owner == me, net.owner_epoch, state.is_some())
                    || copy_settles(net.owner == me, state.as_ref().map(|s| s.speed)))
                && net.street.is_none() && net.model != 0
                && [n::IS_THIS_MODEL_A_HELI, n::IS_THIS_MODEL_A_PLANE, n::IS_THIS_MODEL_A_BOAT]
                    .iter().all(|&q| m.call(q, &Args::new().u64(net.model)).is_some_and(|r| !r.bool()))
                && let Some(initial) = game::coords(m, veh)
            {
                let start = Instant::now();
                l.settle = Some(Settle { car: veh, start, next: start, initial, waking: false });
            }
            l.bound = true;
        }
        if net.owner == me {
            let first = l.granted_at.is_some();
            if first && !reconcile(m, veh, net.model, at, heading) {
                l.doing = "waiting for grant pose";
                objects().by_id.insert(*id, l);
                continue;
            }
            if crate::copy_budget::is_converted(veh) {
                crate::copy_budget::promote_to_pop7(m, veh);
            }
            crate::drive::release(m, veh, false);
            l.copied.stop_horn_and_reset_lights(m, veh);
            l.doing = "ours";
            // Capture on initial ownership only for now. Do not overwrite the
            // retained owner appearance with a newly generated local copy.
            let now = Instant::now();
            let active_driver = player.is_some_and(|p| {
                crate::low_fps::span("car_vehicle", || world::vehicle_of(m, p)) == Some(veh) && crate::low_fps::span("car_seat", || world::seat_of(m, p, veh)) == Some(-1)
            });
            // Work our copy's remote fit still owed (a siren muted by a lightbar
            // it sent) goes with the car into the handover.
            l.looks_sender.carry_owed(l.looks_receiver.take_owed());
            if view.vehicle_looks {
                crate::low_fps::span("car_looks", || crate::vehicle_looks::drive_local(
                    m,
                    client,
                    &mut l.looks_sender,
                    *id,
                    veh,
                    net.model,
                    net.looks.as_ref(),
                    active_driver,
                ));
            } else if let Some(epoch) = net.paint_epoch
                && net.paint.is_none() && l.bound && now >= l.next_paint_read
            {
                l.next_paint_read = now + Duration::from_secs(3);
                if let Some(paint) = crate::vehicle_paint::capture(m, veh, net.model) {
                    client.vehicle_paint(*id, epoch, net.model, paint);
                }
            }
            let driving_here = player.is_some_and(|p| {
                crate::low_fps::span("car_vehicle", || world::vehicle_of(m, p)) == Some(veh) && crate::low_fps::span("car_seat", || world::seat_of(m, p, veh)) == Some(-1)
            });
            let read_switches = |driver_ped: Option<Guid>| crate::low_fps::span("car_switches", || crate::vehicle_lights::VehicleSwitchSample {
                doors: world::open_doors(m, veh),
                engine: world::engine_running(m, veh),
                lights: crate::vehicle_lights::sample_local(m, veh, driver_ped, now),
            });
            let post_exit_sample = if driving_here {
                None
            } else {
                let other_driver = matches!(crate::low_fps::span("car_seat", || world::seat_occupant(m, veh, -1)), Some(Some(_)));
                l.local_sync.poll_post_exit(veh, other_driver, now, || read_switches(None))
            };
            // A parked car standing still says so once a second, unless post-exit grace
            // spotted a door/lights change or scheduled a 250 ms settle tick.
            // Driverless moving traffic sends at 10 Hz when watched (<= 100 m) and
            // 5 Hz beyond 100 m; an owner driving their own traffic car stays at 20 Hz.
            let watched = !net.is_traffic_vehicle()
                || driving_here
                || game::coords(m, veh).is_none_or(|c| view.states.iter().any(|(pid, (s, _))| {
                    *pid != me && c.distance(Vector3::new(s.pos[0], s.pos[1], s.pos[2])) <= 100.0
                }));
            let speed = if l.parked && !driving_here { world::speed(m, veh) } else { 1.0 };
            let every = send_interval(l.parked, net.is_traffic_vehicle(), driving_here, watched, speed);
            let send_due = post_exit_sample.is_some() || l.last_sent.is_none_or(|t| t.elapsed() >= every);
            let on_time = post_exit_sample.is_none() && (every == SEND_EVERY || every == SEND_TRAFFIC_WATCHED);
            // A remote rider can be announced before their ped appears here.
            if net.owner_epoch != 0 { l.settle = None; }
            let remote = l.settle.is_some() && view.states.values().any(|(s, seen)| {
                seen.elapsed() <= Duration::from_secs(2) && s.seat_parent == *id
                    && s.flags & larp_net::flags::IN_VEHICLE != 0
            });
            let waiting_ground = crate::low_fps::span("car_settle", || settling(m, veh, net.model, remote, &mut l.settle, Instant::now()));
            if send_due && !waiting_ground
                && let Some(c) = game::coords(m, veh)
            {
                let switches = post_exit_sample.unwrap_or_else(|| {
                    let sample = read_switches(driving_here.then_some(player).flatten());
                    if driving_here {
                        l.local_sync.note_driver_sample(veh, sample);
                    }
                    sample
                });
                let vel = world::velocity(m, veh);
                let mut s = PlayerState {
                    time: start.elapsed().as_millis() as u32,
                    pos: [c.x, c.y, c.z],
                    heading: world::heading(m, veh).unwrap_or(heading),
                    speed: world::speed(m, veh),
                    velocity: [vel.x, vel.y, vel.z],
                    vehicle: net.model,
                    doors: switches.doors,
                    lights: switches.lights,
                    ..PlayerState::default()
                };
                if switches.engine {
                    s.flags |= larp_net::flags::ENGINE;
                }
                if let Some(r) = world::rotation(m, veh) {
                    (s.pitch, s.roll) = (r.x, r.y);
                    if crate::flight::flies(m, s.vehicle) {
                        s.heading = r.z.rem_euclid(360.0);
                    }
                }
                s.aim = crate::low_fps::span("car_damage", || crate::damage::of(m, veh));
                if driving_here {
                    s.aim[1] = crate::drive::read(m);
                    s.driver_inputs = crate::drive::read_inputs(m, veh, net.model);
                }
                if first {
                    // Even a moving copy must not replace the first verified
                    // pose with its old motion during the sampling calls.
                    s.pos = pos;
                    s.heading = heading;
                    s.speed = 0.;
                    s.velocity = [0.; 3];
                    s.driver_inputs = None;
                    l.granted_at = None;
                }
                let mut o = objects();
                o.seq = o.seq.wrapping_add(1);
                s.seq = o.seq;
                drop(o);
                crate::low_fps::span("car_send", || client.send_object_state(*id, s));
                l.last_sent = Some(if on_time { sent_at(l.last_sent, now, every) } else { now });
            }
        } else {
            // A new copy is set down on the ground before it follows its
            // owner (see `copy_settles`). Someone boarding or the owner
            // moving it ends that at once, as for the owner's own car.
            if l.settle.is_some() {
                let moving = state.as_ref().is_some_and(|s| !s.speed.is_finite() || s.speed.abs() >= 0.3);
                let rider = view.states.values().any(|(s, seen)| {
                    seen.elapsed() <= Duration::from_secs(2) && s.seat_parent == *id
                        && s.flags & larp_net::flags::IN_VEHICLE != 0
                });
                if moving { l.settle = None; }
                if crate::low_fps::span("car_settle", || settling(m, veh, net.model, rider, &mut l.settle, Instant::now())) {
                    l.doing = "copy: setting down on the ground";
                    objects().by_id.insert(*id, l);
                    continue;
                }
            }
            if let Some(looks) = net.looks.as_ref() {
                let priority = manual(net) || net.street.is_some();
                let _ = crate::vehicle_looks::drive_remote(
                    m,
                    &mut l.looks_receiver,
                    *id,
                    net.owner,
                    veh,
                    net.model,
                    looks,
                    priority,
                );
            } else if manual(net) && let Some(paint) = net.paint {
                l.paint_playback.apply(m, veh, net.model, paint);
            }
            if let Some(s) = &state {
                // What we did to it goes to its owner; then it is as theirs.
                if let Some(damage) = crate::damage::taken(m, veh) {
                    let at = [s.pos[0], s.pos[1], s.pos[2]];
                    let mut hit = Impact::hit(0, ImpactKind::Other, damage, 0, at);
                    hit.target = EntityRef::Object(*id);
                    client.impact(hit);
                }
            }
            // Someone else's: in its driver's seat, ask for it; else follow
            // its owner's states.
            let driving = player.is_some_and(|p| crate::low_fps::span("car_vehicle", || world::vehicle_of(m, p)) == Some(veh) && crate::low_fps::span("car_seat", || world::seat_of(m, p, veh)) == Some(-1))
                && !crate::ride::is_remotely_driven(m, view, veh, Some(*id));
            // Gradually convert pre-existing eligible type-7 background copies
            // (both parked and moving) when `copybudget on` is enabled mid-session
            // (3 per tick; same direct_car, ownership, police, occupant, floor, and
            // breaker guards as at creation).
            if crate::copy_budget::active()
                && !l.retro_tried
                && remote_bg
                && !crate::copy_budget::is_converted(veh)
                && l.asked_take.is_none()
            {
                if !crate::direct_car::available() || !crate::direct_car::was_created(veh) {
                    l.retro_tried = true;
                    retro_stats.note_skip(crate::copy_budget::RetroSkip::NotDirectCar);
                } else if crate::vehicle_looks::is_police_model(net.model) {
                    l.retro_tried = true;
                    retro_stats.note_skip(crate::copy_budget::RetroSkip::Police);
                } else if let Err(skip) = retro_gate {
                    // Transient floor or breaker hold: leave retro_tried false so it retries.
                    retro_stats.left += 1;
                    retro_stats.note_skip(skip);
                } else if remote_occupant_alive(view, *id) {
                    retro_stats.left += 1;
                    retro_stats.note_skip(crate::copy_budget::RetroSkip::RemoteOccupied);
                } else if !retro_ready {
                    retro_stats.left += 1;
                } else {
                    let entering_state = if driving {
                        Some(Some(veh))
                    } else if let Some(p) = player {
                        if world::vehicle_of(m, p) == Some(veh) {
                            Some(Some(veh))
                        } else {
                            crate::traffic_vehicles::player_entering_vehicle(m, p)
                        }
                    } else {
                        Some(None)
                    };
                    match entering_state {
                        None => {
                            retro_stats.left += 1;
                            retro_stats.note_skip(crate::copy_budget::RetroSkip::Unreadable);
                        }
                        Some(entering) => {
                            let local_in_or_entering = driving || entering == Some(veh);
                            if local_in_or_entering {
                                // Never auto-convert a car the local player is in or entering,
                                // even if they later leave it.
                                l.retro_tried = true;
                                retro_stats.note_skip(crate::copy_budget::RetroSkip::LocalInOrEntering);
                            } else if crate::copy_budget::should_retro_convert(
                                true,
                                false,
                                l.retro_tried,
                                remote_bg,
                                false,
                                false,
                                false,
                            ) {
                                retro_ready = false;
                                match crate::copy_budget::convert_existing_to_pop6(m, veh) {
                                    Ok(()) => {
                                        l.retro_tried = true;
                                        retro_stats.done += 1;
                                    }
                                    Err(skip @ (crate::copy_budget::RetroSkip::Floor | crate::copy_budget::RetroSkip::Breaker)) => {
                                        retro_stats.left += 1;
                                        retro_stats.note_skip(skip);
                                    }
                                    Err(skip) => {
                                        l.retro_tried = true;
                                        retro_stats.note_skip(skip);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if driving {
                crate::drive::release(m, veh, false);
                l.copied.stop_horn_and_reset_lights(m, veh);
                l.doing = "asked for (we drive it)";
                if l.asked_take.is_none_or(|t| t.elapsed() >= TAKE_EVERY) {
                    client.take(*id);
                    l.asked_take = Some(Instant::now());
                }
                // Promote 6->7 only after ownership confirmation (net.owner == me)
                // so a rejected/abandoned Take cannot strand a remote car at pop 7.
                // Warn (rate-limited) if a player remains driving a type-6 copy.
                if crate::copy_budget::is_converted(veh)
                    && l.asked_take.is_some_and(|t| t.elapsed() >= Duration::from_secs(2))
                    && l.vanish.take_notice_due(now)
                {
                    m.log(&format!("copybudget: local player still driving converted {veh} (object {id}) pending Take confirmation"));
                }
            } else if let Some(far) = far_place(*id, motion.map(|(_, at)| at.elapsed()),
                    view.states.get(&net.owner).map(|(s, at)| (s, at.elapsed())), here)
                && puppets::place_far(m, veh, *id, &far, &mut l.copied)
            {
                l.doing = "far off: moved by its driver's state";
                l.steered = Some(Instant::now());
            } else if let Some(s) = state {
                // Marked as parked, but its owner sits at the wheel: a player's
                // car like any other, not street traffic.
                let standing = l.parked && !owner_driving;
                let slow_window = standing && l.steered.is_some_and(|t| t.elapsed() < Duration::from_millis(500));
                let settled = slow_window && s.speed < 0.3 && l.copied.switches_match(veh, &s) && parked_copy_settled(
                    s.speed, game::coords(m, veh).map(|c| c.distance(at)),
                    world::velocity_read(m, veh).map(|v| v.x.hypot(v.y).hypot(v.z)));
                if !settled {
                    let rtt = view.player_rtt.get(&net.owner).copied();
                    if let Some(doing) = view.object_history.get(id).and_then(|history| {
                        let current: std::collections::VecDeque<_>;
                        let h = if let Some(grant) = l.granted_at {
                            current = history.iter().filter(|(_, t)| *t > grant).copied().collect();
                            if current.len() == history.len() { l.granted_at = None; }
                            &current
                        } else { history };
                        let _damage = crate::damage::observe(Some(veh), view, EntityRef::Object(*id), h);
                        puppets::steer_copy(m, veh, *id, h, rtt, standing, &mut l.copied)
                    }) {
                        l.doing = doing;
                        l.steered = Some(Instant::now());
                    }
                }
            } else {
                l.doing = "parked (no state yet)";
            }
        }
        objects().by_id.insert(*id, l);
    }
    if only.is_none() {
        crate::traffic_vehicles::note_recv_pass(traffic_wait_budget, traffic_wait_create, crate::direct_car::full());
        if crate::background_room::active() {
            let now = Instant::now();
            let waiting = crate::background_room::waiting_count(now);
            let in_flight = crate::background_room::in_flight_count(now);
            crate::background_room::note_pass(waiting, crate::background_room::script_cars_now(), in_flight);
        }
        crate::background_room::maybe_log(m, Instant::now());
        if crate::copy_budget::active() {
            crate::copy_budget::record_retro_tick(m, &retro_stats, Instant::now());
        }
    }
    phases[2] = began.elapsed();
    if phases[2] >= SLOW_TICK {
        static SAID: Mutex<Option<Instant>> = Mutex::new(None);
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if said.is_none_or(|t| t.elapsed() >= Duration::from_secs(2)) {
            *said = Some(Instant::now());
            let mut laps = laps.into_inner();
            laps.sort_unstable_by(|a, b| b.0.cmp(&a.0));
            let o = objects();
            let worst: Vec<String> = laps.iter().take(3).map(|(t, id)| {
                let doing = o.by_id.get(id).map_or("gone", |l| l.doing);
                let whose = view.objects.get(id).map_or(0, |n| n.owner);
                format!("{id}:#{whose}:{}ms:{}", t.as_millis(), doing.replace(' ', "_"))
            }).collect();
            drop(o);
            let ms = |d: Duration| d.as_millis();
            let line = format!(
                "ev=objects_slow ms={} gone={gone_n}/{}ms queue={queued}/{}ms cars={}ms worst={}",
                ms(phases[2]), ms(phases[0]), ms(phases[1] - phases[0]), ms(phases[2] - phases[1]), worst.join(",")
            );
            m.log(&line);
            crate::stats::event(line);
        }
    }
}

/// Another player's damage to one of our shared cars. False when it is not.
pub fn apply(m: &Mod, impact: &Impact) -> bool {
    let EntityRef::Object(id) = impact.target else { return false };
    let Some(car) = objects().by_id.get(&id).filter(|l| l.doing == "ours").and_then(|l| l.slot.guid()) else { return false };
    // Combat dispatch can precede the ordinary object reconciliation pass.
    if !crate::story::free(m) && (!crate::story::active(m)
        || !crate::direct_car::for_slot(car,puppets::VehicleKey::Manual(id))
        || !puppets::story_car(m,car)) { return false; }
    crate::damage::hurt(m, car, impact.damage);
    m.log(&format!("objects: {id} ({car}) took {} damage", impact.damage));
    true
}

pub fn report(view: Option<&View>) -> String {
    let Some(view) = view else { return "not connected".into() };
    let mut o = objects();
    let ours = view.objects.values().filter(|n| view.id == Some(n.owner)).count();
    let mut lines = vec![format!("{} shared objects, {ours} ours", view.objects.len())];
    for (id, n) in ordered_vehicles(&view.objects).filter(|(_, n)| manual(n) || view.id != Some(n.owner)) {
        let here = o.by_id.get_mut(id).map_or("not here yet".to_owned(), |l| {
            let veh = l.slot.guid().map_or("no vehicle".to_owned(), |g| g.to_string());
            format!("{veh}, {}; {}", l.doing, l.copied.report())
        });
        let whose = if view.id == Some(n.owner) { "ours".to_owned() } else { format!("#{}'s", n.owner) };
        lines.push(format!("{id}: {:?} {:x}, {whose}; {here}", n.kind, n.model));
    }
    lines.join("\n")
}


#[cfg(test)]
mod spawn_tests {
    use super::*;
    use larp_net::{NetObject, ObjectKind, PARKED_TAG};

    /// States sent in ten seconds by a game drawing a frame every `frame`.
    fn sent_in_ten_seconds(frame: Duration) -> usize {
        let start = Instant::now();
        let (mut last, mut sent, mut now) = (None::<Instant>, 0, start);
        while now < start + Duration::from_secs(10) {
            if last.is_none_or(|t| now.saturating_duration_since(t) >= SEND_EVERY) {
                last = Some(sent_at(last, now, SEND_EVERY));
                sent += 1;
            }
            now += frame;
        }
        sent
    }

    #[test]
    fn a_car_sends_twenty_states_a_second_whatever_the_frames() {
        for fps in [144.0, 90.0, 72.0, 60.0, 45.0, 30.0, 24.0] {
            let sent = sent_in_ten_seconds(Duration::from_secs_f64(1.0 / fps));
            assert!((198..=201).contains(&sent), "{fps} frames a second: {sent}");
        }
        // Slower than the states themselves: one a frame, never two.
        assert_eq!(sent_in_ten_seconds(Duration::from_millis(100)), 100);
        // After a stall the count starts again: no burst to catch up.
        let start = Instant::now();
        let late = start + Duration::from_millis(400);
        assert_eq!(sent_at(Some(start), late, SEND_EVERY), late);
        assert_eq!(sent_at(None, start, SEND_EVERY), start);
        assert_eq!(sent_at(Some(start), start + Duration::from_millis(66), SEND_EVERY), start + SEND_EVERY);
    }

    #[test]
    fn refuses_overlapping_centers_not_adjacent_spaces_or_decks() {
        let at = Vector3::new(12.0, 15.0, 3.0);
        assert!(spawn_overlap(at, at));
        assert!(spawn_overlap(at, Vector3::new(13.0, 16.0, 3.3)));
        assert!(!spawn_overlap(at, Vector3::new(14.5, 15.0, 3.0)));
        assert!(!spawn_overlap(at, Vector3::new(12.0, 15.0, 6.0)));
    }

    #[test]
    fn make_room_triggers_on_pool_floor_when_room_wanted() {
        assert!(make_room_needed(true, false, true));
        assert!(make_room_needed(true, true, false));
        assert!(!make_room_needed(true, false, false));
        assert!(!make_room_needed(false, true, true));
    }

    #[test]
    fn street_receipts_never_rebind_same_model_after_vehicle_exit_or_reconnect() {
        let mut b=super::StreetBook::default(); let car=larp_mod_api::Guid{high:1,low:8}; let next=larp_mod_api::Guid{high:2,low:8};
        assert_eq!(b.request(5,car,17),Some((1,true)));
        assert_eq!(b.request(5,car,17),Some((1,false)));
        assert_eq!(b.claim(5,1,17),Some(car)); assert_eq!(b.claim(5,1,18),None);
        assert_eq!(b.request(5,next,17),Some((2,true)));assert_eq!(b.claim(5,1,17),None);
        b.active=None; assert_eq!(b.claim(5,2,17),None);
        assert_eq!(b.request(6,car,17),Some((1,true)));assert_eq!(b.claim(5,1,17),None);
    }
    #[test]
    fn manual_vehicles_run_before_parked_traffic() {
        let entry = |id, kind, tag| NetObject { auto_place: false, id, kind, tag, owner: 1, model: 123,
            pos: [0.0; 3], heading: 0.0, parked_source:None,street:None, paint_epoch: None, paint: None, owner_epoch: 0, looks: None };
        let objects: larp_net::sharded::ShardedMap<_> = [
            (1, entry(1, ObjectKind::Vehicle, PARKED_TAG | 1)),
            (2, entry(2, ObjectKind::Ped, 0)),
            (3, entry(3, ObjectKind::Vehicle, 0)),
            (4, entry(4, ObjectKind::Vehicle, 0)),
            (5, entry(5, ObjectKind::Vehicle, PARKED_TAG | 2)),
        ].into_iter().collect();
        for only in [None, Some(1), Some(2), Some(4), Some(999)] {
            let expected: Vec<_> = ordered_vehicles(&objects)
                .filter(|(id, _)| only.is_none_or(|k| k == **id)).map(|(id, _)| *id).collect();
            assert_eq!(tick_vehicles(&objects, only).map(|(id, _)| *id).collect::<Vec<_>>(), expected);
        }
        assert_eq!(ordered_vehicles(&objects).map(|(id, _)| *id).collect::<Vec<_>>(), [3, 4, 1, 5]);
    }

    #[test]
    fn traffic_vehicles_share_ambient_distance_ordering_and_have_outer_cap() {
        let make = |tag| NetObject {
            auto_place: false, id: 1, kind: ObjectKind::Vehicle, tag, owner: 2, model: 123,
            pos: [0.0; 3], heading: 0.0, parked_source: None, street: None, paint_epoch: None,
            paint: None, owner_epoch: 0, looks: None,
        };
        let parked = make(PARKED_TAG | 1);
        let traffic = make(PARKED_TAG | larp_net::TRAFFIC_TAG | 1);
        let manual_car = make(0);

        // Both parked and traffic are ambient priority 2 so distance orders them together;
        // each has its own outer-ring flag beyond PARKED_INNER (160 m).
        assert_eq!(queue_kind(&parked, false, true, Some(220.0)), QueueKind { priority: 2, ambient: true, traffic: false, outer_parked: true, outer_traffic: false });
        assert_eq!(queue_kind(&parked, false, true, Some(100.0)), QueueKind { priority: 2, ambient: true, traffic: false, outer_parked: false, outer_traffic: false });
        assert_eq!(queue_kind(&traffic, false, true, Some(220.0)), QueueKind { priority: 2, ambient: true, traffic: true, outer_parked: false, outer_traffic: true });
        assert_eq!(queue_kind(&traffic, false, true, Some(100.0)), QueueKind { priority: 2, ambient: true, traffic: true, outer_parked: false, outer_traffic: false });
        assert_eq!(queue_kind(&traffic, true, true, Some(220.0)), QueueKind { priority: 1, ambient: false, traffic: false, outer_parked: false, outer_traffic: false });
        assert_eq!(queue_kind(&manual_car, false, true, Some(220.0)), QueueKind { priority: 0, ambient: false, traffic: false, outer_parked: false, outer_traffic: false });

        // A distant traffic copy (220 m) must never sort ahead of a nearer parked (80 m) or traffic (100 m) copy.
        let mut entries = [
            (queue_kind(&traffic, false, true, Some(220.0)).priority, 220.0_f32, "far_traffic"),
            (queue_kind(&parked, false, true, Some(80.0)).priority, 80.0_f32, "near_parked"),
            (queue_kind(&traffic, false, true, Some(100.0)).priority, 100.0_f32, "near_traffic"),
        ];
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        assert_eq!(entries.map(|e| e.2), ["near_parked", "near_traffic", "far_traffic"]);
    }

    #[test]
    fn traffic_budget_evicts_farthest_only_when_full_and_much_nearer() {
        // Under cap: no evictions.
        assert!(traffic_budget_evictions(10, vec![(240.0, 1)], vec![30.0], TRAFFIC_COPIES_MAX, TRAFFIC_EVICT_MARGIN, ROOM_AT_ONCE).is_empty());

        // Full, waiting car within margin (200 + 40 >= 230): no thrashing eviction.
        assert!(traffic_budget_evictions(
            TRAFFIC_COPIES_MAX,
            vec![(230.0, 1), (180.0, 2)],
            vec![200.0],
            TRAFFIC_COPIES_MAX,
            TRAFFIC_EVICT_MARGIN,
            ROOM_AT_ONCE,
        ).is_empty());

        // Full, much nearer cars waiting: farthest active traffic copies give way first, up to max_evict.
        assert_eq!(
            traffic_budget_evictions(
                TRAFFIC_COPIES_MAX,
                vec![(120.0, 1), (245.0, 2), (210.0, 3), (230.0, 4)],
                vec![40.0, 50.0],
                TRAFFIC_COPIES_MAX,
                TRAFFIC_EVICT_MARGIN,
                ROOM_AT_ONCE,
            ),
            vec![2, 4],
        );

        // Outer-ring cap full: much nearer outer car displaces farthest outer copy.
        assert_eq!(
            traffic_budget_evictions(
                TRAFFIC_OUTER_SLOTS,
                vec![(185.0, 10), (245.0, 11)],
                vec![170.0],
                TRAFFIC_OUTER_SLOTS,
                TRAFFIC_EVICT_MARGIN,
                ROOM_AT_ONCE,
            ),
            vec![11],
        );

        // Unreadable (INFINITY/NaN) and protected near (< 20 m) copies are NEVER evicted.
        assert!(traffic_budget_evictions(
            TRAFFIC_COPIES_MAX,
            vec![(f32::INFINITY, 1), (f32::NAN, 2), (19.5, 3)],
            vec![5.0],
            TRAFFIC_COPIES_MAX,
            TRAFFIC_EVICT_MARGIN,
            ROOM_AT_ONCE,
        ).is_empty());
    }

    #[test]
    fn traffic_eviction_protects_occupied_entering_near_and_unreadable_copies() {
        // Safe distant copy returns the nearer of local and network distance.
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(180.0), Some(175.0)), Some(175.0));
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(25.0), Some(150.0)), Some(25.0));
        // Protected: owner driving, remote occupant in any seat, local occupant, entering.
        assert_eq!(evictable_traffic_copy(true, false, true, false, Some(180.0), Some(175.0)), None);
        assert_eq!(evictable_traffic_copy(false, true, true, false, Some(180.0), Some(175.0)), None);
        assert_eq!(evictable_traffic_copy(false, false, false, false, Some(180.0), Some(175.0)), None);
        assert_eq!(evictable_traffic_copy(false, false, true, true, Some(180.0), Some(175.0)), None);
        // Protected: within 20 m (either local or network distance) or unreadable position.
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(19.9), Some(175.0)), None);
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(180.0), Some(19.9)), None);
        assert_eq!(evictable_traffic_copy(false, false, true, false, None, Some(175.0)), None);
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(180.0), None), None);
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(f32::NAN), Some(175.0)), None);
        assert_eq!(evictable_traffic_copy(false, false, true, false, Some(180.0), Some(f32::INFINITY)), None);
    }

    #[test]
    fn traffic_budget_waits_only_new_copies_and_counts_what_make_room_frees() {
        let now = Instant::now();
        let have = Slot::Have { guid: Guid::NONE, model: 1 };
        // A copy that already has a car is never stopped by the caps.
        assert!(!traffic_budget_full(have, true, TRAFFIC_COPIES_MAX, TRAFFIC_OUTER_SLOTS));
        // A new one waits at 32 total, or at 8 beyond the inner ring.
        assert!(traffic_budget_full(Slot::None, false, TRAFFIC_COPIES_MAX, 0));
        assert!(traffic_budget_full(Slot::Failed { since: now }, true, 0, TRAFFIC_OUTER_SLOTS));
        assert!(!traffic_budget_full(Slot::None, false, TRAFFIC_COPIES_MAX - 1, TRAFFIC_OUTER_SLOTS));
        assert!(!traffic_budget_full(Slot::HeldVehicle { model: 1 }, true, 0, TRAFFIC_OUTER_SLOTS - 1));

        // make_room subtracts exactly what run counted for the copy.
        let traffic_outer = QueueKind { priority: 2, ambient: true, traffic: true, outer_parked: false, outer_traffic: true };
        let traffic_inner = QueueKind { outer_traffic: false, ..traffic_outer };
        let parked = QueueKind { traffic: false, outer_traffic: false, ..traffic_outer };
        assert_eq!(counted_traffic(traffic_outer, true, have), (1, 1));
        assert_eq!(counted_traffic(traffic_inner, true, have), (1, 0));
        assert_eq!(counted_traffic(traffic_outer, false, have), (0, 0));
        assert_eq!(counted_traffic(parked, true, have), (0, 0));
        assert_eq!(counted_traffic(traffic_outer, true, Slot::None), (0, 0));
    }

    #[test]
    fn traffic_budget_counts_only_live_or_creating_slots() {
        let now = Instant::now();
        assert!(slot_uses_traffic_budget(Slot::Have { guid: Guid::NONE, model: 1 }));
        assert!(slot_uses_traffic_budget(Slot::Asked { model: 1, at: Vector3::default(), before: None, since: now }));
        assert!(slot_uses_traffic_budget(Slot::VerifyVehicle { guid: Guid::NONE, model: 1, next: now }));
        assert!(!slot_uses_traffic_budget(Slot::None));
        assert!(!slot_uses_traffic_budget(Slot::Failed { since: now }));
        assert!(!slot_uses_traffic_budget(Slot::NotQueued { since: now }));
        assert!(!slot_uses_traffic_budget(Slot::HeldVehicle { model: 1 }));
    }

    #[test]
    fn traffic_send_rate_uses_10hz_watched_5hz_unwatched_and_20hz_when_owner_drives() {
        // Watched moving traffic car (empty): 10 Hz (100 ms).
        assert_eq!(send_interval(true, true, false, true, 12.0), Duration::from_millis(100));
        // Unwatched moving traffic car (> 100 m): 5 Hz (200 ms).
        assert_eq!(send_interval(true, true, false, false, 12.0), Duration::from_millis(200));
        // Owner driving their own traffic car (even beyond 100 m or stopped): full 20 Hz (50 ms).
        assert_eq!(send_interval(true, true, true, false, 12.0), SEND_EVERY);
        assert_eq!(send_interval(true, true, true, false, 0.0), SEND_EVERY);
        // Stopped empty parked/traffic car: 1 Hz.
        assert_eq!(send_interval(true, true, false, true, 0.0), Duration::from_secs(1));
        assert_eq!(send_interval(true, false, false, true, 0.0), Duration::from_secs(1));
        // Regular non-traffic car: 20 Hz.
        assert_eq!(send_interval(false, false, false, false, 12.0), SEND_EVERY);
    }

    #[test]
    fn room_hold_exempts_non_background_and_boarded_copies() {
        let now = Instant::now();
        let until = Some(now + ROOM_HOLD);
        let have = Slot::Have { guid: Guid::NONE, model: 1 };
        // Background copy with no slot stays held until ROOM_HOLD expires.
        assert!(room_hold_active(Slot::None, until, now, true));
        assert!(!room_hold_active(Slot::None, until, now + ROOM_HOLD, true));
        // Once a player boards, drives, or claims it (hold_applies=false), it is exempt immediately.
        assert!(!room_hold_active(Slot::None, until, now, false));
        // A copy that already has a slot is not held.
        assert!(!room_hold_active(have, until, now, true));
        assert!(!room_hold_active(Slot::None, None, now, true));
    }

    #[test]
    fn remote_occupant_stays_protected_for_full_puppet_lifetime() {
        let seated = PlayerState {
            seat_parent: 42,
            seat: 0,
            flags: larp_net::flags::IN_VEHICLE,
            ..Default::default()
        };
        assert!(remote_occupant_in(&seated, Duration::from_secs(1), 42));
        assert!(remote_occupant_in(&seated, Duration::from_secs(5), 42));
        assert!(remote_occupant_in(&seated, puppets::PLAYER_STALE_RETIRE, 42));
        assert!(!remote_occupant_in(&seated, puppets::PLAYER_STALE_RETIRE + Duration::from_millis(1), 42));
        assert!(!remote_occupant_in(&seated, Duration::from_secs(1), 43));
        // Driver flag alone also protects.
        let driver = PlayerState { seat_parent: 42, seat: larp_net::NO_SEAT, flags: larp_net::flags::DRIVER, ..Default::default() };
        assert!(remote_occupant_in(&driver, Duration::from_secs(3), 42));
        // On-foot player does not protect.
        assert!(!remote_occupant_in(&PlayerState::default(), Duration::from_millis(10), 42));
    }

    #[test]
    fn eviction_guard_fails_closed_on_seats_and_attachment() {
        // Clear, all seats confirmed empty, confirmed unattached, no trailer.
        assert!(eviction_guard_allows(true, Some(true), Some(false), Some(false)));
        // Unread trailer check does not deadlock eviction (native unverified in-game).
        assert!(eviction_guard_allows(true, Some(true), Some(false), None));
        // Refuses local occupant, occupied or unreadable seats, attached or unreadable attachment, towing trailer.
        assert!(!eviction_guard_allows(false, Some(true), Some(false), Some(false)));
        assert!(!eviction_guard_allows(true, Some(false), Some(false), Some(false)));
        assert!(!eviction_guard_allows(true, None, Some(false), Some(false)));
        assert!(!eviction_guard_allows(true, Some(true), Some(true), Some(false)));
        assert!(!eviction_guard_allows(true, Some(true), None, Some(false)));
        assert!(!eviction_guard_allows(true, Some(true), Some(false), Some(true)));
    }

    #[test]
    fn unreadable_eviction_fallback_requires_continuous_timeout_and_never_overrides_definite_blocks() {
        let t0 = Instant::now();
        let mut streak = None;

        // First unreadable check starts the streak and refuses.
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut streak, t0),
            EvictCheck::RefusedSeatsUnreadable
        );
        assert_eq!(streak, Some(UnreadableStreak { since: t0, last: t0 }));

        // Continuous unreadable observations every 1 s reach eviction at 30 s.
        for sec in 1..30 {
            let t = t0 + Duration::from_secs(sec);
            assert_eq!(
                eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut streak, t),
                EvictCheck::RefusedSeatsUnreadable
            );
            assert_eq!(streak, Some(UnreadableStreak { since: t0, last: t }));
        }
        let after = t0 + UNREADABLE_EVICT_AFTER;
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut streak, after),
            EvictCheck::ClearUnreadable {
                seats_unreadable: true,
                attach_unreadable: false,
                unreadable_for: UNREADABLE_EVICT_AFTER,
            }
        );

        // A gap larger than UNREADABLE_MAX_GAP (3 s) restarts the streak instead
        // of evicting on two isolated reads 31 s apart.
        let mut gapped = Some(UnreadableStreak { since: t0, last: t0 });
        let t_gap = t0 + UNREADABLE_MAX_GAP + Duration::from_millis(1);
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut gapped, t_gap),
            EvictCheck::RefusedSeatsUnreadable
        );
        assert_eq!(gapped, Some(UnreadableStreak { since: t_gap, last: t_gap }));
        let mut big_gap = Some(UnreadableStreak { since: t0, last: t0 });
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut big_gap, after),
            EvictCheck::RefusedSeatsUnreadable
        );
        assert_eq!(big_gap, Some(UnreadableStreak { since: after, last: after }));

        // Attachment unreadable also works after a continuous 30 s streak.
        let mut a_streak = None;
        for sec in 0..30 {
            let t = t0 + Duration::from_secs(sec);
            assert_eq!(
                eviction_guard_decision(true, Some(true), None, None, || true, &mut a_streak, t),
                EvictCheck::RefusedAttachUnreadable
            );
        }
        assert_eq!(
            eviction_guard_decision(true, Some(true), None, None, || true, &mut a_streak, after),
            EvictCheck::ClearUnreadable {
                seats_unreadable: false,
                attach_unreadable: true,
                unreadable_for: UNREADABLE_EVICT_AFTER,
            }
        );

        // Both unreadable reports both flags.
        let mut b_streak = None;
        for sec in 0..30 {
            let t = t0 + Duration::from_secs(sec);
            assert_eq!(
                eviction_guard_decision(true, None, None, None, || true, &mut b_streak, t),
                EvictCheck::RefusedSeatsUnreadable
            );
        }
        assert_eq!(
            eviction_guard_decision(true, None, None, None, || true, &mut b_streak, after),
            EvictCheck::ClearUnreadable {
                seats_unreadable: true,
                attach_unreadable: true,
                unreadable_for: UNREADABLE_EVICT_AFTER,
            }
        );

        // Definite occupied / attached / towing / local occupant ALWAYS block and reset the streak.
        for (local_clear, seats, attached, trailer, expected) in [
            (false, None, None, None, EvictCheck::RefusedLocal),
            (true, Some(false), None, None, EvictCheck::RefusedSeatsOccupied),
            (true, None, Some(true), None, EvictCheck::RefusedAttached),
            (true, None, None, Some(true), EvictCheck::RefusedAttached),
            (true, Some(true), None, Some(true), EvictCheck::RefusedAttached),
        ] {
            let mut s = Some(UnreadableStreak { since: t0, last: after - Duration::from_secs(1) });
            assert_eq!(
                eviction_guard_decision(local_clear, seats, attached, trailer, || true, &mut s, after),
                expected
            );
            assert_eq!(s, None, "definite block must reset unreadable streak");
        }

        // Any successful clear read resets the streak and skips the lazy fallback closure.
        let mut s = Some(UnreadableStreak { since: t0, last: t0 + Duration::from_secs(28) });
        assert_eq!(
            eviction_guard_decision(
                true,
                Some(true),
                Some(false),
                Some(false),
                || panic!("fallback predicate must not run on clear read"),
                &mut s,
                t0 + Duration::from_secs(29),
            ),
            EvictCheck::Clear
        );
        assert_eq!(s, None);

        // fallback_ok flipping true -> false -> true resets the streak and needs a fresh 30 s.
        let mut flip = None;
        for sec in 0..20 {
            let t = t0 + Duration::from_secs(sec);
            assert_eq!(
                eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut flip, t),
                EvictCheck::RefusedSeatsUnreadable
            );
        }
        let t_off = t0 + Duration::from_secs(20);
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || false, &mut flip, t_off),
            EvictCheck::RefusedSeatsUnreadable
        );
        assert_eq!(flip, None);
        let t_on = t0 + Duration::from_secs(21);
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut flip, t_on),
            EvictCheck::RefusedSeatsUnreadable
        );
        assert_eq!(flip, Some(UnreadableStreak { since: t_on, last: t_on }));
        for sec in 22..51 {
            let t = t0 + Duration::from_secs(sec);
            assert_eq!(
                eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut flip, t),
                EvictCheck::RefusedSeatsUnreadable
            );
        }
        assert_eq!(
            eviction_guard_decision(true, None, Some(false), Some(false), || true, &mut flip, t_on + UNREADABLE_EVICT_AFTER),
            EvictCheck::ClearUnreadable {
                seats_unreadable: true,
                attach_unreadable: false,
                unreadable_for: UNREADABLE_EVICT_AFTER,
            }
        );
    }

    #[test]
    fn unreadable_fallback_eligibility_rejects_traffic_police_and_near_copies() {
        let far = Some(crate::background_room::CORE + 0.1);
        let at_core = Some(crate::background_room::CORE);
        assert!(unreadable_fallback_eligible(true, false, Some(false), false, false, false, far, far));
        assert!(!unreadable_fallback_eligible(false, false, Some(false), false, false, false, far, far), "traffic");
        assert!(!unreadable_fallback_eligible(true, true, Some(false), false, false, false, far, far), "police");
        assert!(!unreadable_fallback_eligible(true, false, Some(true), false, false, false, far, far), "siren on");
        assert!(!unreadable_fallback_eligible(true, false, None, false, false, false, far, far), "siren unreadable");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), true, false, false, far, far), "owner driving");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, true, false, far, far), "remote occ");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, true, far, far), "entering");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, at_core, far), "local<=100m");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, far, at_core), "net<=100m");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, None, far), "no local d");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, far, None), "no net d");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, Some(f32::INFINITY), far), "inf local d");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, far, Some(f32::NAN)), "nan net d");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, Some(-10.0), far), "neg local d");
        assert!(!unreadable_fallback_eligible(true, false, Some(false), false, false, false, far, Some(-10.0)), "neg net d");
        assert!(!crate::vehicle_looks::is_police_model(0x4b07_db89_65f3_9ab4));
        assert!(crate::vehicle_looks::is_police_model(0xab8a_9425_d879_b1c4));
        assert!(crate::vehicle_looks::is_police_model(0xbf0a_70c5_2349_c98f));
        assert!(crate::vehicle_looks::is_police_model(0x006f_b871_5d52_8cae));
        assert!(crate::vehicle_looks::is_police_model(0xe72c_8698_3fef_4c16));
    }
}
