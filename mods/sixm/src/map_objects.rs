//! The objects of a server's map files (`maps` in resource.toml), placed in
//! this game.
//!
//! A resource's map files come with its bundle, already checked by the server;
//! they are read again here and nothing in them is trusted. Each object is made
//! when the player comes within its `distance` and removed again beyond it (a
//! little farther, so that walking along the edge does not make and remove it
//! over and over). One the game takes away by itself is made again. The objects
//! of a resource go when it stops or restarts, and all of them when the player
//! leaves the server.
//!
//! The game makes an object a few frames after it is asked to and says nothing
//! about which one it made: the one found at that place, with that model, that
//! belongs to us and is no other entry's, is the one. Hide entries are checked,
//! kept and not applied (the game's call for that is untested in this build).

use crate::world;
use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, Vector3, game};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The most entries of one resource, and of all, as the server allows them.
const PER_RESOURCE: usize = 2048;
const ALL: usize = 8192;
/// The most objects of map files in this game at once: the nearest ones.
const SHOWN_MAX: usize = 400;
/// The most objects asked for in one look (a frame's worth of work).
const ASK_A_LOOK: usize = 4;
/// How often the entries are looked at.
const LOOK_EVERY: Duration = Duration::from_millis(200);
/// An object goes this much beyond its distance (m).
const KEEP_BEYOND: f32 = 25.0;
/// How long the game may take to load a model, or to make an object, before
/// it is asked again (after [`RETRY_AFTER`]).
const LOAD_FOR: Duration = Duration::from_secs(10);
const MAKE_FOR: Duration = Duration::from_secs(6);
const RETRY_AFTER: Duration = Duration::from_secs(5);
/// How far from its place a new object is looked for (m): the game may put
/// a tall model's origin off the place it was asked for.
const FIND_WITHIN: f32 = 5.0;
/// How many shown objects are checked for still being there in one look.
const CHECK_A_LOOK: usize = 32;

/// One object of a map file, as a server may give it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Spec {
    pub model: u64,
    pub pos: [f32; 3],
    /// Degrees about X, Y and Z.
    pub rotation: [f32; 3],
    pub solid: bool,
    pub frozen: bool,
    pub distance: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum State {
    /// Not in this game.
    Away,
    /// Not in this game; not asked for again before then.
    Wait(Instant),
    Loading(Instant),
    Asked(Instant),
    Shown(Guid),
    /// The game has no such model: never asked for.
    Refused,
}

struct Entry {
    owner: String,
    /// Which start of its resource it came with.
    generation: u64,
    spec: Spec,
    state: State,
}

#[derive(Default)]
struct Placer {
    entries: Vec<Entry>,
    /// Owners whose entries from before a generation go at the next looks.
    leaving: Vec<(String, u64)>,
    generations: u64,
    looked: Option<Instant>,
    /// Where the existence check goes on from.
    check_from: usize,
}

static PLACER: Mutex<Option<Placer>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut Placer) -> R) -> R {
    let mut p = PLACER.lock().unwrap_or_else(|e| e.into_inner());
    f(p.get_or_insert_with(Placer::default))
}

/// Reads one map file. `None` for a file that breaks the server's rules.
pub(crate) fn parse(text: &str) -> Option<Vec<Spec>> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("version")?.as_u64()? != 1 {
        return None;
    }
    let num = |v: &serde_json::Value| v.as_f64().filter(|x| x.is_finite());
    let three = |v: Option<&serde_json::Value>, max: f64| -> Option<[f32; 3]> {
        let a = v?.as_array()?;
        if a.len() != 3 {
            return None;
        }
        let mut out = [0.0; 3];
        for (o, x) in out.iter_mut().zip(a) {
            let x = num(x).filter(|x| x.abs() <= max)?;
            *o = x as f32;
        }
        Some(out)
    };
    let none = Vec::new();
    let objects = match v.get("objects") {
        Some(o) => o.as_array()?,
        None => &none,
    };
    let mut out = Vec::new();
    for o in objects {
        let model = o.get("model")?.as_str()?.strip_prefix("0x").filter(|s| s.len() == 16)?;
        let model = u64::from_str_radix(model, 16).ok().filter(|&m| m != 0)?;
        let distance = num(o.get("distance")?).filter(|d| (1.0..=1000.0).contains(d))? as f32;
        out.push(Spec {
            model,
            pos: three(o.get("pos"), 100_000.0)?,
            rotation: three(o.get("rotation"), 360.0)?,
            solid: o.get("solid")?.as_bool()?,
            frozen: o.get("frozen")?.as_bool()?,
            distance,
        });
    }
    Some(out)
}

/// The map files of a resource that starts: its objects from now on, in
/// place of any it had (`files` is the bundle's, path to text).
pub fn load<'a>(m: &Mod, owner: &str, files: impl IntoIterator<Item = (&'a String, &'a String)>) {
    let mut specs = Vec::new();
    for (path, text) in files {
        if !(path.starts_with("maps/") && path.ends_with(".map.json")) {
            continue;
        }
        match parse(text) {
            Some(s) => specs.extend(s),
            None => m.log(&format!("map objects: [{owner}] {path} is not a map file this game takes")),
        }
    }
    specs.truncate(PER_RESOURCE);
    with(|p| {
        p.generations += 1;
        let generation = p.generations;
        // A restart: the old objects go over the next looks, the new come in.
        if p.entries.iter().any(|e| e.owner == owner) {
            p.leaving.push((owner.to_owned(), generation));
        }
        let room = ALL.saturating_sub(p.entries.iter().filter(|e| !leaves(&p.leaving, e)).count());
        if specs.len() > room {
            m.log(&format!("map objects: [{owner}] {} entries over this game's limit are left out", specs.len() - room));
            specs.truncate(room);
        }
        if !specs.is_empty() {
            m.log(&format!("map objects: [{owner}] {} objects", specs.len()));
        }
        p.entries.extend(specs.into_iter().map(|spec| Entry { owner: owner.to_owned(), generation, spec, state: State::Away }));
    });
}

/// Whether `e` is on its way out.
fn leaves(leaving: &[(String, u64)], e: &Entry) -> bool {
    leaving.iter().any(|(o, before)| *o == e.owner && e.generation < *before)
}

/// A resource stops or fails to start: its objects go at the next look.
pub fn release(owner: &str) {
    with(|p| {
        if p.entries.iter().any(|e| e.owner == owner) {
            p.leaving.push((owner.to_owned(), u64::MAX));
        }
    });
}

/// The player leaves the server: every object goes now.
pub fn clear(m: &Mod) {
    let shown: Vec<Guid> = with(|p| {
        let g = p.entries.iter().filter_map(|e| if let State::Shown(g) = e.state { Some(g) } else { None }).collect();
        *p = Placer::default();
        g
    });
    for g in shown {
        world::delete_object(m, g);
    }
}

/// Which entries to ask for now: the nearest of those wanted, as many as
/// there is room for and at most `budget`. `wanted` is (index, distance).
pub(crate) fn pick(mut wanted: Vec<(usize, f32)>, room: usize, budget: usize) -> Vec<usize> {
    wanted.sort_by(|a, b| a.1.total_cmp(&b.1));
    wanted.into_iter().take(room.min(budget)).map(|(i, _)| i).collect()
}

/// Whether an object at `d` metres with this `distance` is wanted (`shown`:
/// it is in the game now, and stays a little farther).
pub(crate) fn in_reach(d: f32, distance: f32, shown: bool) -> bool {
    d <= distance + if shown { KEEP_BEYOND } else { 0.0 }
}

fn dist(a: [f32; 3], b: Vector3) -> f32 {
    ((a[0] - b.x).powi(2) + (a[1] - b.y).powi(2) + (a[2] - b.z).powi(2)).sqrt()
}

fn v3(a: [f32; 3]) -> Vector3 {
    Vector3::new(a[0], a[1], a[2])
}

/// Slots as title+0x4C129C0 reads them (as `held` makes its objects); the
/// last is the id box's type.
fn ask(m: &Mod, s: &Spec) {
    let args = Args::new().u64(s.model).vector(v3(s.pos)).bool(false).bool(false).bool(false).bool(false).bool(false)
        .int(0).u64(0).u64(world::ID_BOX);
    m.call(n::CREATE_OBJECT, &args);
}

/// The object made for `s`, once the game has it: ours, at its place, with
/// its model, and none of `taken`.
fn made(m: &Mod, s: &Spec, taken: &[Guid]) -> Option<Guid> {
    let args = Args::new().vector(v3(s.pos)).float(FIND_WITHIN).u64(s.model).bool(false).bool(false).bool(false);
    let g = m.call(n::GET_CLOSEST_OBJECT_OF_TYPE, &args)?.guid();
    if g == Guid::NONE || taken.contains(&g) {
        return None;
    }
    let ours = m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT, &Args::new().guid(g).bool(false))?.bool();
    ours.then_some(g)
}

/// Puts a new object exactly where and how its entry says, and keeps the
/// game from tidying it away.
fn settle(m: &Mod, g: Guid, s: &Spec) {
    m.call(n::SET_ENTITY_AS_MISSION_ENTITY, &Args::new().guid(g).bool(true).bool(true));
    m.call(n::SET_ENTITY_COORDS_NO_OFFSET, &Args::new().guid(g).vector(v3(s.pos)).bool(false).bool(false).bool(false));
    world::set_rotation(m, g, v3(s.rotation));
    m.call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(g).bool(s.frozen));
    m.call(n::SET_ENTITY_COLLISION, &Args::new().guid(g).bool(s.solid).bool(false));
    m.call(n::SET_MODEL_AS_NO_LONGER_NEEDED, &Args::new().u64(s.model));
}

/// Looks at the entries every [`LOOK_EVERY`]: makes, finds, keeps and removes.
pub fn tick(m: &Mod, now: Instant) {
    with(|p| {
        if p.looked.is_some_and(|at| now.duration_since(at) < LOOK_EVERY) || (p.entries.is_empty() && p.leaving.is_empty()) {
            return;
        }
        p.looked = Some(now);
        look(m, p, now);
    });
}

fn look(m: &Mod, p: &mut Placer, now: Instant) {
    // Leaving entries first: their objects go, a few a look.
    if !p.leaving.is_empty() {
        let leaving = std::mem::take(&mut p.leaving);
        let mut gone = 0;
        p.entries.retain(|e| {
            if !leaves(&leaving, e) {
                return true;
            }
            if let State::Shown(g) = e.state {
                if gone >= ASK_A_LOOK * 8 {
                    return true;
                }
                gone += 1;
                world::delete_object(m, g);
            }
            false
        });
        p.leaving = leaving.into_iter().filter(|l| p.entries.iter().any(|e| leaves(std::slice::from_ref(l), e))).collect();
    }
    let Some(me) = game::player_ped(m).and_then(|ped| game::coords(m, ped)) else { return };
    let len = p.entries.len();
    // Shown: still there (a few a look), still wanted.
    let mut checked = 0;
    for k in 0..len {
        let i = (p.check_from + k) % len.max(1);
        let e = &mut p.entries[i];
        let State::Shown(g) = e.state else { continue };
        if !in_reach(dist(e.spec.pos, me), e.spec.distance, true) {
            world::delete_object(m, g);
            e.state = State::Away;
        } else if checked < CHECK_A_LOOK {
            checked += 1;
            if world::existence(m, g) == Some(false) {
                e.state = State::Away;
            }
        }
    }
    p.check_from = (p.check_from + CHECK_A_LOOK) % len.max(1);
    // Asked or loading: found, loaded, or given up for a while.
    let mut busy = 0;
    for i in 0..len {
        let spec = p.entries[i].spec;
        match p.entries[i].state {
            State::Asked(at) => {
                let taken: Vec<Guid> = p.entries.iter().filter_map(|e| if let State::Shown(g) = e.state { Some(g) } else { None }).collect();
                if let Some(g) = made(m, &spec, &taken) {
                    settle(m, g, &spec);
                    p.entries[i].state = State::Shown(g);
                } else if now.duration_since(at) > MAKE_FOR {
                    m.log(&format!("map objects: [{}] {:016x} at {:?} not found {} s after asking", p.entries[i].owner, spec.model, spec.pos, MAKE_FOR.as_secs()));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                } else {
                    busy += 1;
                }
            }
            State::Loading(since) => {
                if world::load_model(m, spec.model) {
                    ask(m, &spec);
                    p.entries[i].state = State::Asked(now);
                    busy += 1;
                } else if now.duration_since(since) > LOAD_FOR {
                    m.log(&format!("map objects: [{}] {:016x} not loaded in {} s", p.entries[i].owner, spec.model, LOAD_FOR.as_secs()));
                    p.entries[i].state = State::Wait(now + RETRY_AFTER);
                } else {
                    busy += 1;
                }
            }
            State::Wait(until) if now >= until => p.entries[i].state = State::Away,
            _ => {}
        }
    }
    // Wanted and not in the game: the nearest, within the room left.
    let shown_now = p.entries.iter().filter(|e| matches!(e.state, State::Shown(_))).count();
    let wanted: Vec<(usize, f32)> = p.entries.iter().enumerate()
        .filter(|(_, e)| e.state == State::Away)
        .map(|(i, e)| (i, dist(e.spec.pos, me)))
        .filter(|&(i, d)| in_reach(d, p.entries[i].spec.distance, false))
        .collect();
    let room = SHOWN_MAX.saturating_sub(shown_now + busy);
    for i in pick(wanted, room, ASK_A_LOOK) {
        let spec = p.entries[i].spec;
        if !world::model_valid(m, spec.model) {
            m.log(&format!("map objects: [{}] the game has no model {:016x}", p.entries[i].owner, spec.model));
            for e in p.entries.iter_mut().filter(|e| e.spec.model == spec.model) {
                e.state = State::Refused;
            }
            continue;
        }
        // One made for an earlier ask that was given up on: take it.
        let taken: Vec<Guid> = p.entries.iter().filter_map(|e| if let State::Shown(g) = e.state { Some(g) } else { None }).collect();
        if let Some(g) = made(m, &spec, &taken) {
            settle(m, g, &spec);
            p.entries[i].state = State::Shown(g);
            continue;
        }
        p.entries[i].state = State::Loading(now);
        if world::load_model(m, spec.model) {
            ask(m, &spec);
            p.entries[i].state = State::Asked(now);
        }
    }
}

/// What `mod sixm maps` shows: entries and objects in the game, by resource.
pub fn status() -> String {
    with(|p| {
        // entries, shown, loading, asked, waiting, refused
        let mut by: std::collections::BTreeMap<&str, [usize; 6]> = Default::default();
        for e in &p.entries {
            let c = by.entry(e.owner.as_str()).or_default();
            c[0] += 1;
            c[match e.state {
                State::Shown(_) => 1,
                State::Loading(_) => 2,
                State::Asked(_) => 3,
                State::Wait(_) => 4,
                State::Refused => 5,
                State::Away => continue,
            }] += 1;
        }
        if by.is_empty() {
            return "map objects: none".to_owned();
        }
        by.iter()
            .map(|(o, c)| format!("map objects: [{o}] {} entries, {} in the game, {} loading, {} asked for, {} waiting, {} refused", c[0], c[1], c[2], c[3], c[4], c[5]))
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: &str = r#"{"version":1,"objects":[{"model":"0x29d36e3922988b3d","pos":[10,20,30],"rotation":[0,0,90],"solid":true,"frozen":true,"distance":150}],"hide":[{"model":"0x2222222222222222","pos":[1,2,3],"radius":1}]}"#;

    #[test]
    fn a_map_file_is_read_as_the_server_checks_it() {
        let s = parse(ONE).unwrap();
        assert_eq!(s, vec![Spec { model: 0x29d3_6e39_2298_8b3d, pos: [10.0, 20.0, 30.0], rotation: [0.0, 0.0, 90.0], solid: true, frozen: true, distance: 150.0 }]);
        assert_eq!(parse(r#"{"version":1,"hide":[]}"#), Some(vec![]));
        for bad in [
            ONE.replace("\"version\":1", "\"version\":2"),
            ONE.replace("0x29d36e3922988b3d", "0x29d36e39"),
            ONE.replace("0x29d36e3922988b3d", "0x0000000000000000"),
            ONE.replace("[10,20,30]", "[10,20]"),
            ONE.replace("[10,20,30]", "[10,20,300000]"),
            ONE.replace("[0,0,90]", "[0,0,400]"),
            ONE.replace("\"distance\":150", "\"distance\":0.5"),
            ONE.replace("\"solid\":true", "\"solid\":1"),
            "not json".to_owned(),
        ] {
            assert_eq!(parse(&bad), None, "{bad}");
        }
    }

    #[test]
    fn the_nearest_wanted_are_asked_for_within_room_and_budget() {
        let wanted = vec![(0, 50.0), (1, 5.0), (2, 20.0), (3, 1.0)];
        assert_eq!(pick(wanted.clone(), 10, 2), vec![3, 1]);
        assert_eq!(pick(wanted.clone(), 1, 4), vec![3]);
        assert!(pick(wanted, 0, 4).is_empty());
    }

    #[test]
    fn a_shown_object_stays_a_little_beyond_its_distance() {
        assert!(in_reach(100.0, 100.0, false));
        assert!(!in_reach(101.0, 100.0, false));
        assert!(in_reach(120.0, 100.0, true));
        assert!(!in_reach(100.0 + KEEP_BEYOND + 1.0, 100.0, true));
    }

    #[test]
    fn a_restart_replaces_and_a_stop_removes_a_resources_entries() {
        let spec = parse(ONE).unwrap()[0];
        let e = |owner: &str, generation| Entry { owner: owner.into(), generation, spec, state: State::Away };
        // Restarted at generation 3: its entries from 1 and 2 go, 3 stays, others stay.
        let leaving = vec![("a".to_owned(), 3)];
        assert!(leaves(&leaving, &e("a", 1)) && leaves(&leaving, &e("a", 2)));
        assert!(!leaves(&leaving, &e("a", 3)) && !leaves(&leaving, &e("b", 1)));
        // Stopped: all of them.
        assert!(leaves(&[("a".to_owned(), u64::MAX)], &e("a", 3)));
    }
}
