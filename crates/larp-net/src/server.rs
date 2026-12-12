//! The server: holds who is in, checks their keys, passes pings and fights
//! along reliably and states unreliably. It owns the shared world (the
//! clock, the weather) and who owns each entity: a player's ped is theirs,
//! each shared object its owner's. What a player does to an entity of
//! someone else's comes as an [`Impact`], checked here and passed to the
//! entity's owner alone; states go only to players near the entity
//! ([`RELEVANT`]). `mods/sixm/REPLICATION.md` has the model.
//!
//! Players are in **zones** (0 at first): separate copies of the world on
//! one server. Players, shared objects and what happens to them are only
//! seen within a zone; an object is always in its owner's. Moving between
//! zones ([`Handle::set_zone`]) looks to the games like leaving and joining.
//!
//! What a server's game does beyond that (chat, rules, modes) is its
//! resources': scripts `sixm-server` runs ([`Scripts`]) and client
//! scripts it sends each player ([`Handle::start_resource`]). Here are only
//! the pipes: resource bundles, events both ways (limited per player,
//! [`Limit`]), command lines and notices.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::feed::{Feed, Thing};
use crate::identity;
use crate::outbox::{GATHER, Kind, Outbox, Said, said};
use crate::proto::{Bundle, ClientMsg, Datagram, EntityRef, Impact, ImpactKind, NetObject, ObjectKind, PARKED_TAG, PlayerInfo, PlayerState, ResourceRef, ServerMsg, VERSION, World, read_msg, write_msg};
use crate::{Error, tls};

#[path = "character_names.rs"]
mod character_names;
use character_names::Claims;

/// How a server runs.
#[derive(Clone, Debug)]
pub struct ServerOptions {
    pub bind: SocketAddr,
    pub max_players: usize,
    /// The world at the start; its clock runs from there.
    pub world: World,
    /// Where the certificate is kept (its fingerprint then stays the same
    /// across restarts); `None`, a new one each start.
    pub cert: Option<std::path::PathBuf>,
    /// Events and commands a player may send at once, and how often one
    /// more comes back ([`Limit`]); `None`, no limit (tests).
    pub event_limit: Option<Limit>,
    /// Persistent character-name registry. None preserves legacy admission.
    pub character_names: Option<std::path::PathBuf>,
    /// Introduce games to servers that can't be reached ([`crate::meet`]).
    pub introduce: Option<crate::meet::Introducer>,
    /// For tests: behave as if behind a home router.
    pub behind_router: bool,
}

/// How many messages a player may send in a burst, and how often the
/// allowance grows by one: past it, they are dropped (the player is told).
#[derive(Clone, Copy, Debug)]
pub struct Limit {
    pub burst: f32,
    pub every: Duration,
}

impl Default for Limit {
    /// 60 at once, then 20 a second.
    fn default() -> Self {
        Limit { burst: 60.0, every: Duration::from_millis(50) }
    }
}

/// What the server's resources are told (`sixm-server` runs them). Called
/// on the network's tasks: hand the work off, don't block.
pub trait Scripts: Send + Sync {
    /// Player `player` is in (after their welcome).
    fn joined(&self, player: &PlayerInfo);
    /// Player `player` left for good (not a reload, not a takeover).
    fn left(&self, player: &PlayerInfo);
    /// Player `from` sent event `name` (`net.emit` in a client script).
    fn event(&self, from: u32, name: String, args: Vec<serde_json::Value>);
    /// Player `from` sent a command line (`name args...`).
    fn command(&self, from: u32, line: String);
    /// Player `from` did `impact` to someone's entity: answer on `verdict`
    /// whether it goes on to the owner (`false` cancels it). No answer within
    /// [`IMPACT_WAIT`] lets it go on.
    fn impact(&self, from: u32, impact: Impact, verdict: tokio::sync::oneshot::Sender<bool>) {
        let _ = (from, impact, verdict.send(true));
    }
}

/// How long an impact waits for the resources' verdict.
pub const IMPACT_WAIT: Duration = Duration::from_millis(25);
/// A player gets the states of entities this near (m) them, and of no others
/// (how often: [`crate::feed`]).
pub const RELEVANT: f32 = 400.0;
/// Players farther than [`RELEVANT`] get a player's state this often all the same,
/// so their games know where everyone is (`/tp`).
pub const FAR_EVERY: Duration = Duration::from_secs(1);
/// Impacts a player may send at once, and how fast more come back (30 a second).
pub const IMPACT_LIMIT: Limit = Limit { burst: 30.0, every: Duration::from_millis(33) };

/// How far (m) from its target an impact of `kind` may come from: the
/// sender's last place against the target's.
pub fn reach(kind: ImpactKind) -> f32 {
    match kind {
        ImpactKind::Melee | ImpactKind::Push => 12.0,
        ImpactKind::Vehicle => 40.0,
        ImpactKind::Explosion => 60.0,
        ImpactKind::Bullet | ImpactKind::Other => 300.0,
    }
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions { bind: SocketAddr::from(([0, 0, 0, 0], crate::proto::DEFAULT_PORT)), max_players: 64, world: World::default(), cert: None, event_limit: Some(Limit::default()), character_names: None, introduce: None, behind_router: false }
    }
}

/// Objects one player may have at once.
pub const MAX_OBJECTS_EACH: usize = 16;
/// NPCs one player's game may share at once.
pub const MAX_PEDS_EACH: usize = 96;
/// Parked cars one player's game may share at once.
pub const MAX_PARKED_EACH: usize = 96;
/// Most times one connection is sent the same files of one resource.
pub const MAX_SAME_RESOURCE: u8 = 4;

/// Part of one game's world (an NPC or a parked car), not a thing to keep.
fn ambient(o: &NetObject) -> bool {
    o.kind == ObjectKind::Ped || o.tag & PARKED_TAG != 0
}
/// Players this close (m) share one population: the earliest of them (the
/// lowest id) runs it, the others show clones of its people. One farther
/// than [`POPULATION_LEAVE`] from its leader runs its own again.
pub const POPULATION_JOIN: f32 = 400.0;
pub const POPULATION_LEAVE: f32 = 500.0;
/// An NPC or parked car this far (m) from its owner leaves that owner.
pub const PED_FAR: f32 = 280.0;
/// An NPC goes on in a player's game within this (m) of it, when its owner
/// leaves it behind or leaves.
pub const PED_HANDOVER: f32 = 200.0;
/// An owner this far (m) from its object hands it to a player within
/// [`HANDOVER_NEAR`] of it, if there is one.
pub const HANDOVER_FAR: f32 = 250.0;
pub const HANDOVER_NEAR: f32 = 100.0;
/// A player asking for an object gets it within this distance (m) of it.
pub const TAKE_WITHIN: f32 = 15.0;
/// How often the world is sent again, so clocks don't drift apart.
const WORLD_EVERY: Duration = Duration::from_secs(60);
/// Why a client that said goodbye went, for the log: the game's exit code says
/// whether it was closed or crashed.
fn goodbye(code: Option<u32>) -> String {
    match code {
        None => "said bye".to_owned(),
        Some(0) => "closed the game".to_owned(),
        // DXGI_ERROR_DEVICE_*: what larp ends with when the graphics card is gone.
        Some(code @ 0x887A_0005..=0x887A_0020) => format!("the graphics card stopped ({code:08x})"),
        Some(code) => format!("the game crashed ({code:08x})"),
    }
}

/// Why a client went without a word. `still` is how long its game had sent
/// no movement by the time the last thing came from its PC.
fn lost(error: &str, still: Option<Duration>) -> String {
    match still {
        Some(still) if still >= Duration::from_secs(3) => format!("{error}, its game had hung {} s before", still.as_secs()),
        _ => error.to_owned(),
    }
}

/// What a client whose connection just went had still said: a goodbye and the
/// end of the connection can come together, and either may be seen first.
async fn last_words(incoming: &mut mpsc::UnboundedReceiver<Result<Option<ClientMsg>, Error>>) -> Option<String> {
    let words = async {
        while let Some(Ok(Some(msg))) = incoming.recv().await {
            match msg {
                ClientMsg::Bye { code } => return Some(goodbye(code)),
                ClientMsg::Away => return Some("away for a moment".to_owned()),
                _ => {}
            }
        }
        None
    };
    // The reader ends with the connection, so this only guards against one that does not.
    tokio::time::timeout(Duration::from_millis(500), words).await.ok().flatten()
}

/// How long a player who said [`ClientMsg::Away`] keeps their place: the
/// others see them leave only if no connection with their key comes by then.
pub const AWAY_HOLD: Duration = Duration::from_secs(15);

struct Peer {
    // A replacement inherits public membership until its own welcome is sent.
    announced: bool,
    info: PlayerInfo,
    conn: quinn::Connection,
    tx: mpsc::UnboundedSender<ServerMsg>,
    /// Where their last state put them.
    pos: Option<[f32; 3]>,
    /// When their state last went to everyone, however far.
    far_sent: Option<Instant>,
    last_state_seq: Option<u32>,
    street_session:Option<u64>,
    last_enroll:u32,
    /// Accepted monotonic Share tags, separate for ped, vehicle and parked vehicle.
    last_share: [Option<u32>; 3],
    // Never use the relay-corrected passenger pose to authorize a takeover.
    raw_pose: Option<([f32;3], Instant)>,
    driver_hold: Option<(u32, Instant)>,
    seat_parent: Option<u32>,
    passenger_at: Option<Instant>,
    driver_at: Option<Instant>,
    /// The seat of their last admitted link ([`crate::proto::NO_SEAT`] if none).
    seat: i8,
    /// The car their last state had them in: model, driving, seat, when.
    /// Any car, a shared one or a player's own (see [`rides`]).
    car: Option<(u64, bool, i8, Instant)>,
    /// And which way it faced them (degrees).
    heading: f32,
    /// The population they were last told of: leader, followers.
    population: Option<(Option<u32>, u32)>,
    /// What they wear; `None` until they say (a game too old to).
    look: Option<(Vec<u32>, Option<crate::proto::LookVariants>)>,
    receives_looks: bool,
    /// The copy of the world they are in.
    zone: u32,
    /// Voice frames taken from them in the second that began then.
    voice_sent: Option<(Instant, u32)>,
    /// Car radio datagrams taken from them in the second that began then.
    radio_sent: Option<(Instant, u32)>,
    voice_mode: u8,
    voice_wideband: bool,
    /// Whom they hear talking: who, when last, how far.
    voice_heard: Vec<(u32, Instant, f32)>,
    /// What goes to them of what is near, and how often.
    feed: Feed,
    out: Outbox,
    /// What their last state said besides where they were.
    said: Option<Said>,
}

/// How far (m) a voice carries.
pub const VOICE_RANGE: f32 = 30.0;
pub const VOICE_RESOURCE: &str = "voice";

/// Policy installed by the optional server resource. No policy means no relay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VoicePolicy { ranges: [f32; 3] }

impl VoicePolicy {
    pub fn new(whisper: f32, normal: f32, shout: f32) -> Option<Self> {
        let ranges = [whisper, normal, shout];
        (ranges.into_iter().all(|d| (1.0..=120.0).contains(&d))
            && whisper <= normal && normal <= shout).then_some(Self { ranges })
    }

    fn range(self, mode: u8) -> Option<f32> {
        self.ranges.get(usize::from(mode)).copied()
    }
}
/// The most voice frames a player may send in a second (20 ms each is 50).
const VOICE_PER_SECOND: u32 = 60;
/// The most car radio datagrams a player may send in a second.
const RADIO_PER_SECOND: u32 = 24;
/// The most talkers a player is sent at once: the nearest.
const VOICE_TALKERS: usize = 8;

#[derive(Default, Debug, PartialEq)]
struct ObjectWindow {
    // All pairs are [ped, vehicle]. Fixed cardinality, no per-peer state.
    spawn_ok: [u64; 2],
    spawn_cap: [u64; 2],
    share_ok: [u64; 2],
    share_cap: [u64; 2],
    share_zero_tag: [u64; 2],
    share_nonfinite: [u64; 2],
    share_follower_overlap: [u64; 2],
    transferred: [u64; 2],
    removed: [u64; 2],
    // Accepted object-state packets, not counts of unique entities.
    pedestrian_updates: u64,
    traffic_driver_updates: u64,
    // Vehicle registry audit (docs/vehicle-replication-system.md, step 2).
    // Accepted player states that put a second player in a seat another
    // player holds (passenger seats) or in a car another player drives.
    seat_conflict_states: u64,
    driver_conflict_states: u64,
    // Object states from a connected player for a car someone else owns
    // (a few right after a handoff are the old owner's in-flight packets;
    // more is a double publisher), and for an object the registry no
    // longer has (stale: a removed object still being driven).
    foreign_publish: u64,
    unknown_publish: u64,
}

/// What the seat audit needs of a player: who, the car they are linked to,
/// their seat, and when they last drove it or sat in it as a passenger.
type SeatHolder = (u32, Option<u32>, i8, Option<Instant>, Option<Instant>);

/// Whether player `id`'s seat in `car` is held by another player right now:
/// `Some(true)` another driver, `Some(false)` another passenger in the same
/// seat, `None` no clash. A link older than 2 s no longer holds the seat.
fn seat_clash(holders: impl IntoIterator<Item = SeatHolder>, id: u32, car: u32, seat: i8, flags: u16) -> Option<bool> {
    use crate::proto::flags::{DRIVER, IN_VEHICLE};
    let fresh = |t: Option<Instant>| t.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
    let driving = seat == -1 && flags & (DRIVER | IN_VEHICLE) == (DRIVER | IN_VEHICLE);
    let held = |(other, parent, theirs, driver_at, passenger_at): SeatHolder| other != id && parent == Some(car)
        && if driving { fresh(driver_at) } else { seat >= 0 && theirs == seat && fresh(passenger_at) };
    holders.into_iter().any(held).then_some(driving)
}

fn seat_holders(peers: &BTreeMap<u32, Peer>) -> impl Iterator<Item = SeatHolder> + '_ {
    peers.iter().map(|(id, p)| (*id, p.seat_parent, p.seat, p.driver_at, p.passenger_at))
}

fn bump(pair: &mut [u64; 2], kind: ObjectKind) {
    let i = match kind { ObjectKind::Ped => 0, ObjectKind::Vehicle => 1 };
    pair[i] = pair[i].saturating_add(1);
}

impl ObjectWindow {
    fn reject_share(&mut self, kind: ObjectKind, full: bool, tag: u32, pos: &[f32; 3]) -> bool {
        let bucket = if full { &mut self.share_cap }
            else if tag == 0 { &mut self.share_zero_tag }
            else if !pos.iter().all(|v| v.is_finite()) { &mut self.share_nonfinite }
            else { return false };
        bump(bucket, kind);
        true
    }
}

/// Per-object output numbering survives owner changes. Input numbering belongs
/// to the sender's connection, not to the vehicle/ped and not to this server.
#[derive(Default)]
struct ObjectRelay {
    source: Option<(u32, usize, u32)>,
    output: u32,
    updated: Option<Instant>,
    said: Option<Said>,
}
impl ObjectRelay {
    fn accept(&mut self, owner: u32, connection: usize, seq: u32) -> Option<u32> {
        if let Some((who, conn, last)) = self.source {
            let step = seq.wrapping_sub(last);
            if (who, conn) == (owner, connection) && (step == 0 || step >= (1 << 31)) { return None; }
        }
        self.source = Some((owner, connection, seq));
        self.updated = Some(Instant::now());
        self.output = self.output.wrapping_add(1);
        Some(self.output)
    }
}

struct Hub {
    object_window: ObjectWindow,
    /// Every player runs their own people: no one is told to show another's.
    own_peds: bool,
    next_id: u32,
    /// Each player's id, by key, for as long as the server runs: a player
    /// who comes back (a game reloaded, crashed or lost its network) gets
    /// the same id, so the others' puppets, hits and objects stay theirs.
    ids: std::collections::HashMap<String, u32>,
    /// Each player's zone, by key, kept as their id is.
    zones: std::collections::HashMap<String, u32>,
    peers: BTreeMap<u32, Peer>,
    /// The world as set, and when: the clock has run on since.
    world: World,
    world_at: Instant,
    next_object: u32,
    event_limit: Option<Limit>,
    character_names: Option<Claims>,
    /// The resources players run: their client bundles, by name.
    resources: BTreeMap<String, Bundle>,
    voice_policy: Option<VoicePolicy>,
    scripts: Option<Arc<dyn Scripts>>,
    objects: BTreeMap<u32, NetObject>,
    object_relays: BTreeMap<u32, ObjectRelay>,
}

impl Hub {
    fn remove_object(&mut self, id: u32) -> Option<NetObject> {
        self.object_relays.remove(&id);
        self.objects.remove(&id)
    }
    fn world_now(&self) -> World {
        self.world.advanced(self.world_at.elapsed())
    }

    /// Who owns `e`, and where it last was (if known).
    fn entity(&self, e: EntityRef) -> Option<(u32, Option<[f32; 3]>)> {
        match e {
            EntityRef::Player(id) => self.peers.get(&id).map(|p| (id, p.pos)),
            EntityRef::Object(id) => self.objects.get(&id).map(|o| (o.owner, Some(o.pos))),
        }
    }

    fn zone_of(&self, id: u32) -> u32 {
        self.peers.get(&id).map_or(0, |p| p.zone)
    }

    /// Tells everyone in `zone` but `except` (0: all of them).
    fn tell_zone(&self, zone: u32, except: u32, msg: &ServerMsg) {
        for (id, p) in &self.peers {
            if p.zone == zone && *id != except && (p.street_session.is_some() || !matches!(msg, ServerMsg::Object{object} if object.street.is_some())) {
                let _ = p.tx.send(msg.clone());
            }
        }
    }

    /// `id` is going from `zone`: each of its objects goes to the player
    /// there nearest it, or away. An NPC goes on only in a game near it
    /// (whose clone becomes the real one).
    fn give_up(&mut self, id: u32, zone: u32) -> (Vec<NetObject>, Vec<u32>) {
        let mine: Vec<u32> = self.objects.values().filter(|o| o.owner == id).map(|o| o.id).collect();
        let (mut handed, mut removed) = (Vec::new(), Vec::new());
        for oid in mine {
            if self.objects[&oid].street.is_some() && !self.object_relays.contains_key(&oid) { self.remove_object(oid); removed.push(oid); continue; }
            let at = self.objects[&oid].pos;
            let reach = match &self.objects[&oid] {
                o if o.kind == ObjectKind::Ped => PED_HANDOVER,
                o if ambient(o) => HANDOVER_NEAR,
                _ => f32::INFINITY,
            };
            match self.nearest_for(at, id, zone,self.objects[&oid].street.is_some()).filter(|n| self.peers[n].pos.is_none_or(|p| dist(p, at) <= reach)) {
                Some(n) => {
                    let o = self.objects.get_mut(&oid).expect("object");
                    o.assign_owner(n);
                    handed.push(o.clone());
                    let kind = o.kind;
                    bump(&mut self.object_window.transferred, kind);
                }
                None => {
                    if let Some(o) = self.remove_object(oid) { bump(&mut self.object_window.removed, o.kind); }
                    removed.push(oid);
                }
            }
        }
        (handed, removed)
    }

    /// Moves player `id` to `zone`; false if they are not in.
    fn set_zone(&mut self, id: u32, zone: u32) -> bool {
        let Some(me) = self.peers.get(&id) else { return false };
        if !me.announced { return false; }
        let modern=me.street_session.is_some();
        let (old, info, tx, look, receives_looks) = (me.zone, me.info.clone(), me.tx.clone(), me.look.clone(), me.receives_looks);
        if old == zone {
            return true;
        }
        self.zones.insert(info.key.clone(), zone);
        // What was seen there goes from their game, and they from the others'.
        let seen: Vec<u32> = self.objects.values().filter(|o| self.zone_of(o.owner) == old).map(|o| o.id).collect();
        let (handed, removed) = self.give_up(id, old);
        for object in seen {
            let _ = tx.send(ServerMsg::Removed { object });
        }
        for (other, p) in self.peers.iter().filter(|(other, p)| **other != id && p.zone == old) {
            let _ = p.tx.send(ServerMsg::Left { id });
            if p.announced { let _ = tx.send(ServerMsg::Left { id: *other }); }
        }
        for object in handed {
            self.tell_zone(old, id, &ServerMsg::Object { object });
        }
        for object in removed {
            self.tell_zone(old, id, &ServerMsg::Removed { object });
        }
        if let Some(p) = self.peers.get_mut(&id) {
            p.zone = zone;
            p.raw_pose=None;
            p.driver_hold=None;
            p.seat_parent=None;
            p.passenger_at=None;
            p.driver_at=None;
            p.population = None;
        }
        for (other, p) in self.peers.iter().filter(|(other, p)| **other != id && p.zone == zone) {
            let _ = p.tx.send(ServerMsg::Joined { player: info.clone() });
            if p.announced { let _ = tx.send(ServerMsg::Joined { player: p.info.clone() }); }
            // Receiving another outfit does not require publishing your own.
            if p.receives_looks && let Some((mine, variants)) = &look {
                let _ = p.tx.send(ServerMsg::Look { from: id, items: mine.clone(), variants: variants.clone() });
            }
            if receives_looks && let Some((theirs, variants)) = &p.look {
                let _ = tx.send(ServerMsg::Look { from: *other, items: theirs.clone(), variants: variants.clone() });
            }
        }
        for o in self.objects.values().filter(|o| o.owner != id && self.zone_of(o.owner) == zone && (o.street.is_none() || (modern && self.object_relays.contains_key(&o.id)))) {
            let _ = tx.send(ServerMsg::Object { object: o.clone() });
        }
        true
    }

    /// Puts in order what is near each player whose order is old.
    fn rank_feeds(&mut self, now: Instant) {
        let stale: Vec<(u32, u32, [f32; 3])> = self.peers.iter()
            .filter(|(_, p)| p.feed.stale(now))
            .filter_map(|(&id, p)| Some((id, p.zone, p.pos?)))
            .collect();
        for (id, zone, at) in stale {
            let near = |pos: [f32; 3]| Some(dist(pos, at)).filter(|d| *d <= RELEVANT);
            let players = self.peers.iter()
                .filter(|(other, p)| **other != id && p.zone == zone)
                .filter_map(|(&other, p)| Some((other, near(p.pos?)?)))
                .collect();
            let objects = self.objects.values()
                .filter(|o| o.owner != id && self.zone_of(o.owner) == zone)
                .filter_map(|o| Some((o.id, near(o.pos)?, o.kind == ObjectKind::Ped)))
                .collect();
            if let Some(p) = self.peers.get_mut(&id) {
                p.feed.rank(now, players, objects);
            }
        }
    }

    /// Who gets a body pose, come now, of `thing` at `at` (player `but`, or a
    /// ped they run).
    fn pose_audience(&mut self, thing: Thing, at: [f32; 3], but: u32) -> Vec<Outbox> {
        let (zone, now) = (self.zone_of(but), Instant::now());
        self.rank_feeds(now);
        self.peers
            .iter_mut()
            .filter(|(id, p)| **id != but && p.zone == zone)
            .filter_map(|(_, p)| {
                let d = p.pos.map(|q| dist(q, at));
                p.feed.pose(thing, d, now).then(|| p.out.clone())
            })
            .collect()
    }

    /// Who gets a state, come now, of `thing` at `at` (player `but`, or an
    /// object they run): the others in their zone within [`RELEVANT`] (and
    /// those whose place isn't known yet), each as often as their feed has it.
    /// `changed`: it says more than a new place. `everyone`: however far.
    fn state_audience(&mut self, thing: Thing, at: [f32; 3], but: u32, changed: bool, everyone: bool) -> Vec<Outbox> {
        let (zone, now) = (self.zone_of(but), Instant::now());
        self.rank_feeds(now);
        let (street, vehicle) = match thing {
            Thing::Object(id) => self.objects.get(&id).map_or((false, None), |o|
                (o.street.is_some(), (o.kind == ObjectKind::Vehicle).then_some(id))),
            Thing::Player(_) => (false, None),
        };
        self.peers
            .iter_mut()
            .filter(|(id, p)| **id != but && p.zone == zone && (!street || p.street_session.is_some()))
            .filter_map(|(_, p)| {
                // A car they ride in: all of it, always.
                let riding = subscribed_passenger(vehicle, p.seat_parent, p.passenger_at);
                let near = p.pos.is_none_or(|q| dist(q, at) <= RELEVANT);
                (riding || everyone || (near && p.feed.state(thing, changed, now))).then(|| p.out.clone())
            })
            .collect()
    }

    /// Who gets a voice frame of player `id`: those in its zone within
    /// [`VOICE_RANGE`], each hearing at most [`VOICE_TALKERS`], the nearest.
    /// None for one who sends too fast or has not said where they are.
    fn listeners(&mut self, id: u32, now: Instant) -> Vec<(quinn::Connection, bool)> {
        let Some(policy) = self.voice_policy else { return Vec::new() };
        let Some(talker) = self.peers.get_mut(&id) else { return Vec::new() };
        let (since, count) = match talker.voice_sent {
            Some((since, count)) if now.duration_since(since).as_secs() < 1 => (since, count + 1),
            _ => (now, 1),
        };
        talker.voice_sent = Some((since, count));
        let (Some(at), zone) = (talker.pos, talker.zone) else { return Vec::new() };
        let Some(range) = policy.range(talker.voice_mode) else { return Vec::new() };
        if count > VOICE_PER_SECOND {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (other, p) in self.peers.iter_mut() {
            let Some(far) = p.pos.map(|q| dist(q, at)) else { continue };
            if *other == id || p.zone != zone || !far.is_finite() || far > range {
                continue;
            }
            let heard = &mut p.voice_heard;
            heard.retain(|(who, last, _)| *who != id && now.duration_since(*last).as_secs() < 1);
            if heard.len() >= VOICE_TALKERS {
                let Some(farthest) = (0..heard.len()).max_by(|&a, &b| heard[a].2.total_cmp(&heard[b].2)) else { continue };
                if heard[farthest].2 <= far {
                    continue;
                }
                heard.remove(farthest);
            }
            heard.push((id, now, far));
            out.push((p.conn.clone(), p.voice_wideband));
        }
        out
    }

    /// Who gets a car radio datagram from player `id` for `target`: peers in
    /// the same zone within [`RELEVANT`] (or riding in that shared car). Also
    /// the shared car's [`NetObject::owner_epoch`] (0 for a player's car).
    fn radio_audience(
        &mut self,
        id: u32,
        conn_id: usize,
        target: EntityRef,
        now: Instant,
    ) -> Option<(EntityRef, u32, Vec<quinn::Connection>)> {
        let sender = self.peers.get_mut(&id)?;
        if sender.conn.stable_id() != conn_id {
            return None;
        }
        let (since, count) = match sender.radio_sent {
            Some((since, count)) if now.duration_since(since).as_secs() < 1 => (since, count + 1),
            _ => (now, 1),
        };
        sender.radio_sent = Some((since, count));
        if count > RADIO_PER_SECOND {
            return None;
        }
        let (zone, sender_pos, sender_driving) = (
            sender.zone,
            sender.pos,
            sender.car.is_some_and(|(_, driving, seat, _)| driving && seat == -1),
        );
        let (stamped, at, street, vehicle, epoch) = match target {
            EntityRef::Player(_) => {
                if !sender_driving {
                    return None;
                }
                (EntityRef::Player(id), sender_pos?, false, None, 0)
            }
            EntityRef::Object(oid) => {
                let o = self.objects.get(&oid)?;
                if o.kind != ObjectKind::Vehicle || o.owner != id {
                    return None;
                }
                (EntityRef::Object(oid), o.pos, o.street.is_some(), Some(oid), o.owner_epoch)
            }
        };
        let out = self
            .peers
            .iter()
            .filter(|(other, p)| **other != id && p.zone == zone && (!street || p.street_session.is_some()))
            .filter(|(_, p)| {
                let riding = subscribed_passenger(vehicle, p.seat_parent, p.passenger_at);
                let near = p.pos.is_none_or(|q| dist(q, at) <= RELEVANT);
                riding || near
            })
            .map(|(_, p)| p.conn.clone())
            .collect();
        Some((stamped, epoch, out))
    }

    /// Who gets player `id`'s state: the [`Self::state_audience`], and once in
    /// [`FAR_EVERY`] everyone in the zone.
    fn hearing(&mut self, state: &PlayerState, id: u32) -> Vec<Outbox> {
        let Some(p) = self.peers.get_mut(&id) else { return Vec::new() };
        let everyone = p.far_sent.is_none_or(|t| t.elapsed() >= FAR_EVERY);
        if everyone {
            p.far_sent = Some(Instant::now());
        }
        let says = Some(said(state));
        let changed = std::mem::replace(&mut p.said, says) != says;
        self.state_audience(Thing::Player(id), state.pos, id, changed, everyone)
    }

    /// The player in `zone` nearest `at` other than `but`: the one with a
    /// known place nearest, else any.
    fn nearest(&self, at: [f32; 3], but: u32, zone: u32) -> Option<u32> {self.nearest_for(at,but,zone,false)}
    fn nearest_for(&self, at: [f32; 3], but: u32, zone: u32, street:bool) -> Option<u32> {
        let mut best: Option<(u32, f32)> = None;
        for (id, p) in &self.peers {
            if *id == but || p.zone != zone || (street && p.street_session.is_none()) {
                continue;
            }
            let d = p.pos.map_or(f32::MAX, |q| dist(q, at));
            if best.is_none_or(|(_, bd)| d < bd) {
                best = Some((*id, d));
            }
        }
        best.map(|(id, _)| id)
    }
}

/// An admitted, live occupant follows only its own car outside the normal
/// world radius. A brief position discontinuity must not drop its next frame.
fn subscribed_passenger(vehicle: Option<u32>, parent: Option<u32>, reported_at: Option<Instant>) -> bool {
    vehicle.is_some() && vehicle == parent
        && reported_at.is_some_and(|at| at.elapsed() < Duration::from_secs(2))
}

// A nearby peer may have put its replica into the driver seat locally. That
// must not displace the current network owner while it is actually driving.
fn owner_driving(h: &Hub, o: &NetObject) -> bool {
    o.kind == ObjectKind::Vehicle && h.peers.get(&o.owner).is_some_and(|p|
        p.driver_hold.is_some_and(|(id,at)| id == o.id && at.elapsed() < Duration::from_secs(2)))
}

// A parked tag describes creation, not current occupancy. A fresh exact
// seat receipt must beat ambient retirement (including cross-channel races).
fn occupied_parked(h: &Hub, o: &NetObject) -> bool {
    o.kind == ObjectKind::Vehicle && o.tag & PARKED_TAG != 0 && h.peers.values().any(|p|
        h.zone_of(o.owner) == p.zone && p.seat_parent == Some(o.id)
            && p.driver_at.into_iter().chain(p.passenger_at).any(|t| t.elapsed() < Duration::from_secs(2)))
}

fn share_class(kind: ObjectKind, tag: u32) -> usize {
    if kind == ObjectKind::Ped { 0 } else if tag & PARKED_TAG != 0 { 2 } else { 1 }
}

fn newer_share_tag(class: usize, last: Option<u32>, tag: u32) -> bool {
    let mask = if class == 2 { !PARKED_TAG } else { u32::MAX };
    let delta = last.map_or(1, |old| tag.wrapping_sub(old) & mask);
    delta != 0 && delta <= (mask >> 1)
}

fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

type Shared = Arc<Mutex<Hub>>;
type Log = Arc<dyn Fn(String) + Send + Sync>;

fn hub(s: &Shared) -> std::sync::MutexGuard<'_, Hub> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

/// A started server: where it listens, its certificate's fingerprint, and
/// the task serving.
pub struct Server {
    pub addr: SocketAddr,
    pub fingerprint: String,
    pub task: tokio::task::JoinHandle<()>,
    hub: Shared,
    log: Log,
    host: crate::meet::Host,
    introducer: Option<crate::meet::Introducer>,
}

impl Server {
    /// To be led to by an introducer ([`crate::meet::Host::sign_in`]).
    pub fn host(&self) -> crate::meet::Host {
        self.host.clone()
    }

    /// How many servers are signed in here, if this one introduces.
    pub fn introducing(&self) -> Option<usize> {
        self.introducer.as_ref().map(crate::meet::Introducer::hosts)
    }

    /// The players in now.
    pub fn players(&self) -> Vec<PlayerInfo> {
        hub(&self.hub).peers.values().filter(|p| p.announced).map(|p| p.info.clone()).collect()
    }

    /// Player `id`'s zone.
    pub fn zone(&self, id: u32) -> Option<u32> {
        hub(&self.hub).peers.get(&id).map(|p| p.zone)
    }

    /// `true`: no shared people; each game keeps its own.
    pub fn set_own_peds(&self, own: bool) {
        hub(&self.hub).own_peds = own;
    }

    /// The world now, its clock run on.
    pub fn world(&self) -> World {
        hub(&self.hub).world_now()
    }

    /// Changes the world (from now) and tells everyone.
    pub fn set_world(&self, change: impl FnOnce(&mut World)) -> World {
        let world = {
            let mut h = hub(&self.hub);
            let mut w = h.world_now();
            change(&mut w);
            h.world = w;
            h.world_at = Instant::now();
            w
        };
        broadcast(&self.hub, 0, &ServerMsg::World { world });
        world
    }

    pub fn objects(&self) -> Vec<NetObject> {
        hub(&self.hub).objects.values().cloned().collect()
    }

    /// Takes object `id` away from everyone.
    pub fn remove_object(&self, id: u32) -> bool {
        let gone = self.handle().remove_object(id);
        if gone {
            (self.log)(format!("object {id} removed"));
        }
        gone
    }
}

impl Server {
    /// A handle for the server's resources: it may outlive this borrow and
    /// go to another thread.
    pub fn handle(&self) -> Handle {
        Handle { hub: self.hub.clone(), log: self.log.clone() }
    }

    /// Who the server's resources are (once they are loaded).
    pub fn set_scripts(&self, scripts: Arc<dyn Scripts>) {
        hub(&self.hub).scripts = Some(scripts);
    }
}

/// Whom an event goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    All,
    Player(u32),
}

/// What the server's resources may do with the server.
#[derive(Clone)]
pub struct Handle {
    hub: Shared,
    log: Log,
}

impl Handle {
    /// Change voice policy and reset session modes on resource start/stop.
    pub fn set_voice_policy(&self, policy: Option<VoicePolicy>) {
        let mut h = hub(&self.hub);
        h.voice_policy = policy;
        for peer in h.peers.values_mut() {
            peer.voice_mode = 1;
            peer.voice_sent = None;
            peer.voice_heard.clear();
        }
    }

    /// Players may select a mode, never supply their own distance.
    pub fn set_voice_mode(&self, id: u32, mode: u8) -> Option<f32> {
        let mut h = hub(&self.hub);
        let range = h.voice_policy?.range(mode)?;
        h.peers.get_mut(&id)?.voice_mode = mode;
        Some(range)
    }

    /// Sends event `name` to the client scripts of `to`.
    pub fn emit(&self, to: Target, name: &str, args: Vec<serde_json::Value>) {
        let msg = ServerMsg::Event { name: name.to_owned(), args };
        match to {
            Target::All => broadcast(&self.hub, 0, &msg),
            Target::Player(id) => {
                send_to(&self.hub, id, msg);
            }
        }
    }

    /// A line to player `id` alone, from the server.
    pub fn notice(&self, id: u32, text: &str) {
        send_to(&self.hub, id, ServerMsg::Notice { text: text.to_owned() });
    }

    pub fn players(&self) -> Vec<PlayerInfo> {
        hub(&self.hub).peers.values().filter(|p| p.announced).map(|p| p.info.clone()).collect()
    }

    /// Player `id` and where their last state put them.
    pub fn player(&self, id: u32) -> Option<(PlayerInfo, Option<[f32; 3]>)> {
        hub(&self.hub).peers.get(&id).map(|p| (p.info.clone(), p.pos))
    }

    /// The zone player `id` is in.
    pub fn zone(&self, id: u32) -> Option<u32> {
        hub(&self.hub).peers.get(&id).map(|p| p.zone)
    }

    /// Moves player `id` to `zone`. Their shared cars stay behind.
    pub fn set_zone(&self, id: u32, zone: u32) -> bool {
        let (before, moved) = {
            let mut h = hub(&self.hub);
            (h.zone_of(id), h.set_zone(id, zone))
        };
        if moved && before != zone {
            (self.log)(format!("#{id} is in zone {zone}"));
        }
        moved
    }

    /// A shared car `ahead` metres in front of player `owner`, theirs to
    /// run. None without their place, a model, or room for another.
    pub fn spawn_car(&self, owner: u32, model: u64, ahead: f32) -> Option<u32> {
        let (pos, heading) = {
            let h = hub(&self.hub);
            let p = h.peers.get(&owner)?;
            let (at, r) = (p.pos?, p.heading.to_radians());
            ([at[0] - r.sin() * ahead, at[1] + r.cos() * ahead, at[2]], p.heading)
        };
        let (said, msg) = object_msg(&self.hub, owner, ClientMsg::Spawn { kind: ObjectKind::Vehicle, model, pos, heading });
        (self.log)(said);
        let msg = msg?;
        let ServerMsg::Object { object } = &msg else { return None };
        let id = object.id;
        let h = hub(&self.hub);
        h.tell_zone(h.zone_of(owner), 0, &msg);
        Some(id)
    }

    /// Removes a shared object, whoever's it is.
    pub fn remove_object(&self, object: u32) -> bool {
        let mut h = hub(&self.hub);
        let Some(o) = h.remove_object(object) else { return false };
        bump(&mut h.object_window.removed, o.kind);
        h.tell_zone(h.zone_of(o.owner), 0, &ServerMsg::Removed { object });
        true
    }

    /// Closes player `id`'s connection with `reason`.
    pub fn kick(&self, id: u32, reason: &str) -> bool {
        let conn = hub(&self.hub).peers.get(&id).map(|p| p.conn.clone());
        if let Some(c) = &conn {
            (self.log)(format!("#{id} kicked: {reason}"));
            c.close(3u32.into(), format!("kicked: {reason}").as_bytes());
        }
        conn.is_some()
    }

    /// Players run `bundle` from now (a new resource, or new files for one
    /// they run): everyone in is told at once.
    pub fn start_resource(&self, bundle: Bundle) {
        let resource = bundle.reference();
        let same = hub(&self.hub).resources.insert(bundle.name.clone(), bundle).is_some_and(|old| old.hash == resource.hash);
        if !same {
            broadcast(&self.hub, 0, &ServerMsg::Started { resource });
        }
    }

    /// Players stop resource `name`.
    pub fn stop_resource(&self, name: &str) {
        if hub(&self.hub).resources.remove(name).is_some() {
            broadcast(&self.hub, 0, &ServerMsg::Stopped { name: name.to_owned() });
        }
    }

    /// The resources players run.
    pub fn resources(&self) -> Vec<ResourceRef> {
        hub(&self.hub).resources.values().map(Bundle::reference).collect()
    }
}

/// Starts serving on the current Tokio runtime; `log` gets a line per event.
pub async fn start(options: ServerOptions, log: impl Fn(String) + Send + Sync + 'static) -> Result<Server, Error> {
    let (config, cert, key) = tls::server_config(options.cert.as_deref(), options.introduce.is_some())?;
    let fingerprint = tls::fingerprint(&cert);
    let socket = std::net::UdpSocket::bind(options.bind).and_then(|s| crate::socket::Shared::new(s, options.behind_router)).map_err(|e| Error::Io(e.to_string()))?;
    let endpoint = socket.endpoint(Some(config)).map_err(|e| Error::Io(e.to_string()))?;
    let host = crate::meet::Host { socket, cert: Arc::new(cert), key: Arc::new(key) };
    let introducer = options.introduce.clone();
    let addr = endpoint.local_addr().map_err(|e| Error::Io(e.to_string()))?;
    let character_names = options.character_names.as_deref().map(Claims::open).transpose().map_err(|e| Error::Io(e.to_string()))?;
    let shared: Shared = Arc::new(Mutex::new(Hub {
        object_window: ObjectWindow::default(),
        own_peds: false,
        next_id: 1,
        ids: std::collections::HashMap::new(),
        zones: std::collections::HashMap::new(),
        peers: BTreeMap::new(),
        world: options.world,
        world_at: Instant::now(),
        next_object: 1,
        objects: BTreeMap::new(),
        object_relays: BTreeMap::new(),
        event_limit: options.event_limit,
        character_names,
        resources: BTreeMap::new(),
        voice_policy: None,
        scripts: None,
    }));
    let log: Log = Arc::new(log);
    let hub2 = shared.clone();
    let log2 = log.clone();
    let task = tokio::spawn(async move {
        let keeper = tokio::spawn(keep(hub2.clone(), log2.clone()));
        while let Some(incoming) = endpoint.accept().await {
            let (shared, log, max) = (hub2.clone(), log2.clone(), options.max_players);
            let introduce = options.introduce.clone();
            tokio::spawn(async move {
                let from = incoming.remote_address();
                match incoming.await {
                    Ok(conn) => {
                        let meeting = conn
                            .handshake_data()
                            .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
                            .is_some_and(|h| h.protocol.as_deref() == Some(crate::meet::ALPN));
                        if meeting && let Some(i) = introduce {
                            // Who meets whom is no one's business: not logged.
                            let _ = i.serve(conn).await;
                            return;
                        }
                        if let Err(e) = serve(conn, shared, log.clone(), max).await {
                            log(format!("{from}: {e}"));
                        }
                    }
                    Err(e) => log(format!("{from}: handshake failed: {e}")),
                }
            });
        }
        keeper.abort();
    });
    Ok(Server { addr, fingerprint, task, hub: shared, log, host, introducer })
}

/// Every second: who runs each group's population; every couple of
/// seconds: objects whose owner went far from them go to a player near them
/// (NPCs go away); every minute: the world again.
async fn keep(shared: Shared, log: Log) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut world_sent = Instant::now();
    let mut object_since = world_sent;
    let mut odd = false;
    loop {
        tick.tick().await;
        // Populations.
        let told: Vec<(u32, Option<u32>, u32)> = {
            let mut h = hub(&shared);
            let at: Vec<(u32, [f32; 3])> = h.peers.iter().filter_map(|(id, p)| p.pos.map(|q| (*id, q))).collect();
            let before: BTreeMap<u32, Option<u32>> = h.peers.iter().map(|(id, p)| (*id, p.population.and_then(|(l, _)| l))).collect();
            let cars: Vec<RideCar> = h.peers.iter().filter_map(|(id, p)| {
                let (model, driving, seat, at) = p.car?;
                (at.elapsed() < Duration::from_secs(2)).then_some((*id, p.pos?, model, driving, seat, p.seat_parent))
            }).collect();
            let riding = rides(&cars);
            let mut now = BTreeMap::new();
            let zones: std::collections::BTreeSet<u32> = h.peers.values().map(|p| p.zone).collect();
            // No groups: every leader None, no followers.
            let zones = if h.own_peds { Default::default() } else { zones };
            for zone in zones {
                let there: Vec<(u32, [f32; 3])> = at.iter().copied().filter(|(id, _)| h.zone_of(*id) == zone).collect();
                now.extend(populations_riding(&there, &before, &riding));
            }
            let mut told = Vec::new();
            for (id, p) in h.peers.iter_mut() {
                let leader = now.get(id).copied().flatten();
                let followers = now.values().filter(|l| **l == Some(*id)).count() as u32;
                if p.population != Some((leader, followers)) {
                    p.population = Some((leader, followers));
                    told.push((*id, leader, followers));
                }
            }
            told
        };
        for (id, leader, followers) in told {
            if let Some(l) = leader {
                log(format!("#{id} shows #{l}'s population"));
            }
            send_to(&shared, id, ServerMsg::Population { leader, followers });
        }
        odd = !odd;
        if odd {
            continue;
        }
        let due = object_since.elapsed() >= Duration::from_secs(30);
        let mut registry = [0usize; 3]; // peds, parked vehicles, other vehicles
        let mut report = None;
        let mut gone_peds = Vec::new();
        let moved: Vec<NetObject> = {
            let mut h = hub(&shared);
            let mut moved = Vec::new();
            let ids: Vec<u32> = h.objects.keys().copied().collect();
            for id in ids {
                let o = &h.objects[&id];
                let class = match o.kind {
                    ObjectKind::Ped => 0, ObjectKind::Vehicle if ambient(o) => 1, ObjectKind::Vehicle => 2,
                };
                if due { registry[class] += 1; }
                let owner_at = h.peers.get(&o.owner).and_then(|p| p.pos);
                if ambient(o) {
                    if owner_at.is_some_and(|p| dist(p, o.pos) > PED_FAR) && !occupied_parked(&h, o) {
                        let (owner, at, ped) = (o.owner, o.pos, o.kind == ObjectKind::Ped);
                        // A person goes on in the game of whoever is still by them.
                        let near = h.nearest(at, owner, h.zone_of(owner)).filter(|n| ped && h.peers[n].pos.is_some_and(|p| dist(p, at) <= PED_HANDOVER));
                        match near {
                            Some(n) => {
                                let o = h.objects.get_mut(&id).expect("object");
                                o.assign_owner(n);
                                moved.push(o.clone());
                            }
                            None => {
                                let kind = o.kind;
                                h.remove_object(id);
                                bump(&mut h.object_window.removed, kind);
                                if due { registry[class] -= 1; }
                                gone_peds.push((owner, id));
                            }
                        }
                    }
                    continue;
                }
                if o.street.is_some() && !h.object_relays.contains_key(&id) {continue}
                let owner_far = owner_at.is_some_and(|p| dist(p, o.pos) > HANDOVER_FAR);
                if !owner_far || owner_driving(&h, o) {
                    continue;
                }
                let at = o.pos;
                let near = h.nearest_for(at, o.owner, h.zone_of(o.owner),o.street.is_some()).filter(|n| h.peers[n].pos.is_some_and(|p| dist(p, at) <= HANDOVER_NEAR));
                if let Some(n) = near {
                    let o = h.objects.get_mut(&id).expect("object");
                    o.assign_owner(n);
                    moved.push(o.clone());
                }
            }
            for o in &moved { bump(&mut h.object_window.transferred, o.kind); }
            if due {
                let events = std::mem::take(&mut h.object_window);
                let elapsed = object_since.elapsed().as_secs();
                object_since = Instant::now();
                if events != ObjectWindow::default() { report = Some((elapsed, events)); }
            }
            moved
        };
        if let Some((seconds, events)) = report {
            log(format!("object registry: seconds={seconds} peds={} parked_vehicles={} other_vehicles={} event_pairs=[ped,vehicle] {events:?}", registry[0], registry[1], registry[2]));
        }
        for o in moved {
            // People change hands by the dozen: not logged.
            if o.kind != ObjectKind::Ped {
                log(format!("object {} handed to #{} (its owner went far)", o.id, o.owner));
            }
            let h = hub(&shared);
            h.tell_zone(h.zone_of(o.owner), 0, &ServerMsg::Object { object: o });
        }
        for (owner, object) in gone_peds {
            let h = hub(&shared);
            h.tell_zone(h.zone_of(owner), 0, &ServerMsg::Removed { object });
        }
        if world_sent.elapsed() >= WORLD_EVERY {
            let lines: Vec<String> = hub(&shared).peers.iter().map(|(id, p)| {
                let l = p.conn.stats().path;
                format!("#{id} {} ms (least {}), {:.1} % lost, up to {:.1} Mbit/s", l.rtt.as_millis(), l.min_rtt.as_millis(),
                    100.0 * l.lost_packets as f64 / l.sent_packets.max(1) as f64, l.cwnd as f64 * 8e-6 / l.rtt.as_secs_f64().max(0.001))
            }).collect();
            if !lines.is_empty() { log(format!("lines: {}", lines.join("; "))); }
            world_sent = Instant::now();
            let world = hub(&shared).world_now();
            broadcast(&shared, 0, &ServerMsg::World { world });
        }
    }
}

/// Who runs each player's population: `Some(leader)` for a player who shows
/// another's, `None` for one who runs their own. Players at `at` (id, place),
/// in id order the earliest first; `before` the last answer, kept while the
/// leader stays within [`POPULATION_LEAVE`] and still leads.
pub fn populations(at: &[(u32, [f32; 3])], before: &BTreeMap<u32, Option<u32>>) -> BTreeMap<u32, Option<u32>> {
    populations_riding(at, before, &BTreeMap::new())
}

/// A player in a car: id, place, model, driving, seat, shared car.
pub type RideCar = (u32, [f32; 3], u64, bool, i8, Option<u32>);

/// How far (m) a passenger's place may be from their driver's: a
/// passenger is placed by their own copy of the car, which can lag.
pub const RIDE_REACH: f32 = 40.0;

/// Who each passenger rides with: passenger -> driver. The driver of the
/// same shared car if there is one, else the nearest player driving the
/// same model within [`RIDE_REACH`] (a player's own car is no shared object).
pub fn rides(cars: &[RideCar]) -> BTreeMap<u32, u32> {
    let mut out = BTreeMap::new();
    for &(id, pos, model, driving, seat, parent) in cars {
        if driving || seat < 0 { continue; }
        let drivers = cars.iter().filter(|c| c.0 != id && c.3 && c.2 == model);
        let same_car = parent.and_then(|p| drivers.clone().find(|c| c.5 == Some(p)));
        let nearest = drivers.filter(|c| dist(c.1, pos) <= RIDE_REACH).min_by(|a, b| dist(a.1, pos).total_cmp(&dist(b.1, pos)));
        if let Some(d) = same_car.or(nearest) {
            out.insert(id, d.0);
        }
    }
    out
}

/// [`populations`], with passengers (`rides`: passenger -> driver) showing
/// their driver's population: the driver drives through it first hand, so
/// the cars a passenger sees are the ones their driver saw. A passenger who
/// joined first used to lead, and the shared car then met traffic on the
/// passenger's screen that its driver never had (2026-12-11).
pub fn populations_riding(at: &[(u32, [f32; 3])], before: &BTreeMap<u32, Option<u32>>, rides: &BTreeMap<u32, u32>) -> BTreeMap<u32, Option<u32>> {
    let here = |id: &u32| at.iter().any(|(p, _)| p == id);
    let riding = |id: &u32| rides.get(id).is_some_and(here);
    let mut out = populations_of(&at.iter().copied().filter(|(id, _)| !riding(id)).collect::<Vec<_>>(), before);
    for (id, _) in at.iter().filter(|(id, _)| riding(id)) {
        let driver = rides[id];
        out.insert(*id, Some(out.get(&driver).copied().flatten().unwrap_or(driver)));
    }
    out
}

fn populations_of(at: &[(u32, [f32; 3])], before: &BTreeMap<u32, Option<u32>>) -> BTreeMap<u32, Option<u32>> {
    let mut sorted = at.to_vec();
    sorted.sort_by_key(|(id, _)| *id);
    let mut leaders: Vec<(u32, [f32; 3])> = Vec::new();
    let mut out = BTreeMap::new();
    for (id, pos) in sorted {
        let kept = before.get(&id).copied().flatten().and_then(|l| leaders.iter().find(|(lid, _)| *lid == l)).filter(|(_, lp)| dist(*lp, pos) <= POPULATION_LEAVE);
        let joined = kept.or_else(|| leaders.iter().find(|(_, lp)| dist(*lp, pos) <= POPULATION_JOIN));
        match joined {
            Some((l, _)) => {
                out.insert(id, Some(*l));
            }
            None => {
                leaders.push((id, pos));
                out.insert(id, None);
            }
        }
    }
    out
}

/// Tells everyone but `except` (0: everyone).
fn broadcast(shared: &Shared, except: u32, msg: &ServerMsg) {
    for (id, p) in &hub(shared).peers {
        if *id != except {
            let _ = p.tx.send(msg.clone());
        }
    }
}

/// What is left of a player's allowance ([`Limit`]).
struct Allowance {
    limit: Option<Limit>,
    left: f32,
    at: Instant,
    /// When the player was last told they are over it.
    told: Option<Instant>,
}

impl Allowance {
    fn new(limit: Option<Limit>) -> Self {
        Allowance { limit, left: limit.map_or(0.0, |l| l.burst), at: Instant::now(), told: None }
    }

    /// Takes one message's worth, if there is one.
    fn take(&mut self) -> bool {
        let Some(limit) = self.limit else { return true };
        let now = Instant::now();
        let grown = now.duration_since(self.at).as_secs_f32() / limit.every.as_secs_f32().max(0.001);
        self.left = (self.left + grown).min(limit.burst);
        self.at = now;
        if self.left >= 1.0 {
            self.left -= 1.0;
            true
        } else {
            false
        }
    }

    /// Whether to tell the player again that they are over (once in 5 s).
    fn tell(&mut self) -> bool {
        let tell = self.told.is_none_or(|t| t.elapsed() > Duration::from_secs(5));
        if tell {
            self.told = Some(Instant::now());
        }
        tell
    }
}

fn send_to(shared: &Shared, to: u32, msg: ServerMsg) -> bool {
    hub(shared).peers.get(&to).is_some_and(|p| p.tx.send(msg).is_ok())
}

/// Tells the client why it is turned away and waits (a little) for it to
/// have read that before closing.
async fn refuse_with(conn: &quinn::Connection, send: &mut quinn::SendStream, reason: String) {
    let _ = write_msg(send, &ServerMsg::Refused { reason: reason.clone() }).await;
    let _ = send.finish();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), send.stopped()).await;
    conn.close(1u32.into(), reason.as_bytes());
}

// Within the same nearby road/deck, the assigned leader is the only
// source of new ambient entities. This is an admission gate, not deletion:
// an existing shared entity may still move, change owners or be occupied.
fn follower_ambient_overlap(follower: [f32; 3], leader: [f32; 3], at: [f32; 3]) -> bool {
    dist(follower, leader) < 85.0
        && dist(follower, at) < 55.0
        && dist(leader, at) < 90.0
        && (follower[2] - at[2]).abs() < 6.0
        && (leader[2] - at[2]).abs() < 6.0
}

fn follows_ambient_at(h: &Hub, id: u32, at: [f32; 3]) -> bool {
    if h.own_peds { return false; }
    let Some(follower) = h.peers.get(&id) else { return false; };
    let Some((Some(leader_id), _)) = follower.population else { return false; };
    let Some(leader) = h.peers.get(&leader_id) else { return false; };
    let fresh = |p: &Peer| p.raw_pose.is_some_and(|(_, t)| t.elapsed() <= Duration::from_secs(2));
    leader.zone == follower.zone && fresh(follower) && fresh(leader)
        && follower.pos.zip(leader.pos).is_some_and(|(pf, pl)| follower_ambient_overlap(pf, pl, at))
}

/// Player `id` asks for something with a shared object: an answer to log,
/// and what to tell everyone.
fn object_msg(shared: &Shared, id: u32, msg: ClientMsg) -> (String, Option<ServerMsg>) {
    let mut h = hub(shared);
    match msg {
        ClientMsg::Spawn { kind, model, pos, heading } => {
            if h.objects.values().filter(|o| o.owner == id && !ambient(o)).count() >= MAX_OBJECTS_EACH {
                bump(&mut h.object_window.spawn_cap, kind);
                return (format!("#{id} has {MAX_OBJECTS_EACH} objects already"), None);
            }
            let oid = h.next_object;
            h.next_object += 1;
            let object = NetObject { id: oid, owner: id, kind, model, pos, heading, tag: 0, parked_source:None, street:None, paint_epoch: (kind == ObjectKind::Vehicle).then_some(1), paint: None, owner_epoch: 0, looks: None };
            h.objects.insert(oid, object.clone());
            bump(&mut h.object_window.spawn_ok, kind);
            (format!("#{id} made object {oid} ({kind:?} {model:x})"), Some(ServerMsg::Object { object }))
        }
        ClientMsg::Share { kind, model, pos, heading, tag } => {
            // Reliable Share commands carry a client-generated serial, not a
            // model-based identity. A retry/replay must not allocate another
            // object, even after the first object was handed off or removed.
            let class = share_class(kind, tag);
            if !h.peers.get(&id).is_some_and(|p| newer_share_tag(class, p.last_share[class], tag)) {
                return (String::new(), None);
            }
            let parked = kind == ObjectKind::Vehicle && tag & PARKED_TAG != 0;
            let have = h.objects.values().filter(|o| o.owner == id && o.kind == kind && (kind == ObjectKind::Ped || ambient(o) == parked)).count();
            let most = match kind {
                ObjectKind::Ped => MAX_PEDS_EACH,
                _ if parked => MAX_PARKED_EACH,
                _ => MAX_OBJECTS_EACH,
            };
            if h.object_window.reject_share(kind, have >= most, tag, &pos) {
                return (String::new(), None);
            }
            if (kind == ObjectKind::Ped || parked) && follows_ambient_at(&h, id, pos) {
                bump(&mut h.object_window.share_follower_overlap, kind);
                return (String::new(), None);
            }
            let oid = h.next_object;
            h.next_object += 1;
            let object = NetObject { id: oid, owner: id, kind, model, pos, heading, tag, parked_source:parked.then(||(id,h.peers[&id].street_session.unwrap_or(0))), street:None, paint_epoch: None, paint: None, owner_epoch: 0, looks: None };
            h.objects.insert(oid, object.clone());
            if let Some(peer) = h.peers.get_mut(&id) { peer.last_share[class] = Some(tag); }
            bump(&mut h.object_window.share_ok, kind);
            // Shared NPCs come and go by the dozen: not logged.
            (String::new(), Some(ServerMsg::Object { object }))
        }
        ClientMsg::Take { object } => {
            let zone = h.zone_of(id);
            if h.objects.get(&object).is_some_and(|o|o.street.is_some()) && !h.object_relays.contains_key(&object){return (String::new(),None);}
            if h.objects.get(&object).is_some_and(|o|o.street.is_some()) && !h.peers.get(&id).is_some_and(|p|p.street_session.is_some()) {return (String::new(),None);}
            if h.objects.get(&object).is_some_and(|o| h.zone_of(o.owner) != zone) {
                return (String::new(), None);
            }
            if h.objects.get(&object).is_some_and(|o| owner_driving(&h, o)) {
                return (String::new(), None);
            }
            let Some(claimant) = h.peers.get(&id) else { return (String::new(), None) };
            let Some((near,stamp))=claimant.raw_pose else {return (String::new(),None)};
            if stamp.elapsed() >= Duration::from_secs(2) {return (String::new(),None)}
            // Older peers did not send seat_parent. Still require their own recent
            // raw proximity. New peers must also have an admitted driver seat.
            if h.objects.get(&object).is_some_and(|o|o.kind==ObjectKind::Vehicle)
                && claimant.street_session.is_some()
                && !(claimant.seat_parent==Some(object) && claimant.driver_at.is_some_and(|t|t.elapsed()<Duration::from_secs(2)))
            {return (String::new(),None)}
            let Some(o) = h.objects.get_mut(&object) else { return (format!("#{id} asked for object {object}, gone"), None) };
            if o.owner == id {
                return (String::new(), None);
            }
            if dist(near, o.pos) > TAKE_WITHIN {
                return (format!("#{id} asked for object {object} from too far"), None);
            }
            o.assign_owner(id);
            // A driver's now: kept like any car.
            o.tag &= !PARKED_TAG;
            let updated = o.clone();
            bump(&mut h.object_window.transferred, updated.kind);
            (format!("object {object} taken by #{id}"), Some(ServerMsg::Object { object: updated }))
        }
        ClientMsg::Remove { object } => {
            if h.objects.get(&object).is_some_and(|o| o.owner == id && !occupied_parked(&h, o)) {
                let o = h.remove_object(object).expect("object");
                bump(&mut h.object_window.removed, o.kind);
                let said = if o.kind == ObjectKind::Ped { String::new() } else { format!("#{id} removed object {object}") };
                (said, Some(ServerMsg::Removed { object }))
            } else {
                (format!("#{id} may not remove object {object}"), None)
            }
        }
        _ => (String::new(), None),
    }
}

/// Whose `impact` from player `from` is, or why it goes no further (an
/// empty reason: dropped without a word, as an impact on one's own entity).
fn check_impact(h: &Hub, from: u32, impact: &Impact) -> (u32, Option<String>) {
    let Some((owner, at)) = h.entity(impact.target) else {
        return (0, Some(format!("no {}", impact.target)));
    };
    if owner == from {
        return (owner, Some(String::new()));
    }
    if h.zone_of(owner) != h.zone_of(from) {
        return (owner, Some(String::new()));
    }
    let finite = |v: [f32; 3]| v.iter().all(|x| x.is_finite());
    if !finite(impact.at) || !finite(impact.impulse) {
        return (owner, Some("not a number".into()));
    }
    let mine = h.peers.get(&from).and_then(|p| p.pos);
    if let (Some(a), Some(b)) = (mine, at)
        && dist(a, b) > reach(impact.kind)
    {
        return (owner, Some(format!("{} is {:.0} m away for a {:?}", impact.target, dist(a, b), impact.kind)));
    }
    (owner, None)
}

async fn serve(conn: quinn::Connection, shared: Shared, log: Log, max_players: usize) -> Result<(), Error> {
    let from = conn.remote_address();
    let (mut send, mut recv) = conn.accept_bi().await.map_err(|e| Error::Io(e.to_string()))?;
    // A game's hello is a few hundred bytes: a longer one is not read, so an
    // unknown connection cannot make the server hold a megabyte for it.
    let Some(ClientMsg::Hello { name, key, version, outfits,street }) = crate::proto::read_msg_within::<ClientMsg>(&mut recv, 4096).await? else {
        return Err(Error::Protocol("no hello".into()));
    };
    let key = key.to_ascii_lowercase();
    let supplied_name = name;
    let name: String = supplied_name.trim().chars().filter(|c| !c.is_control()).take(32).collect();
    let gated = hub(&shared).character_names.is_some();
    let problem = if version < VERSION {
        Some(format!("your sixm is older than this server's (protocol {version}, the server {VERSION}): update sixm"))
    } else if version > VERSION {
        Some(format!("this server runs an older sixm (protocol {VERSION}, yours {version}): it needs updating"))
    } else if name.is_empty() && !gated {
        Some("no name".into())
    } else if crate::names::offensive(&name) {
        Some(crate::names::REFUSED.into())
    } else if hub(&shared).peers.values().filter(|p| p.info.key != key).count() >= max_players {
        Some("the server is full".into())
    } else {
        None
    };
    if let Some(reason) = problem {
        refuse_with(&conn, &mut send, reason.clone()).await;
        return Err(Error::Refused(reason));
    }
    let nonce: [u8; 32] = {
        let mut n = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut n).map_err(|_| Error::Key("no randomness".into()))?;
        n
    };
    write_msg(&mut send, &ServerMsg::Challenge { nonce: tls::hex(&nonce) }).await?;
    let Some(ClientMsg::Proof { signature }) = read_msg::<ClientMsg>(&mut recv).await? else {
        return Err(Error::Protocol("no proof".into()));
    };
    if !identity::verify(&key, &nonce, &signature) {
        refuse_with(&conn, &mut send, "the signature does not match the key".into()).await;
        return Err(Error::Refused("bad signature".into()));
    }
    // The same key again, proven: the player came back (a game that crashed,
    // reloaded sixm or lost its network) before its old connection timed
    // out. The new connection takes over the same id; the old one is closed
    // and, finding its place taken, goes without a `Left`.
    let street_session=(street==Some(true)).then(||u64::from_le_bytes(nonce[..8].try_into().unwrap()).max(1));
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();
    let admitted = (|| -> Result<_, String> {
        let mut h = hub(&shared);
        // The pre-proof check is only a fast rejection. Reserve under this
        // lock together with admission, after proving the player's identity.
        if h.peers.values().filter(|p| p.info.key != key).count() >= max_players {
            return Err("the server is full".into());
        }
        let name = match &mut h.character_names {
            Some(claims) => claims.claim(&key, &supplied_name)?,
            None => name,
        };
        let id = match h.ids.get(&key) {
            Some(id) => *id,
            None => {
                let id = h.next_id;
                h.next_id += 1;
                h.ids.insert(key.clone(), id);
                id
            }
        };
        let zone = h.zones.get(&key).copied().unwrap_or(0);
        let others: Vec<PlayerInfo> = h.peers.values().filter(|p| p.announced && p.info.key != key && p.zone == zone).map(|p| p.info.clone()).collect();
        // Queue a snapshot while admission and subsequent look changes are
        // serialized by the same lock. The writer drains it after Welcome.
        let receives_looks = outfits.unwrap_or(false);
        for p in h.peers.values().filter(|p| receives_looks && p.info.key != key && p.zone == zone) {
            if let Some((items, variants)) = &p.look {
                let _ = tx.send(ServerMsg::Look { from: p.info.id, items: items.clone(), variants: variants.clone() });
            }
        }
        // A reconnect has a new receipt scope; its old, possibly occupied native
        // handle is not evidence for the new process. Preserve a confirmed car on
        // another capable participant when possible; discard never-confirmed grants.
        if h.peers.contains_key(&id) {
            let old:Vec<u32>=h.objects.values().filter(|o|o.owner==id && o.street.is_some()).map(|o|o.id).collect();
            for oid in old {
                let next=h.object_relays.contains_key(&oid).then(||h.nearest_for(h.objects[&oid].pos,id,zone,true)).flatten();
                if let Some(next)=next {
                    let o=h.objects.get_mut(&oid).unwrap(); o.assign_owner(next);
                    let msg=ServerMsg::Object{object:o.clone()};h.tell_zone(zone,id,&msg);
                } else {
                    h.remove_object(oid);h.tell_zone(zone,id,&ServerMsg::Removed{object:oid});
                }
            }
        }
        let announced = h.peers.get(&id).is_some_and(|p| p.announced);
        let stale = h.peers.insert(id, Peer { announced, info: PlayerInfo { id, name: name.clone(), key: key.clone() }, conn: conn.clone(), tx, pos: None, far_sent: None, last_state_seq: None, street_session,last_enroll:0, last_share:[None;3], raw_pose:None, driver_hold:None, seat_parent: None, passenger_at: None, driver_at: None, seat: crate::proto::NO_SEAT, car: None, heading: 0.0, population: None, look: None, receives_looks, zone, voice_sent: None, radio_sent: None, voice_mode: 1, voice_wideband:false, voice_heard: Vec::new(), feed: Feed::default(), out: Outbox::new(conn.clone(), GATHER), said: None });
        let resources = h.resources.values().map(Bundle::reference).collect::<Vec<_>>();
        let objects = h.objects.values().filter(|o| h.zone_of(o.owner) == zone && (o.street.is_none() || (street_session.is_some() && h.object_relays.contains_key(&o.id)))).cloned().collect::<Vec<_>>();
        Ok((id, name, others, h.world_now(), objects, resources, stale))
    })();
    let (id, name, others, world, objects, resources, stale) = match admitted {
        Ok(join) => join,
        Err(reason) => {
            refuse_with(&conn, &mut send, reason.clone()).await;
            return Err(Error::Refused(reason));
        }
    };
    if let Some(old) = stale {
        log(format!("{from}: {name} came back as #{id}; the old connection closed"));
        old.conn.close(2u32.into(), b"the same player connected again");
    }
    let me = PlayerInfo { id, name, key };
    log(format!("{from}: #{id} {} ({}) in; {} players", me.name, me.short_key(), others.len() + 1));
    if let Err(e) = write_msg(&mut send, &ServerMsg::Welcome { id, players: others, world, objects, resources, street_session, vehicle_looks: Some(true) }).await {
        depart(&shared, &me, conn.stable_id(), &log);
        return Err(e);
    }
    {
        let mut h = hub(&shared);
        let Some(peer) = h.peers.get_mut(&id).filter(|p| p.conn.stable_id() == conn.stable_id()) else {
            conn.close(0u32.into(), b"replaced");
            return Ok(());
        };
        peer.announced = true;
        h.tell_zone(h.zone_of(id), id, &ServerMsg::Joined { player: me.clone() });
    }
    let scripts = || hub(&shared).scripts.clone();
    if let Some(s) = scripts() {
        s.joined(&me);
    }

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write_msg(&mut send, &msg).await.is_err() {
                break;
            }
        }
    });
    let mut incoming = crate::proto::reader::<ClientMsg>(recv);
    let mut allowance = Allowance::new(hub(&shared).event_limit);
    let mut impacts = Allowance::new(Some(IMPACT_LIMIT));
    // Their big resources go one after another, each read when its turn comes.
    let big_turn = Arc::new(tokio::sync::Semaphore::new(1));
    let big_waiting = Arc::new(());
    let mut street_limit=Allowance::new(Some(Limit{burst:4.,every:Duration::from_millis(350)}));
    let mut vehicle_paint = Allowance::new(Some(Limit { burst: 8.0, every: Duration::from_millis(250) }));
    let mut vehicle_looks = Allowance::new(Some(Limit { burst: 24.0, every: Duration::from_millis(150) }));
    let mut looks = Allowance::new(Some(Limit { burst: 8.0, every: Duration::from_millis(250) }));
    // Each resource asked for on this connection: the hash of it, how often.
    let mut answered: std::collections::HashMap<String, (String, u8)> = Default::default();
    // When their game last moved, and when anything last came: the network side
    // of a client runs on when its game hangs.
    let mut moved: Option<Instant> = None;
    let mut heard = Instant::now();
    let ended = loop {
        tokio::select! {
            msg = incoming.recv() => match msg.unwrap_or(Ok(None)) {
                Ok(Some(msg)) => match msg {
                    ClientMsg::Ping { to, nonce } => { send_to(&shared, to, ServerMsg::Ping { from: id, nonce }); }
                    ClientMsg::Pong { to, nonce } => { send_to(&shared, to, ServerMsg::Pong { from: id, nonce }); }
                    ClientMsg::Event { name, args } if name == "sixm:voice:wideband" && args.is_empty() => {
                        if let Some(peer) = hub(&shared).peers.get_mut(&id) { peer.voice_wideband = true; }
                    }
                    m @ (ClientMsg::Event { .. } | ClientMsg::Command { .. }) => {
                        if !allowance.take() {
                            if allowance.tell() {
                                log(format!("#{id} is sending too much: dropping"));
                                send_to(&shared, id, ServerMsg::Notice { text: "you are sending too much: wait a moment".into() });
                            }
                        } else if let Some(s) = scripts() {
                            match m {
                                ClientMsg::Event { name, args } => s.event(id, name, args),
                                ClientMsg::Command { line } => s.command(id, line),
                                _ => {}
                            }
                        } else if matches!(m, ClientMsg::Command { .. }) {
                            send_to(&shared, id, ServerMsg::Notice { text: "this server runs no resources".into() });
                        }
                    }
                    ClientMsg::Fetch { name } => {
                        // A few times until its files change: more would only
                        // queue copies for a writer that may be stuck on this
                        // player. Not just once: a resource stopped while it was
                        // on its way is dropped by the game, which asks again
                        // when it starts.
                        let hash = hub(&shared).resources.get(&name).map(|b| b.hash.clone());
                        if let Some(hash) = hash {
                            let times = match answered.get(&name) {
                                Some((had, times)) if *had == hash => *times,
                                _ => 0,
                            };
                            if times >= MAX_SAME_RESOURCE { continue; }
                            answered.insert(name.clone(), (hash, times + 1));
                        }
                        let size = hub(&shared).resources.get(&name).map(Bundle::size);
                        if size.is_some_and(|s| s > crate::proto::MAX_INLINE_BUNDLE) {
                            // A game asks for each once; the rest is not answered.
                            if Arc::strong_count(&big_waiting) <= 32 {
                                let (shared, conn, turn, waiting) = (shared.clone(), conn.clone(), big_turn.clone(), big_waiting.clone());
                                tokio::spawn(async move {
                                    let _waiting = waiting;
                                    let Ok(_turn) = turn.acquire().await else { return };
                                    let Some(bundle) = hub(&shared).resources.get(&name).cloned() else { return };
                                    if let Ok(mut send) = conn.open_uni().await {
                                        // After what is said and done.
                                        let _ = send.set_priority(-1);
                                        if write_msg(&mut send, &bundle).await.is_ok() {
                                            let _ = send.finish();
                                            let _ = send.stopped().await;
                                        }
                                    }
                                });
                            }
                            continue;
                        }
                        let bundle = hub(&shared).resources.get(&name).cloned();
                        match bundle {
                            Some(bundle) => {
                                send_to(&shared, id, ServerMsg::Bundle { bundle });
                            }
                            None => {
                                // The name comes back cut: in full, a long one would be queued
                                // whole for every ask.
                                let shown: String = name.chars().take(64).collect();
                                send_to(&shared, id, ServerMsg::Notice { text: format!("no resource `{shown}` here") });
                            }
                        }
                    }
                    ClientMsg::Impact { impact } => {
                        if !impacts.take() {
                            continue;
                        }
                        let (owner, problem) = check_impact(&hub(&shared), id, &impact);
                        if let Some(problem) = problem {
                            if !problem.is_empty() {
                                log(format!("#{id}'s impact dropped: {problem}"));
                            }
                            continue;
                        }
                        // The resources may cancel it (a safe zone, a team).
                        if let Some(s) = scripts() {
                            let (tx, rx) = tokio::sync::oneshot::channel();
                            s.impact(id, impact, tx);
                            if let Ok(Ok(false)) = tokio::time::timeout(IMPACT_WAIT, rx).await {
                                continue;
                            }
                        }
                        let mut impact = impact;
                        impact.damage = impact.damage.clamp(0, 10_000);
                        if send_to(&shared, owner, ServerMsg::Impact { from: id, impact }) && impact.damage > 0 {
                            log(format!("#{id} hit {} for {} ({:?})", impact.target, impact.damage, impact.kind));
                        }
                    }
                    ClientMsg::Melee { target } => {
                        let target = target.filter(|t| *t != id && hub(&shared).peers.contains_key(t));
                        let h = hub(&shared);
                        h.tell_zone(h.zone_of(id), id, &ServerMsg::Melee { from: id, target });
                    }
                    ClientMsg::Look { mut items, variants } => {
                        // Model changes can legitimately repeat identical items. Limit
                        // send frequency separately rather than deduplicating the payload.
                        if !looks.take() { continue; }
                        items.truncate(64);
                        let variants = variants.and_then(|v| v.checked(&items));
                        let mut h = hub(&shared);
                        let Some(me) = h.peers.get_mut(&id) else { continue };
                        // A replaced connection must not re-publish its old outfit.
                        if me.conn.stable_id() != conn.stable_id() { continue; }
                        let zone = me.zone;
                        let newly_capable = !me.receives_looks;
                        me.receives_looks = true;
                        me.look = Some((items.clone(), variants.clone()));
                        let tx = me.tx.clone();
                        for (&other, p) in h.peers.iter().filter(|(other,p)| **other != id && p.zone == zone) {
                            if p.receives_looks {
                                let _ = p.tx.send(ServerMsg::Look { from: id, items: items.clone(), variants: variants.clone() });
                            }
                            // Older outfit-aware clients never declared a capability:
                            // their first Look is evidence their receiver understands it.
                            if newly_capable && let Some((theirs, variants)) = &p.look {
                                let _ = tx.send(ServerMsg::Look { from: other, items: theirs.clone(), variants: variants.clone() });
                            }
                        }
                    }
                    ClientMsg::EnrollStreet{session, request, model,pos,heading} => {
                        let mut h=hub(&shared);
                        let Some(p)=h.peers.get(&id) else {continue};
                        if p.conn.stable_id()!=conn.stable_id() || p.street_session!=Some(session) {continue}
                        let origin=p.tx.clone();
                        let receipt=(id,session,request);
                        if let Some(o)=h.objects.values().find(|o|o.street==Some(receipt)) {
                            if o.owner==id {let _=p.tx.send(ServerMsg::Object{object:o.clone()});}
                            else {let _=p.tx.send(ServerMsg::StreetDenied{request});} continue
                        }
                        if !street_limit.take() || request==0 || request<=p.last_enroll || model==0 || !heading.is_finite() || !pos.iter().all(|v|v.is_finite()) ||
                           h.objects.values().filter(|o|o.owner==id && !ambient(o)).count()>=MAX_OBJECTS_EACH {
                            let _=p.tx.send(ServerMsg::StreetDenied{request}); continue
                        }
                        h.peers.get_mut(&id).unwrap().last_enroll=request;
                        let oid=h.next_object;
                        h.next_object+=1;
                        let object=NetObject{id:oid,owner:id,kind:ObjectKind::Vehicle,model,pos,heading,tag:1,
                            parked_source:None,street:Some(receipt),paint_epoch:None,paint:None,owner_epoch:0,looks:None};
                        h.objects.insert(oid,object.clone());
                        // Nothing is visible to observers until the original handle has produced a real baseline.
                        let _=origin.send(ServerMsg::Object{object});
                    }
                    ClientMsg::VehiclePaint { object, epoch, model, paint } => {
                        if !vehicle_paint.take() { continue; }
                        let mut h = hub(&shared);
                        let Some(me) = h.peers.get(&id) else { continue };
                        if me.conn.stable_id() != conn.stable_id() { continue; }
                        let zone = me.zone;
                        let Some(o) = h.objects.get_mut(&object) else { continue };
                        if !o.cache_paint(id, epoch, model, paint) { continue; }
                        let update = ServerMsg::Object { object: o.clone() };
                        h.tell_zone(zone, 0, &update);
                    }
                    ClientMsg::VehicleLooks { object, looks } => {
                        if !vehicle_looks.take() { continue; }
                        let mut h = hub(&shared);
                        let Some(me) = h.peers.get(&id) else { continue };
                        if me.conn.stable_id() != conn.stable_id() { continue; }
                        let zone = me.zone;
                        let visible = h.objects.get(&object).is_some_and(|o| o.street.is_none() || h.object_relays.contains_key(&object));
                        let Some(o) = h.objects.get_mut(&object) else { continue };
                        if o.cache_looks(id, looks) != crate::proto::LooksCacheResult::Updated { continue; }
                        let update = ServerMsg::Object { object: o.clone() };
                        if visible {
                            h.tell_zone(zone, 0, &update);
                        } else if let Some(origin) = h.peers.get(&id) {
                            let _ = origin.tx.send(update);
                        }
                    }
                    ClientMsg::Died { killer, weapon } => {
                        let killer = killer.filter(|k| *k != id && hub(&shared).peers.contains_key(k));
                        log(match killer { Some(k) => format!("#{id} was killed by #{k}"), None => format!("#{id} died") });
                        let h = hub(&shared);
                        h.tell_zone(h.zone_of(id), id, &ServerMsg::Died { id, killer, weapon });
                    }
                    ClientMsg::Respawned => {
                        log(format!("#{id} respawned"));
                        let h = hub(&shared);
                        h.tell_zone(h.zone_of(id), id, &ServerMsg::Respawned { id });
                    }
                    m @ (ClientMsg::Spawn { .. } | ClientMsg::Share { .. } | ClientMsg::Take { .. } | ClientMsg::Remove { .. }) => {
                        let (said, tell) = object_msg(&shared, id, m);
                        if !said.is_empty() {
                            log(said);
                        }
                        if let Some(tell) = tell {
                            let h = hub(&shared);
                            h.tell_zone(h.zone_of(id), 0, &tell);
                        }
                    }
                    ClientMsg::Bye { code } => break goodbye(code),
                    ClientMsg::Away => break "away for a moment".to_owned(),
                    other => break format!("out of turn: {other:?}"),
                },
                Ok(None) => break "closed its stream".to_owned(),
                // Either reader may be the first to see the connection go: both say why the same way.
                Err(e) => break match conn.close_reason() {
                    Some(why) => lost(&why.to_string(), moved.map(|at| heard.saturating_duration_since(at))),
                    None => e.to_string(),
                },
            },
            datagram = conn.read_datagram() => { if datagram.is_ok() { heard = Instant::now(); } match datagram {
                Ok(bytes) if crate::proto::decode_voice(&bytes).is_some() => {
                    if let Some((_, seq, frame)) = crate::proto::decode_voice(&bytes) {
                        let others = hub(&shared).listeners(id, Instant::now());
                        if others.is_empty() { continue; }
                        let out = bytes::Bytes::from(crate::proto::encode_voice(id, seq, frame));
                        let legacy = crate::proto::voice_extension(frame).map(|(prefix, _)|
                            bytes::Bytes::from(crate::proto::encode_voice(id, seq, prefix)));
                        for (c, wideband) in others {
                            let packet = if wideband { &out } else { legacy.as_ref().unwrap_or(&out) };
                            let _ = c.send_datagram(packet.clone());
                        }
                    }
                }
                Ok(bytes) if crate::proto::decode_pose(&bytes).is_some() => {
                    if let Some((_, seq, pose)) = crate::proto::decode_pose(&bytes) {
                        let out = bytes::Bytes::from(crate::proto::encode_pose(id, seq, pose));
                        let others = {
                            let mut h = hub(&shared);
                            let Some(at) = h.peers.get(&id).and_then(|p| p.pos) else { continue };
                            h.pose_audience(Thing::Player(id), at, id)
                        };
                        for o in others {
                            o.send(Kind::Pose(Thing::Player(id)), out.clone());
                        }
                    }
                }
                Ok(bytes) if crate::proto::decode_object_pose(&bytes).is_some() => {
                    if let Some((oid, _, _)) = crate::proto::decode_object_pose(&bytes) {
                        let others = {
                            let mut h = hub(&shared);
                            if !h.peers.get(&id).is_some_and(|p| p.conn.stable_id() == conn.stable_id()) {
                                continue;
                            }
                            let Some(at) = h.objects.get(&oid).filter(|o| o.kind == ObjectKind::Ped && o.owner == id).map(|o| o.pos)
                                else { continue };
                            h.pose_audience(Thing::Object(oid), at, id)
                        };
                        for o in others {
                            o.send(Kind::Pose(Thing::Object(oid)), bytes.clone());
                        }
                    }
                }
                Ok(bytes) if crate::proto::decode_radio(&bytes).is_some() => {
                    if let Some((target, seq, radio)) = crate::proto::decode_radio(&bytes) {
                        if !radio.track_time_valid() {
                            continue;
                        }
                        let relay = hub(&shared).radio_audience(id, conn.stable_id(), target, Instant::now());
                        if let Some((stamped, epoch, others)) = relay {
                            // A shared car carries its owner and ownership epoch, so a
                            // peer can drop what an earlier owner, or an earlier period
                            // of the same owner, sent after a handover.
                            let out = bytes::Bytes::from(match stamped {
                                EntityRef::Object(_) => crate::proto::encode_radio_owned(stamped, seq, radio, id, epoch),
                                EntityRef::Player(_) => crate::proto::encode_radio(stamped, seq, radio),
                            });
                            for c in others {
                                let _ = c.send_datagram(out.clone());
                            }
                        }
                    }
                }
                Ok(bytes) => match Datagram::decode(&bytes) {
                    Some(Datagram::Echo { .. }) => { let _ = conn.send_datagram(bytes); }
                    Some(Datagram::State { mut state, .. }) => {
                        moved = Some(Instant::now());
                        let others = {
                            let mut h=hub(&shared);
                            let Some(peer)=h.peers.get(&id) else { continue };
                            if peer.conn.stable_id()!=conn.stable_id() || !state.pos.iter().all(|v|v.is_finite())
                                || peer.last_state_seq.is_some_and(|prev| {
                                    let d=state.seq.wrapping_sub(prev); d==0 || d >= 1u32<<31
                                }) { continue; }
                            // A passenger's independent world pose is not the authority on
                            // where the car is. Admit new links near the car; maintain an
                            // already-admitted link using the owner's accepted pose when fresh.
                            let raw=state.pos;
                            let mut admitted=None;
                            if state.seat_parent!=0 {
                                let parent=h.objects.get(&state.seat_parent).filter(|o|
                                    o.kind==ObjectKind::Vehicle && o.model==state.vehicle
                                    && h.zone_of(o.owner)==peer.zone && o.pos.iter().all(|c|c.is_finite())
                                    && (peer.seat_parent==Some(o.id) || dist(o.pos,state.pos)<=35.)
                                );
                                if let Some(o)=parent {
                                    admitted=Some(o.id);
                                    if state.seat>=0 && h.object_relays.get(&o.id).is_some_and(|r|
                                        r.source.is_some_and(|(owner,socket,_)|owner==o.owner && h.peers.get(&owner).is_some_and(|p|p.conn.stable_id()==socket))
                                        && r.updated.is_some_and(|at|at.elapsed()<Duration::from_secs(2))) {
                                        state.pos=o.pos;
                                    }
                                } else {
                                    // Invalid/stale parent: keep the player in the stream but
                                    // do not allow upgraded clients to bind by model instead.
                                    state.seat_parent=crate::proto::UNRESOLVED_SEAT_PARENT;
                                }
                            }
                            if let Some(car)=admitted {
                                if let Some(clash)=seat_clash(seat_holders(&h.peers),id,car,state.seat,state.flags) {
                                    let n=if clash { &mut h.object_window.driver_conflict_states } else { &mut h.object_window.seat_conflict_states };
                                    *n=n.saturating_add(1);
                                }
                            }
                            let peer=h.peers.get_mut(&id).expect("same locked peer");
                            peer.seat=if admitted.is_some() { state.seat } else { crate::proto::NO_SEAT };
                            peer.raw_pose=Some((raw,Instant::now()));
                            peer.last_state_seq=Some(state.seq);
                            peer.seat_parent=admitted;
                            let driving=crate::proto::flags::IN_VEHICLE | crate::proto::flags::DRIVER;
                            peer.driver_at=(admitted.is_some() && state.seat == -1 && state.flags & driving == driving).then(Instant::now);
                            if let (Some(car),Some(at))=(admitted,peer.driver_at) {
                                peer.driver_hold=Some((car,at));
                            } else if (state.vehicle==0 && state.flags & crate::proto::flags::IN_VEHICLE==0)
                                || (admitted.is_some() && state.seat>=0) {
                                peer.driver_hold=None;
                            } // An unresolved link is not proof the previous driver exited.
                            peer.passenger_at=(admitted.is_some() && state.seat>=0).then(Instant::now);
                            peer.car=(state.vehicle!=0 && state.flags & crate::proto::flags::IN_VEHICLE!=0)
                                .then(|| (state.vehicle, state.seat==-1 && state.flags & driving==driving, state.seat, Instant::now()));
                            peer.pos=Some(state.pos);
                            peer.heading=state.heading;
                            h.hearing(&state,id)
                        };
                        let out:bytes::Bytes=Datagram::State{from:id,state}.encode().into();
                        for o in others {
                            o.send(Kind::State(Thing::Player(id), said(&state)), out.clone());
                        }
                    }
                    Some(Datagram::Object { id: oid, mut state }) => {
                        let relay = {
                            let mut h = hub(&shared);
                            let connection = conn.stable_id();
                            let first=!h.object_relays.contains_key(&oid);
                            if h.peers.get(&id).is_some_and(|p| p.conn.stable_id() == connection) {
                                let owner=h.objects.get(&oid).map(|o| o.owner);
                                let w=&mut h.object_window;
                                match owner {
                                    None => w.unknown_publish=w.unknown_publish.saturating_add(1),
                                    Some(owner) if owner != id => w.foreign_publish=w.foreign_publish.saturating_add(1),
                                    _ => {}
                                }
                            }
                            // An old connection for the same player must not reset
                            // the sequence filter of its live replacement.
                            if !h.peers.get(&id).is_some_and(|p| p.conn.stable_id() == connection)
                                || !h.objects.get(&oid).is_some_and(|o| o.owner == id && (o.street.is_none() || (state.vehicle==o.model && state.pos.iter().all(|v|v.is_finite()) && state.heading.is_finite()))) {
                                None
                            } else if let Some(seq) = h.object_relays.entry(oid).or_default().accept(id, connection, state.seq) {
                                state.seq = seq;
                                let o = h.objects.get_mut(&oid).expect("registered object");
                                o.pos = state.pos;
                                o.heading = state.heading;
                                let street=o.street.is_some();
                                if o.kind == ObjectKind::Ped {
                                    use crate::proto::flags::{DRIVER, IN_VEHICLE};
                                    let driving = state.vehicle != 0 && state.seat == -1
                                        && state.flags & (DRIVER | IN_VEHICLE) == (DRIVER | IN_VEHICLE);
                                    let n = if driving { &mut h.object_window.traffic_driver_updates }
                                        else { &mut h.object_window.pedestrian_updates };
                                    *n = n.saturating_add(1);
                                }
                                if street && first {h.tell_zone(h.zone_of(id),id,&ServerMsg::Object{object:h.objects[&oid].clone()});}
                                let says = Some(said(&state));
                                let changed = h.object_relays.get_mut(&oid)
                                    .is_some_and(|r| std::mem::replace(&mut r.said, says) != says);
                                Some(h.state_audience(Thing::Object(oid), state.pos, id, changed, false))
                            } else { None }
                        };
                        if let Some(others) = relay {
                            let out: bytes::Bytes = Datagram::Object { id: oid, state }.encode().into();
                            for o in others { o.send(Kind::State(Thing::Object(oid), said(&state)), out.clone()); }
                        }
                    }
                    None => {}
                },
                Err(e) => break match last_words(&mut incoming).await {
                    Some(said) => said,
                    None => lost(&e.to_string(), moved.map(|at| heard.saturating_duration_since(at))),
                },
            } },
        }
    };
    // Away for a moment: hold the place until the same key comes back.
    writer.abort();
    let mine = |h: &Hub| h.peers.get(&id).is_some_and(|p| p.conn.stable_id() == conn.stable_id());
    if ended == "away for a moment" {
        let until = Instant::now() + AWAY_HOLD;
        while Instant::now() < until && mine(&hub(&shared)) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    // Taken over by the same player's new connection: they are still in.
    let old = if depart(&shared, &me, conn.stable_id(), &log) { "" } else { "old connection " };
    log(format!("#{id} {} {old}out: {ended}", me.name));
    conn.close(0u32.into(), b"bye");
    Ok(())
}

// Check the connection and remove its slot in the same critical section.
fn take_if_current<T>(peers: &mut BTreeMap<u32,T>, id: u32, current: impl FnOnce(&T) -> bool) -> Option<T> {
    if peers.get(&id).is_some_and(current) { peers.remove(&id) } else { None }
}

/// Takes a player out, with what was theirs: false if `connection` is not
/// theirs any more.
fn depart(shared: &Shared, me: &PlayerInfo, connection: usize, log: &Log) -> bool {
    let id = me.id;
    let (handed, removed, scripts) = {
        let mut h = hub(shared);
        let Some(peer) = take_if_current(&mut h.peers, id, |p| p.conn.stable_id() == connection) else { return false };
        let zone = peer.zone;
        let (handed, removed) = h.give_up(id, zone);
        if peer.announced { h.tell_zone(zone, id, &ServerMsg::Left { id }); }
        for o in &handed { h.tell_zone(zone, 0, &ServerMsg::Object { object: o.clone() }); }
        for &object in &removed { h.tell_zone(zone, 0, &ServerMsg::Removed { object }); }
        let scripts = if peer.announced { h.scripts.clone() } else { None };
        (handed, removed, scripts)
    };
    // External callbacks and logs must not run with the hub locked.
    if let Some(s) = scripts { s.left(me); }
    for o in handed { log(format!("object {} handed to #{} (#{id} left)", o.id, o.owner)); }
    for oid in removed { log(format!("object {oid} removed (no one left)")); }
    true
}

#[cfg(test)]
mod last_words_tests {
    use super::*;

    #[test]
    fn a_goodbye_still_waiting_is_heard_when_the_connection_goes() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let after = |said: Vec<Result<Option<ClientMsg>, Error>>| {
            let (tx, mut rx) = mpsc::unbounded_channel();
            for s in said {
                tx.send(s).unwrap();
            }
            drop(tx);
            rt.block_on(last_words(&mut rx))
        };
        let gone = || Err(Error::Io("connection lost".into()));
        let ping = || Ok(Some(ClientMsg::Ping { to: 1, nonce: 2 }));
        assert_eq!(after(vec![ping(), Ok(Some(ClientMsg::Bye { code: Some(0) })), Ok(None)]).as_deref(), Some("closed the game"));
        assert_eq!(after(vec![Ok(Some(ClientMsg::Bye { code: None })), gone()]).as_deref(), Some("said bye"));
        // Keeps their place, as when it is read in time.
        assert_eq!(after(vec![Ok(Some(ClientMsg::Away)), gone()]).as_deref(), Some("away for a moment"));
        // Gone without a word.
        assert_eq!(after(vec![ping(), gone()]), None);
        assert_eq!(after(vec![Ok(None)]), None);
        assert_eq!(after(vec![]), None);
    }
}

#[cfg(test)]
mod object_window_tests {
    use super::*;

    #[test]
    fn departure_can_only_take_its_own_connection_once() {
        let mut peers = BTreeMap::from([(8, 13usize)]);
        assert_eq!(take_if_current(&mut peers, 8, |c| *c == 7), None);
        assert_eq!(peers.get(&8), Some(&13));
        assert_eq!(take_if_current(&mut peers, 8, |c| *c == 13), Some(13));
        assert_eq!(take_if_current(&mut peers, 8, |_| true), None);
    }

    #[test]
    fn outcomes_are_exclusive_and_interval_rotation_is_destructive() {
        let mut w = ObjectWindow::default();
        let bad = [f32::NAN; 3];
        assert!(w.reject_share(ObjectKind::Ped, true, 0, &bad));
        assert!(w.reject_share(ObjectKind::Vehicle, false, 0, &bad));
        assert!(w.reject_share(ObjectKind::Ped, false, 1, &bad));
        assert!(!w.reject_share(ObjectKind::Ped, false, 1, &[0.0; 3]));
        let snapshot = std::mem::take(&mut w);
        assert_eq!(snapshot.share_cap, [1, 0]);
        assert_eq!(snapshot.share_zero_tag, [0, 1]);
        assert_eq!(snapshot.share_nonfinite, [1, 0]);
        assert_eq!(w, ObjectWindow::default());
    }

    #[test]
    fn follower_share_gate_only_covers_same_nearby_road_deck() {
        let f = [0.0, 0.0, 0.0];
        let l = [10.0, 0.0, 0.0];
        assert!(follower_ambient_overlap(f, l, [40.0, 0.0, 0.0]));
        assert!(!follower_ambient_overlap(f, l, [56.0, 0.0, 0.0]));
        assert!(!follower_ambient_overlap(f, l, [1.0, 0.0, 6.0]));
        assert!(!follower_ambient_overlap(f, [10.0, 0.0, 6.0], [1.0, 0.0, 0.0]));
        assert!(!follower_ambient_overlap(f, [85.0, 0.0, 0.0], [10.0, 0.0, 0.0]));
    }

    #[test]
    fn a_seat_is_held_by_one_player() {
        use crate::proto::flags::{DRIVER, IN_VEHICLE};
        let now = Some(Instant::now());
        let old = Instant::now().checked_sub(Duration::from_secs(3));
        let drive = DRIVER | IN_VEHICLE;
        // Player 1 drives car 9, player 2 sits in seat 0.
        let holders = [(1, Some(9), -1, now, None), (2, Some(9), 0, None, now)];
        assert_eq!(seat_clash(holders, 3, 9, -1, drive), Some(true));
        assert_eq!(seat_clash(holders, 3, 9, 0, IN_VEHICLE), Some(false));
        assert_eq!(seat_clash(holders, 3, 9, 1, IN_VEHICLE), None);
        // Your own link and another car never clash.
        assert_eq!(seat_clash(holders, 1, 9, -1, drive), None);
        assert_eq!(seat_clash(holders, 3, 8, -1, drive), None);
        // A link 3 s old has let the seat go (a driver swap).
        assert_eq!(seat_clash([(1, Some(9), -1, old, None)], 3, 9, -1, drive), None);
    }

    #[test]
    fn kind_counts_do_not_wrap_or_alias() {
        let mut pair = [u64::MAX, 0];
        bump(&mut pair, ObjectKind::Ped);
        bump(&mut pair, ObjectKind::Vehicle);
        assert_eq!(pair, [u64::MAX, 1]);
    }
}
