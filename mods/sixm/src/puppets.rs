//! Phase 2: other players as peds of this game ("puppets").
//!
//! Every remote player with a state gets a ped, spawned the way `spawn`
//! spawns (asked, then found by place and model), kept obedient, and steered
//! [`DELAY`] behind the newest state: states are played back on the sender's
//! clock ([`PlayerState::time`]), between the two around that moment, so the
//! 20 Hz states make smooth movement. On foot a puppet walks, runs or
//! sprints to where it should be (`TASK_GO_STRAIGHT_TO_COORD`, aimed ahead
//! so it keeps moving); too far off it is put there. In a vehicle the
//! puppet gets one of the same model, sits in the driver's seat, and the
//! vehicle is pushed by velocity (the driver's, plus what closes the gap):
//! vehicles are synced by their driver. A puppet vehicle stops for anyone on
//! foot in its way and is never put in place onto someone.
//!
//! Phase 3: a puppet has its player's health, so the game fights it as it
//! would anyone; what the player takes off it is a hit on its player, which
//! [`tick`] returns, and it is put back to its player's health. A puppet dies when its player's state
//! says [`flags::DEAD`] and is made again when it stops saying so. A player
//! driving a shared object ([`crate::objects`]) sits in that object's
//! vehicle here instead of a puppet vehicle of its own.
//!
//! Replication (`REPLICATION.md`): the game decides every hit on a puppet
//! (who, with what weapon, on what bone); [`tick`] passes each on as an
//! [`Impact`] for the puppet's player, whose game applies it through the same
//! path (`APPLY_DAMAGE_TO_PED` with that weapon, bone and our puppet as the
//! source, which queues the game's own damage event, so the game plays its
//! own reaction). The puppet's local reaction plays for [`IMPACT_HOLD`] (not
//! steered); it is not steered either while its player's state says
//! [`flags::RAGDOLL`].
//!
//! Phase C: clones of shared NPCs ([`larp_net::ObjectKind::Ped`] objects of
//! another game's, see [`crate::npcs`]) are puppets too, by object id
//! ([`tick_npcs`]): steered along their owner's states, fought as anyone,
//! their hits passed on as impacts on the object.

use std::collections::{BTreeMap, VecDeque};
#[path = "vehicle_binding.rs"]
mod vehicle_binding;
use vehicle_binding::Choice;
use std::sync::Mutex;
#[path="ped_identity.rs"] pub(crate) mod ped_identity;
#[path="ped_request.rs"] mod ped_request;
#[path="ped_admission.rs"] pub(crate) mod ped_admission;
#[path="model_swap.rs"] mod model_swap;
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, Vector3, game};
use larp_net::{EntityRef, Impact, ImpactKind, ObjectKind, PlayerState, View, flags};

use crate::world;

/// How far behind the newest state puppets play.
pub const DELAY: Duration = Duration::from_millis(100);
/// How far past the newest state a puppet goes on (when states stop coming).
const EXTRAPOLATE: f64 = 0.4;
/// Without a fresh state, stop updating an existing nearby replica before
/// retiring it. A brief packet gap should not force another engine ped spawn.
const STALE: Duration = Duration::from_secs(3);
const PLAYER_STALE_RETIRE: Duration = Duration::from_secs(10);
const PED_ABSENCE_GRACE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayerFreshness { Update, Hold, Retire }

fn player_freshness(far: bool, age: Duration) -> PlayerFreshness {
    if far || age > PLAYER_STALE_RETIRE {
        PlayerFreshness::Retire
    } else if age > STALE {
        PlayerFreshness::Hold
    } else {
        PlayerFreshness::Update
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlayerPedPresence { Present, Wait, Gone }

fn player_ped_presence(
    missing_since: &mut Option<Instant>,
    now: Instant,
    exists: Option<bool>,
) -> PlayerPedPresence {
    match exists {
        Some(true) => {
            *missing_since = None;
            PlayerPedPresence::Present
        }
        None => {
            // Unknown is not a negative observation. Do not steer or forget.
            *missing_since = None;
            PlayerPedPresence::Wait
        }
        Some(false) => {
            let since = *missing_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= PED_ABSENCE_GRACE {
                *missing_since = None;
                PlayerPedPresence::Gone
            } else {
                PlayerPedPresence::Wait
            }
        }
    }
}
/// Nor one farther off than this (m): the game has nothing loaded there.
const SHOWN: f32 = 450.0;
/// The most network delay made up for by showing a player ahead of what has
/// arrived: past this, guessing errs more than lagging does.
const LEAD_MOST: Duration = Duration::from_millis(300);
/// Farther off than this (m) a puppet on foot is put in place.
const SNAP_ON_FOOT: f32 = 6.0;
const PLAYER_FLOOR_MAX_XY: f32 = 1.0;
const PLAYER_FLOOR_MAX_Z: f32 = 2.5;
const PLAYER_FLOOR_RETRY: Duration = Duration::from_secs(2);

fn player_airborne(flags: u16, vertical_speed: f32) -> bool {
    !vertical_speed.is_finite() || vertical_speed.abs() > 0.8
        || flags & (flags::JUMPING | flags::CLIMBING | flags::VAULTING | flags::IN_AIR | flags::RAGDOLL) != 0
}

fn player_floor_candidate(player_replica: bool, xy: f32, dz: f32, grounded: bool, stable: bool) -> bool {
    if !player_replica { return false; }
    grounded && stable && xy <= PLAYER_FLOOR_MAX_XY
        && (0.4..=PLAYER_FLOOR_MAX_Z).contains(&dz)
}

fn player_vertical_snap_delay(xy: f32, dz: f32, grounded: bool, stable: bool) -> Option<Duration> {
    if dz.abs() <= 0.75 {
        Some(Duration::ZERO)
    } else if !grounded || !stable {
        None
    } else if dz > PLAYER_FLOOR_MAX_Z && xy <= PLAYER_FLOOR_MAX_XY {
        // A large error at the same XY can be an elevator, bridge or other
        // stacked surface. Give receiver collision time to settle first.
        Some(Duration::from_millis(1500))
    } else if dz > 0.75 {
        Some(Duration::from_millis(350))
    } else {
        Some(Duration::ZERO)
    }
}

fn player_floor_retry_ready(last: Option<(Instant, Vector3)>, now: Instant, target: Vector3) -> bool {
    last.is_none_or(|(at, last_target)| {
        now.saturating_duration_since(at) >= PLAYER_FLOOR_RETRY
            && ((target.z - last_target.z).abs() >= 0.75
                || (target.x - last_target.x).hypot(target.y - last_target.y) >= 1.5)
    })
}
const SNAP_IN_VEHICLE: f32 = 12.0;
/// ...plus this much for each m/s of the car's speed: a fast car's state is farther off without anything wrong (MTA's warp distance grows with speed the same way).
const SNAP_PER_SPEED: f32 = 0.25;
/// A moving car's heading is written only when it is off by more than this (degrees).
const HEADING_DEAD_BAND: f32 = 4.6;
/// How often a puppet's go-to is given again while it moves straight on:
/// sooner when its pace or travel direction changes. Each
/// go-to replaces the last task through a pooled record of the title's
/// (title+0x13B4260), which once faulted (an empty +28h): fewer is safer.
const RETASK: Duration = Duration::from_millis(1000);
/// How near (m) a vehicle must be to the player's place for their puppet to
/// get in, and how far it may drift once in (or when it is theirs).
const RIDE_NEAR: f32 = 8.0;
const RIDE_KEPT: f32 = 40.0;
/// How long a puppet's ped that died here lies before a new one stands in.
const REMADE_AFTER: Duration = Duration::from_secs(3);
/// How long a passenger is given to get in by the door.
const BOARD_FOR: Duration = Duration::from_secs(8);
#[path = "visual_aim.rs"]
mod visual_aim;

/// An aiming puppet is given its task again when the point aimed at has
/// moved this far (m), no sooner than [`AIM_EVERY`] after the last.
const AIM_MOVED: f32 = 1.5;
const AIM_EVERY: Duration = Duration::from_millis(250);
/// And again after this long regardless: one given before the weapon was in
/// its hand raises nothing.
const AIM_AGAIN: Duration = Duration::from_secs(2);
/// How long a swing its player threw is left to play before the steering
/// tasks the puppet again.
const SWING_HOLD: Duration = Duration::from_millis(1200);
/// How long a swing waits to be thrown: the title's task helper sometimes
/// finds the ped unable to take a task just then (a refused `TASK_MELEE`,
/// title+0x13B42CF, about 1 swing in 12); it is tried again each tick.
const SWING_WAIT: Duration = Duration::from_millis(600);
/// The least time between two clears of a fight the game started itself.
const FIGHT_CLEAR_EVERY: Duration = Duration::from_millis(500);
const SPAWN_WAIT: Duration = Duration::from_secs(5);
const PLAYER_SPAWN_PROOF: Duration = Duration::from_secs(14);
/// How long a new puppet ped stands before its first task.
const FRESH: Duration = Duration::from_millis(1000);
const FIND_RADIUS: f32 = 4.0;
/// How long a puppet's own reaction to an impact plays before it is steered again.
const IMPACT_HOLD: Duration = Duration::from_millis(1200);
/// Within this (m) of our player a puppet reacts to events (to being hit:
/// the game's own reaction); farther, it ignores them, so the game's AI
/// does not take it over (fleeing, cowering).
const REACT_RANGE: f32 = 8.0;
/// Farther than this (m) from a puppet, damage we did it was a shot.
const MELEE_RANGE: f32 = 6.0;
/// The least time between two shots shown for a puppet that is firing.
const SHOT_EVERY: Duration = Duration::from_millis(150);
/// The least time between two tries at giving a puppet its weapon.
const ARM_EVERY: Duration = Duration::from_secs(1);
/// How long one crouch task lasts; given again while its player stays down.
const DUCK_FOR: Duration = Duration::from_millis(2000);

/// How far (m) from where it was asked a new car may turn up.
const MADE_WITHIN: f32 = 8.0;

/// Identity scope is server-defined; no local handle or player name is logged.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum VehicleKey { Player(u32), Npc(u32), Shared(u32), Manual(u32) }
impl VehicleKey {
    fn live(self, view:&View)->bool {match self {Self::Player(id)=>view.players.contains_key(&id),Self::Npc(id)|Self::Shared(id)|Self::Manual(id)=>view.objects.contains_key(&id)}}
    fn bind_window(self) -> Duration {
        if matches!(self, Self::Manual(_)) { Duration::from_secs(18) } else { SPAWN_WAIT * 2 }
    }
    fn diag(self,m:&Mod, reason:usize){
        // At most one local log per reason every five seconds, regardless of population.
        static LAST: Mutex<[Option<Instant>;10]>=Mutex::new([None;10]);
        let mut last=LAST.lock().unwrap_or_else(|e|e.into_inner()); let t=Instant::now();
        if last[reason].is_some_and(|at|t.duration_since(at)<Duration::from_secs(5)){return}
        last[reason]=Some(t);drop(last);
        let (kind,id)=match self{Self::Player(id)=>(1,id),Self::Npc(id)=>(2,id),Self::Shared(id)|Self::Manual(id)=>(3,id)};
        m.log(&format!("vehicle_bind kind={kind} id={id} reason={reason}"));
    }
}
/// Once issued, a request that may have completed locally is *not* issued again
/// for this logical identity/model. A late stream reload reuses the active request.
struct Awaited {
    probe: vehicle_binding::ProbeState,
    key: VehicleKey, model: u64, at: Vector3, since: Instant,
    before: Option<std::collections::HashSet<(u64,u64)>>,
    /// The title's request id when the car was asked for directly
    /// ([`crate::direct_car`]): it is handed back, not searched for.
    direct: Option<u32>,
}
const MAX_REQUESTS: usize = 8;
/// Cars asked for directly that may be on their way at once: the title's
/// queue answers each by its id, so they cannot be mixed up, and it says
/// busy (status 1) itself when full.
const DIRECT_IN_FLIGHT: usize = 3;

/// Requests in flight as the budget counts them. Searched-for requests allow
/// one at a time; direct ones [`DIRECT_IN_FLIGHT`], but none beside a search
/// (the search could take a direct car for its own).
fn blocking_pending(waits: &[Awaited], direct: bool) -> usize {
    let pending = waits.iter().filter(|w| w.before.is_some()).count();
    let searching = waits.iter().any(|w| w.before.is_some() && w.direct.is_none());
    direct_budget(pending, searching, direct)
}
fn direct_budget(pending: usize, searching: bool, direct: bool) -> usize {
    if !direct || searching { pending } else { usize::from(pending >= DIRECT_IN_FLIGHT) }
}
const BACKGROUND_MAX_REQUESTS: usize = 3;

/// Whether a car copy may be asked for now. `pending`: requests in flight;
/// `since_any`, `since_background`: since the last request, and the last
/// background one; `priority_waiting`: a spawned car or a player's car was
/// held back by this budget within the last second.
///
/// A player's spawned car and a player's own car go first: they have their own
/// spacing, and while one waits nothing else is asked for. In a follower's
/// game (2026-12-11) the leader's traffic drivers' cars, not marked as
/// background, and its parked cars took every 0.4 s slot first in the frame
/// (13,171 refusals in 10 s): a friend saw none of the cars spawned beside
/// him, his own included.
fn vehicle_spawn_ready(key: VehicleKey, background: bool, pending: usize, since_any: Option<Duration>, since_background: Option<Duration>, priority_waiting: bool) -> bool {
    // One request in flight at a time, for every kind: the game makes one
    // asked-for car at a time. Of the spawned cars asked for while one or two
    // other copies were still pending, none was ever found (2026-12-11); the
    // ones asked for with none pending all were.
    if pending > 0 {
        return false;
    }
    if priority(key) {
        return since_any.is_none_or(|age| age >= Duration::from_millis(150));
    }
    // Everything else is background: copied traffic and parked cars.
    let background = background || matches!(key, VehicleKey::Npc(_));
    // Reserve a slot for moving NPC traffic without increasing the native
    // request ceiling or weakening site and identity checks.
    let cap = match (background, key) {
        (false, _) => MAX_REQUESTS,
        (true, VehicleKey::Shared(_)) => BACKGROUND_MAX_REQUESTS - 1,
        (true, _) => BACKGROUND_MAX_REQUESTS,
    };
    // Drive-by traffic has a shorter useful window than a parked car.
    // Keep the global cooldown and all in-flight limits intact.
    let room = if matches!(key, VehicleKey::Npc(_)) { Duration::from_millis(600) } else { Duration::from_secs(1) };
    !priority_waiting
        && pending < cap
        && since_any.is_none_or(|age| age >= Duration::from_millis(400))
        && (!background || since_background.is_none_or(|age| age >= room))
}

/// Whether the spawned car `key` has waited [`MANUAL_SITE_WAIT`] for its
/// spot (counted from its first wait; forgotten a minute after).
fn manual_overdue(key: Option<VehicleKey>) -> bool {
    let Some(VehicleKey::Manual(id)) = key else { return false };
    static SINCE: Mutex<Vec<(u32, Instant)>> = Mutex::new(Vec::new());
    let mut since = SINCE.lock().unwrap_or_else(|e| e.into_inner());
    since.retain(|(_, t)| t.elapsed() < Duration::from_secs(60));
    let t = match since.iter().find(|(i, _)| *i == id) { Some((_, t)) => *t, None => { since.push((id, Instant::now())); Instant::now() } };
    t.elapsed() >= MANUAL_SITE_WAIT
}
const MANUAL_SITE_WAIT: Duration = Duration::from_secs(2);

/// A car of this game's own that nobody claims: not ours, not shared, not a
/// copy, not a mission or protected car, nobody at the wheel, not the
/// player's.
fn plain_local_car(m: &Mod, car: Guid) -> bool {
    !is_puppet(car) && !retired(car) && !crate::objects::is_object(car) && !crate::is_ours(car)
        && !crate::parked::protected_car(car)
        && game::player_ped(m).is_some_and(|p| world::vehicle_of(m, p) != Some(car))
        && world::seat_occupant(m, car, -1) == Some(None)
        && m.call(larp_mod_api::natives::IS_ENTITY_A_MISSION_ENTITY, &larp_mod_api::Args::new().guid(car)).is_some_and(|r| !r.bool())
}

/// A car a player asked for or sits in: [`VehicleKey::Manual`] or
/// [`VehicleKey::Player`].
fn priority(key: VehicleKey) -> bool {
    matches!(key, VehicleKey::Manual(_) | VehicleKey::Player(_))
}

#[test]
fn gate_counts_pass_the_servers_stats_filter() {
    gate(2); gate(5); gate(5);
    let line = gates_line();
    assert!(line.contains("gate_site=1") && line.contains("gate_budget=2"), "{line}");
    assert!(line.chars().all(|c| c.is_ascii_alphanumeric() || "_=. -".contains(c)), "{line}");
}

#[test]
fn background_vehicle_spawn_backpressure_keeps_room_for_player_cars() {
    use std::time::Duration as D;
    let moving = VehicleKey::Npc(1);
    let parked = VehicleKey::Shared(2);
    let manual = VehicleKey::Manual(3);
    let player = VehicleKey::Player(4);
    let ready = Some(D::from_secs(1));
    assert_eq!(direct_budget(2, false, true), 0);
    assert_eq!(direct_budget(3, false, true), 1);
    assert_eq!(direct_budget(1, true, true), 1);
    assert_eq!(direct_budget(1, false, false), 1);
    assert!(vehicle_spawn_ready(parked, true, 0, ready, ready, false));
    assert!(vehicle_spawn_ready(moving, true, 0, ready, ready, false));
    // One in flight at a time, for every kind.
    for key in [parked, moving, manual, player] {
        assert!(!vehicle_spawn_ready(key, key == parked || key == moving, 1, ready, ready, false));
    }
    assert!(!vehicle_spawn_ready(moving, true, 0, ready, Some(D::from_millis(599)), false));
    assert!(vehicle_spawn_ready(moving, true, 0, ready, Some(D::from_millis(600)), false));
    assert!(!vehicle_spawn_ready(moving, true, 0, Some(D::from_millis(399)), ready, false));
    assert!(!vehicle_spawn_ready(parked, true, 0, ready, Some(D::from_millis(999)), false));
    // A traffic driver's car counts as background even when not marked so.
    assert!(!vehicle_spawn_ready(moving, false, 0, ready, Some(D::from_millis(599)), false));
    // Spawned and players' cars: their own 150 ms spacing, and while one
    // waits, nothing else goes.
    assert!(vehicle_spawn_ready(manual, false, 0, Some(D::from_millis(150)), Some(D::from_millis(10)), false));
    assert!(!vehicle_spawn_ready(manual, false, 0, Some(D::from_millis(149)), None, false));
    assert!(vehicle_spawn_ready(player, false, 0, None, None, true));
    assert!(!vehicle_spawn_ready(parked, true, 0, ready, ready, true));
    assert!(!vehicle_spawn_ready(moving, true, 0, ready, ready, true));
}

#[test]
fn a_spawned_car_is_overdue_for_its_spot_after_two_seconds_only() {
    assert!(!manual_overdue(Some(VehicleKey::Manual(77))));
    assert!(!manual_overdue(Some(VehicleKey::Npc(77))) && !manual_overdue(None));
    std::thread::sleep(MANUAL_SITE_WAIT + Duration::from_millis(50));
    assert!(manual_overdue(Some(VehicleKey::Manual(77))));
    assert!(!manual_overdue(Some(VehicleKey::Manual(78))));
}
static AWAITED: Mutex<Vec<Awaited>>=Mutex::new(Vec::new());
fn awaited()->std::sync::MutexGuard<'static,Vec<Awaited>> {
    let mut a=AWAITED.lock().unwrap_or_else(|e|e.into_inner());
    for w in a.iter_mut(){if w.since.elapsed()>=w.key.bind_window() { w.before=None; }}
    a
}
pub fn on_its_way(model:u64, at:Vector3)->bool {
    awaited().iter().any(|w|w.model==model && w.since.elapsed()<w.key.bind_window() && w.at.distance(at)<MADE_WITHIN)
}
/// Drops the request held for `key`'s `model`, so a new one may go out.
fn forget_held(key:VehicleKey,model:u64){awaited().retain(|w|!(w.key==key && w.model==model && w.before.is_none()));}
fn hold_vehicle(key:VehicleKey,model:u64){if let Some(w)=awaited().iter_mut().find(|w|w.key==key && w.model==model){w.before=None;}}
// Counts only, never coordinates; sent to the server with the gates below.
static WORK:[std::sync::atomic::AtomicU32;6]=[const {std::sync::atomic::AtomicU32::new(0)};6];
fn workload(index:usize){WORK[index].fetch_add(1,std::sync::atomic::Ordering::Relaxed);}
/// Why a car copy was not asked for this tick (counts only): model not in,
/// someone on the spot, a car on the spot, our own car there, another
/// request for the spot, over the request budget, no pool read, refused.
/// `site` is a car read on the spot; `site_noread` no answer to the search,
/// `site_nocoords` a car found whose place could not be read.
const GATES:[&str;10]=["model","someone","site","own_car","one_at_a_time","budget","pool","refused","site_noread","site_nocoords"];
static GATE:[std::sync::atomic::AtomicU32;10]=[const {std::sync::atomic::AtomicU32::new(0)};10];
fn gate(i:usize){GATE[i].fetch_add(1,std::sync::atomic::Ordering::Relaxed);}

/// The shared car-request budget: (last request, last background one, a
/// priority car last held back).
static LAST_CAR: Mutex<(Option<Instant>, Option<Instant>, Option<Instant>)> = Mutex::new((None, None, None));

/// Whether a new copy may use the slots kept back for players (theirs, and
/// the cars they are in).
fn player_drawable(key: Option<VehicleKey>, background: bool) -> bool {
    match key {
        None | Some(VehicleKey::Player(_) | VehicleKey::Manual(_)) => true,
        // An ordinary shared car can become foreground when its owner boards.
        Some(VehicleKey::Shared(_)) => !background,
        Some(VehicleKey::Npc(_)) => false,
    }
}

#[test]
fn drawable_priority_survives_boarding_and_does_not_promote_npc_drivers() {
    let car = VehicleKey::Shared(1);
    assert!(!player_drawable(Some(car), true));
    assert!(player_drawable(Some(car), false));
    assert!(!player_drawable(Some(VehicleKey::Npc(2)), false));
    assert!(player_drawable(Some(VehicleKey::Player(3)), false));
    assert!(player_drawable(None, false));
}

/// Whether the request budget would let `key` ask for a car now, read
/// without taking a turn. Checked before a waiting car's spot is searched:
/// every waiting car searched its spot every tick only to be turned away
/// by the budget, and 100+ of another player's traffic copies waiting at
/// once took 550 ms a tick, 1 fps for 25 s (2026-12-12).
pub(crate) fn vehicle_turn_open(key: VehicleKey, background: bool) -> bool {
    if !crate::crashfix::admits_drawable(player_drawable(Some(key), background)) { return false; }
    let pending = blocking_pending(&awaited(), crate::direct_car::available());
    let mut last = LAST_CAR.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = last.2.is_some_and(|at| at.elapsed() < Duration::from_secs(1));
    let open = vehicle_spawn_ready(key, background, pending, last.0.map(|at| at.elapsed()), last.1.map(|at| at.elapsed()), waiting);
    if !open && priority(key) { last.2 = Some(Instant::now()); }
    open
}
/// The gates counted since the last call, `gate_name=count` for each that
/// held (the server's stats resource takes only `[A-Za-z0-9_=. -]`).
fn gates_line()->String{
    GATE.iter().zip(GATES).filter_map(|(n,name)|{let v=n.swap(0,std::sync::atomic::Ordering::Relaxed);(v>0).then(||format!("gate_{name}={v}"))}).collect::<Vec<_>>().join(" ")
}
fn report_work(m:&Mod,now:Instant) {
    static LAST:Mutex<Option<Instant>>=Mutex::new(None);
    let mut t=LAST.lock().unwrap_or_else(|e|e.into_inner());
    if t.get_or_insert(now).elapsed()<Duration::from_secs(10){return}
    *t=Some(now);drop(t);
    let [requested,probes,ambiguous,timed_out,held,at_peak]=std::array::from_fn(|i|WORK[i].swap(0,std::sync::atomic::Ordering::Relaxed));
    // How full the game's pools are: a full vehicle pool makes no new car
    // (its own spawns included) and is a crash risk. 700 vehicles, 600 peds.
    static POOLS:Mutex<Option<Instant>>=Mutex::new(None);
    let due={let mut p=POOLS.lock().unwrap_or_else(|e|e.into_inner());
        let due=p.is_none_or(|t|now.duration_since(t)>=Duration::from_secs(30)); if due {*p=Some(now);} due};
    if due {
        let n=|v:Option<Vec<Guid>>|v.map_or(-1,|v|v.len() as i64);
        crate::stats::event(format!("ev=pools vehicles={} peds={}",n(crate::pool::vehicle_snapshot()),n(crate::pool::ped_snapshot())));
    }
    let gates=gates_line();
    if requested|probes|ambiguous|timed_out|held!=0 || !gates.is_empty(){
        // To the server too: a game that makes no cars (a friend saw none of
        // the cars spawned beside him, 2026-12-11) says which gate held them.
        let line=format!("ev=vehicle_window requested={requested} probes={probes} ambiguous={ambiguous} timed_out={timed_out} deferred={held} pending_peak={at_peak} {gates}");
        m.log(&line);
        crate::stats::event(line);
    }
}
fn can_probe(key:VehicleKey,model:u64)->bool{
    static GLOBAL:Mutex<Option<Instant>>=Mutex::new(None);
    let now=Instant::now();let mut a=awaited();
    let Some(i)=a.iter().position(|w|w.key==key&&w.model==model&&w.before.is_some())else{return false};
    a[i].probe.seen=Some(now);
    let mut last=GLOBAL.lock().unwrap_or_else(|e|e.into_inner());
    let rows=a.iter().enumerate().filter(|(_,w)|w.before.is_some()).map(|(i,w)|(i,&w.probe));
    if vehicle_binding::probe_turn(rows,now,*last)!=Some(i){return false}
    a[i].probe.last=Some(now);*last=Some(now);
    WORK[5].fetch_max(a.iter().filter(|w|w.before.is_some()).count() as u32,std::sync::atomic::Ordering::Relaxed);
    true
}
/// Only a new, unclaimed full handle may match; a second viable candidate is ambiguity.
fn made_car(m:&Mod,key:VehicleKey,model:u64,at:Vector3)->Choice<Guid>{
    let direct=awaited().iter().find(|w|w.key==key && w.model==model).and_then(|w|w.direct);
    if let Some(id)=direct {
        return match crate::direct_car::take(id) {
            None => Choice::Wait,
            Some(Some(g)) => Choice::Unique(g),
            // No car: the request goes, and the slot's wait runs out into a
            // fresh request as after any unanswered one.
            Some(None) => { awaited().retain(|w|w.direct!=Some(id)); Choice::Wait }
        };
    }
    if !can_probe(key,model){return Choice::Wait}
    workload(1);
    let Some(all)=crate::pool::vehicle_snapshot() else{return Choice::Wait};
    let (fresh, radius): (Vec<_>, _) = {
        let waits=awaited();
        let Some(request)=waits.iter().find(|w|w.key==key && w.model==model) else {return Choice::Wait};
        let Some(before)=request.before.as_ref() else {return Choice::Wait};
        let radius = if request.since.elapsed() >= SPAWN_WAIT * 2 { 3.0 } else { MADE_WITHIN };
        (all.into_iter().filter(|g|!before.contains(&(g.low,g.high))).collect(), radius)
    };
    if fresh.is_empty(){return Choice::Wait}
    let Some(local)=occupied_by_us(m) else{return Choice::Wait};
    let candidates=fresh.into_iter().map(|g| {
        if Some(g)==local || is_puppet(g) || crate::objects::is_object(g) || crate::is_ours(g){return Ok(None)}
        let model_here=world::model_of(m,g);
        if model_here.is_some_and(|value|value!=model){return Ok(None)}
        let loc=game::coords(m,g).map(|v|v.distance(at));
        match vehicle_binding::candidate(g,model,model_here,loc,radius)? {
            Some(g) => match world::seat_occupant(m,g,-1) {
                Some(None) => Ok(Some(g)), Some(Some(_)) => Ok(None), None => Err(()),
            }, _=>Ok(None)
        }
    });
    vehicle_binding::resolve(candidates)
}

/// An entity of a puppet's, from asked to there.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Slot {
    #[default]
    None,
    /// Asked for at `at`; `before` was nearest there before.
    Asked { model: u64, at: Vector3, before: Option<Guid>, since: Instant },
    Have { guid: Guid, model: u64 },
    /// Gave up (the model did not load or nothing was made); tried again after a while.
    Failed { since: Instant },
    /// Outcome uncertain: never submit a duplicate for this identity/model.
    HeldVehicle { model: u64 },
    VerifyVehicle { guid: Guid, model: u64, next: Instant },
}

fn can_service(slot: Slot, admit_new: impl FnOnce() -> bool) -> bool {
    !matches!(slot, Slot::None) || admit_new()
}

#[test]
fn drawable_pressure_never_blocks_existing_peds_or_inflight_receipts() {
    let now = Instant::now();
    for slot in [
        Slot::Asked { model: 1, at: Vector3::default(), before: None, since: now },
        Slot::Have { guid: Guid::NONE, model: 1 }, Slot::VerifyVehicle { guid: Guid::NONE, model: 1, next: now },
        Slot::HeldVehicle { model: 1 }, Slot::Failed { since: now },
    ] {
        assert!(can_service(slot, || panic!("queried pressure for existing work")));
    }
    assert!(!can_service(Slot::None, || false));
}

impl Slot {
    pub(crate) fn guid(self) -> Option<Guid> {
        match self {
            Slot::Have { guid, .. } => Some(guid),
            _ => None,
        }
    }
}

#[derive(Default,Debug)]
struct PlayerSpawnProof {
    before: std::collections::HashSet<Guid>,
    next_probe: Option<Instant>,
    ambiguous: bool,
    retried_here: bool,
    waiting_reported: bool,
}

/// The game's creation native may ground-snap peds below the request.
/// Admit a narrowly bounded downward offset, never an actor on a floor
/// above the request. Expanded matches must also be script-created.
fn ped_spawn_distance(origin: Vector3, actual: Vector3) -> Option<(f32, bool)> {
    let d = origin.distance(actual);
    if !d.is_finite() { return None; }
    if d < FIND_RADIUS { return Some((d, false)); }
    let down = origin.z - actual.z;
    let flat = (origin.x - actual.x).hypot(origin.y - actual.y);
    if (0.0..=8.0).contains(&down) && flat < 2.0 { Some((flat, true)) }
    else { Some((d, false)) }
}

fn ped_spawn_sites_overlap(a: Vector3, b: Vector3) -> bool {
    (a.x - b.x).hypot(a.y - b.y) < 2.0 * FIND_RADIUS
        && (a.z - b.z).abs() < 8.0 + FIND_RADIUS
}

fn is_script_spawn(m: &Mod, g: Guid) -> Option<bool> {
    use larp_mod_api::{Args, natives as n};
    m.call(n::GET_ENTITY_POPULATION_TYPE, &Args::new().guid(g)).map(|r| r.int() == 8)
}

impl PlayerSpawnProof {
    fn claim(&mut self,m:&Mod,model:u64,at:Vector3)->Option<Guid>{
        let now=Instant::now();
        if self.ambiguous || self.next_probe.is_some_and(|t|now<t) {return None;}
        self.next_probe=Some(now+Duration::from_millis(160));
        let local=game::player_ped(m)?;
        let all=crate::pool::ped_snapshot()?;
        let eligible=ped_identity::new_handles(&self.before,all.into_iter()).map(|g|{
            if local==g || is_puppet(g) || crate::objects::is_object(g) || crate::is_ours(g) || crate::npcs::is_shared(g) {return Ok(None);}
            let live=world::model_of(m,g).filter(|v| *v!=0);
            if live.is_some_and(|v|v!=model) {return Ok(None);}
            let site=game::coords(m,g).and_then(|v| ped_spawn_distance(at, v));
            let evidence=vehicle_binding::candidate(g,model,live,site.map(|(d,_)|d),FIND_RADIUS);
            if site.is_some_and(|(_, grounded)| grounded) && !matches!(evidence, Ok(None)) {
                match is_script_spawn(m, g) {
                    Some(true) => evidence,
                    Some(false) => Ok(None),
                    None => Err(()),
                }
            } else { evidence }
        });
        match vehicle_binding::resolve(eligible) {
            Choice::Unique(g) => Some(g),
            Choice::Wait => None,
            Choice::Ambiguous => {
                // A later departure from the area can't establish which ped was ours.
                self.ambiguous=true;
                m.log(&format!("player_spawn model={model:016x} result=ambiguous"));
                None
            }
        }
    }
}
fn stationary_retry(age:Duration,retried:bool,ambiguous:bool)->bool {
    !retried && !ambiguous && age>=PLAYER_SPAWN_PROOF
}
/// An expected player replica must not be exported or retired as ambient
/// traffic between asynchronous creation and its first successful bind probe.
pub(crate) fn pending_player_ped(g:Guid,model:u64,at:Vector3)->bool {
    puppets().by_player.values().any(|p| {
        matches!(p.ped,
            Slot::Asked{model:m,at:there,since,..} if m==model && since.elapsed()<=PLAYER_SPAWN_PROOF &&
            !p.player_spawn.before.contains(&g) && ped_spawn_distance(there, at).is_some_and(|(d,_)| d < FIND_RADIUS))
        || model_swap::has_pending_player_ped(p, g, model, at)
    }) || model_swap::orphan_pending_player_ped(g, model, at)
}
#[cfg(test)]
mod player_spawn_recovery_tests {
    use super::*;
    #[test] fn stationary_retry_is_bounded_and_never_resolves_ambiguity_by_respawning(){
        assert!(!stationary_retry(SPAWN_WAIT,false,false));
        assert!(!stationary_retry(SPAWN_WAIT*2,false,false));
        assert!(stationary_retry(PLAYER_SPAWN_PROOF,false,false));
        assert_eq!(player_spawn_preset(Some(17), false), Some(17));
        assert_eq!(player_spawn_preset(Some(17), true), None);
        assert!(!stationary_retry(SPAWN_WAIT*10,true,false));
        assert!(!stationary_retry(SPAWN_WAIT*10,false,true));
    }
}
fn player_spawn_preset(preset: Option<u32>, retry: bool) -> Option<u32> {
    // Keep the exact actor model. If the inline outfit never became visible,
    // don't repeat the same creation-only selector; ordinary gear applies later.
    if retry { None } else { preset }
}
fn pending_ped_at(model:u64,at:Vector3)->bool{
    let all=puppets();
    let near = |p: &Puppet, limit| matches!(p.ped, Slot::Asked{model:m,at:there,since,..}
        if m==model && since.elapsed()<=limit && ped_spawn_sites_overlap(there, at));
    all.by_player.values().any(|p| near(p, PLAYER_SPAWN_PROOF) || model_swap::has_pending_at(p, model, at))
        || all.by_object.values().any(|p| near(p, NPC_PROOF_WINDOW))
        || model_swap::orphan_pending_at(model, at)
}
#[derive(Debug)]
struct Puppet {
    player_spawn: PlayerSpawnProof,
    npc_spawn: NpcSpawnProof,
    model_swap: model_swap::ModelSwapTracker,
    pending_swap: Option<model_swap::PendingSwap>,
    ped: Slot,
    ped_missing_since: Option<Instant>,
    window: crate::stats::Window,
    /// For its car's front wheels (see [`wheel_angle`]).
    steering: Option<(f32, Instant, f32)>,
    /// The owner's heading (degrees), when, and their yaw rate (rad/s), for
    /// turning a copy with the owner: see [`owner_yaw_rate`].
    yaw_track: Option<(f32, Instant, f32)>,
    /// Its player's clock against ours, steadied (see [`steady`]).
    clock: Option<f64>,
    motion_lead: Option<(Instant, Duration)>,
    /// How much its car shakes: its velocity last tick, and the changes in it
    /// since the last report, flat and vertical (sum, sum, count).
    shake: (Option<Vector3>, f32, f32, u32),
    /// In the relationship group the player likes (it is in a vehicle).
    liked: bool,
    /// The car it is getting into by the door, and since when.
    boarding: Option<(Guid, Instant)>,
    /// What its player wears, and what it was dressed in.
    look: Option<Vec<u32>>,
    look_epoch: crate::outfit::LookEpoch,
    look_variants: Vec<(u32,u32)>,
    look_preset: Option<u32>,
    dressed: crate::outfit::Dressed,
    vehicle: Slot,
    /// On-foot movement smoothing state (`crate::walk`).
    walk: crate::walk::WalkState,
    health: i16,
    weapon: u64,
    /// When its weapon was last asked for.
    armed_at: Option<Instant>,
    seated_check: Option<Instant>,
    /// When a vehicle copy that died here, not in its owner's game, was last replaced.
    copy_renewed: Option<Instant>,
    /// Since when this puppet's aircraft request has been held unbound.
    held_since: Option<Instant>,
    /// The boat copy whose anchor was let go, and when (see `steer_vehicle`).
    boat_freed: Option<(Guid, Instant)>,
    /// Seat tries in a row that left the ped out of its seat, and on which
    /// car (see [`seat_or_keep_aboard`]).
    seat_fails: (Option<Guid>, u8),
    /// The boat copy and when it was first steered.
    boat_born: Option<(Guid, Instant)>,
    /// The road copy and when it was first steered; when it was last woken.
    road_born: Option<(Guid, Instant)>,
    road_woken: Option<Instant>,
    /// When a running aircraft copy's blades were last set spinning.
    rotor_at: Option<Instant>,
    /// The doors last set on its vehicle.
    doors: u8,
    /// The engine state last set on its vehicle.
    engine: Option<bool>,
    /// Discrete lighting, indicator, siren, and horn apply state.
    lights: crate::vehicle_lights::VehicleLightsApplied,
    /// What the last steer did, for `mod sixm puppets`.
    doing: &'static str,
    /// The error (m) between the puppet and where it should be, last tick.
    error: f32,
    /// Steering since the last report: ticks, their summed and largest error, snaps.
    ticks: u32,
    error_sum: f32,
    error_max: f32,
    snaps: u32,
    vehicle_tick: Option<(Guid, Instant)>,
    cabin_bias: (f32, f32),
    cabin_track: Option<(Guid, Instant, f32, bool)>,
    cabin_probe: Option<(Guid, Instant)>,
    cabin_write_probe: Option<(Guid, Instant)>,
    cabin_travel: CabinTravel,
    /// Where the car was last read when that changed, since when it has not moved, and when it was last freed.
    last_at: Option<Vector3>,
    /// When the car's place last read differently.
    fresh_time: Option<Instant>,
    /// A passenger's copy out of its seat (or with no car) since when, and when this last said so.
    seat_miss: Option<Instant>,
    seat_said: Option<Instant>,
    /// On foot: the target's last height, and since when the ped has sat below it.
    prev_target_z: Option<f32>,
    sunk_since: Option<Instant>,
    player_floor_attempt: Option<(Instant, Vector3)>,
    player_hard_floor_since: Option<Instant>,
    /// The last round trip to this player, for what is reported.
    last_rtt_ms: f32,
    still_since: Option<Instant>,
    freed_at: Option<Instant>,
    /// Since when a car copy has been more than [`DESYNC_M`] off its owner's.
    far_since: Option<Instant>,
    ambient_wake_at: Option<Instant>,
    ambient_burst: Option<TrafficBurst>,
    /// Ticks its vehicle stood still for someone in the way, since the last report.
    yields: u32,
    /// Take-off queue, air/climb state machine, and Euphoria ragdoll state.
    air: crate::takeoff::PuppetAirState,
    /// Jumps/climbs since the last report.
    jumps: u32,
    /// The aiming task it has: when it was given, at what point, what pace.
    aiming: Option<(Instant, Vector3, f32)>,
    /// When its last shot was shown, and its last crouch task given.
    shot_at: Option<Instant>,
    /// Since when its ped has lain dead while its player lives.
    died_at: Option<Instant>,
    ducked_at: Option<Instant>,
    /// The vehicle it rides in as a passenger: another puppet's.
    riding: Option<Guid>,
    last_ride_seat: Option<i8>,
    ride_status: &'static str,
    /// Whether its health was raised to the buffer; whether it was killed
    /// for its player's death; health the player took off it, not yet sent.
    /// The health it was topped up to (the game caps what can be set, so
    /// this is read back, not assumed); None until topped up.
    base: Option<i32>,
    dead: bool,
    /// The ped last steered and since when it was there: a ped is left a
    /// moment ([`FRESH`]) before its first task.
    ped_since: Option<(Guid, Instant)>,
    /// Ticks a task was held back because the ped could not take one.
    held: u32,
    /// Fights of its own the game started that were cleared.
    fights_stopped: u32,
    /// When its player last swung (the replayed attack is playing), and
    /// when a fight of its own was last cleared.
    swung_at: Option<Instant>,
    /// A swing to throw at the next ticks: its target, when it came, tries.
    swing_queued: Option<(Guid, Instant, u32)>,
    /// Swings thrown only on a later try, and swings given up.
    swing_retried: u32,
    swing_dropped: u32,
    fight_cleared_at: Option<Instant>,
    swings: u32,
    hurt: i32,
    /// Whether our vehicle did the damage in `hurt`.
    hurt_by_vehicle: bool,
    /// When we last struck it: its reaction plays until IMPACT_HOLD after.
    struck_at: Option<Instant>,
    stale_knockdown: Option<(Guid, Instant)>,
    knockdown_repair_at: Option<Instant>,
    owner_walking_now: bool,
    /// The impact we gave it this tick, for its player.
    impact: Option<Impact>,
    /// Impacts given since it came.
    impacts: u32,
    /// Whether it reacts to events now (near our player).
    events_open: bool,
}

/// A puppet's vehicle another puppet may ride in: whose, which, what model.
#[derive(Clone, Copy)]
struct Host {
    player: u32,
    vehicle: Guid,
    model: u64,
    /// A shared object's vehicle (its owner drives it), not a puppet's.
    shared: bool,
}

impl Puppet {
    fn note(&mut self, error: f32) {
        self.error = error;
        self.ticks += 1;
        self.error_sum += error;
        self.error_max = self.error_max.max(error);
    }

    fn new() -> Self {
        Puppet { player_spawn: Default::default(), npc_spawn: Default::default(), model_swap: model_swap::ModelSwapTracker::new(), pending_swap: None, ped: Slot::None, ped_missing_since: None, look: None, look_epoch: Default::default(), look_variants: Vec::new(), look_preset:None, dressed: Default::default(), vehicle: Slot::None, lights: Default::default(), walk: Default::default(), health: 0, weapon: 0, armed_at: None, seated_check: None, copy_renewed: None, held_since: None, boat_freed: None, seat_fails: (None, 0), boat_born: None, road_born: None, road_woken: None, rotor_at: None, doors: 0, engine: None, doing: "new", error: 0.0, ticks: 0, error_sum: 0.0, error_max: 0.0, snaps: 0, vehicle_tick: None, cabin_bias: (0.0, 0.0), cabin_track: None, cabin_probe: None, cabin_write_probe: None, cabin_travel: Default::default(), last_at: None, fresh_time: None, seat_miss: None, seat_said: None, prev_target_z: None, sunk_since: None, player_floor_attempt: None, player_hard_floor_since: None, last_rtt_ms: 0.0, still_since: None, freed_at: None, ambient_wake_at: None, ambient_burst: None, yields: 0, air: crate::takeoff::PuppetAirState::new(), jumps: 0, shot_at: None, died_at: None, ducked_at: None, riding: None, last_ride_seat: None, ride_status:"seat unverified", base: None, dead: false, hurt: 0, ped_since: None, held: 0, fights_stopped: 0, swung_at: None, swing_queued: None, swing_retried: 0, swing_dropped: 0, fight_cleared_at: None, swings: 0, hurt_by_vehicle: false, struck_at: None, stale_knockdown: None, knockdown_repair_at: None, owner_walking_now: false, impact: None, impacts: 0, events_open: false, aiming: None, boarding: None, liked: false, shake: (None, 0.0, 0.0, 0), clock: None, motion_lead: None, steering: None, yaw_track: None, far_since: None, window: Default::default() }
    }
}

struct Puppets {
    on: bool,
    by_player: BTreeMap<u32, Puppet>,
    /// Clones of other games' NPCs, by object id.
    by_object: BTreeMap<u32, Puppet>,
}

static PUPPETS: Mutex<Puppets> = Mutex::new(Puppets { on: true, by_player: BTreeMap::new(), by_object: BTreeMap::new() });

fn puppets() -> std::sync::MutexGuard<'static, Puppets> {
    PUPPETS.lock().unwrap_or_else(|e| e.into_inner())
}

/// A player joined again under the same id (a reload before the old connection
/// timed out): their sequence numbers start over, so the take-off state starts over.
pub fn peer_rejoined(id: u32) {
    if let Some(p) = puppets().by_player.get_mut(&id) {
        p.air.session_replaced();
    }
}

/// Player `player`'s puppet ped here.
/// The clone showing shared NPC `object` here.
pub fn clone_of(object: u32) -> Option<Guid> {
    puppets().by_object.get(&object).and_then(|p| p.ped.guid())
}

pub fn ped_of(player: u32) -> Option<Guid> {
    puppets().by_player.get(&player).and_then(|p| p.ped.guid())
}

/// What is kept from tick to tick for a copy of someone's vehicle (a shared
/// object's): its owner's clock, its wheels, doors and engine.
pub(crate) struct Copied(Puppet);
impl Copied {
    pub(crate) fn cabin_track(&self, veh: Guid, now: Instant) -> Option<(f32, bool)> {
        let (g, at, metres, precise) = self.0.cabin_track?;
        (g == veh && now.saturating_duration_since(at) <= Duration::from_millis(150) && metres.is_finite())
            .then_some((metres, precise))
    }

    pub(crate) fn stop_horn_and_reset_lights(&mut self, m: &Mod, veh: Guid) {
        self.0.lights.stop_horn_and_reset(m, veh);
    }

    pub(crate) fn switches_match(&self, veh: Guid, s: &PlayerState) -> bool {
        let engine = s.flags & flags::ENGINE != 0 || s.speed > 1.0;
        self.0.doors == s.doors
            && self.0.engine == Some(engine)
            && self.0.lights.matches_target(veh, s.lights)
    }
}

impl Default for Copied {
    fn default() -> Self {
        Self(Puppet::new())
    }
}

impl Copied {
    /// How it has followed since the last asking, in words.
    pub(crate) fn report(&mut self) -> String {
        let p = &mut self.0;
        let n = std::mem::take(&mut p.ticks);
        let mean = std::mem::take(&mut p.error_sum) / n.max(1) as f32;
        let (_, flat, up, k) = std::mem::replace(&mut p.shake, (None, 0.0, 0.0, 0));
        let k = k.max(1) as f32;
        let max = std::mem::take(&mut p.error_max);
        format!("{n} ticks, off {mean:.2} max {max:.2} m, shake {:.2}/{:.2}, {} put in place", flat / k, up / k, std::mem::take(&mut p.snaps))
    }
}

/// Pushes a copy of someone's vehicle along its owner's states the way a
/// puppet's is pushed: played back on the owner's clock and carried on over
/// the network's delay (`rtt` to the owner). What it did, in words.
pub(crate) fn steer_copy(m: &Mod, veh: Guid, id:u32, history: &VecDeque<(PlayerState, Instant)>, rtt: Option<Duration>, ambient: bool, kept: &mut Copied) -> Option<&'static str> {
    let _freeze = crate::Freeze(m, "steer_copy", Instant::now());
    let now = Instant::now();
    let history = one_sender(history);
    let trim = steady(&mut kept.0.clock, &history, now);
    let compensation = steady_lead(&mut kept.0.motion_lead, motion_lead(rtt, true, &history), now);
    let s = sample_at(&history, now, compensation, trim)?;
    // What moment of the owner's run that was, as `sample_at` worked it out.
    let cursor = compensation.as_secs_f64() - DELAY.as_secs_f64() - (offset_of(&history, now) + trim);
    let role = if ambient {
        crate::vehtrace::Role::Traffic
    } else if game::player_ped(m).is_some_and(|p| world::vehicle_of(m, p) == Some(veh)) {
        crate::vehtrace::Role::Rider
    } else {
        crate::vehtrace::Role::Watch
    };
    crate::vehtrace::note(id, role, &history, cursor, game::coords(m, veh), s.pos, rtt);
    kept.0.last_rtt_ms = rtt.map_or(-1.0, |d| d.as_secs_f32() * 1000.0);
    let close_timing = rtt.is_some_and(|r| r <= Duration::from_millis(120))
        && history.len() >= 3
        && history.back().is_some_and(|(_, rx)| now.saturating_duration_since(*rx) <= Duration::from_millis(125));
    steer_vehicle(m, &mut kept.0, veh, &s, confirmed_stationary(&history, now), owner_fresh(&history, now), close_timing, if ambient { "ambient_shared" } else { "shared" }, id);
    Some(kept.0.doing)
}

/// The newest run of states on one clock: after a vehicle changes hands the
/// older ones are on the last owner's, which says nothing about this one's.
fn one_sender(history: &VecDeque<(PlayerState, Instant)>) -> VecDeque<(PlayerState, Instant)> {
    let clock = |(s, at): &(PlayerState, Instant), newest: Instant| f64::from(s.time) / 1000.0 + newest.saturating_duration_since(*at).as_secs_f64();
    let Some(last) = history.back() else { return VecDeque::new() };
    let mut from = history.len() - 1;
    while from > 0 {
        let (a, b) = (&history[from - 1], &history[from]);
        if a.0.time >= b.0.time || (clock(a, last.1) - clock(last, last.1)).abs() > 2.0 {
            break;
        }
        from -= 1;
    }
    history.iter().skip(from).copied().collect()
}

/// The player whose puppet `ped` is.
pub fn player_of(ped: Guid) -> Option<u32> {
    puppets().by_player.iter().find(|(_, p)| p.ped.guid() == Some(ped)).map(|(id, _)| *id)
}

/// Player `player` swung (at `target`, a ped here): their puppet plays the
/// attack. Its damage here is nothing (the AI's melee damage is off while
/// connected); the hit, if it lands in their game, comes as a hit event.
pub fn swing(m: &Mod, player: u32, target: Option<Guid>) -> Result<(), String> {
    let ped = ped_of(player).ok_or("no puppet")?;
    // A posed puppet already throws the real swing, bone for bone; a
    // TASK_MELEE of its own picked another attack and pulled it off its
    // place (2026-12-12).
    if crate::pose::posed(player) {
        if let Some(p) = puppets().by_player.get_mut(&player) {
            p.swings += 1;
        }
        return Ok(());
    }
    // TASK_MELEE requires a real target. Never redirect an untargeted hit at a bystander.
    let target = target.ok_or("no target")?;
    let ready = world::can_take_task(m, ped) && world::exists(m, target);
    if ready && world::melee(m, ped, target).is_some() {
        if let Some(p) = puppets().by_player.get_mut(&player) {
            swung(p);
        }
        return Ok(());
    }
    // Refused just now: the puppet's ticks try again for a moment.
    let mut all = puppets();
    let p = all.by_player.get_mut(&player).ok_or("no puppet")?;
    p.swing_queued = Some((target, Instant::now(), if ready { 1 } else { 0 }));
    Err("swing queued for retry".into())
}

fn swung(p: &mut Puppet) {
    p.swung_at = Some(Instant::now());
    p.swing_queued = None;
    p.walk.forget();
    p.swings += 1;
    p.doing = "swinging";
}

/// A swing refused before: thrown now if it can be, before anything else
/// tasks the ped this tick.
fn throw_queued(m: &Mod, p: &mut Puppet, ped: Guid) {
    let Some((target, at, tries)) = p.swing_queued else { return };
    if at.elapsed() > SWING_WAIT {
        p.swing_queued = None;
        p.swing_dropped += 1;
        m.log(&format!("puppet: a swing given up after {tries} tries"));
        return;
    }
    if !world::can_take_task(m, ped) || !world::exists(m, target) {
        return;
    }
    if world::melee(m, ped, target).is_some() {
        swung(p);
        p.swing_retried += 1;
        m.log(&format!("puppet: a swing thrown at try {}", tries + 1));
    } else {
        p.swing_queued = Some((target, at, tries + 1));
    }
}

/// Whether `g` is a puppet's ped or vehicle (an NPC clone's too).
pub(crate) fn retired(g: Guid) -> bool {
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(r, _, _)| *r == g)
}

/// The cars of players' puppets here (not NPC clones'), for the registry audit.
pub(crate) fn player_cars() -> Vec<Guid> {
    puppets().by_player.values().filter_map(|p| p.vehicle.guid()).collect()
}

pub fn is_puppet(g: Guid) -> bool {
    if retired(g) {
        return true;
    }
    let p = puppets();
    p.by_player.values().chain(p.by_object.values()).any(|p| p.ped.guid() == Some(g) || p.vehicle.guid() == Some(g))
}

/// Whether `g` is currently an active (non-retired) player or NPC ped replica
/// bound to `model`. Used by the outfit apply queue to refuse recycled GUIDs.
pub(crate) fn is_active_ped_puppet(g: Guid, model: u64) -> bool {
    if retired(g) {
        return false;
    }
    let p = puppets();
    p.by_player
        .values()
        .chain(p.by_object.values())
        .any(|p| matches!(p.ped, Slot::Have { guid, model: bound } if guid == g && bound == model))
}

/// NPC object `id`'s clone here, taken out of the puppets and left standing:
/// the object became ours, so its clone is now the real one.
pub(crate) fn known_npc(id:u32)->bool { puppets().by_object.contains_key(&id) }

/// Only bound network NPCs can replace the local crowd.
pub(crate) fn bound_npc_guids() -> Vec<(u32, Guid, Option<Guid>)> {
    puppets().by_object.iter().filter_map(|(&id, p)| {
        Some((id, p.ped.guid()?, p.vehicle.guid()))
    }).collect()
}

pub fn take_npc(id: u32) -> Option<Guid> {
    let guid = puppets().by_object.remove(&id).and_then(|p| p.ped.guid());
    if let Some(g) = guid {
        crate::outfit::cancel_ped(g);
    }
    guid
}

pub fn set_on(m: &Mod, on: bool) {
    puppets().on = on;
    if !on {
        purge_streamed(m);
    }
}

/// Forget streamed puppets now; never bypass the retirement grace on a teleport, toggle or disconnect.
pub fn purge_streamed(m: &Mod) {
    crate::outfit::clear_queue();
    let (players, objects) = {
        let mut p = puppets();
        (std::mem::take(&mut p.by_player), std::mem::take(&mut p.by_object))
    };
    for (id, mut p) in players { remove_player(m, id, &mut p); }
    for mut p in objects.into_values() { remove_object(m, &mut p); }
}

fn remove_object(m: &Mod, p: &mut Puppet) {
    if let Some(g) = p.ped.guid() { retire(m, g); }
    if let Some(g) = p.vehicle.guid() {
        p.lights.stop_horn_and_reset(m, g);
        retire_car(m, g);
    }
}

fn remove_player(m: &Mod, id: u32, p: &mut Puppet) {
    let _freeze = crate::Freeze(m, "remove_player", Instant::now());
    crate::ride::release_driver(m, id);
    model_swap::stash_orphan(p.pending_swap.take());
    // Stream-out/disconnect can happen before the next identity check in step().
    if let Slot::Have { guid, model } = p.ped {
        crate::outfit::cancel_ped(guid);
        if world::existence(m, guid) == Some(true)
            && ped_identity::bound(model, model, world::model_of(m, guid), game::player_ped(m) == Some(guid)) == ped_identity::Bound::Keep
        {
            retire(m, guid);
        }
    }
    if let Some(g) = p.vehicle.guid() {
        p.lights.stop_horn_and_reset(m, g);
        retire_car(m, g);
    }
}

/// Peds on their way out, and since when.
static RETIRED: Mutex<Vec<(Guid, Option<Instant>, bool)>> = Mutex::new(Vec::new());
const RETIRE_FOR: Duration = Duration::from_secs(2);
/// A dead vehicle copy is made again at most this often per player.
const COPY_RENEW_EVERY: Duration = Duration::from_secs(5);
/// An aircraft copy's request held unbound this long is asked for again.
const AIRCRAFT_HOLD: Duration = Duration::from_secs(8);

/// Takes a puppet's ped out of simulation; it remains visible until deleted a
/// little later. Deleted at once while walking, the game went on reading what
/// it had and faulted (shared people coming and going, 2026-12-09).
pub(crate) fn retire(m: &Mod, ped: Guid) {
    retire_ped(m, ped, true);
}

/// Retires the predecessor (or a late stale replacement) during a model swap:
/// hides peaceful peds immediately so there is no frozen duplicate, while
/// keeping combat peds visible per the combat-task rule and moving them out of
/// view until deletion.
pub(super) fn retire_for_swap(m: &Mod, ped: Guid) {
    retire_ped_inner(m, ped, true, true);
}

fn retire_ped(m: &Mod, ped: Guid, interrupt_tasks: bool) {
    retire_ped_inner(m, ped, interrupt_tasks, false);
}

fn retire_ped_inner(m: &Mod, ped: Guid, interrupt_tasks: bool, hide_for_swap: bool) {
    use larp_mod_api::{Args, natives as n};
    crate::outfit::cancel_ped(ped);
    if retired(ped) || game::player_ped(m) == Some(ped) || crate::skin::is_own(ped) || !world::exists(m, ped) { return; }
    let combat = world::in_combat(m, ped);
    let _ = world::detach_for_retirement(m, ped, false);
    // The native may leave a combat task alive while the removal is pending.
    // Never make that actor invisible. A busy deletion queue or failed delete
    // can extend the grace well beyond RETIRE_FOR. Retired handles remain
    // excluded from adoption; they are not a second simulation authority.
    world::block_events(m, ped, true);
    if interrupt_tasks && !combat {
        world::stop(m, ped);
    } else {
        world::end_tasks(m, ped);
    }
    m.call(n::SET_ENTITY_COLLISION, &Args::new().guid(ped).bool(false).bool(false));
    if hide_for_swap {
        if !combat {
            m.call(n::SET_ENTITY_VISIBLE, &Args::new().guid(ped).bool(false).bool(false));
        } else if let Some(at) = game::coords(m, ped) {
            let _ = world::set_coords(m, ped, Vector3::new(at.x, at.y, at.z + 200.0));
        }
    }
    m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(ped).bool(true));
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push((ped, Some(Instant::now()), false));
}

/// Takes a car away the same way: hidden and frozen now, deleted a little
/// later, a few at a time. Deleted at once among a burst of others the game's
/// worker threads read a freed car and faulted (2026-12-09, in a city drive).
pub(crate) fn retire_car(m: &Mod, car: Guid) {
    crate::drive::release(m, car, false);
    crate::vehicle_lights::forget_vehicle(car);
    if retired(car) || !world::exists(m, car) { return; }
    let hidden = if car_is_clear(m, car) {
        hide_car(m, car);
        Some(Instant::now())
    } else {
        // Keep tracking the exact handle, but do not touch the player's vehicle.
        None
    };
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).push((car, hidden, true));
}

fn retired_hidden(m: &Mod, car: Guid, hidden: bool) {
    use larp_mod_api::{Args, natives as n};
    m.call(n::SET_ENTITY_VISIBLE, &Args::new().guid(car).bool(!hidden).bool(false));
    m.call(n::SET_ENTITY_COLLISION, &Args::new().guid(car).bool(!hidden).bool(false));
    m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(car).bool(hidden));
}

fn hide_car(m: &Mod, car: Guid) {
    use larp_mod_api::{Args, natives as n};
    m.call(n::SET_ENTITY_AS_MISSION_ENTITY, &Args::new().guid(car).bool(true).bool(true));
    let _ = world::detach_for_retirement(m, car, true);
    retired_hidden(m, car, true);
}

/// None means that the player's seat could not be read, not that the vehicle is empty.
fn occupied_by_us(m: &Mod) -> Option<Option<Guid>> {
    let me = game::player_ped(m)?;
    if !game::in_any_vehicle(m, me)? { return Some(None); }
    world::vehicle_of(m, me).map(Some)
}

pub(crate) fn car_is_clear(m: &Mod, car: Guid) -> bool {
    occupied_by_us(m).is_some_and(|v| v != Some(car))
}

/// Most retired things deleted in one playing tick: never a burst.
const BURY_MOST: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Disposal { Wait, Restore, Hide, Delete }

fn disposal(clear: Option<bool>, hidden_for: Option<Duration>, deleted: usize, unloading: bool) -> Disposal {
    // No future ticks after unload: restore and hand off pending entities.
    // Never turn unloading into an immediate/bulk deletion bypass.
    if unloading { return if hidden_for.is_some() { Disposal::Restore } else { Disposal::Wait }; }
    match (clear, hidden_for) {
        (Some(false), Some(_)) => Disposal::Restore,
        (None | Some(false), _) => Disposal::Wait,
        (Some(true), None) => Disposal::Hide,
        (Some(true), Some(age)) if age >= RETIRE_FOR && deleted < BURY_MOST => Disposal::Delete,
        _ => Disposal::Wait,
    }
}

/// Called exactly once per game tick, even offline, with puppets off, or in story mode.
/// While the world is streaming, keep the hidden objects queued until it is settled.
pub(crate) fn collect_retired(m: &Mod) {
    if !crate::tp::busy() && world::screen_faded_in(m) {
        model_swap::drain_orphans(m);
        if !RETIRED.lock().unwrap_or_else(|e| e.into_inner()).is_empty() {
            bury(m, false);
        }
    }
}

/// No more ticks after unload: restore pending entities and release safe ownership.
/// Swaps still waiting for their replacement are resolved first, so what
/// they created is retired with the rest.
pub(crate) fn finish_unload(m: &Mod) {
    model_swap::resolve_orphans_at_unload(m);
    bury(m, true);
}

fn bury(m: &Mod, unloading: bool) {
    let _freeze = crate::Freeze(m, "bury", Instant::now());
    let old = std::mem::take(&mut *RETIRED.lock().unwrap_or_else(|e| e.into_inner()));
    if old.is_empty() { return; }
    let occupied = occupied_by_us(m);
    let mut wait = Vec::new();
    let mut deleted = 0;
    for (g, mut hidden, car) in old {
        let clear = if car { occupied.map(|v| v != Some(g)) } else { Some(true) };
        let action = disposal(clear, hidden.map(|at| at.elapsed()), deleted, unloading);
        // Most entries are just waiting for their grace. Do not poll every handle each frame.
        if action != Disposal::Wait && !world::exists(m, g) { continue; }
        match action {
            Disposal::Delete => {
                deleted += 1;
                if world::delete(m, g, car) { continue; }
                hidden = Some(Instant::now()); // includes any newly detached occupant
            }
            Disposal::Restore => {
                retired_hidden(m, g, false);
                if unloading && clear == Some(true) {
                    if !car { world::block_events(m, g, false); }
                    crate::leftovers::note(m, g, car);
                    world::release(m, g);
                }
                hidden = None;
            }
            Disposal::Hide => { hide_car(m, g); hidden = Some(Instant::now()); }
            Disposal::Wait => {}
        }
        if !unloading { wait.push((g, hidden, car)); }
    }
    RETIRED.lock().unwrap_or_else(|e| e.into_inner()).extend(wait);
}

/// How far ahead to show a player whose ping round trip is `rtt`: the one
/// way, all of it in a vehicle (its path is steady) and half on foot.
fn lead(rtt: Option<Duration>, driving: bool) -> Duration {
    let one_way = rtt.map_or(Duration::ZERO, |r| r / 2).min(LEAD_MOST);
    if driving { one_way } else { one_way / 2 }
}

/// Bound prediction at high RTT; back off when packets arrive unevenly.
fn motion_lead(rtt: Option<Duration>, driving: bool, history: &VecDeque<(PlayerState, Instant)>) -> Duration {
    let requested = lead(rtt, driving);
    if history.len() < 5 {
        return requested.min(Duration::from_millis(if driving { 110 } else { 80 }));
    }
    let (reference, first) = history[0];
    let mut offsets: Vec<_> = history.iter().map(|(s, at)| {
        let arrival = at.checked_duration_since(first).map_or_else(
            || -first.duration_since(*at).as_secs_f64(), |d| d.as_secs_f64()
        );
        arrival - (i64::from(s.time) - i64::from(reference.time)) as f64 / 1000.0
    }).collect();
    offsets.sort_by(f64::total_cmp);
    let spread_ms = (offsets[offsets.len() * 3 / 4] - offsets[offsets.len() / 4]) * 1000.0;
    let cap_ms = if driving { 185.0 } else { 110.0 };
    requested.min(Duration::from_millis((cap_ms - spread_ms * 1.5).max(35.0) as u64))
}

// Don't move the playback clock by the size of a sudden jitter estimate.
fn steady_lead(kept: &mut Option<(Instant, Duration)>, desired: Duration, now: Instant) -> Duration {
    let next = match *kept {
        Some((at, old)) => {
            let step = now.saturating_duration_since(at).min(Duration::from_millis(50)) / 4;
            desired.clamp(old.saturating_sub(step), old + step)
        }
        None => desired,
    };
    *kept = Some((now, next));
    next
}

fn same_motion(a: &PlayerState, b: &PlayerState) -> bool {
    a.model == b.model && a.vehicle == b.vehicle && a.seat_parent == b.seat_parent
        && (a.vehicle == 0 || (a.seat == b.seat && (a.flags ^ b.flags) & flags::DRIVER == 0))
}

/// The state `player` should show now: [`DELAY`] behind the newest on its
/// clock, less `lead` for what the network held it back.
pub fn sample(history: &VecDeque<(PlayerState, Instant)>, now: Instant, lead: Duration) -> Option<PlayerState> {
    sample_at(history, now, lead, 0.0)
}

/// The sender's clock against ours: the median of the recent states'. The least
/// delayed one followed the network's luckiest state and showed a car ahead
/// of where it was by the jitter times its speed; on a recorded drive with
/// +-60 ms jitter and some loss the median kept the mean error at 0.08 m where the
/// least delayed gave 0.41 m (`carries_a_recorded_drive`).
fn offset_of(history: &VecDeque<(PlayerState, Instant)>, now: Instant) -> f64 {
    let mut offsets: Vec<f64> = history
        .iter()
        .map(|(s, at)| -(now.saturating_duration_since(*at).as_secs_f64()) - f64::from(s.time) / 1000.0)
        .collect();
    if offsets.is_empty() {
        return f64::INFINITY;
    }
    offsets.sort_by(f64::total_cmp);
    offsets[offsets.len() / 2]
}

/// How far the steadied clock is from what the states say now. The least
/// delayed state changes as states come and go, and following it at once made
/// a driven car jump by the network's jitter times its speed: `kept` moves to
/// it at most [`SLEW`] a tick instead.
fn steady(kept: &mut Option<f64>, history: &VecDeque<(PlayerState, Instant)>, now: Instant) -> f64 {
    static START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
    let start = *START;
    let said = offset_of(history, now) + now.saturating_duration_since(start).as_secs_f64();
    if !said.is_finite() {
        return 0.0;
    }
    let next = match *kept {
        Some(k) if (said - k).abs() < 0.25 => k + (said - k).clamp(-SLEW, SLEW),
        _ => said,
    };
    *kept = Some(next);
    next - said
}

const SLEW: f64 = 0.001;

fn sample_at(history: &VecDeque<(PlayerState, Instant)>, now: Instant, lead: Duration, trim: f64) -> Option<PlayerState> {
    let newest = history.back()?;
    let offset = offset_of(history, now) + trim;
    let t = lead.as_secs_f64() - DELAY.as_secs_f64() - offset; // the sender's time to show
    let time = |s: &PlayerState| f64::from(s.time) / 1000.0;
    if t <= time(&history[0].0) {
        return Some(history[0].0);
    }
    if history.len() == 1 {
        let mut s = newest.0;
        if s.vehicle != 0 { predict_vehicle(&mut s, history, t - time(&newest.0)); }
        return Some(s);
    }
    let i = history.iter().position(|(s, _)| time(s) >= t);
    let (a, b, span, k) = match i {
        Some(i) => {
            let (a, b) = (&history[i - 1].0, &history[i].0);
            let span = time(b) - time(a);
            (a, b, span, if span > 0.0 { (t - time(a)) / span } else { 1.0 })
        }
        None => {
            // Past the newest: go on along the last step, a little.
            let (a, b) = (&history[history.len() - 2].0, &newest.0);
            let span = time(b) - time(a);
            let past = (t - time(b)).min(EXTRAPOLATE);
            (a, b, span, if span > 0.0 { 1.0 + past / span } else { 1.0 })
        }
    };
    // Discrete changes must not blend a ped into a different vehicle or seat.
    if !same_motion(a, b) {
        let mut s = if t < time(b) { *a } else { *b };
        if t > time(b) && s.vehicle != 0 {
            predict_vehicle(&mut s, history, t - time(b));
        }
        return Some(s);
    }
    let k = k as f32;
    let lerp = |x: f32, y: f32| x + (y - x) * k;
    let mut s = if k < 0.5 { *a } else { *b };
    s.driver_inputs = crate::drive::blend(a.driver_inputs, b.driver_inputs, k);
    if a.vehicle == 0 && b.vehicle == 0 {
        let (pos, vel) = crate::walk::interpolate_on_foot(a.pos, a.velocity, b.pos, b.velocity, span as f32, k);
        s.pos = pos;
        s.velocity = vel;
        s.speed = (a.speed + (b.speed - a.speed) * k.clamp(0.0, 1.0)).max(0.0);
    } else {
        s.pos = [lerp(a.pos[0], b.pos[0]), lerp(a.pos[1], b.pos[1]), lerp(a.pos[2], b.pos[2])];
        s.speed = lerp(a.speed, b.speed);
        s.velocity = [lerp(a.velocity[0], b.velocity[0]), lerp(a.velocity[1], b.velocity[1]), lerp(a.velocity[2], b.velocity[2])];
    }
    let turn = ((b.heading - a.heading + 540.0) % 360.0) - 180.0;
    s.heading = (a.heading + turn * k.min(1.0) + 360.0) % 360.0;
    // Aim is a world point on foot but unrelated vehicle payload in a car.
    // Never blend through the origin on a reversal or predict unseen turns.
    if s.flags & flags::SHOOTING == 0 && a.vehicle == 0 && b.vehicle == 0
        && (a.flags & b.flags & flags::AIMING) != 0 && a.model == b.model
    {
        if let Some(point) = visual_aim::between(a.pos, a.aim, b.pos, b.aim, k) {
            s.aim = point;
        }
    }
    // A vehicle past its newest state is carried on from it.
    let age = t - time(&newest.0);
    if age > 0.0 && newest.0.vehicle != 0 {
        predict_vehicle(&mut s, history, age);
    } else if age > EXTRAPOLATE && newest.0.vehicle == 0 {
        s.velocity = [0.0; 3];
        s.speed = 0.0;
    }
    Some(s)
}

fn predict_vehicle(s: &mut PlayerState, history: &VecDeque<(PlayerState, Instant)>, age: f64) {
    let Some((newest, _)) = history.back() else { return; };
    carry(s, history, age.min(EXTRAPOLATE) as f32);
    // After the prediction horizon, stop pushing the car against its frozen target.
    let weight = (1.0 - ((age - EXTRAPOLATE) / 0.15).clamp(0.0, 1.0)) as f32;
    s.speed = newest.speed * weight;
    for axis in &mut s.velocity { *axis *= weight; }
}

/// How long a stretch the turning is measured over (s): shorter is noisy,
/// longer is late.
const TREND: f64 = 0.2;

/// Moves `s` on `past` seconds from the newest state of a vehicle, going on
/// turning as it was. Its speed is held: carrying braking and speeding up
/// on as well erred more on recorded drives.
fn carry(s: &mut PlayerState, history: &VecDeque<(PlayerState, Instant)>, past: f32) {
    let Some((n, _)) = history.back() else { return };
    let level = |s: &PlayerState| s.velocity[0].hypot(s.velocity[1]);
    let along = |s: &PlayerState| s.velocity[1].atan2(s.velocity[0]);
    let (speed, start) = (level(n), along(n));
    let mut turn = 0.0;
    let older = history.iter().rev().take_while(|(o, _)| same_motion(o, n))
        .find(|(o, _)| f64::from(n.time.saturating_sub(o.time)) / 1000.0 >= TREND);
    if let Some((o, _)) = older.filter(|(o, _)| o.vehicle == n.vehicle) {
        let dt = n.time.saturating_sub(o.time) as f32 / 1000.0;
        // Hardly moving, the velocity's direction means nothing.
        if speed > 2.0 && level(o) > 2.0 {
            let by = (along(n) - along(o) + 3.0 * std::f32::consts::PI) % std::f32::consts::TAU - std::f32::consts::PI;
            turn = (by / dt).clamp(-1.5, 1.5);
        }
    }
    let steps = (past / 0.02).ceil().max(1.0);
    let step = past / steps;
    let mut pos = [n.pos[0], n.pos[1], n.pos[2] + n.velocity[2] * past];
    for i in 0..steps as u32 {
        let at = (i as f32 + 0.5) * step;
        let a = start + turn * at;
        pos[0] += speed * a.cos() * step;
        pos[1] += speed * a.sin() * step;
    }
    let a = start + turn * past;
    s.pos = pos;
    s.velocity = [speed * a.cos(), speed * a.sin(), n.velocity[2]];
    s.heading = (n.heading + (turn * past).to_degrees() + 360.0) % 360.0;
}

fn v3(p: [f32; 3]) -> Vector3 {
    Vector3::new(p[0], p[1], p[2])
}

/// Spawns, steers and removes puppets to match `view`; `shared` are the
/// shared objects' vehicles here (owner, vehicle, model). Gives back the
/// impacts the player gave puppets, for their players.
pub fn tick(m: &Mod, view: &View, _local_model: u64, shared: &[(u32, Guid, u64)]) -> Vec<Impact> {
    report_work(m,Instant::now());
    if view.id.is_some() { awaited().retain(|w|w.key.live(view)); }
    let mut hits = Vec::new();
    // As for spawns: nothing is made while the screen is faded out.
    if !puppets().on || !world::screen_faded_in(m) {
        return hits;
    }
    let now = Instant::now();
    // Players gone: their puppets go.
    let gone: Vec<(u32, Puppet)> = {
        let mut p = puppets();
        let ids: Vec<u32> = p.by_player.keys().copied().filter(|id| !view.players.contains_key(id)).collect();
        ids.iter().filter_map(|id| p.by_player.remove(id).map(|p| (*id, p))).collect()
    };
    for (id, mut p) in gone {
        remove_player(m, id, &mut p);
    }
    let here = game::player_ped(m).and_then(|me| game::coords(m, me));
    let unbound=crate::objects::unbound_cars(view);
    for (id, history) in &view.history {
        if !view.players.contains_key(id) {
            continue;
        }
        let Some((newest, received)) = history.back() else { continue };
        let far = here.is_some_and(|here| v3(newest.pos).distance(here) > SHOWN);
        match player_freshness(far, now.saturating_duration_since(*received)) {
            PlayerFreshness::Update => {}
            PlayerFreshness::Hold => {
                if let Some(p) = puppets().by_player.get_mut(id) {
                    p.doing = "waiting for player state";
                }
                continue;
            }
            PlayerFreshness::Retire => {
                let old = puppets().by_player.remove(id);
                if let Some(mut p) = old {
                    m.log(&format!("puppet: #{id} {}, taken away until they are", if far { "far off" } else { "not heard from" }));
                    remove_player(m, *id, &mut p);
                }
                continue;
            }
        }
        let driving = history.back().is_some_and(|(s, _)| s.vehicle != 0);
        let trim = puppets().by_player.get_mut(id).map_or(0.0, |p| steady(&mut p.clock, history, now));
        let rtt = view.player_rtt.get(id).copied();
        let desired = motion_lead(rtt, driving, history);
        let compensation = puppets().by_player.get_mut(id)
            .map_or(desired, |p| steady_lead(&mut p.motion_lead, desired, now));
        let Some(s) = sample_at(history, now, compensation, trim) else { continue };
        if driving {
            // The same measurement as a shared car's (vehtrace), for the car
            // a player's puppet drives here.
            let cursor = compensation.as_secs_f64() - DELAY.as_secs_f64() - (offset_of(history, now) + trim);
            if let Some(car) = puppets().by_player.get(id).and_then(|p| p.vehicle.guid()) {
                let rider = game::player_ped(m).is_some_and(|me| world::vehicle_of(m, me) == Some(car));
                let role = if rider { crate::vehtrace::Role::Rider } else { crate::vehtrace::Role::Watch };
                crate::vehtrace::note(crate::vehtrace::PLAYER_CAR | *id, role, history, cursor, game::coords(m, car), s.pos, rtt);
            }
        }
        // Other puppets' vehicles: a passenger's puppet rides in its driver's.
        let mut hosts: Vec<Host> = puppets()
            .by_player
            .iter()
            .filter(|(other, _)| *other != id)
            .filter_map(|(other, q)| match q.vehicle {
                Slot::Have { guid, model } => Some(Host { player: *other, vehicle: guid, model, shared: false }),
                _ => None,
            })
            .collect();
        hosts.extend(shared.iter().map(|&(player, vehicle, model)| Host { player, vehicle, model, shared: true }));
        // The car our player is in: someone riding with us sits in it.
        if let Some(car) = game::player_ped(m).and_then(|me| world::vehicle_of(m, me))
            && !hosts.iter().any(|h| h.vehicle == car)
            && let Some(model) = world::model_of(m, car)
        {
            hosts.push(Host { player: view.id.unwrap_or(0), vehicle: car, model, shared: false });
        }
        let mut p = puppets().by_player.remove(id).unwrap_or_else(Puppet::new);
        p.air.ingest_history(history);
        p.owner_walking_now = now.saturating_duration_since(*received) < Duration::from_millis(500)
            && owner_walking(newest);
        p.last_rtt_ms = rtt.map_or(-1.0, |r| r.as_secs_f32() * 1000.0);
        p.window.frame(*id, history, now, DELAY.saturating_sub(compensation), rtt);
        let Some((model, invalid_advertised)) = model_swap::resolve_remote_model(m, &mut p, *id, s.model) else {
            p.doing = "waiting for remote ped model";
            puppets().by_player.insert(*id, p);
            continue;
        };
        let epoch_model = if invalid_advertised { s.model } else { model };
        let arriving = history.iter().rev().take_while(|(st, _)| st.model == epoch_model)
            .last().map_or(now, |(_, at)| *at);
        model_swap::update_look_for_model(
            &mut p.look_epoch,
            s.model,
            model,
            invalid_advertised,
            arriving,
            view.look_received.get(id).copied(),
            view.looks.get(id),
            view.look_variants.get(id),
            &mut p.look,
            &mut p.look_variants,
            &mut p.look_preset,
        );
        let declared=unbound.get(id).is_some_and(|cars|cars.iter().any(|(model,at)|*model==s.vehicle && at.distance(v3(s.pos))<RIDE_NEAR));
        step(m, &mut p, &s, model, &hosts, *id, EntityRef::Player(*id), declared, confirmed_stationary(history, now), owner_fresh(history, now));
        if let Some(i) = p.impact.take() {
            hits.push(i);
        }
        puppets().by_player.insert(*id, p);
    }
    crate::timed(m, "outfit queue", || crate::outfit::step_queue(m));
    hits
}

/// Snapshot only real player replicas, never shared NPCs/objects. No native
/// queries while the puppets lock is held.
pub(crate) fn plate_guids() -> Vec<(u32, Guid)> {
    let p = puppets();
    if !p.on { return Vec::new(); }
    p.by_player.iter().filter_map(|(&id, actor)| actor.ped.guid().map(|guid| (id, guid))).collect()
}

pub(super) fn player_car(id: u32) -> Option<Guid> {
    let puppets = puppets();
    let p = puppets.by_player.get(&id)?;
    p.riding.or_else(|| p.vehicle.guid())
}

/// Only the player's own private driver replica, never a vehicle they ride in.
pub(super) fn driver_car(id: u32) -> Option<Guid> {
    puppets().by_player.get(&id)?.vehicle.guid()
}

/// Migrate only an already managed driver's replica. No world search, native
/// creation, ejection or move is performed by this handoff. A live cabin is
/// admissible only when the exact driver puppet is observed in its wheel.
pub(crate) fn promote_driver_car(m:&Mod,id:u32,object:u32,model:u64,declared:bool)->Result<Option<Slot>,()>{
    let mut ps=puppets();
    let mut aw=awaited();
    let mut ticket=aw.iter_mut().find(|w|w.key==VehicleKey::Player(id));
    let Some(p)=ps.by_player.get_mut(&id) else{return if ticket.is_none(){Ok(None)}else{Err(())}};
    if matches!(p.vehicle,Slot::None|Slot::Failed{..}) && ticket.is_none(){return Ok(None)}
    if !declared{return Err(())}
    match p.vehicle {
        Slot::Have{guid,model:had}|Slot::VerifyVehicle{guid,model:had,..} => {
            if world::existence(m,guid)==Some(false){
                p.vehicle=Slot::None;return Ok(None)
            }
            if had!=model || world::model_of(m,guid)!=Some(model) || !p.ped.guid().is_some_and(|d|
                world::seat_occupant(m,guid,-1)==Some(Some(d))) {return Err(())}
            if ticket.is_some(){return Err(())}
            p.vehicle=Slot::None;p.riding=Some(guid);p.lights.reset();
            return Ok(Some(Slot::Have{guid,model}))
        }
        Slot::Asked{model:had,..}|Slot::HeldVehicle{model:had} if had==model => {
            let w=ticket.as_mut().filter(|w|w.model==model).ok_or(())?;
            w.key=VehicleKey::Shared(object);
            return Ok(Some(std::mem::take(&mut p.vehicle)))
        }
        _=>{}
    }
    Err(())
}

/// The vehicles of other players' puppets here.
pub fn vehicles() -> Vec<Guid> {
    puppets().by_player.values().filter_map(|p| p.vehicle.guid()).collect()
}

/// Other players' private puppet vehicles paired with their owning player id.
pub fn player_vehicles() -> Vec<(u32, Guid)> {
    puppets().by_player.iter().filter_map(|(&id, p)| p.vehicle.guid().map(|g| (id, g))).collect()
}

/// New ambient replicas should not consume spawn slots outside the local scene.
fn ambient_replica_rank(continuing: bool, distance: Option<f32>, driving: bool, age: Duration) -> Option<f32> {
    if continuing { return Some(-1.0); }
    let reach = if driving { larp_net::server::RELEVANT } else { 120.0 };
    distance.filter(|d| (0.0..=reach).contains(d) && age <= Duration::from_secs(2))
}

#[test]
fn ambient_admission_prioritizes_fresh_nearby_replicas_without_abandoning_pending() {
    let fresh = Duration::from_millis(200);
    assert!(ambient_replica_rank(false, Some(10.0), false, fresh).unwrap()
        < ambient_replica_rank(false, Some(90.0), false, fresh).unwrap());
    assert_eq!(ambient_replica_rank(false, Some(135.0), false, fresh), None);
    assert_eq!(ambient_replica_rank(false, Some(135.0), true, fresh), Some(135.0));
    assert_eq!(ambient_replica_rank(false, Some(400.0), true, fresh), Some(400.0));
    assert_eq!(ambient_replica_rank(false, Some(400.1), true, fresh), None);
    assert_eq!(ambient_replica_rank(false, Some(10.0), true, Duration::from_secs(3)), None);
    assert_eq!(ambient_replica_rank(false, Some(f32::NAN), true, fresh), None);
    assert_eq!(ambient_replica_rank(true, None, false, Duration::from_secs(10)), Some(-1.0));
}

fn traffic_warm_model(state: &PlayerState, distance: f32, age: Duration) -> Option<u64> {
    let driving = flags::IN_VEHICLE | flags::DRIVER;
    (state.vehicle != 0 && state.seat == -1 && state.flags & driving == driving
        && state.flags & flags::DEAD == 0 && (0.0..=larp_net::server::RELEVANT).contains(&distance)
        && age <= Duration::from_millis(700)).then_some(state.vehicle)
}

#[test]
fn preloads_models_only_for_nearby_fresh_living_drivers() {
    let mut s = PlayerState { vehicle: 9, seat: -1, flags: flags::IN_VEHICLE | flags::DRIVER, ..PlayerState::default() };
    assert_eq!(traffic_warm_model(&s, 150.0, Duration::from_millis(600)), Some(9));
    assert_eq!(traffic_warm_model(&s, 400.0, Duration::ZERO), Some(9));
    assert_eq!(traffic_warm_model(&s, 400.1, Duration::ZERO), None);
    assert_eq!(traffic_warm_model(&s, 150.0, Duration::from_millis(701)), None);
    s.seat = 0;
    assert_eq!(traffic_warm_model(&s, 150.0, Duration::ZERO), None);
    s.seat = -1;
    s.flags |= flags::DEAD;
    assert_eq!(traffic_warm_model(&s, 150.0, Duration::ZERO), None);
}

/// Clones of other games' NPCs: made, steered and removed to match `view`'s
/// [`ObjectKind::Ped`] objects not ours. Gives back the impacts the player
/// gave them, for their owners.
pub fn tick_npcs(m: &Mod, view: &View) -> Vec<Impact> {
    let mut hits = Vec::new();
    if !puppets().on || !world::screen_faded_in(m) {
        return hits;
    }
    let me = view.id;
    let theirs = |id: &u32| view.objects.get(id).is_some_and(|o| o.kind == ObjectKind::Ped && Some(o.owner) != me);
    let mut gone: Vec<Puppet> = {
        let mut p = puppets();
        // One handed to us is left for `crate::npcs` to take over later this
        // tick: removed here, the person vanished at every change of hands
        // and was shared anew, over and over.
        let handed = |id: &u32| view.objects.get(id).is_some_and(|o| o.kind == ObjectKind::Ped && Some(o.owner) == me);
        let ids: Vec<u32> = p.by_object.keys().copied().filter(|id| !theirs(id) && !handed(id)).collect();
        ids.iter().filter_map(|id| p.by_object.remove(id)).collect()
    };
    for p in &mut gone {
        remove_object(m, p);
    }
    let now = Instant::now();
    let here = game::player_ped(m).and_then(|g| game::coords(m, g));
    let motion = crate::arrival::observer(here, now);
    let mut candidates = Vec::new();
    // Bound the extra streaming ring without taking slots from close traffic.
    const OUTER_TRAFFIC_SLOTS: usize = 8;
    const INNER_TRAFFIC_RING: f32 = 180.0;
    let mut outer_live = 0;
    {
        let p = puppets();
        for (id, object) in &view.objects {
            if !theirs(id) { continue; }
            let Some(history) = view.object_history.get(id) else { continue; };
            let Some((latest, received)) = history.back() else { continue; };
            // Do not abandon a submitted request: it still needs proof and may
            // result in a live entity. New work competes for the same budget,
            // so admit fresh local traffic first, not the oldest network IDs.
            let continuing = p.by_object.get(id).is_some_and(|p| !matches!(p.ped, Slot::None));
            let distance = here.map(|pos| pos.distance(v3(latest.pos)));
            let Some(rank) = ambient_replica_rank(continuing, distance, latest.vehicle != 0, now.saturating_duration_since(*received)) else { continue; };
            let outer = latest.vehicle != 0 && distance.is_some_and(|d| d > INNER_TRAFFIC_RING);
            if outer && continuing { outer_live += 1; }
            let car_waiting = latest.vehicle != 0 && p.by_object.get(id).is_some_and(|p|
                matches!(p.ped, Slot::Have { .. }) && matches!(p.vehicle, Slot::None));
            let car_bound = p.by_object.get(id).is_some_and(|p| p.vehicle.guid().is_some());
            // Retain submitted proofs and live work before *all* new work. Only
            // reorder admissions, including a bound driver still waiting for a car.
            let class = if !continuing { 2u8 } else if car_waiting { 1 } else { 0 };
            let rank = if class == 0 { rank } else {
                distance.zip(here).map_or(f32::INFINITY, |(d, at)| {
                    if now.saturating_duration_since(*received) > Duration::from_millis(700) { d }
                    else { crate::arrival::score(at, motion, latest.pos, latest.velocity, d) }
                })
            };
            candidates.push((class, rank, outer && !continuing, id, object, history, car_bound));
        }
    }
    candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)).then(a.3.cmp(b.3)));
    // Warm the model before waiting for the driver replica to materialize.
    // Limit this to two distinct, nearby models per window, and never create
    // a vehicle until drive_slot can prove identity and a clear spawn site.
    static LAST_TRAFFIC_WARM: Mutex<Option<Instant>> = Mutex::new(None);
    let warm = if here.is_some() {
        let mut last = LAST_TRAFFIC_WARM.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_millis(250)) {
            *last = Some(now);
            true
        } else { false }
    } else { false };
    if warm && let Some(here) = here {
        let mut upcoming: Vec<_> = candidates.iter().filter_map(|(_, _, _, _, _, history, bound)| {
            if *bound { return None; }
            let (s, received) = history.back()?;
            let distance = here.distance(v3(s.pos));
            traffic_warm_model(s, distance, now.saturating_duration_since(*received))
                .map(|model| (crate::arrival::score(here, motion, s.pos, s.velocity, distance), model))
        }).collect();
        upcoming.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        static RECENT: Mutex<crate::arrival::WarmHistory> = Mutex::new(crate::arrival::WarmHistory::new());
        let models = RECENT.lock().unwrap_or_else(|e| e.into_inner())
            .choose(now, upcoming.into_iter().map(|(_, model)| model));
        for model in models.into_iter().flatten() {
            if world::model_valid(m, model) { let _ = world::load_model(m, model); }
        }
    }
    for (_, _, outer_new, id, o, history, _) in candidates {
        if outer_new {
            if outer_live >= OUTER_TRAFFIC_SLOTS { continue; }
            outer_live += 1;
        }
        let Some(s) = sample(history, now, lead(view.player_rtt.get(&o.owner).copied(), history.back().is_some_and(|(s, _)| s.vehicle != 0))) else { continue };
        let model = if world::model_valid(m, o.model) { o.model } else { continue };
        let mut p = puppets().by_object.remove(id).unwrap_or_else(Puppet::new);
        p.air.ingest_history(history);
        step(m, &mut p, &s, model, &[], o.owner, EntityRef::Object(*id), false, confirmed_stationary(history, now), owner_fresh(history, now));
        if let Some(i) = p.impact.take() {
            hits.push(i);
        }
        puppets().by_object.insert(*id, p);
    }
    hits
}

/// Keeps a puppet's health at its player's and counts what the player took
/// off it; kills it when its player is dead, and makes it again after.
/// False when the puppet is not to be steered this tick.
///
/// A player replica measures local hit deltas with a health reserve: its NPC
/// injury threshold must not decide that a living player is dead. NPC replicas
/// retain their original health behavior; only player replicas use the reserve.
fn fight(m: &Mod, p: &mut Puppet, ped: Guid, s: &PlayerState, npc: bool) -> bool {
    let owner_hp = i32::from(s.health).max(1);
    let want = replica_health(owner_hp, npc);
    if s.flags & flags::DEAD != 0 {
        if !p.dead {
            m.log("puppet: its player died");
            world::set_health(m, ped, 0);
            p.dead = true;
        }
        p.doing = "dead";
        return false;
    }
    if p.dead {
        // Respawned: a new ped, where the player is now.
        m.log("puppet: its player respawned; a new ped");
        retire(m, ped);
        p.ped = Slot::None;
        p.dead = false;
        p.base = None;
        p.walk.reset(m, None);
        p.doing = "respawning";
        return false;
    }
    let proxy_dead = if npc { world::is_dead(m, ped) } else {
        // A player replica can still get up; DEAD_OR_DYING conflates the two.
        match m.call(larp_mod_api::natives::IS_ENTITY_DEAD, &larp_mod_api::Args::new().guid(ped)) {
            Some(result) => result.bool(),
            None => return false,
        }
    };
    if proxy_dead {
        // Killed here while its player lives (a blow bigger than its
        // health): count it, and a new ped stands in. Not at once: one that
        // dies again and again (traffic, a fire) was deleted and made many
        // times a second, and the game faulted on the churn.
        let died = *p.died_at.get_or_insert_with(Instant::now);
        if p.base.is_some() && game::player_ped(m).is_some_and(|me| world::damaged_by(m, ped, me)) {
            let lost = world::health(m,ped).zip(p.base.take()).map_or(0, |(hp,base)| base.saturating_sub(hp).max(0));
            p.hurt = p.hurt.saturating_add(lost.min(owner_hp));
        }
        if died.elapsed() < REMADE_AFTER {
            return false;
        }
        p.died_at = None;
        m.log("puppet: died here, its player did not; a new ped");
        retire_ped(m, ped, npc);
        p.ped = Slot::None;
        p.base = None;
        p.walk.reset(m, None);
        return false;
    }
    p.died_at = None;
    // In a group the player can fight, the game's own AI would fight back:
    // a puppet only does what its player does (a swing they threw plays for
    // SWING_HOLD), so a fight of its own is ended and the steering tasks it
    // again. Gently (`CLEAR_PED_TASKS`, at most every FIGHT_CLEAR_EVERY):
    // clearing a ped's tasks at once mid-melee with the player crashed the
    // game in the player's melee update (title+0x8119FD, 2026-12-07).
    throw_queued(m, p, ped);
    let swinging = p.swing_queued.is_some() || p.swung_at.is_some_and(|at| at.elapsed() < SWING_HOLD);
    // Near our player it reacts to events, so a hit plays the game's own
    // reaction on it; farther, it ignores them.
    let near = game::player_ped(m).and_then(|me| game::coords(m, me)).zip(game::coords(m, ped)).is_some_and(|(a, b)| a.distance(b) < REACT_RANGE);
    if near != p.events_open {
        world::block_events(m, ped, !near);
        p.events_open = near;
    }
    // A hit's reaction is the game's melee playing on it: left alone.
    let reacting = p.struck_at.is_some_and(|at| at.elapsed() < IMPACT_HOLD);
    if !swinging && !reacting && p.fight_cleared_at.is_none_or(|at| at.elapsed() >= FIGHT_CLEAR_EVERY) && world::in_combat(m, ped) {
        world::end_tasks(m, ped);
        p.fight_cleared_at = Some(Instant::now());
        p.walk.reset(m, Some(ped));
        p.fights_stopped += 1;
    }
    let Some(base) = p.base else {
        world::make_fightable(m, ped);
        p.liked = false;
        // A player's puppet has our player's max (the same kind of
        // character); an NPC its own health, as its owner's game has it.
        let max = if npc { want } else { replica_health(game::player_ped(m).and_then(|me| world::max_health(m, me)).unwrap_or(200).max(owner_hp), false) };
        world::set_max_health(m, ped, max);
        world::set_health(m, ped, want);
        world::clear_damage(m, ped);
        let got = world::health(m, ped).unwrap_or(0);
        if got > 0 {
            m.log(&format!("puppet: owner_hp={owner_hp} proxy_hp={got} proxy_max={max}"));
            p.base = Some(got);
        }
        return true;
    };
    let health = world::health(m, ped).unwrap_or(base);
    if health < base {
        let by_player = game::player_ped(m).is_some_and(|me| {
            world::damaged_by(m, ped, me) || world::vehicle_of(m, me).is_some_and(|v| world::damaged_by(m, ped, v))
        });
        if by_player {
            p.hurt = p.hurt.saturating_add((base - health).min(owner_hp));
            p.hurt_by_vehicle = game::player_ped(m).and_then(|me| world::vehicle_of(m, me)).is_some_and(|v| world::damaged_by(m, ped, v));
        }
        world::clear_damage(m, ped);
    }
    if health != want {
        // Back to its player's health: what we took off went to them.
        world::set_health(m, ped, want);
        p.base = world::health(m, ped).filter(|&h| h > 0);
    } else {
        // Even when no write was needed this sample is the next delta baseline.
        p.base = Some(health);
    }
    true
}

/// Moves `slot` on toward having an entity of `model` near `at`.
pub(crate) fn drive_slot(m: &Mod, slot: &mut Slot, key: Option<VehicleKey>, model: u64, at: Vector3, heading: f32, driver: Option<Guid>, background: bool) {
    drive_slot_with_player(m,slot,key,model,at,heading,driver,None,background)
}
fn drive_slot_with_player(m:&Mod,slot:&mut Slot,key:Option<VehicleKey>,model:u64,at:Vector3,heading:f32,driver:Option<Guid>,mut proof:Option<(&mut PlayerSpawnProof,Option<u32>)>,background:bool){
    let _freeze = crate::Freeze(m, "drive_slot", Instant::now());
    let vehicle = key.is_some();
    if !can_service(*slot, || crate::crashfix::admits_drawable(player_drawable(key, background))) { return; }
    let closest = |m: &Mod, at: Vector3| world::closest_ped(m, at, FIND_RADIUS);
    match *slot {
        Slot::VerifyVehicle {guid,model:had,next} if vehicle => {
            if Instant::now()<next{return}
            *slot=match world::existence(m,guid) {
                Some(false)=>Slot::None,
                Some(true) => match world::model_of(m,guid){
                    Some(current) if current==had=>Slot::Have{guid,model:had},
                    Some(_)=>Slot::None, // foreign handle; do not retire it
                    None=>Slot::VerifyVehicle{guid,model:had,next:Instant::now()+Duration::from_millis(500)},
                },
                None=>Slot::VerifyVehicle{guid,model:had,next:Instant::now()+Duration::from_millis(500)},
            };
            // If the requested model changed, never expose the previous model
            // to this frame's steering/seat path.
            if matches!(*slot,Slot::Have{..}) && had!=model{retire_car(m,guid);*slot=Slot::None;}
        }
        Slot::VerifyVehicle {..} => return,
        Slot::Have {guid,model:had} if vehicle => {
            match world::existence(m,guid){
                Some(true) if had==model=>{},
                Some(true)=>{if world::model_of(m,guid)==Some(had){retire_car(m,guid);}*slot=Slot::None;},
                Some(false)=>*slot=Slot::None,
                None=>*slot=Slot::VerifyVehicle{guid,model:had,next:Instant::now()+Duration::from_millis(500)},
            }
        }
        Slot::Have { guid, model: had } => {
            if had != model || !world::exists(m, guid) {
                if world::exists(m, guid) {
                    if vehicle {
                        retire_car(m, guid);
                    } else {
                        retire(m, guid);
                    }
                }
                *slot = Slot::None;
            }
        }
        Slot::None => {
            if !world::load_model(m, model) {
                if vehicle { gate(0); }
                return;
            }
            // A vehicle is not made on top of someone: it waits until the
            // spot is clear.
            // A car a player spawned is the one everyone sees: after a wait,
            // someone standing on its spot does not hold it back (the car
            // pushes them aside), and a plain local car of this game's own
            // there gives way. A friend's game held back every spawned car
            // for a car or a person on its spot (2026-12-11).
            // The budget first: it costs nothing, the searches below do.
            if vehicle && let Some(key) = key && !vehicle_turn_open(key, background) { gate(5); return; }
            let overdue = vehicle && manual_overdue(key);
            if vehicle && !overdue && someone_at(m, at, 3.0, driver) { gate(1); return; }
            let site = if vehicle { world::closest_vehicle_read(m, at, 2.5, 0) } else { Some(None) };
            let read = site.map(|maybe| maybe.map(|car| game::coords(m, car)));
            if vehicle && !spawn_site_clear(at, read) {
                // No answer, or a car whose place cannot be read, is no car
                // seen on the spot: a spawned car goes ahead after its wait.
                // In a friend's game every spot read as taken, every car of
                // every kind, ~90,000 times in 10 s (2026-12-11).
                let unknown = matches!(read, None | Some(Some(None)));
                if !(overdue && unknown) {
                    if overdue && let Some(Some(local)) = site && plain_local_car(m, local) {
                        crate::stats::event(format!("ev=spawn_site_cleared model={model:016x}"));
                        crate::npcs::delete_car(m, local);
                    }
                    gate(match read { None => 8, Some(Some(None)) => 9, _ => 2 });
                    return;
                }
                crate::stats::event(format!("ev=spawn_site_unknown model={model:016x} noread={}", u8::from(read.is_none())));
            }
            // A streamed-out replica may now be the player's car. Never replace that
            // protected, still-physical car with another copy at the same site.
            if vehicle && let Some(Some(local)) = occupied_by_us(m)
                && retired(local) && world::model_of(m, local) == Some(model)
                && game::coords(m, local).is_none_or(|here| here.distance(at) <= MADE_WITHIN) {
                gate(3);
                return;
            }
            if !vehicle && !ped_admission::admit() {return;}
            if let Some((state,_))=proof.as_mut(){
                if pending_ped_at(model,at) { return; }
                let Some(full)=crate::pool::ped_snapshot() else { crate::stats::event(format!("ev=player_spawn phase=baseline_unavailable model={model:016x}")); *slot=Slot::Failed{since:Instant::now()};return };
                state.before=full.into_iter().collect();
                state.next_probe=None;
                state.ambiguous=false;
                state.waiting_reported=false;
            }
            let before = if vehicle || proof.is_some() {None} else {closest(m, at)};
            let mut pending = 0;
            if let Some(key)=key {
                // One request for a spot at a time: two could not be told apart.
                {
                    let waits=awaited();
                    use vehicle_binding::Admission;
                    let existing=waits.iter().find(|w|w.key==key && w.model==model);
                    let direct_ok=crate::direct_car::available();
                    pending = blocking_pending(&waits, direct_ok);
                    // A direct car comes back by its id: a request beside it is no ambiguity.
                    let overlap=!direct_ok && waits.iter().any(|w|w.before.is_some() && vehicle_binding::overlaps(w.model==model,w.at.distance(at),MADE_WITHIN));
                    match vehicle_binding::admission(existing.map(|w|w.before.is_some()),overlap,false){
                        Admission::Resume=>{gate(4);if let Some(w)=existing{*slot=Slot::Asked{model,at:w.at,before:None,since:w.since};}return}
                        Admission::Hold=>{gate(4);*slot=Slot::HeldVehicle{model};return}
                        Admission::Wait=>{gate(4);workload(4);key.diag(m,1);*slot=Slot::Failed{since:Instant::now()};return}
                        Admission::Issue=>{}
                    }
                }
                // Share a process-wide budget across all network replica paths.
                // Keep spare slots for player and explicitly spawned cars.
                // (last request, last background one, a priority car last held back)
                {
                    let mut last = LAST_CAR.lock().unwrap_or_else(|e| e.into_inner());
                    let now = Instant::now();
                    let waiting = last.2.is_some_and(|at| at.elapsed() < Duration::from_secs(1));
                    if !vehicle_spawn_ready(key, background, pending, last.0.map(|at| at.elapsed()), last.1.map(|at| at.elapsed()), waiting) {
                        if priority(key) { last.2 = Some(now); }
                        gate(5);
                        return;
                    }
                    last.0 = Some(now);
                    if priority(key) { last.2 = None; }
                    if background || matches!(key, VehicleKey::Npc(_)) { last.1 = Some(now); }
                }
                // Asked directly, the car comes back by its request id: no
                // pool snapshot to tell it from the cars already there.
                let direct = if vehicle { crate::direct_car::submit(model, [at.x, at.y, at.z], heading) } else { None };
                // Refused directly while others are on their way: try again
                // later rather than search beside them.
                if vehicle && direct.is_none() && crate::direct_car::available()
                    && awaited().iter().any(|w| w.before.is_some()) {
                    gate(5); *slot=Slot::Failed{since:Instant::now()}; return;
                }
                let there = if direct.is_some() { std::collections::HashSet::new() } else {
                    let Some(pool)=crate::pool::vehicle_snapshot() else {
                        gate(6); workload(4); key.diag(m,0); *slot=Slot::Failed{since:Instant::now()}; return
                    };
                    pool.into_iter().map(|g|(g.low,g.high)).collect()
                };
                awaited().push(Awaited { probe:vehicle_binding::ProbeState::new(Instant::now()),key,model,at,since:Instant::now(),before:Some(there),direct });
                workload(0);
                if direct.is_some() {
                    *slot = Slot::Asked { model, at, before, since: Instant::now() };
                    return;
                }
            }
            let asked = if vehicle {
                world::request_vehicle(m, model, at, heading, if background { "ambient" } else { "priority" }, pending)
            } else {
                let result=if let Some((state,preset))=proof.as_mut(){
                    let (ok,used)=world::request_ped_with_preset(m,model,at,heading,player_spawn_preset(*preset,state.retried_here));
                    if ok { crate::stats::event(format!("ev=player_spawn phase=issued model={model:016x} preset={} retry={}",u8::from(used.is_some()),u8::from(state.retried_here))); }
                    ok
                }else{world::request_ped(m, model, at, heading)};
                ped_admission::returned(result);
                result
            };
            *slot = if asked { Slot::Asked { model, at, before, since: Instant::now() } }
                else if let Some(key)=key {gate(7);hold_vehicle(key,model);key.diag(m,4);Slot::HeldVehicle{model}}
                else { Slot::Failed { since: Instant::now() } };
        }
        Slot::Asked { model: asked_model, at: asked_at, before, since } => {
            // Never move, condition or retire an unidentified late ped from an
            // obsolete request. Failed is a three-second, non-mutating cooldown.
            if !vehicle && ped_request::stale(asked_model, model) {
                *slot = Slot::Failed { since: Instant::now() };
                return;
            }
            // Keep one bounded stationary recovery; every resubmission takes a
            // new complete baseline, so earlier, already-present actors are excluded.
            if let Some((state,_))=proof.as_mut() {
                let age = since.elapsed();
                if age >= SPAWN_WAIT && !state.waiting_reported {
                    state.waiting_reported = true;
                    crate::stats::event(format!("ev=player_spawn phase=awaiting_confirmation model={asked_model:016x} ambiguous={} retry={}",u8::from(state.ambiguous),u8::from(state.retried_here)));
                }
                // Keep the original baseline and continue probing after the
                // first warning; clearing it made late arrivals unbindable.
                if age >= PLAYER_SPAWN_PROOF {
                    if !state.before.is_empty() {
                        state.before.clear();
                        crate::stats::event(format!("ev=player_spawn phase=unresolved model={asked_model:016x} ambiguous={} retry={}",u8::from(state.ambiguous),u8::from(state.retried_here)));
                    }
                    if asked_at.distance(at)>2.0*FIND_RADIUS {
                        state.retried_here=false;
                        *slot=Slot::None;
                    } else if stationary_retry(age,state.retried_here,state.ambiguous) {
                        state.retried_here=true;
                        *slot=Slot::None;
                    }
                    return;
                }
            }
            let player = game::player_ped(m);
            let candidate=if let Some(key)=key {
                if asked_model!=model {hold_vehicle(key,asked_model);*slot=Slot::None;key.diag(m,5);return}
                match made_car(m,key,asked_model,asked_at){
                    Choice::Unique(g)=>Some(g),
                    Choice::Wait=>None,
                    Choice::Ambiguous=>{ workload(2);hold_vehicle(key,model);*slot=Slot::HeldVehicle{model};key.diag(m,2);return }
                }
            } else if let Some((state,_))=proof.as_mut(){state.claim(m,asked_model,asked_at)} else {closest(m,asked_at)};
            let found = candidate.filter(|g| {
                Some(*g) != before
                    && Some(*g) != player
                    && !is_puppet(*g)
                    && !retired(*g)
                    && !crate::objects::is_object(*g)
                    && !crate::is_ours(*g)
                    && world::model_of(m, *g) == Some(asked_model)
            });
            match found {
                Some(guid) => {
                    if let Some((state,_))=proof.as_mut(){state.before.clear();state.retried_here=false;crate::stats::event(format!("ev=player_spawn phase=bound model={asked_model:016x}"));}
                    m.log(&format!("puppet: found {guid}; placing"));
                    if !vehicle {
                        world::set_coords(m, guid, at);
                        world::set_heading(m, guid, heading);
                        m.log("puppet: obedient");
                        world::make_obedient(m, guid);
                    }
                    if vehicle {
                        m.call(larp_mod_api::natives::SET_ENTITY_AS_MISSION_ENTITY, &larp_mod_api::Args::new().guid(guid).bool(true).bool(true));
                        if let Some(key)=key{awaited().retain(|w| !(w.key==key && w.model==asked_model));key.diag(m,6);}
                    }
                    m.log("puppet: settled");
                    *slot = Slot::Have { guid, model: asked_model };
                }
                None if key.is_some_and(|k| since.elapsed() >= k.bind_window()) => { if let Some(key)=key{workload(3);hold_vehicle(key,model);key.diag(m,3);} *slot=Slot::HeldVehicle{model}; }
                None if !vehicle && proof.is_none() && since.elapsed() > SPAWN_WAIT => { ped_admission::timeout(); *slot = Slot::Failed { since: Instant::now() }; }
                None => {}
            }
        }
        Slot::HeldVehicle { model: held } => {if model!=held {*slot=Slot::None}}
        Slot::Failed { since } => {
            if since.elapsed() > Duration::from_secs(3) {
                *slot = Slot::None;
            }
        }
    }
}

/// Unlike a nearest-ped result, a local snapshot proves the candidate was
/// not already here when this particular CREATE_PED was submitted.
#[derive(Default, Debug)]
struct NpcSpawnProof {
    before: std::collections::HashSet<Guid>,
    checked: Option<Instant>,
    failed: Option<(u64, Vector3)>,
    // A successful dispatch with an unknown outcome must not be repeated for a moving owner.
    unresolved_model: Option<u64>,
}

const NPC_PENDING_LIMIT: usize = 3;
const NPC_PROOF_WINDOW: Duration = Duration::from_secs(12);
const NPC_DISCOVERY_EVERY: Duration = Duration::from_millis(180);

type NpcPoolSample = (Instant, std::sync::Arc<[Guid]>);
static NPC_AFTER: Mutex<Option<(Instant, Option<std::sync::Arc<[Guid]>>)>> = Mutex::new(None);

fn npc_pool_sample(now: Instant) -> Option<NpcPoolSample> {
    let mut cached = NPC_AFTER.lock().unwrap_or_else(|e| e.into_inner());
    if cached.as_ref().is_none_or(|(when, _)| now.saturating_duration_since(*when) >= NPC_DISCOVERY_EVERY) {
        *cached = Some((now, crate::pool::ped_snapshot().map(Into::into)));
    }
    cached.as_ref().and_then(|(when, all)| Some((*when, all.clone()?)))
}

fn npc_can_submit(unresolved: Option<u64>, failed: Option<(u64, Vector3)>, model: u64, target: Vector3) -> bool {
    unresolved != Some(model) && failed.is_none_or(|(old_model, old)| old_model != model || old.distance(target) > 2.0 * FIND_RADIUS)
}

/// A moving owner does not invalidate the original spawn proof. Keep
/// probing at the submitted position; only reuse a proven replica within
/// a bounded distance of its present target.
fn npc_keep_probing(asked: u64, model: u64, elapsed: Duration) -> bool {
    model == asked && elapsed <= NPC_PROOF_WINDOW
}

fn npc_can_place(target_drift: f32) -> bool {
    (0.0..=4.0 * FIND_RADIUS).contains(&target_drift)
}

fn npc_probe_due(sampled: Instant, submitted: Instant, checked: Option<Instant>) -> bool {
    sampled > submitted && checked != Some(sampled)
}

fn drive_npc_ped(m: &Mod, p: &mut Puppet, model: u64, at: Vector3, heading: f32) {
    if !can_service(p.ped, || crate::crashfix::admits_drawable(false)) { return; }
    match p.ped {
        Slot::Have { guid, model: had } => {
            match world::existence(m, guid) {
                Some(false) => {
                    crate::outfit::cancel_ped(guid);
                    p.ped = Slot::None;
                }
                Some(true) if had != model && world::model_of(m, guid) == Some(had) => {
                    retire(m, guid);
                    p.ped = Slot::None;
                }
                Some(true) if world::model_of(m, guid).is_some_and(|actual| actual != had) => {
                    // A recycled GUID is not this replica; do not touch it.
                    crate::outfit::cancel_ped(guid);
                    p.ped = Slot::None;
                }
                _ => {}
            }
        }
        Slot::None => {
            let now = Instant::now();
            if !npc_can_submit(p.npc_spawn.unresolved_model, p.npc_spawn.failed, model, at) || pending_ped_at(model, at) {
                return;
            }
            let active = puppets().by_object.values().filter(|p| matches!(
                p.ped, Slot::Asked {since, ..} if now.saturating_duration_since(since) <= SPAWN_WAIT
            )).count();
            if active >= NPC_PENDING_LIMIT || !world::load_model(m, model) || !ped_admission::admit() {
                return;
            }
            let Some(all) = crate::pool::ped_snapshot() else { return };
            p.npc_spawn.before = all.into_iter().collect();
            p.npc_spawn.checked = None;
            let asked = world::request_ped(m, model, at, heading);
            ped_admission::returned(asked);
            if asked {
                p.npc_spawn.unresolved_model = Some(model);
                p.ped = Slot::Asked { model, at, before: None, since: Instant::now() };
            } else {
                p.npc_spawn.failed = Some((model, at));
                p.npc_spawn.before.clear();
            }
        }
        Slot::Asked { model: asked, at: origin, since, .. } => {
            if !npc_keep_probing(asked, model, since.elapsed()) {
                if since.elapsed() > SPAWN_WAIT { ped_admission::timeout(); }
                p.npc_spawn.failed = Some((asked, origin));
                p.npc_spawn.before.clear();
                p.ped = Slot::None;
                return;
            }
            let Some((sampled, all)) = npc_pool_sample(Instant::now()) else { ped_admission::npc_evidence(0); return };
            if !npc_probe_due(sampled, since, p.npc_spawn.checked) { return }
            p.npc_spawn.checked = Some(sampled);
            let Some(local) = game::player_ped(m) else { return };
            let mut issue = 1;
            let candidates = ped_identity::new_handles(&p.npc_spawn.before, all.iter().copied()).map(|g| {
                if g == local || is_puppet(g) || crate::objects::is_object(g) || crate::is_ours(g)
                    || crate::skin::is_own(g) || crate::npcs::is_shared(g) {
                    return Ok(None);
                }
                let live = world::model_of(m, g).filter(|v| *v != 0);
                if live.is_some_and(|candidate| candidate != asked) {return Ok(None)}
                let loc = game::coords(m, g);
                let site = loc.and_then(|v| ped_spawn_distance(origin, v));
                let candidate = vehicle_binding::candidate(g, asked, live, site.map(|(d,_)| d), FIND_RADIUS);
                if matches!(candidate, Ok(None)) { return Ok(None) }
                if loc.is_some_and(|at| pending_player_ped(g, asked, at)) {return Ok(None)}
                // Ambient, including a new unrelated one, is not ours.
                match is_script_spawn(m, g) {
                    Some(true) => { if candidate.is_err() { issue = issue.max(3); } candidate }
                    Some(false) => { issue = issue.max(2); Ok(None) }
                    None => { issue = issue.max(3); Err(()) }
                }
            });
            match vehicle_binding::resolve(candidates) {
                Choice::Unique(guid) => {
                    ped_admission::npc_evidence(4);
                    p.npc_spawn.unresolved_model = None;
                    p.npc_spawn.before.clear();
                    if !npc_can_place(origin.distance(at)) {
                        // The original body was identified, but its owner
                        // moved too far. Retire it before releasing this ticket.
                        retire(m, guid);
                        p.npc_spawn.failed = Some((asked, origin));
                        p.ped = Slot::None;
                        return;
                    }
                    p.npc_spawn.failed = None;
                    world::set_coords(m, guid, at);
                    world::set_heading(m, guid, heading);
                    world::make_obedient(m, guid);
                    p.ped = Slot::Have { guid, model: asked };
                }
                Choice::Ambiguous => {
                    p.npc_spawn.before.clear();
                    p.npc_spawn.failed = Some((asked, origin));
                    p.ped = Slot::None;
                    ped_admission::npc_evidence(5);
                }
                Choice::Wait => { ped_admission::npc_evidence(issue); }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod npc_discovery_tests {
    use super::*;
    #[test]
    fn ground_snap_match_stays_local_and_below_request() {
        let at = Vector3::new(0., 0., 10.);
        assert_eq!(ped_spawn_distance(at, Vector3::new(1., 0., 4.)), Some((1., true)));
        for other in [Vector3::new(0., 0., 16.), Vector3::new(0., 0., 1.), Vector3::new(3., 0., 4.)] {
            assert!(ped_spawn_distance(at, other).is_some_and(|(d, ground)| d >= FIND_RADIUS && !ground));
        }
        assert!(ped_spawn_sites_overlap(at, Vector3::new(0., 0., 20.)));
        assert!(!ped_spawn_sites_overlap(at, Vector3::new(0., 0., 22.)));
    }
    #[test]
    fn movement_does_not_cancel_inflight_discovery_or_authorize_an_unbounded_jump() {
        assert!(npc_keep_probing(7, 7, Duration::from_secs(1)));
        assert!(!npc_keep_probing(7, 8, Duration::from_secs(1)));
        assert!(npc_keep_probing(7, 7, SPAWN_WAIT + Duration::from_millis(1)));
        assert!(!npc_keep_probing(7, 7, NPC_PROOF_WINDOW + Duration::from_millis(1)));
        assert!(npc_can_place(9.0));
        assert!(!npc_can_place(20.0));
        assert!(!npc_can_place(f32::NAN));
    }
    #[test]
    fn retry_requires_disjoint_site_or_changed_model() {
        let origin = Vector3::new(0., 0., 0.);
        let failed = Some((7, origin));
        assert!(!npc_can_submit(None, failed, 7, origin));
        assert!(!npc_can_submit(None, failed, 7, Vector3::new(FIND_RADIUS, 0., 0.)));
        assert!(npc_can_submit(None, failed, 7, Vector3::new(2. * FIND_RADIUS + 1., 0., 0.)));
        assert!(npc_can_submit(None, failed, 8, origin));
        assert!(!npc_can_submit(Some(7), failed, 7, Vector3::new(300., 0., 0.)));
        assert!(npc_can_submit(Some(7), failed, 8, origin));
    }
    #[test]
    fn probe_requires_an_unseen_post_submit_pool_sample() {
        let submit = Instant::now();
        let after = submit + NPC_DISCOVERY_EVERY;
        assert!(!npc_probe_due(submit, submit, None));
        assert!(!npc_probe_due(after, submit, Some(after)));
        assert!(npc_probe_due(after, submit, None));
    }
}

fn step(m: &Mod, p: &mut Puppet, s: &PlayerState, model: u64, hosts: &[Host], player: u32, entity: EntityRef, pending_host: bool, authority_parked: bool, fresh_owner: bool) {
    let target = v3(s.pos);
    let in_vehicle = s.flags & flags::IN_VEHICLE != 0 && s.vehicle != 0;
    let player_replica = matches!(entity, EntityRef::Player(_));
    if player_replica && !in_vehicle && matches!(p.ped, Slot::None) && p.pending_swap.is_none()
        && player_airborne(s.flags, s.velocity[2])
    {
        p.doing = "waiting for player landing";
        return;
    }
    if p.ped.guid().is_none() {
        p.weapon = 0;
        p.base = None;
        p.stale_knockdown = None;
        p.player_floor_attempt = None;
        p.player_hard_floor_since = None;
        p.air.reset_active(s.time);
    }
    if let (EntityRef::Player(_), Slot::Have { guid, model: had }) = (entity, p.ped) {
        match player_ped_presence(&mut p.ped_missing_since, Instant::now(), world::existence(m, guid)) {
            PlayerPedPresence::Wait => {
                p.doing = "waiting to verify player ped";
                return;
            }
            PlayerPedPresence::Gone => {
                crate::outfit::cancel_ped(guid);
                p.ped = Slot::None;
                p.model_swap.reset();
            }
            PlayerPedPresence::Present => match ped_identity::bound(
                had, model, world::model_of(m, guid), game::player_ped(m) == Some(guid),
            ) {
                // Late outfit metadata must not make a visible, correctly modeled
                // replica disappear on vehicle exit. Dress it in place; use a
                // creation-only preset on its next natural spawn.
                ped_identity::Bound::Keep => {
                    model_swap::on_keep(m, p, guid, had, model, target, s, in_vehicle, player);
                }
                ped_identity::Bound::Wait => {
                    p.doing = "waiting to verify player ped model";
                    return;
                }
                ped_identity::Bound::Forget => {
                    crate::outfit::cancel_ped(guid);
                    p.ped = Slot::None;
                    p.model_swap.reset();
                }
                ped_identity::Bound::Retire => {
                    model_swap::step_model_swap(m, p, guid, had, model, target, s, in_vehicle, player);
                }
            },
        }
    } else {
        p.ped_missing_since = None;
        if player_replica {
            if !model_swap::drive_pending_without_old(m, p, model, target, s, player) {
                let proof = Some((&mut p.player_spawn,p.look_preset));
                drive_slot_with_player(m, &mut p.ped, None, model, target, s.heading, None,proof,false);
            }
        } else {
            drive_npc_ped(m, p, model, target, s.heading);
            if let Slot::Have { guid, model: had } = p.ped
                && (world::existence(m, guid) != Some(true) || world::model_of(m, guid) != Some(had)) {
                return;
            }
        }
    }
    let Slot::Have {guid:ped, model:bound}=p.ped else {
        if let EntityRef::Player(id) = entity { crate::ride::release_driver(m, id); }
        p.doing = "spawning";
        return;
    };
    if !player_replica && bound != model { p.doing="waiting for changed ped model"; return; }
    if matches!(entity, EntityRef::Object(_)) && NPC_BARE.load(std::sync::atomic::Ordering::Relaxed) {
        p.doing = "bare";
        return;
    }
    if bound == model && let Some(items) = p.look.as_deref() {
        crate::timed(m, "dressing a puppet", || crate::outfit::dress(m, &mut p.dressed, ped, model, items, &p.look_variants));
    }
    // Its player's health is theirs to keep (their game applies the hits):
    // here the puppet only carries the buffer.
    p.health = s.health;
    if !fight(m, p, ped, s, matches!(entity, EntityRef::Object(_))) {
        if let EntityRef::Player(id) = entity { crate::ride::release_driver(m, id); }
        p.air.reset_active(s.time);
        // A locally lethal hit must be sent from this guid now, not a later replacement.
        if p.hurt > 0 { struck(m, p, ped, entity); }
        return;
    }
    if s.weapon != p.weapon && p.armed_at.is_none_or(|at| at.elapsed() >= ARM_EVERY) {
        p.armed_at = Some(Instant::now());
        if world::set_weapon(m, ped, s.weapon) {
            p.weapon = s.weapon;
        }
    }
    struck(m, p, ped, entity);
    // A player in a vehicle is liked, so that others get in beside them; on
    // foot they can be fought.
    if !matches!(entity, EntityRef::Object(_)) && p.liked != in_vehicle {
        if in_vehicle {
            world::make_liked(m, ped);
        } else {
            world::make_fightable(m, ped);
        }
        p.liked = in_vehicle;
    }
    // A passenger rides in any puppet's or shared vehicle of its model
    // nearby, a driver in a shared object (the game's objects steer that).
    // At a high ping the car here and the player's place drift apart, and the
    // car changes hands a round trip after they get in: a copy of their own
    // made then lands on top of the car and throws everyone about. So the car
    // they are in is kept, and a driver takes one with a free wheel before it
    // is theirs.
    let passenger = in_vehicle && s.seat >= 0;
    // If the sender supplied an exact network object, do not search by
    // proximity or create a private driver copy while that object streams in.
    let exact = if player_replica && in_vehicle && s.seat_parent != 0 {
        let Some(host)=crate::objects::seat_vehicle(s.seat_parent) else {
            p.doing="waiting for registered seat vehicle"; return;
        };
        if !hosts.iter().any(|h|h.shared && h.vehicle==host && h.model==s.vehicle)
            || world::model_of(m,host)!=Some(s.vehicle) {
            p.doing="waiting for verified seat vehicle"; return;
        }
        Some(host)
    } else { None };
    let ride = |h: &&Host| {
        if let Some(host)=exact { return h.shared && h.vehicle==host && h.model==s.vehicle; }
        if h.model != s.vehicle || !(passenger || h.shared) {
            return false;
        }
        let theirs = h.player == player;
        let kept = p.riding == Some(h.vehicle);
        let reach = if kept || (h.shared && theirs) { RIDE_KEPT } else { RIDE_NEAR };
        game::coords(m, h.vehicle).is_some_and(|c| c.distance(target) < reach)
            && (passenger || theirs || kept || world::ped_in_seat(m, h.vehicle, -1).is_none_or(|at| at == ped))
    };
    if in_vehicle {
        p.walk.reset(m, Some(ped));
    }
    let key=match entity {EntityRef::Player(id)=>VehicleKey::Player(id),EntityRef::Object(id)=>VehicleKey::Npc(id)};
    if exact.is_none() && in_vehicle && pending_host && !hosts.iter().any(|h| p.riding==Some(h.vehicle) && ride(&h)){
        key.diag(m,9);p.doing="waiting for shared vehicle";return
    }
    let found=if !in_vehicle {None} else if let Some(kept)=hosts.iter().find(|h|p.riding==Some(h.vehicle) && ride(h)){Some(kept)}else{
        match vehicle_binding::unique(hosts.iter().filter(ride)){
            Choice::Wait=>None, Choice::Unique(host)=>Some(host),
            Choice::Ambiguous=>{key.diag(m,8);p.doing="waiting for unambiguous host";return}
        }
    };
    if in_vehicle && let Some(host) = found {
        // A passenger rides in the driver's puppet vehicle; its own copy
        // (if it had one before the driver's came) goes.
        if let Some(own) = p.vehicle.guid() {
            if own != host.vehicle {
                p.lights.stop_horn_and_reset(m, own);
                retire_car(m, own);
            }
            p.vehicle = Slot::None;
        }
        // Selecting the right object and being safe to board its current physical
        // replica are separate facts. Keep reporting its real residual while
        // the sole object motion writer catches up; never steer from here.
        let residual=game::coords(m,host.vehicle).map(|c|c.distance(target)).filter(|d|d.is_finite());
        p.error=residual.unwrap_or(-1.);
        let check_due = p.seated_check.is_none_or(|at| at.elapsed() >= Duration::from_millis(if exact.is_some(){350}else{1000})) || p.riding != Some(host.vehicle) || p.last_ride_seat != Some(s.seat);
        if check_due {
            p.seated_check = Some(Instant::now());
            p.last_ride_seat = Some(s.seat);
            let observed = world::seat_occupant(m, host.vehicle, i32::from(s.seat));
            if observed == Some(Some(ped)) {
                p.seat_fails = (Some(host.vehicle), 0);
                p.ride_status="riding (seat verified)";
                p.boarding = None;
                p.seat_miss = None;
            } else {
                let since = *p.seat_miss.get_or_insert_with(Instant::now);
                if since.elapsed() > Duration::from_secs(4) && p.seat_said.is_none_or(|at| at.elapsed() > Duration::from_secs(20)) {
                    p.seat_said = Some(Instant::now());
                    let near=residual.unwrap_or(-1.);
                    let now_in = world::vehicle_of(m, ped) == Some(host.vehicle);
                    crate::stats::event(format!(
                        "ev=seat_stuck seat={} in_car={} boarding={} speed={:.0} car_m={:.1} secs={:.0}",
                        s.seat, u8::from(now_in), u8::from(p.boarding.is_some()), s.speed, near, since.elapsed().as_secs_f32()
                    ));
                }
                // Never force a remote ped into another occupant (including the local
                // passenger), or into a seat whose native lookup failed.
                if !crate::ride::may_board(observed) {
                    p.boarding = None;
                    p.riding = Some(host.vehicle);
                    p.ride_status="waiting for free verified seat";
                    p.doing=p.ride_status;
                    return;
                }
                if exact.is_some() && !can_reseat(residual,s.speed,p.last_rtt_ms) {
                    p.boarding=None;
                    p.ride_status="waiting for host position";
                    p.riding=Some(host.vehicle);
                    p.doing=p.ride_status;
                    return;
                }
                p.ride_status="boarding (seat unverified)";
                // In by the door while the car stands; put in the seat if it
                // moves off or the way in does not get there.
                match p.boarding {
                    Some((car, since)) if car == host.vehicle && since.elapsed() < if exact.is_some(){Duration::from_millis(650)}else{BOARD_FOR} && s.speed < 1.0 => {}
                    None if s.speed < 1.0 => {
                        world::board(m, ped, host.vehicle, i32::from(s.seat));
                        p.boarding = Some((host.vehicle, Instant::now()));
                    }
                    _ => {
                        if seat_or_keep_aboard(m, p, ped, host.vehicle, i32::from(s.seat)) {
                            p.boarding=Some((host.vehicle,Instant::now()));
                        }
                    }
                }
            }
        }
        p.riding = Some(host.vehicle);
        let _ = host.player;
        if let EntityRef::Player(id) = entity { crate::ride::sync_driver(m, id, ped, (!passenger).then_some(host.vehicle)); }
        keep_aboard(m, p, ped, host.vehicle);
        p.air.reset_active(s.time);
        p.doing=p.ride_status;
        return;
    }
    p.riding = None;
    p.boarding = None;
    if in_vehicle && passenger {
        let since = *p.seat_miss.get_or_insert_with(Instant::now);
        if since.elapsed() > Duration::from_secs(3) && p.seat_said.is_none_or(|at| at.elapsed() > Duration::from_secs(20)) {
            p.seat_said = Some(Instant::now());
            crate::stats::event(format!("ev=no_host_car seat={} hosts={} speed={:.0} secs={:.0}", s.seat, hosts.len(), s.speed, since.elapsed().as_secs_f32()));
        }
    } else {
        p.seat_miss = None;
    }
    if in_vehicle {
        if vehicle_binding::without_host(s.seat,s.flags & flags::DRIVER !=0)==vehicle_binding::MissingHost::Wait {
            key.diag(m,7);p.doing="waiting for vehicle host";return
        }
        // A copy wrecked here while its owner's is whole (a helicopter copy
        // that brushed wires burned on, 2026-12-12) cannot be mended: a dead
        // vehicle stays dead. It is retired and made again.
        if let Some(old) = p.vehicle.guid()
            && !crate::damage::wrecked(s)
            && p.copy_renewed.is_none_or(|at| at.elapsed() > COPY_RENEW_EVERY)
            && m.call(larp_mod_api::natives::IS_ENTITY_DEAD, &larp_mod_api::Args::new().guid(old)).is_some_and(|r| r.bool())
        {
            p.copy_renewed = Some(Instant::now());
            crate::stats::event(format!("ev=copy_renewed model={:016x}", s.vehicle));
            p.lights.stop_horn_and_reset(m, old);
            retire_car(m, old);
            p.vehicle = Slot::None;
        }
        // An aircraft copy made in the air drops out of the spot it is
        // looked for at before it is told apart, and its request was held
        // for good: a hovering player's helicopter never showed after a
        // reload (2026-12-12). After a while it is asked for again; a copy
        // that turns up late is swept as a double of the new one.
        if matches!(p.vehicle, Slot::HeldVehicle { .. }) && crate::flight::flies(m, s.vehicle) {
            if p.held_since.get_or_insert_with(Instant::now).elapsed() > AIRCRAFT_HOLD {
                crate::stats::event(format!("ev=aircraft_hold_retry model={:016x}", s.vehicle));
                forget_held(key, s.vehicle);
                p.vehicle = Slot::None;
                p.held_since = None;
            }
        } else {
            p.held_since = None;
        }
        // Only the confirmed driver may create and steer a private replica.
        if p.vehicle.guid().is_none() {
            p.doors = 0;
            p.engine = None;
            p.lights.reset();
        }
        drive_slot(m, &mut p.vehicle, Some(key), s.vehicle, target, s.heading, Some(ped), matches!(entity, EntityRef::Object(_)));
        let Some(veh) = p.vehicle.guid() else {
            p.doing = "vehicle spawning";
            return;
        };
        let check_due = p.seated_check.is_none_or(|at| at.elapsed() > Duration::from_secs(1));
        if check_due {
            p.seated_check = Some(Instant::now());
            // A private replica can become locally occupied between snapshots.
            // Do not evict its driver or trust a failed seat lookup.
            match world::seat_occupant(m, veh, -1) {
                Some(Some(at)) if at == ped => p.seat_fails = (Some(veh), 0),
                observed if crate::ride::may_board(observed) => { seat_or_keep_aboard(m, p, ped, veh, -1); }
                _ => {}
            }
        }
        let (source, object_id) = match entity {
            EntityRef::Object(id) => ("npc_copy", id),
            _ => ("player_copy", 0),
        };
        steer_vehicle(m, p, veh, s, authority_parked, fresh_owner, false, source, object_id);
        if let EntityRef::Player(id) = entity { crate::ride::sync_driver(m, id, ped, Some(veh)); }
        keep_aboard(m, p, ped, veh);
        p.air.reset_active(s.time);
        return;
    }
    if let EntityRef::Player(id) = entity { crate::ride::sync_driver(m, id, ped, None); }
    if p.vehicle.guid().is_none() && game::in_any_vehicle(m, ped).unwrap_or(false) {
        // Was riding, now on foot: out where the player is.
        world::set_coords(m, ped, target);
    }
    if let Some(veh) = p.vehicle.guid() {
        // Out of the vehicle: the puppet steps out where the player is.
        world::set_coords(m, ped, target);
        p.lights.stop_horn_and_reset(m, veh);
        retire_car(m, veh);
        p.vehicle = Slot::None;
        p.walk.reset(m, Some(ped));
    }
    if s.flags & flags::SHOOTING != 0 && s.aim != [0.0; 3] && p.shot_at.is_none_or(|at| at.elapsed() >= SHOT_EVERY) {
        p.shot_at = Some(Instant::now());
        world::shoot(m, ped, v3(s.aim), s.weapon);
    }
    // Crouching only while standing: a crouch task would end a walk.
    let still = s.flags & (flags::WALKING | flags::RUNNING | flags::SPRINTING) == 0;
    if s.flags & flags::CROUCHING != 0 && s.flags & flags::AIMING == 0 && still {
        if p.ducked_at.is_none_or(|at| at.elapsed() >= DUCK_FOR) {
            p.ducked_at = Some(Instant::now());
            world::duck(m, ped, DUCK_FOR.as_millis() as i32 + 250);
        }
        p.doing = "crouched";
        p.walk.reset(m, Some(ped));
        return;
    }
    p.ducked_at = None;
    if matches!(entity, EntityRef::Object(_)) && !NPC_TASKS.load(std::sync::atomic::Ordering::Relaxed) {
        // Put along its path with no tasks of its own (it slides).
        if game::coords(m, ped).is_some_and(|c| c.distance(target) > 0.15) {
            world::set_coords(m, ped, target);
            world::set_heading(m, ped, s.heading);
        }
        p.doing = "placed";
        return;
    }
    steer_on_foot(m, p, ped, s, player_replica);
}

/// Whether other games' people walk by go-to tasks (`mod sixm npctasks off`
/// places them instead), to tell the tasks' faults apart.
static NPC_TASKS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Other games' people are only made, nothing else (`mod sixm npcbare`).
static NPC_BARE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_npc_bare(on: bool) -> String {
    NPC_BARE.store(on, std::sync::atomic::Ordering::Relaxed);
    format!("NPC clones only made: {on}")
}

pub fn set_npc_tasks(on: bool) -> String {
    NPC_TASKS.store(on, std::sync::atomic::Ordering::Relaxed);
    format!("NPC clones walk by tasks: {on}")
}

// Only the owning client authorizes player death. An NPC proxy uses different
// incapacitation thresholds; a reserve keeps ordinary melee from killing it first.
// Hit deltas use the measured before/after, never the reserve as player damage.
fn replica_health(owner: i32, npc: bool) -> i32 {
    if npc { owner } else { owner.saturating_add(256) }
}

fn owner_walking(s: &PlayerState) -> bool {
    s.health > 0 && s.flags & (flags::DEAD | flags::RAGDOLL | flags::IN_VEHICLE | flags::JUMPING | flags::CLIMBING | flags::VAULTING | flags::IN_AIR) == 0
        && s.vehicle == 0 && s.speed > 0.35 && s.velocity[2].abs() < 1.5
        && s.flags & (flags::WALKING | flags::RUNNING | flags::SPRINTING) != 0
}

fn knockdown_repair_due(stuck: Duration, last: Option<Duration>) -> bool {
    stuck >= Duration::from_secs(2) && last.is_none_or(|d| d >= Duration::from_secs(15))
}

fn steer_on_foot(m: &Mod, p: &mut Puppet, ped: Guid, s: &PlayerState, player_replica: bool) {
    let Some(at) = game::coords(m, ped) else { return };
    let target = v3(s.pos);
    let error = at.distance(target);
    p.note(error);
    // How far off is too far grows with the speed: a runner's state is farther
    // off without anything wrong (MTA's warp distance does the same).
    let snap = SNAP_ON_FOOT + s.speed;
    let sunk = target.z - at.z;
    let flat_error = (target.x - at.x).hypot(target.y - at.y);
    let climb_delta = p.prev_target_z.map(|z| (z - target.z).abs());
    p.prev_target_z = Some(target.z);
    let reacting = p.struck_at.is_some_and(|at| at.elapsed() < IMPACT_HOLD);
    let airborne_task = p.air.is_active();
    // Do not task or teleport a body across the map when its owner has already
    // recovered. Only a sustained disagreement with fresh walking samples qualifies.
    let stuck = player_replica && p.owner_walking_now && owner_walking(s) && !airborne_task && !reacting
        && world::is_ragdoll(m, ped);
    let now = Instant::now();
    if stuck {
        let (g, since) = *p.stale_knockdown.get_or_insert((ped, now));
        if g != ped { p.stale_knockdown = Some((ped, now)); }
        else if knockdown_repair_due(now.saturating_duration_since(since), p.knockdown_repair_at.map(|t| now.saturating_duration_since(t))) {
            // No immediate task clear on an active melee/ragdoll ped.
            retire_ped(m, ped, false);
            p.ped = Slot::None;
            p.base = None;
            p.walk.reset(m, None);
            p.swing_queued = None;
            p.died_at = None;
            p.stale_knockdown = None;
            p.knockdown_repair_at = Some(now);
            p.doing = "recovering remote knockdown";
            crate::stats::event(format!("ev=player_knockdown_recovery hp={} speed={:.1}", s.health, s.speed));
        }
        return;
    }
    p.stale_knockdown = None;
    let grounded = !player_airborne(s.flags, s.velocity[2]) && !airborne_task && !reacting;
    let stable = climb_delta.is_some_and(|delta| delta <= 0.05);
    if error <= snap || sunk <= 0.75 || !grounded || !stable {
        p.player_hard_floor_since = None;
    }
    // The Z-only hard lift on an ambient NPC faulted in SET_ENTITY_COORDS.
    // Keep ambient replicas on their normal steering path; only the player
    // floor repair uses a hard move and copies the sender's full position.
    if player_floor_candidate(player_replica, flat_error, sunk, grounded, stable) {
        let now = Instant::now();
        let since = *p.sunk_since.get_or_insert(now);
        if player_floor_retry_ready(p.player_floor_attempt, now, target)
            && now.saturating_duration_since(since) > Duration::from_millis(350)
            && larp_mod_api::script::entity::has_collision_loaded_around_entity(m, ped) == Some(true)
        {
            p.player_floor_attempt = Some((now, target));
            if world::set_coords(m, ped, target).is_some() {
                p.doing = "corrected player floor";
            }
            p.sunk_since = None;
            p.walk.reset(m, Some(ped));
            return;
        }
    } else {
        p.sunk_since = None;
    }
    let since = match p.ped_since {
        Some((g, at)) if g == ped => at,
        _ => {
            p.ped_since = Some((ped, Instant::now()));
            Instant::now()
        }
    };
    let swinging = p.swing_queued.is_some() || p.swung_at.is_some_and(|at| at.elapsed() < SWING_HOLD);
    // The take-off code clears this whenever it takes the copy over (a
    // ragdoll, a swing, a jump or climb) or hands it back on landing; on main
    // it is `tasked`. Here the walk order lives in `p.walk`, so the same signal
    // drops it: an order from before a jump is never taken for one still running.
    let mut walk_order = Some((Instant::now(), 0.0, 0.0));
    let outcome = crate::takeoff::drive_air_and_ragdoll(
        m,
        &mut p.air,
        ped,
        at,
        s,
        snap,
        reacting,
        swinging,
        since.elapsed() >= FRESH,
        &mut p.aiming,
        &mut walk_order,
        &mut p.jumps,
    );
    if walk_order.is_none() {
        p.walk.reset(m, Some(ped));
    }
    if let crate::takeoff::AirDriveOutcome::Hold(doing) = outcome {
        p.doing = doing;
        return;
    }
    if error > snap {
        if player_replica {
            let Some(wait) = player_vertical_snap_delay(flat_error, sunk, grounded, stable) else {
                p.doing = "waiting for player floor";
                p.walk.clear_boost(m, ped);
                p.walk.forget();
                return;
            };
            if sunk > 0.75 {
                let now = Instant::now();
                let since = *p.player_hard_floor_since.get_or_insert(now);
                if now.saturating_duration_since(since) < wait
                    || !player_floor_retry_ready(p.player_floor_attempt, now, target)
                    || larp_mod_api::script::entity::has_collision_loaded_around_entity(m, ped) != Some(true)
                {
                    p.doing = "waiting for player collision";
                    p.walk.clear_boost(m, ped);
                    p.walk.forget();
                    return;
                }
                p.player_hard_floor_since = None;
                p.player_floor_attempt = Some((now, target));
            }
        }
        p.snaps += 1;
        world::set_coords(m, ped, target);
        world::set_heading(m, ped, s.heading);
        p.walk.reset(m, Some(ped));
        p.doing = "put in place";
        return;
    }
    // A task only when the ped can take one: not just made, not dead,
    // ragdolling, falling or getting up (a refused task faults the title's
    // task helper).
    if since.elapsed() < FRESH || !world::can_take_task(m, ped) {
        p.held += 1;
        p.doing = "waiting to be steerable";
        p.walk.clear_boost(m, ped);
        p.walk.forget();
        return;
    }
    if s.flags & flags::AIMING != 0 && s.aim != [0.0; 3] {
        let pace = if s.flags & flags::SPRINTING != 0 {
            3.0
        } else if s.flags & flags::RUNNING != 0 {
            2.0
        } else if s.flags & flags::WALKING != 0 || s.speed > 0.3 {
            if s.speed > 5.5 { 3.0 } else if s.speed > 2.6 { 2.0 } else { 1.0 }
        } else {
            0.0
        };
        let aim = v3(s.aim);
        let lead = if pace > 0.0 { (s.speed * 0.75).max(1.5) } else { 0.0 };
        let up = if pace > 0.0 { 0.0 } else { world::STAND };
        let [dx, dy] = travel_lead(s.velocity, lead);
        let to = Vector3::new(target.x + dx, target.y + dy, target.z + up);
        let due = p.aiming.is_none_or(|(at, was, was_pace)| {
            let moved = was.distance(aim) > AIM_MOVED || was_pace != pace || (pace > 0.0 && at.elapsed() >= RETASK);
            moved && (at.elapsed() >= AIM_EVERY || (was.distance(aim) > 30.0 && at.elapsed() >= AIM_EVERY / 2)) || at.elapsed() >= AIM_AGAIN || error > 1.5 && at.elapsed() >= RETASK / 2
        });
        if due {
            if world::go_aiming(m, ped, to, aim, pace.max(1.0), if pace > 0.0 { 0.25 } else { 0.0 }).is_some() {
                p.aiming = Some((Instant::now(), aim, pace));
                p.walk.clear_boost(m, ped);
                p.walk.forget();
                p.doing = "aiming";
                return;
            }
            // The native is gone for this run: walk as before.
        } else {
            p.doing = "aiming";
            return;
        }
    } else if p.aiming.take().is_some() {
        // The weapon comes down; the go-to below starts again.
        world::end_tasks(m, ped);
        p.walk.reset(m, Some(ped));
    }
    p.doing = crate::walk::steer(m, &mut p.walk, ped, at, s, player_replica);
}

#[path = "puppet_facing.rs"]
#[allow(dead_code)]
mod facing;
use facing::travel_lead;

/// Our player, on foot (not `driver`), within `radius` of `at`. Passers-by
/// do not count: each game has its own, and a puppet car braking for one the
/// driver never saw falls far behind.
fn someone_at(m: &Mod, at: Vector3, radius: f32, driver: Option<Guid>) -> bool {
    let on_foot = |g: Guid| Some(g) != driver && !game::in_any_vehicle(m, g).unwrap_or(false);
    let player = game::player_ped(m).filter(|p| on_foot(*p)).and_then(|p| game::coords(m, p));
    let near = |c: Vector3| {
        let (dx, dy, dz) = (c.x - at.x, c.y - at.y, c.z - at.z);
        dx * dx + dy * dy <= radius * radius && dz.abs() < 3.0
    };
    player.is_some_and(near)
}

/// Whether someone on foot stands in the way of a vehicle at `at` about to
/// be pushed at `v`: in its lane (about 2 m either side) from its front to
/// where it gets in the next ~0.8 s. (The push, not the vehicle's velocity
/// now: that is zero while it stands for someone, and it would then be
/// pushed into them the tick after.)
fn someone_ahead(m: &Mod, v: Vector3, at: Vector3, driver: Option<Guid>) -> bool {
    let speed = (v.x * v.x + v.y * v.y).sqrt();
    if speed < 0.5 {
        return false;
    }
    let (dx, dy) = (v.x / speed, v.y / speed);
    let reach = (speed * 0.8).clamp(2.0, 12.0);
    // From just past the bonnet to the reach, a point every ~2 m.
    let steps = (reach / 2.0).ceil() as i32;
    (0..=steps).any(|i| {
        let d = 3.5 + reach * i as f32 / steps as f32;
        someone_at(m, Vector3::new(at.x + dx * d, at.y + dy * d, at.z), 2.0, driver)
    })
}

/// The front wheels' angle (radians, left positive) for the turn `s` is
/// making: from how fast its heading changes at its speed, eased. `kept` is
/// the heading, when, and the angle last time.
fn wheel_angle(kept: &mut Option<(f32, Instant, f32)>, s: &PlayerState, now: Instant) -> f32 {
    /// Between the axles (m), an ordinary car's.
    const WHEELBASE: f32 = 2.9;
    let Some((heading, at, angle)) = *kept else {
        *kept = Some((s.heading, now, 0.0));
        return 0.0;
    };
    let dt = now.saturating_duration_since(at).as_secs_f32();
    // Measured over a little while: one frame's change is mostly noise.
    if dt < 0.05 {
        return angle;
    }
    let turn = ((s.heading - heading + 540.0) % 360.0) - 180.0;
    let (sin, cos) = s.heading.to_radians().sin_cos();
    let forward = -sin * s.velocity[0] + cos * s.velocity[1];
    let want = if forward.abs() > 1.0 { (WHEELBASE * turn.to_radians() / dt / forward).atan().clamp(-0.6, 0.6) } else { 0.0 };
    let angle = angle + (want - angle) * 0.5;
    *kept = Some((s.heading, now, angle));
    angle
}

/// `mod sixm cardebug`: lines left to log about how a puppet car moves, tick by tick.
pub static CARDEBUG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub static CARGAIN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x40000000); // 2.0

// Limit the correction on top of actual driver velocity, not the driver's
// speed itself. Vector limiting keeps a diagonal error from getting two caps.
fn vehicle_correction(dx: f32, dy: f32, gain: f32, speed: f32) -> (f32, f32) {
    let gain = gain.clamp(0.0, 12.0);
    let (x, y) = (dx * gain, dy * gain);
    let scale = ((2.5 + 0.20 * speed.abs()).min(7.0) / x.hypot(y).max(0.001)).min(1.0);
    (x * scale, y * scale)
}
/// Whether a copy's pitch or roll (`pitch_off`, `roll_off`: degrees from the
/// owner's) is far enough off to turn it back to the owner's. Which way a car
/// faces is its owner's: a copy rolled onto its roof here while the owner's
/// is upright is put back, with a rider aboard too. With a rider (or no one)
/// aboard (`protect`) only a real roll-over counts, so bumps don't jolt the
/// passenger's view.
fn tilted_off(pitch_off: f32, roll_off: f32, protect: bool) -> bool {
    let limit = if protect { 60.0 } else { 15.0 };
    pitch_off.abs() > limit || roll_off.abs() > limit
}

/// The owner's yaw rate (rad/s, + turns the heading up) from their sampled
/// heading (degrees) over at least 50 ms, eased: one frame's change is
/// mostly noise. `kept` is the heading, when, and the rate last time.
fn owner_yaw_rate(kept: &mut Option<(f32, Instant, f32)>, heading: f32, now: Instant) -> f32 {
    let Some((last, at, rate)) = *kept else {
        *kept = Some((heading, now, 0.0));
        return 0.0;
    };
    let dt = now.saturating_duration_since(at).as_secs_f32();
    if dt < 0.05 {
        return rate;
    }
    // Over a long gap (a pause, a teleport) there is no rate to speak of.
    let seen = if dt > 0.5 { 0.0 } else { (((heading - last + 540.0) % 360.0) - 180.0).to_radians() / dt };
    let rate = rate + (seen - rate) * 0.5;
    *kept = Some((heading, now, rate));
    rate
}

/// The yaw rate (rad/s) to give a moving copy: the owner's own (`owner`),
/// plus what closes the heading error `off` (degrees, owner's minus the
/// copy's) in about a quarter of a second. Capped, lower with a rider
/// aboard (`protect`), so a big error turns it round smoothly.
fn yaw_command(owner: f32, off: f32, protect: bool) -> f32 {
    let close = (off.to_radians() * 4.0).clamp(-1.5, 1.5);
    let cap = if protect { 2.5 } else { 4.0 };
    (owner + close).clamp(-cap, cap)
}

fn vehicle_turn(turn: f32, dt: f32) -> f32 {
    let dt = dt.clamp(0.0, 0.10);
    (turn * (1.0 - (-8.0 * dt).exp())).clamp(-155.0 * dt, 155.0 * dt)
}
/// An unreadable query or unreadable coordinates never authorize creation.
/// A confirmed nearby car on another level does not block this deck.
fn spawn_site_clear(at: Vector3, read: Option<Option<Option<Vector3>>>) -> bool {
    match read {
        Some(None) => true,
        Some(Some(Some(car))) => (car.z - at.z).abs() > 1.5
            || (car.x - at.x).hypot(car.y - at.y) > 1.8,
        None | Some(Some(None)) => false,
    }
}

/// Use actual owner snapshots, not the predicted speed which reaches zero
/// when packets go missing. Accept the slower parked-object heartbeat.
fn owner_fresh(history: &VecDeque<(PlayerState, Instant)>, now: Instant) -> bool {
    history.back().is_some_and(|(_, rx)| now.saturating_duration_since(*rx) <= Duration::from_millis(250))
}
fn confirmed_stationary(history: &VecDeque<(PlayerState, Instant)>, now: Instant) -> bool {
    let mut last = history.iter().rev();
    let (Some((latest, rx)), Some((before, prev_rx))) = (last.next(), last.next()) else { return false; };
    let delta = rx.saturating_duration_since(*prev_rx);
    now.saturating_duration_since(*rx) <= Duration::from_millis(1250)
        && (Duration::from_millis(20)..=Duration::from_millis(1250)).contains(&delta)
        && latest.vehicle != 0 && before.vehicle == latest.vehicle && before.seat == latest.seat
        && latest.speed.abs() < 1.0 && before.speed.abs() < 1.0
        && latest.velocity.iter().chain(before.velocity.iter()).all(|v| v.abs() < 1.0)
        && v3(latest.pos).distance(v3(before.pos)) < 1.0
}

fn can_reseat(residual:Option<f32>,speed:f32,rtt_ms:f32)->bool {
    // Account for a bounded fraction of travel over the link. Do not let high
    // RTT, a corrupt speed report or a match on model authorize distant entry.
    let reach=RIDE_NEAR+(speed.abs().min(70.)*(0.5*rtt_ms/1000.).clamp(0.,0.20)).min(8.);
    residual.is_some_and(|d|d.is_finite() && (0.0..=reach).contains(&d))
}
#[cfg(test)]
#[test]
fn never_issue_seat_command_to_displaced_or_unreadable_host() {
    assert!(can_reseat(Some(0.3),0.,250.));
    assert!(can_reseat(Some(13.),45.,300.));
    assert!(can_reseat(Some(RIDE_NEAR),0.,0.));
    for miss in [Some(34.7),Some(314.),None,Some(f32::NAN),Some(-1.)]{assert!(!can_reseat(miss,70.,1800.));}
}

/// The vertical speed written to a copy that keeps its own (`local`, read
/// back from the game): its wheels and weight still move it, but never more
/// than 2 m/s off the owner's (`owner`). Written back unbounded, a falling
/// speed is fed again every tick, gravity adds to it, and the car goes
/// through the road.
fn own_vertical(local: f32, owner: f32) -> f32 {
    local.clamp(owner - 2.0, owner + 2.0)
}

/// A copy `below` metres under the owner's place (`flat` metres from it
/// across) and still falling at `vz` has gone through the road. A copy on
/// a lower road (under a bridge) is not falling.
fn fell_under(below: f32, flat: f32, vz: f32) -> bool {
    below > 4.0 && flat < 15.0 && vz < -5.0
}

/// How far (m, across) a car copy may be off its owner's before it is put
/// there: past what following by speed closes (a few metres a second).
const DESYNC_M: f32 = 12.0;

/// Whether a car copy `far` metres off, for `for_` so far, is put on its
/// owner's place: only one a player rides in or a player's own car
/// (`eligible`), after a second, and not again within the cooldown.
fn desync_due(far: f32, for_: Option<Duration>, eligible: bool, cooldown: bool) -> bool {
    eligible && cooldown && far > DESYNC_M && for_.is_some_and(|d| d >= Duration::from_secs(1))
}

fn vehicle_recovery_due(error: f32, speed: f32, still_for: Duration, cooldown: bool) -> bool {
    error > 35.0 && speed.abs() < 1.0 && still_for >= Duration::from_secs(1) && cooldown
}

fn velocity_after_rotation(local_rider: bool, npc_copy: bool, protected: bool) -> bool {
    local_rider || (npc_copy && !protected)
}

fn npc_wake_due(fresh: bool, grounded: bool, gap: f32, speed: f32, local_speed: Option<f32>, still: Duration, cooldown: bool) -> bool {
    fresh && grounded && gap.is_finite() && gap >= 3.0
        && speed.is_finite() && speed >= 5.0
        && local_speed.is_some_and(|v| (0.0..1.0).contains(&v))
        && still >= Duration::from_millis(300) && cooldown
}

// Vehicle-native longitudinal recovery on the same stretch of road.
// Use real source speed rather than a slow kick that guarantees a growing gap.
fn traffic_forward_nudge(delta: Vector3, velocity: [f32; 3], heading: f32, readback: f32) -> Option<(Vector3, f32)> {
    if !heading.is_finite() || !(0.0..0.5).contains(&readback)
        || delta.z.abs() > 1.0 || !delta.z.is_finite()
        || !velocity.iter().all(|v| v.is_finite()) { return None; }
    let (sin, cos) = heading.to_radians().sin_cos();
    let (fx, fy) = (-sin, cos);
    let forward = velocity[0] * fx + velocity[1] * fy;
    let side = velocity[0] * fy - velocity[1] * fx;
    let ahead = delta.x * fx + delta.y * fy;
    let across = delta.x * fy - delta.y * fx;
    ((3.0..=28.0).contains(&ahead) && across.abs() <= 2.0
        && (4.0..=18.0).contains(&forward) && side.abs() <= forward * 0.25)
        .then_some((Vector3::new(fx, fy, 0.0), (forward + (ahead * 0.15).min(2.0)).min(18.0)))
}

#[test]
fn stalled_traffic_nudge_never_chases_across_a_lane_or_deck() {
    let forward = [0., 10., 0.];
    let at = Vector3::new(0., 10., 0.);
    assert_eq!(traffic_forward_nudge(at, forward, 0., 0.).map(|(_, speed)| speed), Some(11.5));
    assert_eq!(traffic_forward_nudge(at, [0., 17.5, 0.], 0., 0.).map(|(_, speed)| speed), Some(18.0));
    assert!(traffic_forward_nudge(at, [0., 23., 0.], 0., 0.).is_none());
    assert!(traffic_forward_nudge(at, forward, 0., 1.).is_none());
    assert!(traffic_forward_nudge(at, forward, 180., 0.).is_none());
    assert!(traffic_forward_nudge(at, [-10., 4., 0.], 0., 0.).is_none());
    assert!(traffic_forward_nudge(Vector3::new(3., 10., 0.), forward, 0., 0.).is_none());
    assert!(traffic_forward_nudge(Vector3::new(0., 10., 2.), forward, 0., 0.).is_none());
    assert!(traffic_forward_nudge(Vector3::new(0., 100., 0.), forward, 0., 0.).is_none());
}

#[derive(Debug)]
struct TrafficBurst {
    guid: Guid,
    start: Instant,
    last: Instant,
    origin: Vector3,
    gap: f32,
    attempts: u8,
}

const TRAFFIC_RECOVERY_WINDOW: Duration = Duration::from_millis(1500);
const TRAFFIC_RECOVERY_ATTEMPTS: u8 = 10;
fn traffic_burst_due(age: Duration, since_call: Duration, attempts: u8) -> bool {
    age < TRAFFIC_RECOVERY_WINDOW && since_call >= Duration::from_millis(120) && attempts < TRAFFIC_RECOVERY_ATTEMPTS
}

#[test]
fn traffic_follow_through_has_a_fixed_end_and_rate() {
    use std::time::Duration as D;
    assert!(traffic_burst_due(D::from_millis(1400), D::from_millis(120), 9));
    assert!(!traffic_burst_due(D::from_millis(1500), D::from_millis(120), 9));
    assert!(!traffic_burst_due(D::from_millis(1400), D::from_millis(119), 9));
    assert!(!traffic_burst_due(D::from_millis(1400), D::from_millis(120), 10));
}

fn traffic_push(m: &Mod, veh: Guid, driver: Option<Guid>, at: Vector3, target: Vector3,
    s: &PlayerState, readback: f32) -> bool {
    use larp_mod_api::{Args, natives as n};
    let Some(h) = world::heading(m, veh) else { return false; };
    let Some((dir, speed)) = traffic_forward_nudge(
        Vector3::new(target.x - at.x, target.y - at.y, target.z - at.z), s.velocity, h, readback)
    else { return false; };
    let args = Args::new().guid(veh);
    if retired(veh) || crate::tp::busy() || world::model_of(m, veh) != Some(s.vehicle)
        || !replica_seats_match(m, veh, driver)
        || [n::_IS_ENTITY_FROZEN, n::IS_ENTITY_STATIC, n::_IS_VEHICLE_BROUGHT_TO_HALT]
            .into_iter().any(|native| !m.call(native, &args).is_some_and(|r| !r.bool()))
        || !m.call(n::IS_ENTITY_IN_AIR, &args).is_some_and(|r| !r.bool())
        || !m.call(n::HAS_COLLISION_LOADED_AROUND_ENTITY, &args).is_some_and(|r| r.bool())
    { return false; }
    // Expand the clearance check with the commanded speed instead of
    // pushing faster into the old short check. Unknown queries block it.
    let checks = ((speed + 3.0) / 2.5).ceil() as u32;
    let clear = (0..checks).all(|i| {
        let d = 3.5 + i as f32 * 2.5;
        let point = Vector3::new(at.x + dir.x*d, at.y + dir.y*d, at.z);
        !someone_at(m, point, 2.5, driver)
            && world::closest_vehicle_read(m, point, 2.5, 0) == Some(None)
    });
    clear && m.call(n::SET_VEHICLE_FORWARD_SPEED, &Args::new().guid(veh).float(speed).bool(false)).is_some()
}

fn replica_seats_match(m: &Mod, car: Guid, driver: Option<Guid>) -> bool {
    use larp_mod_api::{Args, natives as n};
    let args = Args::new().guid(car);
    let count = m.call(n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS, &args).map(|r| r.int());
    count.is_some_and(|n| (0..=15).contains(&n)
        && world::seat_occupant(m, car, -1) == Some(driver)
        && (0..n).all(|i| world::seat_occupant(m, car, i) == Some(None)))
}

#[test]
fn moving_npc_wake_requires_a_measured_stall_and_fresh_motion() {
    let still = Duration::from_millis(500);
    assert!(npc_wake_due(true, true, 30., 16., Some(0.2), still, true));
    assert!(!npc_wake_due(false, true, 30., 16., Some(0.2), still, true));
    assert!(!npc_wake_due(true, false, 30., 16., Some(0.2), still, true));
    assert!(!npc_wake_due(true, true, 30., 0., Some(0.2), still, true));
    assert!(!npc_wake_due(true, true, 30., 16., None, still, true));
    assert!(!npc_wake_due(true, true, 30., 16., Some(2.0), still, true));
    assert!(!npc_wake_due(true, true, 30., 16., Some(0.2), still, false));
}

#[test]
fn npc_velocity_follows_heading_without_changing_other_replica_order() {
    assert!(velocity_after_rotation(true, false, true));
    assert!(velocity_after_rotation(false, true, false));
    assert!(!velocity_after_rotation(false, true, true));
    assert!(!velocity_after_rotation(false, false, false));
}

fn cabin_correction(previous: (f32, f32), desired: (f32, f32), dt: f32) -> (f32, f32) {
    let (dx, dy) = (desired.0 - previous.0, desired.1 - previous.1);
    let f = (7.0 * dt.clamp(0.0, 0.10) / dx.hypot(dy).max(0.001)).min(1.0);
    (previous.0 + dx * f, previous.1 + dy * f)
}

/// Compare observed replica displacement with the integrated owner motion
/// over the exact same local interval. A stale mean is not evidence that a
/// passenger failed to keep up with the owner's instantaneous speed.
#[derive(Clone,Copy,Debug)]
struct CabinTravelSample {
    actual: Vector3,
    owner: (f32,f32),
    at: Instant,
}
#[derive(Debug)]
struct CabinTravelAnchor {
    car: Guid,
    from: Instant,
    origin: Vector3,
    last: Instant,
    velocity: (f32,f32),
    integrated: (f32,f32),
}
#[derive(Debug,Default)]
struct CabinTravel {
    anchor: Option<CabinTravelAnchor>,
    last: Option<CabinTravelSample>,
}
impl CabinTravel {
    fn sample(&mut self, car: Guid, now: Instant, pos: Vector3, owner:(f32,f32)) -> Option<CabinTravelSample> {
        if ![pos.x,pos.y,pos.z,owner.0,owner.1].iter().all(|v|v.is_finite()) {
            *self=Self::default();
            return None;
        }
        if let Some(a) = self.anchor.as_mut() && a.car==car
            && now.saturating_duration_since(a.last)<=Duration::from_millis(175) {
            let step=now.saturating_duration_since(a.last).as_secs_f32();
            a.integrated.0+=(a.velocity.0+owner.0)*0.5*step;
            a.integrated.1+=(a.velocity.1+owner.1)*0.5*step;
            a.last=now;
            a.velocity=owner;
            let dt=now.saturating_duration_since(a.from).as_secs_f32();
            if dt>=0.25 {
                self.last=Some(CabinTravelSample{
                    actual: Vector3::new((pos.x-a.origin.x)/dt,(pos.y-a.origin.y)/dt,(pos.z-a.origin.z)/dt),
                    owner:(a.integrated.0/dt,a.integrated.1/dt),at:now,
                });
                a.from=now;
                a.origin=pos;
                a.integrated=(0.0,0.0);
            }
            return self.last.filter(|s| now.saturating_duration_since(s.at)<=Duration::from_millis(170));
        }
        self.anchor=Some(CabinTravelAnchor{car,from:now,origin:pos,last:now,velocity:owner,integrated:(0.0,0.0)});
        self.last=None;
        None
    }
}
fn cabin_target_bias(desired:(f32,f32), gap:f32, precise:bool) -> (f32,f32) {
    let regular = (0.55 * (gap - 0.25).max(0.0)).min(7.0);
    // Improve small errors without raising the large-error ceiling.
    let cap = if precise { regular.max((1.9 * (gap - 0.025).max(0.0)).min(1.85)) } else { regular };
    let scale=(cap/desired.0.hypot(desired.1).max(0.001)).min(1.0);
    (desired.0*scale,desired.1*scale)
}
/// Correct extra longitudinal lag only when the replica is demonstrably
/// rolling in the same direction as its driver. A speed write alone is not
/// proof of motion. Never boost a stop, an obstruction, or a lateral slide.
fn cabin_forward_assist(delta:(f32,f32), owner:(f32,f32), travel:(f32,f32)) -> (f32,f32) {
    if ![delta.0,delta.1,owner.0,owner.1,travel.0,travel.1].iter().all(|v|v.is_finite()) { return (0.0,0.0); }
    let speed=owner.0.hypot(owner.1);
    if speed < 8.0 { return (0.0,0.0); }
    let axis=(owner.0/speed,owner.1/speed);
    let along=delta.0*axis.0+delta.1*axis.1;
    let cross=delta.0*axis.1-delta.1*axis.0;
    let pace=travel.0*axis.0+travel.1*axis.1;
    let side=travel.0*axis.1-travel.1*axis.0;
    if along <= 0.65 || cross.abs() > 2.0 || pace < speed*0.55 || side.abs() > speed*0.35 {
        return (0.0,0.0);
    }
    let amount=(along-0.65).min((speed-pace-0.5).max(0.0)*0.65).min(2.0);
    (axis.0*amount,axis.1*amount)
}

/// Only a shared, real passenger cabin may be released from a local physics latch.
fn cabin_release_allowed(shared:bool, seat:Option<i8>, retired_or_travelling:bool, braking:Option<bool>) -> bool {
    shared && seat.is_some_and(|s|s>=0) && !retired_or_travelling && braking == Some(false)
}
// Flag bits: frozen, static, halted. Unknown query results are not proof of a latch.
fn cabin_latches(f:Option<bool>, s:Option<bool>, h:Option<bool>) -> (u8,u8) {
    let vals=[f,s,h]; let mut known=0; let mut active=0;
    for (bit,val) in vals.into_iter().enumerate() { if let Some(on)=val {known |= 1<<bit; if on {active |= 1<<bit;}} }
    (known,active)
}
fn cabin_vertical(local: f32, owner: f32, dz: f32, flat_gap: f32, dt: f32) -> f32 {
    // Match a rising/falling trajectory early, not the height of a different road or deck.
    if flat_gap > 8.0 || dz.abs() > 2.5 || owner.abs() < 0.4 || dz * owner <= 0.0 { return local; }
    let step = 8.0 * dt.clamp(0.0, 0.10);
    local + (owner - local).clamp(-step, step)
}

/// `mod sixm flightlog`: a line a second about a flying copy.
pub static FLIGHTLOG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn steer_vehicle(m: &Mod, p: &mut Puppet, veh: Guid, s: &PlayerState, authority_parked: bool, fresh_owner: bool, close_timing: bool, source:&str, car_id:u32) {
    let _freeze = crate::Freeze(m, "steer_vehicle", Instant::now());
    p.cabin_track = None;
    let occupied = occupied_by_us(m);
    let local_rider = occupied == Some(Some(veh));
    let local_driver = crate::drive::local_driver(occupied, veh, || game::player_ped(m).and_then(|me| world::seat_occupant(m, veh, -1).map(|d| d == Some(me))));
    if local_driver == Some(true) {
        crate::drive::release(m, veh, false);
        p.lights.stop_horn_and_reset(m, veh);
        p.ambient_burst = None;
        p.doing = "holding for local driver authority";
        return;
    }
    let protect = local_rider || occupied.is_none();
    crate::damage::follow(m, veh, s);
    if crate::damage::wrecked(s) {
        crate::drive::release(m, veh, crate::drive::may_leave_parked(local_driver));
        if p.engine != Some(false) { world::set_engine(m, veh, false); p.engine = Some(false); }
        p.lights.stop_horn_and_reset(m, veh);
        p.ambient_burst = None;
        p.doing = "replica wreck (no blast)";
        return;
    }
    for door in 0..world::DOORS {
        if (p.doors ^ s.doors) & 1 << door != 0 {
            world::set_door(m, veh, door, s.doors & 1 << door != 0);
        }
    }
    p.doors = s.doors;
    // A moving car runs, whatever the sender says.
    let engine = s.flags & flags::ENGINE != 0 || s.speed > 1.0;
    if p.engine.is_none() {
        world::keep_whole(m, veh);
    }
    if p.engine != Some(engine) {
        world::set_engine(m, veh, engine);
        p.engine = Some(engine);
    }
    crate::vehicle_lights::apply(m, veh, s.lights, fresh_owner, &mut p.lights, Instant::now());
    // A copy's blades stood still on the ground while its owner's turned
    // (2026-12-12): its puppet pilot gives no throttle, so the rotor never
    // spins up. A running aircraft copy is kept running, blades at speed.
    if engine && crate::flight::flies(m, s.vehicle)
        && p.rotor_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
    {
        p.rotor_at = Some(Instant::now());
        if !world::engine_running(m, veh) {
            world::set_engine(m, veh, true);
        }
        m.call(larp_mod_api::natives::SET_HELI_BLADES_FULL_SPEED, &larp_mod_api::Args::new().guid(veh));
    }
    let Some(at) = game::coords(m, veh) else { return };
    let target = v3(s.pos);
    let error = at.distance(target);
    p.note(error);
    let now = Instant::now();
    let prior = p.vehicle_tick.replace((veh, now)).filter(|(g, _)| *g == veh);
    if prior.is_none() || !protect { p.cabin_bias = (0.0, 0.0); }
    let dt = prior.map_or(1.0 / 30.0, |(_, t)| now.saturating_duration_since(t).as_secs_f32());
    let driver = p.ped.guid();
    // A boat with nobody at its helm, or far from the camera, is anchored by
    // the game: velocity writes read back 0 and the copy sat in place while
    // its owner went on (2026-12-11: 45 s, put in place every 3 s). It anchors
    // again whenever it comes to a stop (6 s stuck after its owner stopped
    // to turn), so it is let go again every half second. A helicopter on
    // floats is anchored the same way when it rests on water: a copy made
    // there while its owner hovered sat on the sea 18 m under them with its
    // velocity set (2026-12-12); let go, it climbed at once.
    if (crate::flight::floats(m, s.vehicle) || crate::flight::flies(m, s.vehicle))
        && p.boat_freed.is_none_or(|(g, t)| g != veh || t.elapsed() >= Duration::from_millis(500)) {
        use larp_mod_api::{Args, natives as n};
        let first = p.boat_freed.is_none_or(|(g, _)| g != veh);
        if p.boat_born.is_none_or(|(g, _)| g != veh) { p.boat_born = Some((veh, Instant::now())); }
        p.boat_freed = Some((veh, Instant::now()));
        m.call(n::SET_BOAT_ANCHOR, &Args::new().guid(veh).bool(false));
        if first {
            m.call(n::SET_BOAT_LOW_LOD_ANCHOR_DISTANCE, &Args::new().guid(veh).float(9999.0));
            if FLIGHTLOG.load(std::sync::atomic::Ordering::Relaxed) { m.log(&format!("boat: anchor let go car={car_id}")); }
        }
    }
    // Helicopters and planes fly the owner's path on all three axes, with
    // the owner's whole rotation (flight.rs); the road follower below would
    // let one sink and tip in level flight.
    if crate::flight::flies(m, s.vehicle) {
        let turned = world::rotation(m, veh).map_or([s.pitch, s.roll, s.heading], |r| [r.x, r.y, r.z]);
        let step = crate::flight::step([at.x, at.y, at.z], turned, s.pos, [s.pitch, s.roll, s.heading], s.velocity, dt, fresh_owner);
        if step.snap {
            p.snaps += 1;
            p.window.snapped();
            crate::stats::event(format!("ev=vehicle_recover src={source} car={car_id} why=flight err_m={error:.1} rtt_ms={:.0}", p.last_rtt_ms));
            world::set_coords(m, veh, target);
        }
        // Rotation first: writing it can zero the velocity in the same frame.
        if let Some(r) = step.rotation {
            world::set_rotation(m, veh, Vector3::new(r[0], r[1], r[2]));
        }
        if let Some(w) = step.spin {
            world::set_angular_velocity(m, veh, Vector3::new(w[0], w[1], w[2]));
        }
        let read = world::velocity_read(m, veh);
        if let Some(v) = step.velocity {
            world::set_velocity(m, veh, Vector3::new(v[0], v[1], v[2]));
        }
        {
            static LAST: Mutex<Option<Instant>> = Mutex::new(None);
            let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
            if FLIGHTLOG.load(std::sync::atomic::Ordering::Relaxed) && l.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                *l = Some(now);
                let r = world::rotation(m, veh);
                m.log(&format!("flight: car={car_id} err={error:.1} dz={:.1} read={:?} cmd={:?} owner_v=({:.1},{:.1},{:.1}) rot={:?} owner_rot=({:.0},{:.0},{:.0}) dt={:.3} fresh={fresh_owner}",
                    target.z - at.z, read.map(|v| (v.x, v.y, v.z)), step.velocity, s.velocity[0], s.velocity[1], s.velocity[2], r.map(|r| (r.x, r.y, r.z)), s.pitch, s.roll, s.heading, dt));
            }
        }
        p.ambient_burst = None;
        p.doing = if step.snap { "put where its owner flies" } else { "flying the owner's path" };
        return;
    }
    // The game moves a car 30 times a second and our ticks come at the frame
    // rate: every other read shows the same place. Only a read that changed is
    // acted on, and a car that does not move at all for a quarter of a second
    // while its driver is going fast is stuck (a new copy sat still for a second
    // with its velocity set, then moved after being put in place).
    let fresh = p.last_at.is_none_or(|a| a.distance(at) > 0.001);
    if fresh {
        p.last_at = Some(at);
        p.fresh_time = Some(Instant::now());
        p.still_since = None;
    } else if p.still_since.is_none() {
        p.still_since = Some(Instant::now());
    }
    let still_for = p.still_since.map_or(Duration::ZERO, |t| t.elapsed());
    // The place read is stale every other tick (the game moves the car 30
    // times a second): carried on by the time since it last changed, so the gap
    // the velocity closes does not swing from tick to tick.
    let ahead = p.fresh_time.map_or(0.0, |t| t.elapsed().as_secs_f32().min(0.05));
    let travel_window = if local_rider && fresh_owner {
        p.cabin_travel.sample(veh,now,at,(s.velocity[0],s.velocity[1]))
    } else { p.cabin_travel=Default::default(); None };
    let travel = travel_window.map(|w|w.actual);
    let observed_at = at;
    let at = if fresh || s.speed < 3.0 { at } else { Vector3::new(at.x + s.velocity[0] * ahead, at.y + s.velocity[1] * ahead, at.z) };
    let measured = world::velocity_read(m, veh);
    if let Some((g, written)) = p.cabin_write_probe {
        let elapsed = now.saturating_duration_since(written);
        if !local_rider || g != veh || elapsed > Duration::from_millis(250) {
            p.cabin_write_probe = None;
        } else if elapsed >= Duration::from_millis(30) {
            p.cabin_write_probe = None;
            let next = measured.map_or(-1.0, |r| r.x.hypot(r.y));
            crate::stats::event(format!("ev=cabin_next src={source} car={car_id} ms={} read_mps={next:.1}", elapsed.as_millis()));
        }
    }
    let reliable_velocity = measured.or(travel);
    // A boat copy that came to rest sleeps: velocity writes read back 0 and
    // it stayed put for 6-8 s after its owner set off again (2026-12-12,
    // river jetski). Neither the anchor nor waking its physics moved it;
    // SET_VEHICLE_FORWARD_SPEED does, at once. Waking a copy made a frame
    // before crashed the game (2026-12-12), so a copy is left alone in its
    // first second and while we teleport. SET_VEHICLE_FORWARD_SPEED pushes
    // along the nose, so only a copy that faces its owner's way of travel
    // is pushed: after a turn on the spot it pushed one backwards.
    if crate::flight::floats(m, s.vehicle) && s.speed > 1.0
        && measured.is_some_and(|r| r.x.hypot(r.y) < 0.3)
        && p.boat_born.is_some_and(|(g, t)| g == veh && t.elapsed() >= Duration::from_secs(1))
        && world::heading(m, veh).is_some_and(|h| boat_may_push(h, s.heading, s.velocity, s.speed))
        && p.ambient_wake_at.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(500))
        && !retired(veh) && !crate::tp::busy()
    {
        use larp_mod_api::{Args, natives as n};
        p.ambient_wake_at = Some(now);
        m.call(n::SET_VEHICLE_FORWARD_SPEED, &Args::new().guid(veh).float(s.speed));
        if FLIGHTLOG.load(std::sync::atomic::Ordering::Relaxed) {
            m.log(&format!("boat: woken car={car_id} owner_mps={:.1} after={:?}", s.speed,
                m.call(n::GET_ENTITY_SPEED, &Args::new().guid(veh)).map(|r| r.float())));
        }
    }
    let moving = reliable_velocity.unwrap_or(Vector3::new(0.0,0.0,0.0));
    if s.speed > 8.0 && CARDEBUG.load(std::sync::atomic::Ordering::Relaxed) > 0 {
        static LAST: Mutex<Option<(Instant, Vector3)>> = Mutex::new(None);
        let now = Instant::now();
        if let Some((t0, a0)) = LAST.lock().unwrap().replace((now, at)) {
            let dt = now.duration_since(t0).as_secs_f32().max(0.0005);
            CARDEBUG.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            m.log(&format!(
                "cardbg: dt {:.0} ms, moved {:.2} m = {:.1} m/s, game says {:.1}, sender {:.1}, error {:.1}",
                dt * 1000.0, a0.distance(at), a0.distance(at) / dt, moving.x.hypot(moving.y), s.speed, error
            ));
        }
    }
    if let Some(last) = p.shake.0 {
        let (flat, up) = ((moving.x - last.x).hypot(moving.y - last.y), (moving.z - last.z).abs());
        p.shake.1 += flat;
        p.shake.2 += up;
        p.shake.3 += 1;
        p.window.drove(error, flat, up);
    }
    p.shake.0 = Some(moving);
    // A puppet car is pushed along the sender's path whatever is in it: it
    // stops for anyone on foot in its way (the player, a spawn, anyone),
    // and is not put in place onto someone.
    // The driver's velocity, plus what closes the gap in about half a second.
    let gain = f32::from_bits(CARGAIN.load(std::sync::atomic::Ordering::Relaxed));
    // Height is left to the car's own wheels and weight unless the sender is
    // flying or it is well off theirs: forced, the car floats. A fast car on
    // a hill climbs several metres a second with its wheels down, and the
    // place carried on over a long delay is a little above or below the road.
    let climb = 2.5 + 0.2 * s.velocity[0].hypot(s.velocity[1]);
    let grounded = (target.z - at.z).abs() < 2.0 && s.velocity[2].abs() < climb;
    let precise = close_timing && local_rider && grounded && s.speed >= 1.0 && measured.is_some()
        && game::player_ped(m).and_then(|ped| world::seat_of(m, ped, veh)).is_some_and(|seat| seat >= 0);
    if local_rider && fresh_owner && matches!(source, "shared" | "ambient_shared") {
        p.cabin_track = Some((veh, now, error, precise));
    }
    let correction = vehicle_correction(target.x - at.x, target.y - at.y, gain, s.speed);
    let assist = if precise && (target.z-at.z).abs() <= 0.85
        && crate::drive::braking(s) == Some(false)
        && let Some(w)=travel_window {
        cabin_forward_assist((target.x-at.x,target.y-at.y),w.owner,(w.actual.x,w.actual.y))
    } else { (0.0,0.0) };
    let (cx, cy) = if protect {
        let base=cabin_target_bias(correction,(target.x-at.x).hypot(target.y-at.y),precise);
        let desired=(base.0+assist.0,base.1+assist.1);
        let cap=(7.0/desired.0.hypot(desired.1).max(0.001)).min(1.0);
        p.cabin_bias = cabin_correction(p.cabin_bias, (desired.0*cap,desired.1*cap), dt);
        p.cabin_bias
    } else { correction };
    let v = Vector3::new(
        s.velocity[0] + cx,
        s.velocity[1] + cy,
        if protect && !fresh_owner { own_vertical(moving.z, s.velocity[2]) } else if protect { own_vertical(cabin_vertical(moving.z, s.velocity[2], target.z - at.z, (target.x-at.x).hypot(target.y-at.y), dt), s.velocity[2]) } else if grounded { own_vertical(moving.z, s.velocity[2]) } else { s.velocity[2] + ((target.z - at.z) * gain).clamp(-3.0, 3.0) },
    );
    // Under the road: the copy fell through it (2026-12-11: twice on one
    // downhill, at 23-25 m/s, freezing the game and killing the passenger).
    // Nothing physical brings it back up, so it is put on the owner's road,
    // rider and all, with the owner's velocity.
    if fell_under(target.z - at.z, (target.x-at.x).hypot(target.y-at.y), moving.z)
        && p.freed_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
        p.freed_at = Some(now);
        p.snaps += 1;
        p.window.snapped();
        crate::stats::event(format!("ev=vehicle_recover src={source} car={car_id} why=fell_under err_m={error:.1} below_m={:.1} vz={:.1} rtt_ms={:.0}", target.z - at.z, moving.z, p.last_rtt_ms));
        world::set_coords(m, veh, target);
        world::set_velocity(m, veh, Vector3::new(s.velocity[0], s.velocity[1], s.velocity[2]));
        p.doing = "put back on the road";
        return;
    }
    // Desynced: a copy that crashed here (on something the owner never
    // met) chased 30-48 m behind for 15 s and crashed again (2026-12-11).
    // A copy a player rides in, or a player's own car, that stays more than
    // DESYNC_M off is put on the owner's place, heading and velocity, the
    // way FiveM puts a far-off entity where it is. Shared traffic keeps
    // closing in by speed (a jump there shows to everyone on the street).
    let far = (target.x - at.x).hypot(target.y - at.y);
    p.far_since = (far > DESYNC_M).then(|| p.far_since.unwrap_or(now));
    if desync_due(far, p.far_since.map(|t| now.saturating_duration_since(t)), local_rider || source == "player_copy",
        p.freed_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(3)))
        && !someone_at(m, target, 2.5, driver) {
        p.freed_at = Some(now);
        p.far_since = None;
        p.snaps += 1;
        p.window.snapped();
        crate::stats::event(format!("ev=vehicle_recover src={source} car={car_id} why=desync err_m={error:.1} rider={} rtt_ms={:.0}", u8::from(local_rider), p.last_rtt_ms));
        world::set_coords(m, veh, target);
        world::set_rotation(m, veh, Vector3::new(s.pitch, s.roll, s.heading));
        world::set_velocity(m, veh, Vector3::new(s.velocity[0], s.velocity[1], s.velocity[2]));
        p.doing = "put back where its owner is";
        return;
    }
    // Never teleport normal moving traffic as a correction. Only allow a
    // settled, abandoned-location recovery into a clear destination.
    let why = if !protect && someone_ahead(m, v, at, driver) {
        Some("stopped for someone ahead")
    } else { None };
    if let Some(why) = why {
        if p.yields == 0 { m.log(&format!("puppet: vehicle {why}")); }
        p.yields += 1;
        p.ambient_burst = None;
        crate::drive::release(m, veh, crate::drive::may_leave_parked(local_driver));
        world::set_velocity(m, veh, Vector3::new(0.0, 0.0, 0.0));
        p.doing = why;
        return;
    }
    if !protect && authority_parked
        && m.call(larp_mod_api::natives::GET_ENTITY_SPEED, &larp_mod_api::Args::new().guid(veh))
            .is_some_and(|r| r.float().abs() < 1.0)
        && vehicle_recovery_due(error, s.speed, still_for,
        p.freed_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(5))) {
        p.freed_at = Some(now);
        let clear = !someone_at(m, target, 4.0, driver)
            && world::closest_vehicle_read(m, target, 4.0, 0) == Some(None);
        if clear {
            p.snaps += 1;
            p.window.snapped();
            p.still_since = None;
            crate::stats::event(format!("ev=vehicle_recover src={source} car={car_id} err_m={error:.1} rtt_ms={:.0}", p.last_rtt_ms));
            world::set_coords(m, veh, target);
            world::set_heading(m, veh, s.heading);
            p.doing = "stationary vehicle recovered";
            return;
        }
    }
    // A road copy parked some 20 m or more from the camera sleeps as a
    // boat's does: its owner set off and it stood still, velocity writes
    // reading back 0, until it was put in place 45-64 m behind (2026-12-13;
    // parked close by it goes at once). Waking its physics didn't move it;
    // SET_VEHICLE_FORWARD_SPEED does. A copy made a moment ago is left
    // alone, as a boat's is. Shared traffic has `traffic_push`, which looks
    // for cars in front.
    if p.road_born.is_none_or(|(g, _)| g != veh) { p.road_born = Some((veh, now)); }
    if !protect && fresh_owner && !matches!(source, "ambient_shared" | "npc_copy") && !crate::flight::floats(m, s.vehicle)
        && measured.is_some_and(|r| r.x.hypot(r.y) < 0.3)
        && p.road_born.is_some_and(|(_, t)| now.saturating_duration_since(t) >= Duration::from_secs(1))
        && p.road_woken.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(500))
        && let Some(push) = world::heading(m, veh).and_then(|h| road_push(h, s.velocity))
        && !someone_ahead(m, Vector3::new(s.velocity[0], s.velocity[1], 0.0), at, driver)
        && !retired(veh) && !crate::tp::busy()
    {
        p.road_woken = Some(now);
        m.call(larp_mod_api::natives::SET_VEHICLE_FORWARD_SPEED, &larp_mod_api::Args::new().guid(veh).float(push));
    }
    // Real control-component inputs on Road/Bike copies when sent; else steer bias + handbrake.
    let guessed = wheel_angle(&mut p.steering, s, Instant::now());
    crate::drive::apply_controls(m, veh, s, guessed, HEADING_DEAD_BAND, fresh_owner, local_driver);
    // A parked car that is where it should be is left alone.
    let parked = s.speed < 0.3 && grounded && (target.x - at.x).hypot(target.y - at.y) < 0.35;
    let mut cabin_report = None;
    if fresh_owner && local_rider && s.speed >= 5.0 && error >= 3.0
        && p.cabin_probe.is_none_or(|(g, t)| g != veh || now.saturating_duration_since(t) >= Duration::from_secs(2)) {
        p.cabin_probe = Some((veh, now));
        let stalled = grounded && measured.is_some_and(|r| r.x.hypot(r.y)<1.0) && travel.is_some_and(|r| r.x.hypot(r.y)<1.0)
            && m.call(larp_mod_api::natives::IS_ENTITY_IN_AIR, &larp_mod_api::Args::new().guid(veh)).is_some_and(|r| !r.bool());
        use larp_mod_api::{Args, natives as n};
        let mut latch=(0u8,0u8); let mut released=0u8;
        if stalled {
            let args=Args::new().guid(veh);
            let get=|native|m.call(native,&args).map(|r|r.bool());
            latch=cabin_latches(get(n::_IS_ENTITY_FROZEN),get(n::IS_ENTITY_STATIC),get(n::_IS_VEHICLE_BROUGHT_TO_HALT));
            let braking=crate::drive::braking(s);
            let seat=game::player_ped(m).and_then(|me|world::seat_of(m,me,veh));
            if cabin_release_allowed(matches!(source, "shared" | "ambient_shared") && car_id!=0,seat,retired(veh)||crate::tp::busy(),braking) && world::screen_faded_in(m) {
                // The velocity native alone cannot transition a frozen/static/halted body.
                // Restore only the state actually read as set; never detach or move the cabin.
                if latch.1&1!=0 && m.call(n::FREEZE_ENTITY_POSITION,&Args::new().guid(veh).bool(false)).is_some(){released|=1;}
                if latch.1&2!=0 && m.call(n::SET_ENTITY_DYNAMIC,&Args::new().guid(veh).bool(true)).is_some(){released|=2;}
                if latch.1&4!=0 && m.call(n::STOP_BRINGING_VEHICLE_TO_HALT,&args).is_some(){released|=4;}
                // SixM normally writes the brake only on edges; the engine can engage
                // its own parking brake after our last edge. Owner explicitly sent OFF.
                crate::drive::forget_brake(veh);
                if m.call(n::SET_VEHICLE_HANDBRAKE,&Args::new().guid(veh).bool(false)).is_some(){released|=8;}
            }
        }
        let woke = stalled && m.call(n::ACTIVATE_PHYSICS, &Args::new().guid(veh)).is_some();
        cabin_report = Some((woke, latch.0, latch.1, released));
        m.log(&format!("cabin-motion: gap={error:.1} dz={:.1} actual={:.1},{:.1},{:.1} command={:.1},{:.1},{:.1} owner={:.1} wake={woke}", target.z-at.z, moving.x, moving.y, moving.z, v.x,v.y,v.z,s.speed));
    }
    let npc_copy = source == "npc_copy";
    let ambient = npc_copy || source == "ambient_shared";
    let mut ambient_latches = None;
    if ambient && !protect
        && npc_wake_due(fresh_owner, grounded, error, s.speed, measured.map(|v| v.x.hypot(v.y)),
            still_for, p.ambient_wake_at.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(3)))
    {
        use larp_mod_api::{Args, natives as n};
        p.ambient_wake_at = Some(now);
        let args = Args::new().guid(veh);
        if !retired(veh) && !crate::tp::busy() && world::model_of(m, veh) == Some(s.vehicle)
            && (!npc_copy || driver.is_some())
            && replica_seats_match(m, veh, driver)
            && m.call(n::IS_ENTITY_IN_AIR, &args).is_some_and(|r| !r.bool())
        {
            // ACTIVATE_PHYSICS doesn't clear a frozen/static/halt latch. Only
            // repair one we can read as set on this verified ambient replica.
            let get = |native| m.call(native, &args).map(|r| r.bool());
            let (known, active) = cabin_latches(get(n::_IS_ENTITY_FROZEN), get(n::IS_ENTITY_STATIC),
                get(n::_IS_VEHICLE_BROUGHT_TO_HALT));
            let mut released = 0u8;
            if active & 1 != 0 && m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(veh).bool(false)).is_some() { released |= 1; }
            if active & 2 != 0 && m.call(n::SET_ENTITY_DYNAMIC, &Args::new().guid(veh).bool(true)).is_some() { released |= 2; }
            if active & 4 != 0 && crate::drive::braking(s).is_none_or(|braking| !braking)
                && m.call(n::STOP_BRINGING_VEHICLE_TO_HALT, &args).is_some() { released |= 4; }
            let woke = m.call(n::ACTIVATE_PHYSICS, &args).is_some();
            ambient_latches = Some((known, active, released, woke));
        }
    }
    let write_velocity = !parked && (!protect || reliable_velocity.is_some());
    // Heading writes can zero velocity within the same frame. NPC copies use
    // the same one-write ordering already used for local passengers, without
    // changing player-driven shared vehicles or any passenger correction.
    let write_last = velocity_after_rotation(local_rider, ambient, protect);
    let mut dispatched = !write_last && write_velocity && world::set_velocity(m, veh, v);
    if FLIGHTLOG.load(std::sync::atomic::Ordering::Relaxed) && crate::flight::floats(m, s.vehicle) {
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let mut l = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if l.is_none_or(|t| t.elapsed() >= Duration::from_millis(500)) {
            *l = Some(now);
            let sub = m.call(larp_mod_api::natives::GET_ENTITY_SUBMERGED_LEVEL, &larp_mod_api::Args::new().guid(veh)).map_or(-1.0, |r| r.float());
            let r = world::rotation(m, veh);
            m.log(&format!("boat: car={car_id} src={source} err={error:.1} dz={:.2} z={:.2} sub={sub:.2} grounded={grounded} protect={protect} write={write_velocity} last={write_last} cmd=({:.1},{:.1},{:.1}) read={:?} owner_v=({:.1},{:.1},{:.1}) rot={:?} owner=({:.0},{:.0},{:.0}) seat_driver={:?}",
                target.z - at.z, at.z, v.x, v.y, v.z, measured.map(|v| (v.x, v.y, v.z)), s.velocity[0], s.velocity[1], s.velocity[2], r.map(|r| (r.x, r.y, r.z)), s.pitch, s.roll, s.heading, world::seat_occupant(m, veh, -1)));
        }
    }
    let mut yaw_delta = None;
    // Heading eased by elapsed time. Pitch and roll are left to the
    // vehicle's own physics on the ground, and set only when far off the
    // sender's (a jump, a roll-over): the whole rotation is put then.
    let wrap = |d: f32| ((d + 540.0) % 360.0) - 180.0;
    match world::rotation(m, veh) {
        // On water each game's waves pitch and roll a boat their own way: a
        // boat is put back only when capsized against its owner's, as a
        // rotation write stops the copy for that frame.
        Some(r) if tilted_off(wrap(s.pitch - r.x), wrap(s.roll - r.y), protect || crate::flight::floats(m, s.vehicle)) => {
            world::set_rotation(m, veh, Vector3::new(
                r.x + vehicle_turn(wrap(s.pitch - r.x), dt),
                r.y + vehicle_turn(wrap(s.roll - r.y), dt),
                r.z + vehicle_turn(wrap(s.heading - r.z), dt),
            ));
        }
        _ => {
            if let Some(h) = world::heading(m, veh) {
                let turn = wrap(s.heading - h);
                // Small steps often: a 2 degree dead band with half-way
                // jumps showed as twitching in every bend.
                let rate = owner_yaw_rate(&mut p.yaw_track, s.heading, now);
                let still = measured.is_none_or(|r| r.x.hypot(r.y) < 1.0);
                if !parked && crate::flight::floats(m, s.vehicle) && still && turn.abs() > 30.0 {
                    // A boat at rest sleeps: spin writes read back 0 as
                    // velocity writes do, so its owner's turn on the spot
                    // left it facing the other way (2026-12-12). Put, with
                    // its pitch and roll kept as the water has them.
                    let next = (h + vehicle_turn(turn, dt) + 360.0) % 360.0;
                    yaw_delta = Some(wrap(next - h));
                    if let Some(r) = world::rotation(m, veh) {
                        world::set_rotation(m, veh, Vector3::new(r.x, r.y, next));
                    }
                } else if !parked {
                    // A moving copy is turned the way its wheels would turn
                    // it: by how fast it spins, never by writing where it
                    // points. A rotation written every tick fought the
                    // tyres (the copy swung back and forth) and pressed the
                    // body into the road (crunching).
                    let w = yaw_command(rate, turn, protect);
                    // Its pitch and roll rates are its own (suspension),
                    // eased so a read a frame old is never fed back whole.
                    let spin = world::angular_velocity(m, veh).unwrap_or(Vector3::new(0.0, 0.0, 0.0));
                    world::set_angular_velocity(m, veh, Vector3::new(spin.x * 0.8, spin.y * 0.8, w));
                    yaw_delta = Some(w.to_degrees() * dt);
                } else if turn.abs() > 2.0 {
                    // Parked, nothing turns it: put, with its pitch and roll
                    // kept so it stays as it lies on the road.
                    let next = (h + vehicle_turn(turn, dt) + 360.0) % 360.0;
                    yaw_delta = Some(wrap(next - h));
                    match world::rotation(m, veh) {
                        Some(r) => world::set_rotation(m, veh, Vector3::new(r.x, r.y, next)),
                        None => {
                            world::set_heading(m, veh, next);
                        }
                    }
                }
            }
        }
    }
    let probe_velocity = || world::velocity_read(m, veh).map_or(-1.0, |r| r.x.hypot(r.y));
    let before_write = if cabin_report.is_some() && yaw_delta.is_some() && write_velocity { probe_velocity() } else { -1.0 };
    if write_last && write_velocity { dispatched = world::set_velocity(m, veh, v); }
    let can_push = ambient && !protect && fresh_owner && grounded
        && crate::drive::braking(s).is_none_or(|braking| !braking);
    if let Some(mut burst) = p.ambient_burst.take() {
        let age = now.saturating_duration_since(burst.start);
        // Never carry a burst between vehicle handles or through occupancy,
        // stale authority, or braking. Read actual travel even if speed lies.
        if burst.guid == veh && can_push && age < TRAFFIC_RECOVERY_WINDOW && burst.attempts < TRAFFIC_RECOVERY_ATTEMPTS {
            if traffic_burst_due(age, now.saturating_duration_since(burst.last), burst.attempts) {
                burst.last = now;
                if dispatched && traffic_push(m, veh, driver, observed_at, target, s, probe_velocity()) {
                    burst.attempts += 1;
                }
            }
            p.ambient_burst = Some(burst);
        } else if burst.guid == veh {
            crate::stats::event(format!("ev=traffic_burst_end car={car_id} pulses={} travel_m={:.1} gap_before_m={:.1} gap_after_m={error:.1}",
                burst.attempts, burst.origin.distance(observed_at), burst.gap));
        }
    }
    if let Some((known, active, released, woke)) = ambient_latches {
        let after = if dispatched { probe_velocity() } else { -1.0 };
        let pushed = known == 7 && active == 0 && can_push
            && p.ambient_burst.is_none() && traffic_push(m, veh, driver, observed_at, target, s, after);
        if pushed {
            p.ambient_burst = Some(TrafficBurst { guid: veh, start: now, last: now, origin: observed_at, gap: error, attempts: 1 });
        }
        let kick_read = if pushed { probe_velocity() } else { -1.0 };
        crate::stats::event(format!("ev=traffic_stall src={source} car={car_id} gap_m={error:.1} owner_mps={:.1} cmd_mps={:.1} known={known} latch={active} release={released} wake={} immediate_mps={after:.1} kick={} kick_mps={kick_read:.1}",
            s.speed, v.x.hypot(v.y), u8::from(woke), u8::from(pushed)));
    }
    if let Some((woke, known, latch, released)) = cabin_report {
        let angle = yaw_delta.unwrap_or(0.0);
        let applied = if dispatched { probe_velocity() } else { -1.0 };
        if dispatched { p.cabin_write_probe = Some((veh, now)); }
        let brake = crate::drive::braking(s).map_or(-1, i8::from);
        let assist_mps=assist.0.hypot(assist.1);
        let window_owner=travel_window.map_or(-1.0,|w|w.owner.0.hypot(w.owner.1));
        crate::stats::event(format!("ev=cabin_motion src={source} car={car_id} gap_m={error:.1} dz={:.1} actual_mps={:.1} travel_mps={:.1} cmd_mps={:.1} owner_mps={:.1} wake={} known={known} latch={latch} release={released} brake={brake} dispatch={} immediate_mps={applied:.1} before_write_mps={before_write:.1} yaw_deg={angle:.2} assist_mps={assist_mps:.2} window_owner_mps={window_owner:.1}",target.z-at.z,measured.map_or(-1.0,|r|r.x.hypot(r.y)),travel.map_or(-1.0,|r|r.x.hypot(r.y)),v.x.hypot(v.y),s.speed,u8::from(woke),u8::from(dispatched)));
    }
    p.doing = "driving";
}

/// One line per puppet, for `mod sixm puppets`.
/// One line a player for the flight recorder: what each puppet did, what it
/// was told, and how far apart those were. `me` is where we are.
pub fn flight(m: &Mod, view: &View, me: Option<Vector3>) -> Vec<String> {
    let p = puppets();
    p.by_player
        .iter()
        .map(|(id, q)| {
            let rtt = view.player_rtt.get(id).map_or(-1, |r| r.as_millis() as i64);
            let state = view.states.get(id).map_or("nostate".to_string(), |(s, at)| {
                format!(
                    "st={:.1},{:.1},{:.1} spd={:.1} hd={:.0} seat={} veh={:x} fl={:x} hp={} age={}",
                    s.pos[0], s.pos[1], s.pos[2], s.speed, s.heading, s.seat, s.vehicle & 0xffff_ffff, s.flags, s.health, at.elapsed().as_millis()
                )
            });
            let ped = q.ped.guid();
            let at = ped.and_then(|g| game::coords(m, g));
            let shown = at.map_or("none".to_string(), |c| format!("{:.1},{:.1},{:.1}", c.x, c.y, c.z));
            let away = match (at, me) {
                (Some(a), Some(b)) => a.distance(b),
                _ => -1.0,
            };
            let in_car = ped.and_then(|g| world::vehicle_of(m, g)).is_some();
            let car = q.vehicle.guid().and_then(|g| game::coords(m, g)).map_or("none".to_string(), |c| format!("{:.1},{:.1},{:.1}", c.x, c.y, c.z));
            format!(
                "p{id} do={} err={:.2} shown={shown} car={car} in_car={} ride={} look={} dressed={} snaps={} held={} rtt={rtt} away={away:.0} {state}",
                q.doing.replace(' ', "_"),
                q.error,
                u8::from(in_car),
                u8::from(q.riding.is_some()),
                q.look.as_ref().map_or(0, Vec::len),
                q.dressed.count(),
                q.snaps,
                q.held
            )
        })
        .collect()
}

/// The current confirmed replica, not an NPC or a pending spawn.
pub(crate) fn appearance_replica(m: &Mod, id: u32) -> Option<Guid> {
    let (g, expected) = {
        let p = puppets();
        let Slot::Have { guid, model } = p.by_player.get(&id)?.ped else { return None; };
        (guid, model)
    };
    (world::existence(m, g) == Some(true)
        && world::model_of(m, g) == Some(expected)
        && game::player_ped(m) != Some(g)).then_some(g)
}

pub fn report(view: &View) -> String {
    let mut p = puppets();
    let mut lines = vec![format!(
        "puppets {} ({} players with a state); {} NPC clones",
        if p.on { "on" } else { "off" },
        view.history.len(),
        p.by_object.len()
    )];
    for (id, q) in p.by_player.iter_mut() {
        let name = view.players.get(id).map_or("?", |i| i.name.as_str());
        let ped = q.ped.guid().map_or(format!("{:?}", q.ped).chars().take(40).collect(), |g| g.to_string());
        let veh = q.vehicle.guid().map(|g| format!(" vehicle {g}")).unwrap_or_default();
        let mean = if q.ticks > 0 { q.error_sum / q.ticks as f32 } else { 0.0 };
        let (_, flat, up, n) = std::mem::replace(&mut q.shake, (None, 0.0, 0.0, 0));
        if n > 0 {
            lines.push(format!("#{id} car shake a tick: flat {:.3} up {:.3} m/s over {n}", flat / n as f32, up / n as f32));
        }
        lines.push(format!(
            "#{id} {name}: ped {ped}{veh}; {} {:.2} m off; since the last report {} ticks, error mean {mean:.2} max {:.2} m, {} put in place, {} stopped for someone, {} jumps, {} held back, {} swings ({} on a later try, {} given up), {} fights of its own stopped; {} impacts given",
            q.doing, q.error, q.ticks, q.error_max, q.snaps, q.yields, q.jumps, q.held, q.swings, q.swing_retried, q.swing_dropped, q.fights_stopped, q.impacts
        ));
        (q.ticks, q.error_sum, q.error_max, q.snaps, q.yields, q.jumps, q.held, q.swings, q.fights_stopped) = (0, 0.0, 0.0, 0, 0, 0, 0, 0, 0);
        (q.swing_retried, q.swing_dropped) = (0, 0);
    }
    lines.join("\n")
}

/// The hit the game gave puppet `ped` (of player `player`) this tick, as
/// [`fight`] counted it: an impact for its player, with our weapon and the
/// bone the game says it hit.
fn struck(m: &Mod, p: &mut Puppet, ped: Guid, target: EntityRef) {
    let damage = std::mem::take(&mut p.hurt);
    let by_vehicle = std::mem::take(&mut p.hurt_by_vehicle);
    if damage <= 0 {
        return;
    }
    let Some(me) = game::player_ped(m) else { return };
    let Some(at) = game::coords(m, ped) else { return };
    let kind = if by_vehicle {
        ImpactKind::Vehicle
    } else if game::coords(m, me).is_some_and(|c| c.distance(at) > MELEE_RANGE) {
        ImpactKind::Bullet
    } else {
        ImpactKind::Melee
    };
    let mut impact = Impact::hit(0, kind, damage, if by_vehicle { 0 } else { world::weapon(m, me) }, [at.x, at.y, at.z]);
    impact.target = target;
    impact.bone = world::last_damage_bone(m, ped).unwrap_or(-1);
    p.impact = Some(impact);
    p.struck_at = Some(Instant::now());
    p.impacts += 1;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_combat_reserve_and_knockdown_recovery() {
        assert_eq!(replica_health(10, false) - replica_health(3, false), 7);
        assert_eq!(replica_health(10, true), 10);
        let mut s=PlayerState { health:10, speed:1.0, flags:flags::WALKING, ..Default::default() };
        assert!(owner_walking(&s));
        for bit in [flags::DEAD, flags::RAGDOLL, flags::JUMPING, flags::CLIMBING, flags::VAULTING, flags::IN_AIR, flags::IN_VEHICLE] {
            s.flags |= bit; assert!(!owner_walking(&s)); s.flags &= !bit;
        }
        s.health=0; assert!(!owner_walking(&s));
        assert!(!knockdown_repair_due(Duration::from_millis(1999),None));
        assert!(knockdown_repair_due(Duration::from_secs(2),None));
        assert!(!knockdown_repair_due(Duration::from_secs(2),Some(Duration::from_secs(14))));
    }

    #[test]
    fn player_replica_survives_brief_snapshot_gap_but_not_distance_or_long_silence() {
        assert_eq!(player_freshness(false, STALE), PlayerFreshness::Update);
        assert_eq!(player_freshness(false, STALE + Duration::from_millis(1)), PlayerFreshness::Hold);
        assert_eq!(player_freshness(false, PLAYER_STALE_RETIRE), PlayerFreshness::Hold);
        assert_eq!(player_freshness(false, PLAYER_STALE_RETIRE + Duration::from_millis(1)), PlayerFreshness::Retire);
        assert_eq!(player_freshness(true, Duration::ZERO), PlayerFreshness::Retire);
    }

    #[test]
    fn player_floor_repairs_require_grounded_stable_nearby_sender() {
        assert!(player_floor_candidate(true, 0.5, 0.8, true, true));
        assert!(!player_floor_candidate(false, 0.5, 0.8, true, true));
        assert!(!player_floor_candidate(true, 1.5, 0.8, true, true));
        assert!(!player_floor_candidate(true, 0.5, 5.0, true, true));
        assert!(!player_floor_candidate(true, 0.5, 0.8, false, true));
        assert!(!player_floor_candidate(true, 0.5, 0.8, true, false));
        assert!(player_airborne(flags::JUMPING, 0.0));
        assert!(player_airborne(flags::CLIMBING, 0.0));
        assert!(player_airborne(flags::VAULTING, 0.0));
        assert!(player_airborne(flags::IN_AIR, 0.0));
        assert!(player_airborne(flags::RAGDOLL, 0.0));
        assert!(player_airborne(0, -2.0));
        assert!(player_airborne(0, f32::NAN));
        assert!(!player_airborne(flags::WALKING, 0.3));
    }

    #[test]
    fn player_position_snap_respects_jumps_and_stacked_surfaces() {
        assert_eq!(player_vertical_snap_delay(0.5, 7.0, true, true), Some(Duration::from_millis(1500)));
        assert_eq!(player_vertical_snap_delay(5.0, 3.0, false, true), None);
        assert_eq!(player_vertical_snap_delay(5.0, 3.0, true, false), None);
        assert_eq!(player_vertical_snap_delay(8.0, 0.3, false, false), Some(Duration::ZERO));
        assert_eq!(player_vertical_snap_delay(8.0, 3.0, true, true), Some(Duration::from_millis(350)));
        let now = Instant::now();
        let target = Vector3::new(10.0, 20.0, 7.0);
        let old = Some((now, target));
        let moved = Vector3::new(11.6, 20.0, 7.0);
        let changed_level = Vector3::new(10.0, 20.0, 8.0);
        assert!(!player_floor_retry_ready(old, now + Duration::from_millis(350), moved));
        assert!(!player_floor_retry_ready(old, now + PLAYER_FLOOR_RETRY * 10, target));
        assert!(player_floor_retry_ready(old, now + PLAYER_FLOOR_RETRY, moved));
        assert!(player_floor_retry_ready(old, now + PLAYER_FLOOR_RETRY, changed_level));
    }

    #[test]
    fn player_ped_absence_needs_sustained_confirmations() {
        let now = Instant::now();
        let mut missing = None;
        assert_eq!(player_ped_presence(&mut missing, now, Some(false)), PlayerPedPresence::Wait);
        assert_eq!(player_ped_presence(&mut missing, now + PED_ABSENCE_GRACE, None), PlayerPedPresence::Wait);
        assert_eq!(player_ped_presence(&mut missing, now + PED_ABSENCE_GRACE, Some(false)), PlayerPedPresence::Wait);
        assert_eq!(player_ped_presence(&mut missing, now + PED_ABSENCE_GRACE * 2, Some(true)), PlayerPedPresence::Present);
        assert_eq!(player_ped_presence(&mut missing, now + PED_ABSENCE_GRACE * 2, Some(false)), PlayerPedPresence::Wait);
        assert_eq!(player_ped_presence(&mut missing, now + PED_ABSENCE_GRACE * 3, Some(false)), PlayerPedPresence::Gone);
    }

    #[test]
    fn retirement_grace_limit_and_occupied_handover() {
        use Disposal::*;
        let two = Some(RETIRE_FOR);
        assert_eq!(disposal(Some(true), Some(RETIRE_FOR - Duration::from_millis(1)), 0, false), Wait);
        let mut deleted = 0;
        for _ in 0..12 {
            if disposal(Some(true), two, deleted, false) == Delete { deleted += 1; }
        }
        assert_eq!(deleted, BURY_MOST);
        for unloading in [false, true] {
            assert_eq!(disposal(Some(false), None, 0, unloading), Wait);
            assert_eq!(disposal(Some(false), two, 0, unloading), Restore);
            assert_eq!(disposal(None, None, 0, unloading), Wait);
        }
        assert_eq!(disposal(None, two, 0, false), Wait);
        assert_eq!(disposal(None, two, 0, true), Restore);
        assert_eq!(disposal(Some(true), None, 0, false), Hide);
        assert_eq!(disposal(Some(true), Some(Duration::ZERO), 0, false), Wait);
    }

    #[test]
    fn unloading_never_bypasses_retirement_or_frees_pending_entities() {
        for clear in [None, Some(false), Some(true)] {
            assert_eq!(disposal(clear, None, 0, true), Disposal::Wait);
            for age in [Duration::ZERO, RETIRE_FOR, RETIRE_FOR * 10] {
                assert_eq!(disposal(clear, Some(age), 0, true), Disposal::Restore);
            }
        }
    }



    /// How far off (m) the shown place is, for a car on `path` (seconds to
    /// x, y) whose states take `delay` to arrive: carried straight on, and
    /// carried on turning. Mean and worst of each.
    fn errors(path: impl Fn(f32) -> [f32; 2], seconds: f32, delay: f32) -> [(f32, f32); 2] {
        errors_jittery(path, seconds, delay, 0)
    }

    /// As [`errors`], the network's delay varying by up to `jitter` ms either way
    /// from state to state, and one state in twenty lost when `jitter` is set.
    fn errors_jittery(path: impl Fn(f32) -> [f32; 2], seconds: f32, delay: f32, jitter: u32) -> [(f32, f32); 2] {
        let state = |ms: u32| {
            let t = ms as f32 / 1000.0;
            let (a, b, p) = (path((t - 0.025).max(0.0)), path(t + 0.025), path(t));
            let dt = t + 0.025 - (t - 0.025).max(0.0);
            PlayerState { time: ms, pos: [p[0], p[1], 0.0], velocity: [(b[0] - a[0]) / dt, (b[1] - a[1]) / dt, 0.0], vehicle: 1, ..PlayerState::default() }
        };
        let mut sums = [(0.0f32, 0.0f32); 2];
        let mut count = 0.0;
        let base = Instant::now();
        let mut ms = 1000;
        let mut kept = None;
        while (ms as f32) < seconds * 1000.0 {
            let now = base + Duration::from_millis(u64::from(ms)) + Duration::from_secs_f32(delay);
            let late = |at: u32| -> i64 {
                if jitter == 0 { return 0 }
                (i64::from(at / 50).wrapping_mul(2654435761) % (2 * i64::from(jitter) + 1)).abs() - i64::from(jitter)
            };
            let lost = |at: u32| jitter > 0 && (at / 50) % 20 == 7;
            let history: VecDeque<_> = (0..40u32)
                .rev()
                .map(|i| (ms / 50 * 50u32).saturating_sub(i * 50))
                .filter(|&at| !lost(at))
                .map(|at| (state(at), base + Duration::from_millis((i64::from(at) + late(at)).max(0) as u64) + Duration::from_secs_f32(delay)))
                .filter(|(_, arrived)| *arrived <= now)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .take(20)
                .rev()
                .collect();
            let lead = lead(Some(Duration::from_secs_f32(delay * 2.0)), true);
            let shown = ms as f32 / 1000.0 + (lead.as_secs_f32() - DELAY.as_secs_f32());
            let n = history.back().unwrap().0;
            let past = shown - n.time as f32 / 1000.0;
            if past > 0.0 {
                let truth = path(shown);
                let straight = [n.pos[0] + n.velocity[0] * past, n.pos[1] + n.velocity[1] * past];
                let trim = steady(&mut kept, &history, now);
                let curved = sample_at(&history, now, lead, trim).unwrap().pos;
                for (sum, p) in sums.iter_mut().zip([straight, [curved[0], curved[1]]]) {
                    let e = (p[0] - truth[0]).hypot(p[1] - truth[1]);
                    *sum = (sum.0 + e, sum.1.max(e));
                }
                count += 1.0;
            }
            ms += 17;
        }
        sums.map(|(total, worst)| (total / count, worst))
    }

    #[test]
    fn occupied_cabin_tracks_rising_road_over_300m_without_chasing_other_decks() {
        let mut height=0.0; let mut vz=0.0; let dt=1.0/30.0;
        for frame in 1..=450 { let z=frame as f32*dt*1.2; vz=cabin_vertical(vz,1.2,z-height,0.2,dt);height+=vz*dt; }
        assert!((18.0-height).abs()<0.3);
        assert_eq!(cabin_vertical(-0.1,1.2,18.0,2.0,dt),-0.1);
        // A copy's own falling speed is never fed back past the owner's.
        assert_eq!(own_vertical(-23.3, 0.0), -2.0);
        // Turned with the owner: their rate passes through, an error closes
        // toward the owner, and the command is capped.
        assert_eq!(yaw_command(0.3, 0.0, true), 0.3);
        assert!(yaw_command(0.0, 10.0, true) > 0.0 && yaw_command(0.0, -10.0, true) < 0.0);
        assert_eq!(yaw_command(0.0, 170.0, true), 1.5);
        assert_eq!(yaw_command(5.0, 0.0, true), 2.5);
        assert_eq!(yaw_command(5.0, 0.0, false), 4.0);
        // A copy turned by this command follows a steady turn and settles
        // on the owner's heading: within a degree after 2 s from 30 off.
        let (mut owner_h, mut copy_h, mut kept) = (0.0f32, -30.0f32, None);
        let t0 = Instant::now();
        let mut rate = 0.0;
        for i in 1..=60 {
            let now = t0 + Duration::from_millis(i * 33);
            owner_h += 20.0 * 0.033;
            rate = owner_yaw_rate(&mut kept, owner_h, now);
            let off = ((owner_h - copy_h + 540.0) % 360.0) - 180.0;
            copy_h += yaw_command(rate, off, true).to_degrees() * 0.033;
        }
        assert!((rate - 20f32.to_radians()).abs() < 0.02, "rate {rate}");
        assert!((((owner_h - copy_h + 540.0) % 360.0) - 180.0).abs() < 1.0, "off {}", owner_h - copy_h);
        assert_eq!(own_vertical(-0.4, 0.1), -0.4);
        assert_eq!(own_vertical(9.0, 0.0), 2.0);
        // Read back, written, and pulled by gravity each tick, it stays bounded.
        let mut vz = 0.0f32;
        for _ in 0..300 { vz = own_vertical(vz - 9.8 / 30.0, 0.0); }
        assert!(vz >= -2.0);
        // Through the road and falling: put back. Under a bridge, level: not.
        assert!(fell_under(6.0, 3.0, -23.0));
        // 30 m behind after a crash for over a second: put back. Briefly,
        // closer, shared traffic, or straight after the last time: not.
        let s1 = Some(Duration::from_millis(1200));
        assert!(desync_due(30.0, s1, true, true));
        assert!(!desync_due(30.0, Some(Duration::from_millis(400)), true, true));
        assert!(!desync_due(8.0, s1, true, true));
        assert!(!desync_due(30.0, s1, false, true));
        assert!(!desync_due(30.0, s1, true, false));
        assert!(!fell_under(6.0, 3.0, -0.2));
        assert!(!fell_under(1.0, 3.0, -9.0));
        assert!(!fell_under(6.0, 40.0, -23.0));
        assert_eq!(cabin_vertical(-0.1,1.2,1.0,150.0,dt),-0.1);
    }
    #[test]
    fn passenger_correction_tapers_close_but_can_still_recover_distance() {
        assert_eq!(cabin_target_bias((7.0,0.0),0.2,false),(0.0,0.0));
        assert!(cabin_target_bias((7.0,0.0),3.0,false).0 < 1.6);
        assert_eq!(cabin_target_bias((7.0,0.0),300.0,false),(7.0,0.0));
    }
    #[test]
    fn cabin_displacement_survives_repeated_native_frames_and_resets_on_gaps() {
        let mut w=CabinTravel::default(); let now=Instant::now(); let car=Guid{low:1,high:0}; let at=|x|Vector3::new(x,0.,0.);
        assert!(w.sample(car,now,at(0.),(30.,0.)).is_none());
        assert!(w.sample(car,now+Duration::from_millis(45),at(0.),(30.,0.)).is_none());
        assert!(w.sample(car,now+Duration::from_millis(145),at(4.35),(30.,0.)).is_none());
        let got=w.sample(car,now+Duration::from_millis(300),at(9.),(30.,0.)).unwrap();
        assert!((got.actual.x-30.).abs()<0.01 && (got.owner.0-30.).abs()<0.01);
        assert!(w.sample(car,now+Duration::from_secs(4),at(12.),(0.,0.)).is_none());
    }
    #[test]
    fn cabin_travel_compares_acceleration_over_the_same_interval() {
        let mut w=CabinTravel::default(); let t=Instant::now(); let car=Guid{low:2,high:0};
        let _=w.sample(car,t,Vector3::new(0.,0.,0.),(10.,0.));
        let _=w.sample(car,t+Duration::from_millis(150),Vector3::new(2.25,0.,0.),(20.,0.));
        let w=w.sample(car,t+Duration::from_millis(300),Vector3::new(6.,0.,0.),(30.,0.)).unwrap();
        assert!((w.actual.x-20.).abs()<0.01 && (w.owner.0-20.).abs()<0.01);
        assert_eq!(cabin_forward_assist((3.,0.),w.owner,(w.actual.x,0.)),(0.,0.));
    }

    #[test]
    fn cabin_latch_release_fails_closed() {
        assert!(cabin_release_allowed(true,Some(0),false,Some(false)));
        for seat in [Some(-1),None] {assert!(!cabin_release_allowed(true,seat,false,Some(false)));}
        assert!(!cabin_release_allowed(false,Some(0),false,Some(false)));
        assert!(!cabin_release_allowed(true,Some(1),true,Some(false)));
        for brake in [None,Some(true)] {assert!(!cabin_release_allowed(true,Some(1),false,brake));}
        assert_eq!(cabin_latches(None,Some(false),Some(true)),(6,4));
    }
    #[test]
    fn cabin_forward_assist_uses_displacement_and_declines_unsafe_cases() {
        assert_eq!(cabin_forward_assist((5.,1.),(22.,0.),(16.,0.)),(2.,0.));
        assert_eq!(cabin_forward_assist((0.7,0.),(22.,0.),(16.,0.)).0,0.7_f32-0.65_f32);
        for (delta, owner, travel) in [
            ((5.,1.),(22.,0.),(0.,0.)), ((5.,1.),(22.,0.),(22.,0.)),
            ((-5.,1.),(22.,0.),(16.,0.)), ((5.,3.),(22.,0.),(16.,0.)),
            ((5.,1.),(22.,0.),(16.,9.)), ((5.,1.),(3.,0.),(2.,0.)),
            ((f32::NAN,1.),(22.,0.),(16.,0.))] {
            assert_eq!(cabin_forward_assist(delta,owner,travel),(0.,0.));
        }
        assert_eq!(cabin_forward_assist((-6.,0.),(-22.,0.),(-16.,0.)),(-2.,0.));
    }

    #[test]
    fn precise_cabin_corrects_below_old_dead_band_and_respects_cap() {
        assert_eq!(cabin_target_bias((0.2,0.0),0.1,false),(0.0,0.0));
        let near = cabin_target_bias((0.2,0.0),0.1,true);
        assert!(near.0 > 0.1 && near.0 <= 0.2);
        assert_eq!(cabin_target_bias((0.04,0.),0.02,true),(0.,0.));
        let diag = cabin_target_bias((1.4,1.4),1.,true);
        assert!(diag.0.hypot(diag.1)<=1.851);
        assert_eq!(cabin_target_bias((7.,0.),20.,true),cabin_target_bias((7.,0.),20.,false));
    }

    #[test]
    fn cabin_bias_does_not_jump_when_correction_reverses() {
        let before = (5.0_f32, 0.0_f32);
        let after = cabin_correction(before, (-5.0, 4.0), 1.0 / 60.0);
        assert!((after.0 - before.0).hypot(after.1 - before.1) <= 7.0 / 60.0 + 0.001);
        assert!(after.0 > 4.8 && after.1 > 0.0);
    }

    #[test]
    fn jitter_budget_caps_high_ping_without_delaying_stable_low_ping() {
        let now = Instant::now();
        let mut timing = None;
        assert_eq!(steady_lead(&mut timing, Duration::from_millis(180), now), Duration::from_millis(180));
        assert_eq!(steady_lead(&mut timing, Duration::from_millis(40), now + Duration::from_millis(16)), Duration::from_millis(176));
        let base = Instant::now();
        let history = |jitter: u64| -> VecDeque<_> {
            (0..12).map(|i| {
                let time = i * 50;
                let delay = 300 + u64::from(time) + if i % 2 == 0 { jitter } else { 0 };
                (PlayerState { time, ..PlayerState::default() }, base + Duration::from_millis(delay))
            }).collect()
        };
        let high = Some(Duration::from_millis(620));
        let low = Some(Duration::from_millis(40));
        assert_eq!(motion_lead(low, true, &history(0)), Duration::from_millis(20));
        assert_eq!(motion_lead(high, true, &history(0)), Duration::from_millis(185));
        assert!(motion_lead(high, true, &history(70)) <= Duration::from_millis(81));
        assert!(motion_lead(high, false, &history(70)) <= Duration::from_millis(40));
    }

    #[test]
    fn interpolation_holds_ped_vehicle_and_seat_discontinuities() {
        let t = Instant::now();
        let a = PlayerState { time: 100, pos: [1.0, 0.0, 2.0], model: 9, ..PlayerState::default() };
        let old_car = PlayerState { vehicle: 88, seat: 0, ..a };
        let car = PlayerState { time: 150, pos: [40.0, 0.0, 6.0], model: 9, vehicle: 88, seat: -1,
            flags: flags::DRIVER | flags::IN_VEHICLE, ..PlayerState::default() };
        let now = t + Duration::from_millis(50);
        for first in [a, old_car] {
            let samples = VecDeque::from([(first, t), (car, now)]);
            let between = sample_at(&samples, now, Duration::from_millis(75), 0.0).unwrap();
            assert_eq!((between.pos, between.vehicle, between.seat), (first.pos, first.vehicle, first.seat));
            let after = sample_at(&samples, now, Duration::from_millis(101), 0.0).unwrap();
            assert_eq!((after.pos, after.vehicle, after.seat), (car.pos, car.vehicle, car.seat));
        }
    }

    #[test]
    fn silence_cannot_turn_a_moving_owner_into_a_parked_owner() {
        let now = Instant::now();
        let moving = PlayerState { vehicle: 12, speed: 15.0, ..Default::default() };
        let still = PlayerState { speed: 0.0, ..moving };
        let mut history = VecDeque::from([(moving, now - Duration::from_secs(3)), (moving, now - Duration::from_secs(2))]);
        assert!(!confirmed_stationary(&history, now));
        history.push_back((still, now - Duration::from_millis(100)));
        assert!(!confirmed_stationary(&history, now));
        history.push_back((still, now));
        assert!(confirmed_stationary(&history, now));
        assert!(!confirmed_stationary(&history, now + Duration::from_secs(2)));
    }

    #[test]
    fn all_vehicle_spawn_requests_wait_for_a_checked_clear_site() {
        let at = Vector3::new(5.0, 3.0, 2.0);
        assert!(!spawn_site_clear(at, None));
        assert!(!spawn_site_clear(at, Some(Some(None))));
        assert!(!spawn_site_clear(at, Some(Some(Some(at)))));
        assert!(spawn_site_clear(at, Some(None)));
        assert!(spawn_site_clear(at, Some(Some(Some(Vector3::new(5.0, 3.0, 5.0))))));
    }

    #[test]
    fn vehicle_motion_correction_is_bounded_and_points_at_target() {
        let (x, y) = vehicle_correction(6.0, 8.0, 2.0, 10.0);
        assert!((x.hypot(y) - 4.5).abs() < 0.001 && (x / y - 0.75).abs() < 0.001);
        assert_eq!(vehicle_correction(0.5, -0.5, 2.0, 25.0), (1.0, -1.0));
        // A passenger's car on its roof is turned back; a bump is left be.
        assert!(tilted_off(0.0, 178.0, true));
        assert!(tilted_off(-90.0, 0.0, true));
        assert!(!tilted_off(20.0, -20.0, true));
        assert!(tilted_off(20.0, 0.0, false));
        assert!(!vehicle_recovery_due(18.1, 23.0, Duration::from_secs(1), true));
        assert!(!vehicle_recovery_due(50.0, 10.0, Duration::from_secs(2), true));
        assert!(!vehicle_recovery_due(50.0, 0.0, Duration::from_secs(2), false));
        assert!(vehicle_recovery_due(50.0, 0.0, Duration::from_secs(2), true));
        assert!(VehicleKey::Manual(1).bind_window() > VehicleKey::Shared(1).bind_window());
    }

    #[test]
    fn vehicle_motion_rotation_is_frame_rate_independent() {
        let residual = |fps: usize| {
            (0..fps).fold(12.0f32, |angle, _| angle - vehicle_turn(angle, 1.0 / fps as f32))
        };
        assert!((residual(25) - residual(120)).abs() < 0.001);
        assert!(vehicle_turn(170.0, 0.01) <= 1.56);
    }

    #[test]
    fn vehicle_motion_stale_stream_does_not_keep_driving_at_frozen_target() {
        let now = Instant::now(); let mut h = VecDeque::new();
        for i in 0..3 {
            let s = PlayerState { time: i*50, pos:[i as f32,0.,0.], vehicle:1, speed:20., velocity:[20.,0.,0.], ..Default::default() };
            h.push_back((s, now + Duration::from_millis(u64::from(i)*50)));
        }
        let sample = |ms| sample_at(&h, now + Duration::from_millis(ms), Duration::ZERO, 0.0).unwrap();
        let a = sample(1200); let b = sample(1800);
        assert_eq!(a.pos, b.pos);
        assert_eq!(a.velocity, [0.;3]); assert_eq!(a.speed, 0.);
        assert!(sample(150).speed > 0.);
        h.truncate(1);
        let lone = sample_at(&h, now + Duration::from_secs(2), Duration::ZERO, 0.0).unwrap();
        assert_eq!(lone.velocity, [0.;3]); assert_eq!(lone.speed, 0.);
    }

    #[test]
    fn carries_a_car_round_a_bend() {
        let [straight, curved] = errors(|t| [20.0 * (t * 0.75).cos(), 20.0 * (t * 0.75).sin()], 8.0, 0.225);
        println!("bend: straight {straight:?}, curved {curved:?}");
        assert!(curved.0 < straight.0 * 0.4);
    }

    fn recorded_points(csv: &str) -> Result<Vec<[f32; 3]>, String> {
        let mut points = Vec::new();
        for (line, text) in csv.lines().enumerate() {
            let text = text.trim().trim_start_matches('\u{feff}').trim();
            if text.is_empty() || text.starts_with('#') { continue; }
            let mut fields = text.split(',').map(str::trim);
            let (Some(ms), Some(x), Some(y)) = (fields.next(), fields.next(), fields.next()) else {
                return Err(format!("route row {} needs time, x and y", line + 1));
            };
            let parse = |cell: &str| cell.parse::<f32>().ok().filter(|f| f.is_finite())
                .ok_or_else(|| format!("route row {} has an invalid number", line + 1));
            let ms = parse(ms)?;
            let point = [ms / 1000.0, parse(x)?, parse(y)?];
            if ms < 0.0 || points.last().is_some_and(|p: &[f32; 3]| p[0] >= point[0]) {
                return Err(format!("route row {} has a duplicate or reversed timestamp", line + 1));
            }
            points.push(point);
        }
        if points.len() < 2 { return Err("route requires at least two samples".into()); }
        Ok(points)
    }

    #[test]
    fn recorded_csv_supports_launcher_output_and_rejects_bad_samples() {
        let points = recorded_points("\u{feff}0, 1, 2, 3, 4\n\n  # checkpoint\n50, 4, 5, 6, 7\n").unwrap();
        assert_eq!(points, vec![[0., 1., 2.], [0.05, 4., 5.]]);
        assert!(recorded_points("0,1,2\n0,3,4").is_err());
        assert!(recorded_points("0,1,2\n1,NaN,4").is_err());
        assert!(recorded_points("0,1,2\n1,4").is_err());
    }

    /// Replay the recorded path against the real netcode sampler, not game physics.
    #[test]
    fn carries_a_recorded_drive() {
        // A route of your own with SIXM_PATH; else the bundled city drive,
        // so the test always runs and always checks something.
        let bundled = std::env::var("SIXM_PATH").is_err();
        let csv = std::env::var("SIXM_PATH").map_or_else(|_| include_str!("testdata/city-drive.csv").to_owned(), |file| std::fs::read_to_string(file).unwrap());
        let points = recorded_points(&csv).unwrap();
        let span = points.last().unwrap()[0];
        assert!(span >= 3.0, "recorded replay needs at least 3 seconds");
        if bundled {
            assert!(span >= 100.0 && points.len() > 2000, "the bundled drive is 120 s");
        }
        let distance: f32 = points.windows(2).map(|p| (p[1][1]-p[0][1]).hypot(p[1][2]-p[0][2])).sum();
        println!("recorded path: {:.1} m, {:.1} s, {} samples", distance, span, points.len());
        let path = |t: f32| {
            let i = points.partition_point(|p| p[0] <= t).clamp(1, points.len() - 1);
            let (a, b) = (points[i - 1], points[i]);
            let k = ((t - a[0]) / (b[0] - a[0]).max(0.001)).clamp(0.0, 1.0);
            [a[1] + (b[1] - a[1]) * k, a[2] + (b[2] - a[2]) * k]
        };
        for delay in [0.1, 0.225] {
            let [straight, curved] = errors(path, points.last().unwrap()[0] - 0.5, delay);
            assert!(curved.0.is_finite() && curved.1.is_finite());
            println!("drive, {delay} s one way: straight {straight:?}, curved {curved:?}");
            for jitter in [20, 60] {
                let [straight, curved] = errors_jittery(path, points.last().unwrap()[0] - 0.5, delay, jitter);
                assert!(curved.0.is_finite() && curved.1.is_finite());
                println!("drive, {delay} s one way, +-{jitter} ms and loss: straight {straight:?}, curved {curved:?}");
                // The bundled drive's baseline (2026-12-11): mean 0.14 / 0.59 m,
                // worst 3.8 / 8.6 m. About double that is a regression.
                if bundled {
                    let (mean, worst) = if delay < 0.2 { (0.3, 8.0) } else { (1.2, 17.0) };
                    assert!(curved.0 < mean && curved.1 < worst, "{delay} s, +-{jitter} ms: {curved:?} against {mean} / {worst} m");
                }
            }
        }
    }

    #[test]
    fn on_foot_sampler_uses_hermite_on_curves_and_guards_bad_tangents() {
        let base = Instant::now();
        let r = 4.0f32;
        let omega = 1.5f32;
        let pos = |t: f32| [r * (omega * t).cos(), r * (omega * t).sin(), 2.0];
        let vel = |t: f32| [-r * omega * (omega * t).sin(), r * omega * (omega * t).cos(), 0.0];
        let make = |ms: u32, v_override: Option<[f32; 3]>| {
            let t = ms as f32 / 1000.0;
            let v = v_override.unwrap_or_else(|| vel(t));
            PlayerState {
                time: ms,
                pos: pos(t),
                velocity: v,
                speed: v[0].hypot(v[1]),
                vehicle: 0,
                ..PlayerState::default()
            }
        };

        let history: VecDeque<_> = [0u32, 200]
            .into_iter()
            .map(|ms| (make(ms, None), base + Duration::from_millis(u64::from(ms))))
            .collect();
        let sampled = sample_at(&history, base + Duration::from_millis(200), Duration::ZERO, 0.0).unwrap();
        let truth = pos(0.1);
        let linear_mid = [
            0.5 * (pos(0.0)[0] + pos(0.2)[0]),
            0.5 * (pos(0.0)[1] + pos(0.2)[1]),
            2.0,
        ];
        let hermite_err = (sampled.pos[0] - truth[0]).hypot(sampled.pos[1] - truth[1]);
        let linear_err = (linear_mid[0] - truth[0]).hypot(linear_mid[1] - truth[1]);
        assert!(hermite_err < linear_err * 0.15, "hermite {hermite_err} vs linear {linear_err}");

        let noisy = VecDeque::from([
            (make(0, Some([0.0, 80.0, 0.0])), base),
            (make(200, Some([0.0, -80.0, 0.0])), base + Duration::from_millis(200)),
        ]);
        let guarded = sample_at(&noisy, base + Duration::from_millis(200), Duration::ZERO, 0.0).unwrap();
        assert!((guarded.pos[0] - linear_mid[0]).hypot(guarded.pos[1] - linear_mid[1]) < 1e-4);

        let stale = sample_at(&history, base + Duration::from_secs(2), Duration::ZERO, 0.0).unwrap();
        assert_eq!(stale.velocity, [0.0; 3]);
        assert_eq!(stale.speed, 0.0);
    }
}


/// The speed along its own nose (back is negative) that wakes a road copy
/// facing `heading` so it goes its owner's way; none while the owner is
/// nearly still or goes across it.
fn road_push(heading: f32, velocity: [f32; 3]) -> Option<f32> {
    let (sin, cos) = heading.to_radians().sin_cos();
    let along = -sin * velocity[0] + cos * velocity[1];
    let speed = velocity[0].hypot(velocity[1]);
    (along.is_finite() && speed > 1.0 && along.abs() >= 0.7 * speed).then_some(along)
}

/// After this many seat tries in a row that left the ped out, the ped is
/// placed aboard first; after `ABOARD_AFTER`, kept aboard between tries.
/// A copy facing `copy_heading` may be pushed along its nose when its owner,
/// facing `owner_heading`, travels forwards and the two face within 45°.
fn boat_may_push(copy_heading: f32, owner_heading: f32, owner_velocity: [f32; 3], speed: f32) -> bool {
    let off = ((owner_heading - copy_heading + 540.0) % 360.0) - 180.0;
    let h = owner_heading.to_radians();
    let ahead = -h.sin() * owner_velocity[0] + h.cos() * owner_velocity[1];
    off.abs() < 45.0 && ahead > 0.7 * speed
}

const PLACE_AFTER: u8 = 2;
const ABOARD_AFTER: u8 = 4;

/// What a ped that is out of its seat gets, by tries in a row that failed:
/// the seat; the seat after its task is cleared and it is put on the car;
/// then, while the seat keeps failing, kept standing aboard the car (put
/// back on it when more than 2.5 m off), with the seat tried every third
/// time. A rider thrown off a boat was left swimming where it fell while
/// its player went on (2026-12-11): the seat call alone does nothing for
/// some peds, and nothing else moved it. True when the seat was tried.
fn seat_or_keep_aboard(m: &Mod, p: &mut Puppet, ped: Guid, veh: Guid, seat: i32) -> bool {
    use larp_mod_api::{Args, natives as n};
    if p.seat_fails.0 != Some(veh) { p.seat_fails = (Some(veh), 0); }
    let fails = p.seat_fails.1;
    let onto = |m: &Mod| game::coords(m, veh).map(|c| Vector3::new(c.x, c.y, c.z + 1.0));
    let (try_seat, place) = seat_plan(fails);
    if FLIGHTLOG.load(std::sync::atomic::Ordering::Relaxed) {
        m.log(&format!("seat: fails={fails} try={try_seat} place={place} seat={seat} ped_off={:.1}",
            game::coords(m, veh).zip(game::coords(m, ped)).map_or(-1.0, |(a, b)| a.distance(b))));
    }
    let tried = if try_seat {
        if place {
            m.call(n::CLEAR_PED_TASKS_IMMEDIATELY, &Args::new().guid(ped));
            if let Some(at) = onto(m) { world::set_coords(m, ped, at); }
        }
        world::put_in(m, ped, veh, seat)
    } else { false };
    if world::seat_occupant(m, veh, seat) == Some(Some(ped)) {
        if fails >= PLACE_AFTER { crate::stats::event(format!("ev=seat_recovered seat={seat} tries={fails}")); }
        p.seat_fails.1 = 0;
        return tried;
    }
    p.seat_fails.1 = fails.saturating_add(1);
    if p.seat_fails.1 == ABOARD_AFTER {
        crate::stats::event(format!("ev=seat_fallback seat={seat} boat={}", u8::from(world::model_of(m, veh).is_some_and(|mo| crate::flight::floats(m, mo)))));
    }
    tried
}

/// Every tick while a ped keeps failing its seat on `veh`: kept with the
/// car where its player is, moving at the car's velocity and put back on
/// it when more than a metre off. Placed once a second, a ped fell off a
/// jetski at 7 m/s and was 7 m behind each time (2026-12-12).
fn keep_aboard(m: &Mod, p: &Puppet, ped: Guid, veh: Guid) {
    if p.seat_fails != (Some(veh), p.seat_fails.1) || p.seat_fails.1 < ABOARD_AFTER { return; }
    if world::seat_occupant(m, veh, -1) == Some(Some(ped)) || world::vehicle_of(m, ped).is_some() { return; }
    let (Some(c), Some(at)) = (game::coords(m, veh), game::coords(m, ped)) else { return };
    let to = Vector3::new(c.x, c.y, c.z + 1.0);
    if at.distance(to) > 1.0 {
        world::set_coords(m, ped, to);
    }
    if let Some(v) = world::velocity_read(m, veh) {
        world::set_velocity(m, ped, v);
    }
}

/// Whether this try (after `fails` in a row) asks for the seat, and whether
/// the ped is put on the car first.
fn seat_plan(fails: u8) -> (bool, bool) {
    let seat = fails < ABOARD_AFTER || fails % 3 == 0;
    (seat, seat && fails >= PLACE_AFTER)
}

#[cfg(test)]
#[test]
fn a_sleeping_car_is_pushed_along_its_nose_either_way() {
    // Facing north, its owner goes forwards, backwards, across, and stands.
    assert_eq!(road_push(0.0, [0.0, 7.0, 0.0]), Some(7.0));
    assert_eq!(road_push(0.0, [0.0, -3.0, 0.0]), Some(-3.0));
    assert_eq!(road_push(0.0, [7.0, 0.0, 0.0]), None);
    assert_eq!(road_push(0.0, [0.0, 0.5, 0.0]), None);
    assert!(road_push(270.0, [8.0, 0.0, 0.0]).is_some_and(|v| v > 7.9));
}

#[test]
fn a_boat_is_pushed_only_along_its_owners_way() {
    // Seen 2026-12-12: owner 107° going (-6.7,-2.1); copy left at 277°.
    assert!(boat_may_push(107.0, 107.0, [-6.7, -2.1, 0.0], 7.0));
    assert!(!boat_may_push(277.0, 107.0, [-6.7, -2.1, 0.0], 7.0));
    assert!(boat_may_push(350.0, 10.0, [-0.17 * 7.0, 0.98 * 7.0, 0.0], 7.0));
    // Owner reversing: never pushed nose first.
    assert!(!boat_may_push(107.0, 107.0, [6.7, 2.1, 0.0], 7.0));
}

#[cfg(test)]
#[test]
fn a_ped_that_will_not_sit_is_placed_then_kept_aboard() {
    assert_eq!(seat_plan(0), (true, false));
    assert_eq!(seat_plan(1), (true, false));
    assert_eq!(seat_plan(2), (true, true));
    assert_eq!(seat_plan(3), (true, true));
    assert_eq!(seat_plan(4), (false, false));
    assert_eq!(seat_plan(5), (false, false));
    assert_eq!(seat_plan(6), (true, true));
    assert_eq!(seat_plan(255), (true, true));
}
