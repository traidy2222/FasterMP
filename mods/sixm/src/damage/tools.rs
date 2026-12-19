use super::*;
use crate::{objects, puppets, ui};
use larp_net::{ObjectKind, View};

#[derive(Clone, Copy, PartialEq)]
struct Driver(Guid, Guid, u64, Option<(u32, u32)>);

fn driver(m: &Mod, v: &View) -> Option<Driver> {
    let who = own_seat(m, v)?;
    if with(|c| c.get(&who.1).is_some_and(|c| c.broken & EXPLODED != 0)) { return None; }
    Some(who)
}

/// The car we drive, when it is ours to change: `driver` without its damage
/// rule. `car.unlock_keys` and `car.lock_keys` ask this too.
pub(crate) fn own_car(m: &Mod, v: &View) -> Option<Guid> {
    own_seat(m, v).map(|who| who.1)
}

/// Free roam, our player alive at the wheel, nobody else driving, not a
/// mission's car, and ours: a shared car the server says is ours, or a car
/// that is not a copy, a shared NPC's or a street car still to be granted.
fn own_seat(m: &Mod, v: &View) -> Option<Driver> {
    let id = v.id?;
    if crate::story::must_switch(m, false) || crate::tp::pending() || crate::combat::dead() { return None; }
    let me = game::player_ped(m)?;
    let car = world::vehicle_of(m, me)?;
    let model = world::model_of(m, car).filter(|n| *n != 0)?;
    let bound = objects::object_id_for_vehicle(car);
    if !alive(m, me) || !alive(m, car) || world::seat_occupant(m, car, -1) != Some(Some(me))
        || crate::ride::is_remotely_driven(m, v, car, bound) { return None; }
    if mission_car(m, car)? { return None; }
    let grant = if let Some(key) = bound {
        let o = v.objects.get(&key)?;
        if o.owner != id || o.kind != ObjectKind::Vehicle || o.model != model
            || !objects::grant_ready(o, car)
            || v.object_states.get(&key).is_some_and(|(s, _)| wrecked(s)) { return None; }
        Some((key, o.owner_epoch))
    } else {
        if !objects::private_car(v, car) || crate::npcs::is_shared(car)
            || puppets::possible_copy(car, model, game::coords(m, car)?) { return None; }
        None
    };
    Some(Driver(me, car, model, grant))
}

/// A mission's car: one the game's own scripts hold and ours do not.
fn mission_car(m: &Mod, car: Guid) -> Option<bool> {
    Some(m.call(n::IS_ENTITY_A_MISSION_ENTITY, &Args::new().guid(car))?.bool()
        && !m.call(n::DOES_ENTITY_BELONG_TO_THIS_SCRIPT, &Args::new().guid(car).bool(false))?.bool())
}

/// How far from a car's centre a player on foot may stand to repair or turn
/// it (m): a bonnet is about 2.5 m from the centre of a car.
const BESIDE_M: f32 = 4.0;

/// How long a player waits between one repair or flip from beside a car and
/// the next. Each repair makes the game keep a record for good (see
/// `set_body`), so a script that asks in a loop must not reach it more often.
const OUTSIDE_WAIT: Duration = Duration::from_secs(5);

/// Whether a repair or flip from beside a car may reach the game at `now`,
/// given when the last one did.
fn outside_ready(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|at| now.saturating_duration_since(at) >= OUTSIDE_WAIT)
}

thread_local! {
    /// When this player's last repair or flip from beside a car reached the game.
    static OUTSIDE_LAST: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

#[test]
fn a_repair_from_beside_a_car_waits_five_seconds_for_the_next() {
    let t = Instant::now();
    assert!(outside_ready(None, t), "the first one");
    let at = |s: u64| t + Duration::from_secs(s);
    assert!(!outside_ready(Some(t), t), "at once");
    assert!(!outside_ready(Some(t), at(4)), "4 s on");
    assert!(outside_ready(Some(t), at(5)), "5 s on");
    assert!(!outside_ready(Some(at(10)), t), "a clock that reads earlier waits, it does not panic");
}

/// Forgets the last repair or flip from beside a car, for a test.
#[cfg(test)]
pub(crate) fn forget_outside_use() {
    OUTSIDE_LAST.set(None);
}

/// Forgets the windows `car` read broken after a repair, for a test.
#[cfg(test)]
pub(crate) fn forget_unrepairable(car: Guid) {
    with(|c| c.entry(car).or_default().unrepairable = 0);
}

const BESIDE_UNAVAILABLE: &str = "Stand beside the car on foot in free roam.";

/// Whether anyone sits in the car: its driver's seat, or for `any_seat` every
/// seat. A seat count the game does not answer counts as someone there.
fn occupied(m: &Mod, car: Guid, any_seat: bool) -> bool {
    if world::seat_occupant(m, car, -1) != Some(None) { return true; }
    if !any_seat { return false; }
    let seats = m.call(n::GET_VEHICLE_MAX_NUMBER_OF_PASSENGERS, &Args::new().guid(car))
        .map(|r| r.int().clamp(0, world::MAX_PASSENGERS));
    seats.is_none_or(|n| (0..n).any(|seat| world::seat_occupant(m, car, seat) != Some(None)))
}

/// The shared car `id` when our player may repair (or, for `flip`, turn) it
/// from beside it: a car our game runs and the server's grant to us has
/// reached (so every other game follows what we do to it), nobody in its
/// driver's seat (nobody at all for a flip), and our player alive, on foot,
/// in free roam, standing still, within [`BESIDE_M`] of its centre.
fn beside(m: &Mod, v: &View, id: u32, flip: bool) -> Result<Guid, &'static str> {
    let me = v.id.ok_or("not yours")?;
    if crate::story::must_switch(m, false) || crate::tp::pending() || crate::combat::dead() {
        return Err(BESIDE_UNAVAILABLE);
    }
    let ped = game::player_ped(m).ok_or(BESIDE_UNAVAILABLE)?;
    if !alive(m, ped) { return Err(BESIDE_UNAVAILABLE); }
    if world::vehicle_of(m, ped).is_some() { return Err("Get out of the car first."); }
    let (car, model) = objects::paint_vehicle(v, id).ok_or("no car")?;
    let o = v.objects.get(&id).ok_or("no car")?;
    if !alive(m, car) || v.object_states.get(&id).is_some_and(|(s, _)| wrecked(s))
        || with(|c| c.get(&car).is_some_and(|c| c.broken & EXPLODED != 0)) { return Err("no car"); }
    if o.owner != me || o.kind != ObjectKind::Vehicle || o.model != model || !objects::grant_ready(o, car)
        || world::model_of(m, car) != Some(model) || mission_car(m, car) != Some(false) { return Err("not yours"); }
    let apart = match (game::coords(m, ped), game::coords(m, car)) {
        (Some(a), Some(b)) if [a.x, a.y, a.z, b.x, b.y, b.z].iter().all(|c| c.is_finite()) => Some(a.distance(b)),
        _ => None,
    };
    if !apart.is_some_and(|d| d <= BESIDE_M) { return Err("Too far from the car."); }
    let still = |e: Guid| float(m, n::GET_ENTITY_SPEED, e).is_some_and(|s| (0.0..=0.5).contains(&s));
    if !still(ped) || !still(car) { return Err("Stop first."); }
    if occupied(m, car, flip) { return Err("Someone is in the car."); }
    Ok(car)
}

pub(crate) struct Pending(Driver, Instant);

pub(crate) fn tick(m: &Mod, v: &View, action: Option<String>, pending: &mut Option<Pending>) {
    if let Some(Pending(who, start)) = pending.take() {
        if start.elapsed() > Duration::from_secs(1) || driver(m, v) != Some(who) {
            ui::notify(m, "Couldn't confirm the repair.", 4000);
        } else if body(m, who.1) == Some(1.0) {
            ui::notify(m, "Car body repaired.", 4000);
        } else {
            *pending = Some(Pending(who, start));
        }
    }
    if let Some(action) = action && pending.is_none() {
        match run(m, v, &action) {
            Ok(Some(p)) => *pending = Some(p),
            Ok(None) => ui::notify(m, "Car turned upright.", 4000),
            Err(message) => ui::notify(m, message, 4000),
        }
    }
}

fn run(m: &Mod, v: &View, action: &str) -> Result<Option<Pending>, &'static str> {
    let unavailable = "Stop in the driver's seat of your own car in free roam.";
    let who = driver(m, v).ok_or(unavailable)?;
    let started = work(m, v, action, who.1, unavailable, &|| driver(m, v) == Some(who))?;
    Ok(started.map(|start| Pending(who, start)))
}

/// A repair or a flip of `car`, which the caller has found ours to change:
/// `same` asks again, just before the game is called, whether it still is.
/// A repair answers when it reached the game; a flip answers `None`.
fn work(m: &Mod, v: &View, action: &str, car: Guid, unavailable: &'static str, same: &dyn Fn() -> bool)
    -> Result<Option<Instant>, &'static str> {
    let stop = "Stop the car first.";
    let still = || float(m, n::GET_ENTITY_SPEED, car).is_some_and(|s| (0.0..=0.5).contains(&s));
    if !still() { return Err(stop); }
    if action == "flip" {
        let at = game::coords(m, car).filter(|p| p.x.is_finite() && p.y.is_finite() && p.z.is_finite())
            .ok_or(unavailable)?;
        for id in v.players.keys().filter(|id| Some(**id) != v.id) {
            if v.states.get(id).is_some_and(|(s, _)| {
                let [x, y, z] = s.pos;
                (x - at.x).hypot(y - at.y).hypot(z - at.z) <= 3.0
            }) || puppets::ped_of(*id).and_then(|p| game::coords(m, p)).is_some_and(|p| p.distance(at) <= 3.0) {
                return Err("Another player is too close. Give them room first.");
            }
        }
        if !world::rotation(m, car).is_some_and(|r| r.y.is_finite() && r.y.abs() > 60.) {
            return Err("The car needs to be on its side or roof.");
        }
        if !same() || !still() { return Err(unavailable); }
        return if world::on_ground(m, car) { Ok(None) } else { Err("Couldn't turn the car upright.") };
    }
    let start = Instant::now();
    if action != "fix" || !same() || !still() || !fixed(m, car) {
        return Err("Couldn't repair the car.");
    }
    let p = parts(m, car);
    let read = body(m, car);
    with(|cars| {
        let c = cars.entry(car).or_default();
        // A window still broken on a whole body after the game's own repair
        // is one this car does not have: a fresh car of some models reads two.
        c.unrepairable = if read.is_some_and(|b| b >= WHOLE_BODY) { p & WINDOW_BITS } else { 0 };
        c.parts = Some((start, p));
        (c.broken, c.body, c.wanted, c.whole) = (p, read, None, None);
    });
    Ok(Some(start))
}

/// What `car.repair(car?)` and `car.flip(car?)` answer a script: true, or
/// false and why. With no `car`, the rules of the car-tools resource's own
/// calls (`run`), which stays as it is; with a shared car's id, the rules of
/// [`beside`] and one call to the game per [`OUTSIDE_WAIT`]. Nothing is held
/// afterwards, so there is nothing to give back when the resource stops or
/// fails to start.
pub(crate) fn act(m: &Mod, v: Option<&View>, action: &str, car: Option<u32>) -> Result<(), &'static str> {
    let v = v.ok_or("Not connected to a server.")?;
    // Each repair makes the game keep a record for good (see `set_body`), and
    // car-tools has the server's wait between them; a script has none. So a
    // repair only reaches the game for a car that is damaged: a script that
    // asks every frame changes nothing after the first.
    if let Some(id) = car {
        let flip = action == "flip";
        let car = beside(m, v, id, flip)?;
        if action == "fix" && nothing_to_repair(m, car) {
            return Err("The car is not damaged.");
        }
        let now = Instant::now();
        if !outside_ready(OUTSIDE_LAST.get(), now) { return Err("Wait a moment."); }
        work(m, v, action, car, BESIDE_UNAVAILABLE, &|| beside(m, v, id, flip) == Ok(car))?;
        OUTSIDE_LAST.set(Some(now));
        return Ok(());
    }
    let own = game::player_ped(m).and_then(|ped| world::vehicle_of(m, ped));
    if action == "fix" && own.is_some_and(|car| nothing_to_repair(m, car)) {
        return Err("The car is not damaged.");
    }
    // A repair is not confirmed after a moment as it is for car-tools: the
    // script is told the game took the call, and reads `car.health()`.
    run(m, v, action).map(|_| ())
}

/// Most mod items one `car.fit` call takes, to add and to remove each. A
/// stock car has about 60 fitted items and a police build up to about 180;
/// the game's own list holds 256 (`paint_factory::MAX_RAW_MOD_ITEMS`).
pub(crate) const MAX_FIT_ITEMS: usize = 256;

/// A hash as scripts write it, the way `set_car_looks` and `car_looks` do:
/// 1 to 8 hex digits, `0x` allowed.
pub(crate) fn hex_hash(text: &str) -> Option<u32> {
    let digits = text.strip_prefix("0x").unwrap_or(text);
    if digits.is_empty() || digits.len() > 8 {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

/// The items of a `car.fit` list. Each entry is an item (`{"05945925"}`) or a
/// `{slot, item}` pair as `car_looks` and `car.looks` give them; only the item
/// is fitted, the game puts it in its own slot.
pub(crate) fn fit_items(entries: &[Vec<String>]) -> Result<Vec<u32>, &'static str> {
    if entries.len() > MAX_FIT_ITEMS {
        return Err("Too many items.");
    }
    entries.iter().map(|e| match e.as_slice() {
        [item] | [_, item] => hex_hash(item).filter(|h| *h != 0 && *h != u32::MAX).ok_or("A hash is not up to 8 hex digits."),
        _ => Err("Each part is an item, or a {slot, item} pair."),
    }).collect()
}

/// What `car.fit(looks [, remove])` answers a script: how many items, removals
/// and additions together, were sent to the game (the native doesn't say
/// whether one took), or why none were, also when every call was refused.
/// The same rules as `car.repair()`: the
/// driver's seat of your own car, standing still, in free roam. `remove` goes first, so
/// a script can swap a livery or light set for another. A `kit` given with the
/// looks must be this car's own (as `car.looks` and `car_looks` read it);
/// otherwise nothing is fitted. The game decides what an item does on this
/// model; an item the model has no slot for is left out by the game itself.
/// The owner's game then reports the new looks to the server like any change
/// (up to `MAX_VEHICLE_LOOKS_PARTS`). Nothing is held afterwards.
pub(crate) fn fit(m: &Mod, v: Option<&View>, kit: Option<u32>, add: &[u32], remove: &[u32]) -> Result<usize, &'static str> {
    let v = v.ok_or("Not connected to a server.")?;
    if add.len() > MAX_FIT_ITEMS || remove.len() > MAX_FIT_ITEMS {
        return Err("Too many items.");
    }
    if add.is_empty() && remove.is_empty() {
        return Err("No items given.");
    }
    if !m.native_exists(n::_ADD_MOD_ITEM_TO_VEHICLE) || !m.native_exists(n::_REMOVE_MOD_ITEM_FROM_VEHICLE) {
        return Err("This game build can't fit parts.");
    }
    let who = driver(m, v).ok_or("Stop in the driver's seat of your own car in free roam.")?;
    let car = who.1;
    if !float(m, n::GET_ENTITY_SPEED, car).is_some_and(|s| (0.0..=0.5).contains(&s)) {
        return Err("Stop the car first.");
    }
    if let Some(kit) = kit {
        let own = crate::paint_factory::inspect_mod_comp(car).and_then(readable).ok_or("Couldn't read this car's kit.")?.kit;
        if own != kit {
            return Err("Those looks are for another kit (another model or spec).");
        }
    }
    send_items(add, remove, |native, item| m.call(native, &Args::new().guid(car).uint(item)).is_some())
}

/// Sends the removals, then the additions, and counts the calls that went out.
/// None going out, for a list that wasn't empty, is an error, not a count of 0.
pub(crate) fn send_items(add: &[u32], remove: &[u32], mut call: impl FnMut(u64, u32) -> bool) -> Result<usize, &'static str> {
    let removed = remove.iter().filter(|&&item| call(n::_REMOVE_MOD_ITEM_FROM_VEHICLE, item)).count();
    let added = add.iter().filter(|&&item| call(n::_ADD_MOD_ITEM_TO_VEHICLE, item)).count();
    match removed + added {
        0 if !(add.is_empty() && remove.is_empty()) => Err("Nothing could be sent."),
        sent => Ok(sent),
    }
}

#[test]
fn a_fit_counts_removals_and_additions_that_were_sent() {
    assert_eq!(send_items(&[], &[1, 2], |_, _| true), Ok(2), "remove only");
    let mut sent = Vec::new();
    assert_eq!(send_items(&[3], &[1, 2], |native, item| { sent.push((native, item)); true }), Ok(3), "mixed");
    assert_eq!(sent, [(n::_REMOVE_MOD_ITEM_FROM_VEHICLE, 1), (n::_REMOVE_MOD_ITEM_FROM_VEHICLE, 2), (n::_ADD_MOD_ITEM_TO_VEHICLE, 3)], "removals go first");
    assert_eq!(send_items(&[3], &[1], |_, item| item == 3), Ok(1), "one not sent");
    assert_eq!(send_items(&[3], &[1], |_, _| false), Err("Nothing could be sent."), "nothing sent");
    assert_eq!(send_items(&[], &[1], |_, _| false), Err("Nothing could be sent."), "a removal not sent");
}

/// What `car.model()` answers: the 64-bit model of the car you are in (any
/// seat), as `spawn_car` takes it (16 hex digits), or None when not in one.
pub(crate) fn model(m: &Mod) -> Option<String> {
    let car = world::vehicle_of(m, game::player_ped(m)?)?;
    world::model_of(m, car).filter(|n| *n != 0).map(|n| format!("{n:016x}"))
}

/// What `car.looks()` answers: the kit and every `(slot, item)` fitted on the
/// car you are in (any seat), as shared looks carry them (paint and livery
/// first, up to 256), or None when not in one, when this game build can't be
/// read, or when the car's looks aren't readable (see `readable`). Read only.
pub(crate) fn looks(m: &Mod) -> Option<(u32, Vec<(u32, u32)>)> {
    let car = world::vehicle_of(m, game::player_ped(m)?)?;
    if !alive(m, car) { return None; }
    let snap = readable(crate::paint_factory::inspect_mod_comp(car)?)?;
    Some((snap.kit, snap.parts))
}

/// A snapshot that is really this car's looks. `inspect_mod_comp` answers with
/// a placeholder (kit 0, no items) for a vehicle class it doesn't read and for
/// a car with no mod component: that is neither looks to hand to a script nor
/// a kit to check against.
fn readable(snap: crate::paint_factory::ModCompSnapshot) -> Option<crate::paint_factory::ModCompSnapshot> {
    (snap.road_or_bike && snap.comp != 0).then_some(snap)
}

#[test]
fn a_placeholder_is_not_looks_or_a_kit() {
    let snap = |road_or_bike, comp, kit| crate::paint_factory::ModCompSnapshot {
        road_or_bike,
        has_draw_handler: true,
        comp,
        kit,
        preset: 0,
        parts: Vec::new(),
        parts_complete: true,
    };
    assert!(readable(snap(false, 0, 0)).is_none(), "a class that isn't read");
    assert!(readable(snap(true, 0, 0)).is_none(), "no mod component");
    assert!(readable(snap(false, 0x20000, 0xb15d46ff)).is_none(), "unsupported, whatever else it says");
    assert_eq!(readable(snap(true, 0x20000, 0xb15d46ff)).map(|s| s.kit), Some(0xb15d46ff));
}

#[test]
fn fit_takes_items_and_pairs_written_as_car_looks_writes_them() {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(hex_hash("c3a1"), Some(0xc3a1));
    assert_eq!(hex_hash("0x05945925"), Some(0x05945925));
    assert_eq!(hex_hash(""), None);
    assert_eq!(hex_hash("123456789"), None, "more than 8 digits");
    assert_eq!(hex_hash("xyz"), None);
    assert_eq!(fit_items(&[v(&["5945925"]), v(&["fdb508cb", "c3a1"])]), Ok(vec![0x05945925, 0xc3a1]));
    assert!(fit_items(&[v(&["0"])]).is_err(), "a zero hash");
    assert!(fit_items(&[v(&["ffffffff"])]).is_err(), "an all-ones hash");
    assert!(fit_items(&[v(&["1", "2", "3"])]).is_err(), "three hashes");
    assert!(fit_items(&[v(&[])]).is_err(), "an empty entry");
    assert!(fit_items(&vec![v(&["1"]); MAX_FIT_ITEMS + 1]).is_err(), "too many");
    assert_eq!(fit_items(&vec![v(&["1"]); MAX_FIT_ITEMS]).map(|i| i.len()), Ok(MAX_FIT_ITEMS));
}

/// Body health from which the game reads a body as whole.
const WHOLE_BODY: f32 = 0.999;
/// The window bits of a car's parts.
const WINDOW_BITS: u32 = (1 << WINDOWS) - 1;

/// Full body health and no broken window or door: nothing to repair.
fn undamaged(body: f32, parts: u32) -> bool {
    body >= WHOLE_BODY && parts == 0
}

/// Whether `car` has nothing to repair: [`undamaged`], leaving out the windows
/// it read broken after our last repair of it, which the repair cannot mend.
/// Until a repair has been made the car has none, so one call reaches the game
/// for a car that has such windows, and no more.
fn nothing_to_repair(m: &Mod, car: Guid) -> bool {
    let lacks = with(|c| c.get(&car).map_or(0, |c| c.unrepairable));
    reading(m, car).is_some_and(|(body, parts)| undamaged(body, parts & !lacks))
}

#[test]
fn only_a_damaged_car_is_repaired() {
    assert!(undamaged(1.0, 0));
    assert!(!undamaged(0.98, 0), "a dented body");
    assert!(!undamaged(1.0, 1), "a broken window");
    assert!(!undamaged(1.0, 1 << 8), "a broken door");
    assert_eq!(WINDOW_BITS, 0xff);
}

/// The car the player is in, as the script reads it: body health as the game
/// reads it (0 to 1) and the broken windows (bit 0 up) and doors (bit 8 up)
/// as `damage::parts` counts them. Nil when not in a car, or it is wrecked.
pub(crate) fn health(m: &Mod) -> Option<(f32, u32)> {
    reading(m, world::vehicle_of(m, game::player_ped(m)?)?)
}

/// The same for the shared car `id` bound here, whoever runs it and wherever
/// our player is. Read only.
pub(crate) fn health_of(m: &Mod, v: Option<&View>, id: u32) -> Option<(f32, u32)> {
    reading(m, objects::paint_vehicle(v?, id)?.0)
}

fn reading(m: &Mod, car: Guid) -> Option<(f32, u32)> {
    if !alive(m, car) { return None; }
    Some((body(m, car).filter(|b| b.is_finite())?, parts(m, car)))
}

#[test]
fn access_and_cooldown_are_server_side() {
    let source = include_str!("../../../../apps/sixm-server/resources/car-tools/server.luau");
    // Uses after the first moment, then five seconds on: admin 1 never
    // waits, player 2 does.
    for (role, first, later) in [
        ("admin", 2, 3),
        ("all", 3, 5),
        ("off", 0, 0),
        ("typo", 0, 0),
    ] {
        let lua = mlua::Lua::new();
        lua.load(r#"
            cmd = {}
            function register_command(name, fn) cmd[name] = fn end
            function is_admin(id) return id == 1 end
            function player(id) return true end
            function on() end
            t, uses = 0, 0
            function now() return t end
            net = {on=on, emit=function(id, event) if event == "car-tools:use" then uses += 1 end end}
        "#).exec().unwrap();
        lua.load(source.replacen("\"admin\"", &format!("\"{role}\""), 1)).exec().unwrap();
        lua.load("cmd.fix(0); cmd.fix(1); cmd.flip(1); cmd.fix(2); cmd.flip(2)")
            .exec()
            .unwrap();
        assert_eq!(lua.globals().get::<i32>("uses").unwrap(), first);
        lua.load("t = 5; cmd.flip(1); cmd.flip(2)").exec().unwrap();
        assert_eq!(lua.globals().get::<i32>("uses").unwrap(), later);
    }
}
