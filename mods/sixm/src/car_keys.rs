//! `car.key_locked`, `car.unlock_keys` and `car.lock_keys`: the game's own key
//! lock on the car our player is in.
//!
//! A modern car can carry a key lock: the game shows its "Clone Key" offer
//! and will not start the car. It is two bits on the car, "needs keys" and
//! "never unlocks", and `_VEHICLE_IS_KEY_LOCKED` is true while either is set.
//! The game sets the lock itself on a parked or new car and clears it on one
//! that has run. The lock lives in each game's own copy of the car, so these
//! calls change only this player's copy, and nothing goes on the wire.
//!
//! `unlock_keys` clears both bits and sets the doors unlocked, then clears
//! the bits again 1 s and 4 s later: the game can lock a new car again in its
//! first frames. `lock_keys` sets both bits and drops those pending clears
//! for the car, so an unlock a moment earlier cannot undo it. Both work from
//! the driver's seat only: a script cannot name a car it is still getting
//! into, and which player may have a car is the server's to say, through its
//! own client script. They take `car.repair`'s rules for whose car it is
//! (`damage::tools::own_car`): free roam, not a copy of another player's
//! car, not a shared car the server gives another player, not a mission's
//! car, nobody else driving it. And not while a race has the car, as with
//! `car.engine`.
//!
//! The hashes and the repeated clear are from Kerosene's ACDevkit (MIT); the
//! same calls are in oakboat's gta6master and in VISE (both MIT). No code is
//! taken from them.
//!
//! A script may call any of them every frame for hours. A read costs the game
//! a few lookups. `unlock_keys` leaves a car that is not key-locked alone.
//! `lock_keys` writes two flags and keeps nothing. The only thing kept is the
//! pending clears, at most two per car, dropped when the resource stops or
//! fails to start, when we leave that seat (or the character changes), and by
//! a lock.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, game, script::vehicle as native};
use larp_net::View;

/// When the bits are cleared again after an unlock, from the unlock.
const RECLEARS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];

/// Our player at the wheel of a car. A new character in the same car is a new seat.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seat {
    ped: Guid,
    veh: Guid,
}

/// Where our player is, as far as the key lock is concerned.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    OnFoot,
    /// In a car, in any seat but the driver's.
    Passenger(Guid),
    Driver(Seat),
}

const NOT_DRIVER: &str = "Not in the driver's seat.";
const NOT_CONNECTED: &str = "Not connected to a server.";
const RACING: &str = "A race has the car.";
const NOT_OURS: &str = "Sit in the driver's seat of your own car in free roam.";
const NOT_LOCKED: &str = "The car is not key-locked.";
const UNREADABLE: &str = "The key lock cannot be read.";

/// What the game is asked to do, and read from it.
trait Keys {
    /// Whether the car's key lock is on; None where the game cannot say.
    fn locked(&self, veh: Guid) -> Option<bool>;
    /// Both bits, on or off.
    fn set(&self, veh: Guid, locked: bool);
    /// The doors as unlocked (1).
    fn doors_unlocked(&self, veh: Guid);
}

struct Live<'a>(&'a Mod);

impl Keys for Live<'_> {
    fn locked(&self, veh: Guid) -> Option<bool> {
        native::vehicle_is_key_locked(self.0, veh)
    }
    fn set(&self, veh: Guid, locked: bool) {
        native::set_vehicle_needs_keys(self.0, veh, locked);
        native::set_vehicle_never_unlocks(self.0, veh, locked);
    }
    fn doors_unlocked(&self, veh: Guid) {
        // Left alone when the game says they are not locked (0 none, 1 unlocked).
        if !matches!(native::get_vehicle_door_lock_status(self.0, veh), Some(0 | 1)) {
            native::set_vehicle_doors_locked(self.0, veh, 1);
        }
    }
}

/// One clear still to come.
#[derive(Debug)]
struct Pending {
    owner: String,
    seat: Seat,
    due: Instant,
}

/// The clears still to come, from unlocks.
#[derive(Debug, Default)]
struct Queue(Vec<Pending>);

impl Queue {
    /// `owner` unlocked the car at `seat`: it is cleared again at each of
    /// [`RECLEARS`]. Whatever was queued is stale: it is for a seat we have
    /// left (we only unlock from the seat we are in) or an earlier unlock of
    /// this car, which this replaces. So there are never more than two.
    fn unlocked(&mut self, owner: &str, seat: Seat, now: Instant) {
        self.0.clear();
        for after in RECLEARS {
            self.0.push(Pending {
                owner: owner.to_owned(),
                seat,
                due: now + after,
            });
        }
    }

    /// The car is locked again: its clears must not undo that.
    fn drop_car(&mut self, veh: Guid) {
        self.0.retain(|p| p.seat.veh != veh);
    }

    fn release(&mut self, owner: &str) {
        self.0.retain(|p| p.owner != owner);
    }

    /// The cars to clear now. A clear for a seat we no longer hold is dropped.
    fn due(&mut self, driving: Option<Seat>, now: Instant) -> Vec<Guid> {
        self.0.retain(|p| Some(p.seat) == driving);
        let mut cars = Vec::new();
        self.0.retain(|p| {
            if p.due > now {
                return true;
            }
            if !cars.contains(&p.seat.veh) {
                cars.push(p.seat.veh);
            }
            false
        });
        cars
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue(Vec::new()));

fn queue() -> std::sync::MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The car we are in, and whether we drive it. None where it cannot be read.
fn place(m: &Mod) -> Option<Place> {
    let me = game::player_ped(m)?;
    if !game::in_any_vehicle(m, me)? {
        return Some(Place::OnFoot);
    }
    let Some(veh) = crate::world::vehicle_of(m, me) else {
        return Some(Place::OnFoot);
    };
    Some(if crate::drive::local_driver_now(m, veh)? {
        Place::Driver(Seat { ped: me, veh })
    } else {
        Place::Passenger(veh)
    })
}

fn read(keys: &impl Keys, at: Option<Place>) -> Option<bool> {
    match at? {
        Place::OnFoot => None,
        Place::Passenger(veh) | Place::Driver(Seat { veh, .. }) => keys.locked(veh),
    }
}

/// Whether the car at `seat` may be changed: no race has it, and it is our
/// own car in free roam, by `car.repair`'s rules.
fn may(m: &Mod, v: Option<&View>, racing: bool, seat: Seat) -> Result<(), &'static str> {
    if racing {
        return Err(RACING);
    }
    let v = v.ok_or(NOT_CONNECTED)?;
    match crate::damage::tools::own_car(m, v) {
        Some(car) if car == seat.veh => Ok(()),
        _ => Err(NOT_OURS),
    }
}

/// `may` says whether the car at the seat is ours to change; it is asked
/// only of a driver, so a passenger hears they are not one.
fn unlock(
    keys: &impl Keys,
    queue: &mut Queue,
    at: Option<Place>,
    may: impl FnOnce(Seat) -> Result<(), &'static str>,
    owner: &str,
    now: Instant,
) -> Result<(), &'static str> {
    let Some(Place::Driver(seat)) = at else {
        return Err(NOT_DRIVER);
    };
    may(seat)?;
    match keys.locked(seat.veh) {
        Some(true) => {}
        Some(false) => return Err(NOT_LOCKED),
        None => return Err(UNREADABLE),
    }
    keys.set(seat.veh, false);
    keys.doors_unlocked(seat.veh);
    queue.unlocked(owner, seat, now);
    Ok(())
}

fn lock(
    keys: &impl Keys,
    queue: &mut Queue,
    at: Option<Place>,
    may: impl FnOnce(Seat) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let Some(Place::Driver(seat)) = at else {
        return Err(NOT_DRIVER);
    };
    may(seat)?;
    // Written even when the car reads as locked: a lock of the "needs keys"
    // bit alone is cleared by the game on a car that has run, so both bits
    // are always set.
    keys.set(seat.veh, true);
    queue.drop_car(seat.veh);
    Ok(())
}

/// `car.key_locked()`: nil when we are not in a car, or the game cannot say.
pub fn locked(m: &Mod) -> Option<bool> {
    read(&Live(m), place(m))
}

/// `car.unlock_keys()`: true, or false and why.
pub fn unlock_keys(m: &Mod, v: Option<&View>, owner: &str) -> Result<(), &'static str> {
    let racing = crate::race::current_lock().is_some();
    let at = place(m);
    let ours = |seat| may(m, v, racing, seat);
    unlock(&Live(m), &mut queue(), at, ours, owner, Instant::now())
}

/// `car.lock_keys()`: true, or false and why.
pub fn lock_keys(m: &Mod, v: Option<&View>) -> Result<(), &'static str> {
    let racing = crate::race::current_lock().is_some();
    let at = place(m);
    let ours = |seat| may(m, v, racing, seat);
    lock(&Live(m), &mut queue(), at, ours)
}

/// A resource stopped or failed to start: its pending clears go.
pub fn release(owner: &str) {
    queue().release(owner);
}

/// Every frame. Free when nothing is pending.
pub fn tick(m: &Mod) {
    tick_at(m, Instant::now());
}

fn tick_at(m: &Mod, now: Instant) {
    let due = {
        let mut q = queue();
        if q.0.is_empty() {
            return;
        }
        let Some(at) = place(m) else { return };
        let driving = match at {
            Place::Driver(seat) => Some(seat),
            _ => None,
        };
        q.due(driving, now)
    };
    let keys = Live(m);
    for veh in due {
        // Only a car the game says is locked is cleared.
        if keys.locked(veh) == Some(true) {
            keys.set(veh, false);
        }
    }
}

/// The tick, as of `now`.
#[cfg(test)]
pub(crate) fn tick_for_test(m: &Mod, now: Instant) {
    tick_at(m, now);
}

/// Whether `owner` has a clear still to come.
#[cfg(test)]
pub(crate) fn pending(owner: &str) -> usize {
    queue().0.iter().filter(|p| p.owner == owner).count()
}

/// The queue is one list for the whole client: a test that fills it holds this.
#[cfg(test)]
pub(crate) fn serial_for_test() -> std::sync::MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Puts `owner`'s clears for the car at `seat` in the queue, as an unlock would.
#[cfg(test)]
pub(crate) fn queue_for_test(owner: &str) {
    let seat = Seat {
        ped: Guid { low: 100, high: 1 },
        veh: Guid { low: 7, high: 1 },
    };
    queue().unlocked(owner, seat, Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn g(n: u64) -> Guid {
        Guid { low: n, high: 1 }
    }

    fn seat(n: u64) -> Seat {
        Seat {
            ped: g(100),
            veh: g(n),
        }
    }

    /// Cars that remember their key lock, and what was asked of the game.
    #[derive(Default)]
    struct Fake {
        /// (car, key-locked)
        cars: RefCell<Vec<(Guid, bool)>>,
        log: RefCell<Vec<String>>,
        unreadable: bool,
    }

    impl Fake {
        fn with(cars: &[(u64, bool)]) -> Self {
            Fake {
                cars: RefCell::new(cars.iter().map(|&(n, on)| (g(n), on)).collect()),
                ..Fake::default()
            }
        }
        fn said(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.borrow_mut())
        }
        fn is_locked(&self, n: u64) -> bool {
            self.cars.borrow().iter().find(|c| c.0 == g(n)).unwrap().1
        }
    }

    impl Keys for Fake {
        fn locked(&self, veh: Guid) -> Option<bool> {
            if self.unreadable {
                return None;
            }
            self.cars.borrow().iter().find(|c| c.0 == veh).map(|c| c.1)
        }
        fn set(&self, veh: Guid, locked: bool) {
            self.log
                .borrow_mut()
                .push(format!("set {} {locked}", veh.low));
            if let Some(c) = self.cars.borrow_mut().iter_mut().find(|c| c.0 == veh) {
                c.1 = locked;
            }
        }
        fn doors_unlocked(&self, veh: Guid) {
            self.log.borrow_mut().push(format!("doors {}", veh.low));
        }
    }

    fn driver(n: u64) -> Option<Place> {
        Some(Place::Driver(seat(n)))
    }

    /// The car is ours to change.
    fn ok(_: Seat) -> Result<(), &'static str> {
        Ok(())
    }

    #[test]
    fn a_read_answers_for_any_seat_and_nil_on_foot() {
        let car = Fake::with(&[(7, true), (8, false)]);
        assert_eq!(read(&car, driver(7)), Some(true));
        assert_eq!(read(&car, Some(Place::Passenger(g(7)))), Some(true));
        assert_eq!(read(&car, Some(Place::Passenger(g(8)))), Some(false));
        assert_eq!(read(&car, Some(Place::OnFoot)), None);
        assert_eq!(read(&car, None), None, "unreadable");
        assert_eq!(
            read(
                &Fake {
                    unreadable: true,
                    ..Fake::default()
                },
                driver(7)
            ),
            None
        );
        assert!(car.said().is_empty(), "a read writes nothing");
    }

    #[test]
    fn an_unlock_clears_both_bits_and_the_doors_then_again_at_one_and_four_seconds() {
        let car = Fake::with(&[(7, true)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        assert_eq!(unlock(&car, &mut q, driver(7), ok, "shop", t0), Ok(()));
        assert_eq!(car.said(), ["set 7 false", "doors 7"]);
        assert!(!car.is_locked(7));
        let mine = Some(seat(7));
        assert!(
            q.due(mine, t0 + Duration::from_millis(900)).is_empty(),
            "not yet"
        );
        assert_eq!(q.due(mine, t0 + Duration::from_secs(1)), [g(7)]);
        assert!(
            q.due(mine, t0 + Duration::from_secs(3)).is_empty(),
            "the first is spent"
        );
        assert_eq!(q.due(mine, t0 + Duration::from_secs(4)), [g(7)]);
        assert!(q.0.is_empty());
        assert!(q.due(mine, t0 + Duration::from_secs(60)).is_empty());
    }

    #[test]
    fn a_late_tick_clears_the_car_once() {
        let car = Fake::with(&[(7, true)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        unlock(&car, &mut q, driver(7), ok, "shop", t0).unwrap();
        assert_eq!(
            q.due(Some(seat(7)), t0 + Duration::from_secs(30)),
            [g(7)],
            "both due, one clear"
        );
        assert!(q.0.is_empty());
    }

    #[test]
    fn an_unlock_is_refused_off_the_driver_seat_and_on_a_car_that_is_not_locked() {
        let car = Fake::with(&[(7, true), (8, false)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        for at in [None, Some(Place::OnFoot), Some(Place::Passenger(g(7)))] {
            assert_eq!(
                unlock(&car, &mut q, at, ok, "shop", t0),
                Err("Not in the driver's seat.")
            );
        }
        assert_eq!(
            unlock(&car, &mut q, driver(8), ok, "shop", t0),
            Err("The car is not key-locked.")
        );
        let blind = Fake {
            unreadable: true,
            ..Fake::default()
        };
        assert_eq!(
            unlock(&blind, &mut q, driver(7), ok, "shop", t0),
            Err("The key lock cannot be read.")
        );
        assert!(
            car.said().is_empty() && blind.said().is_empty(),
            "nothing written"
        );
        assert!(car.is_locked(7), "the passenger's car is as it was");
        assert!(q.0.is_empty(), "nothing queued");
    }

    #[test]
    fn an_unlock_every_frame_writes_once() {
        let car = Fake::with(&[(7, true)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        let results: Vec<_> = (0..120)
            .map(|frame| {
                unlock(
                    &car,
                    &mut q,
                    driver(7),
                    ok,
                    "shop",
                    t0 + Duration::from_millis(frame * 8),
                )
            })
            .collect();
        assert_eq!(results[0], Ok(()));
        assert!(
            results[1..]
                .iter()
                .all(|r| *r == Err("The car is not key-locked."))
        );
        assert_eq!(car.said(), ["set 7 false", "doors 7"]);
        assert_eq!(q.0.len(), 2, "two clears, however often it is asked");
    }

    #[test]
    fn a_lock_sets_both_bits_from_the_driver_seat_even_when_already_locked() {
        let car = Fake::with(&[(7, false), (8, true)]);
        let mut q = Queue::default();
        assert_eq!(lock(&car, &mut q, driver(7), ok), Ok(()));
        assert_eq!(car.said(), ["set 7 true"]);
        assert!(car.is_locked(7));
        assert_eq!(lock(&car, &mut q, driver(8), ok), Ok(()), "already locked");
        assert_eq!(
            car.said(),
            ["set 8 true"],
            "written again: one bit alone may be cleared by the game"
        );
    }

    #[test]
    fn a_lock_is_refused_off_the_driver_seat_and_writes_nothing() {
        let car = Fake::with(&[(7, false)]);
        let mut q = Queue::default();
        for at in [None, Some(Place::OnFoot), Some(Place::Passenger(g(7)))] {
            assert_eq!(lock(&car, &mut q, at, ok), Err("Not in the driver's seat."));
        }
        assert!(car.said().is_empty());
        assert!(!car.is_locked(7));
    }

    #[test]
    fn a_car_that_is_not_ours_to_change_is_refused_and_nothing_is_written() {
        let car = Fake::with(&[(7, true), (8, false)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        let refused = |seat: Seat| {
            assert_eq!(seat, self::seat(7), "asked of the seat we drive from");
            Err("A race has the car.")
        };
        assert_eq!(
            unlock(&car, &mut q, driver(7), refused, "shop", t0),
            Err("A race has the car.")
        );
        let refused = |_| Err("A race has the car.");
        assert_eq!(lock(&car, &mut q, driver(8), refused), Err("A race has the car."));
        assert!(car.said().is_empty(), "nothing written");
        assert!(car.is_locked(7) && !car.is_locked(8));
        assert!(q.0.is_empty(), "nothing queued");
        // A passenger is told they are not the driver: the rules are not asked.
        let never = |_| -> Result<(), &'static str> { panic!("asked of a passenger") };
        let passenger = Some(Place::Passenger(g(7)));
        assert_eq!(unlock(&car, &mut q, passenger, never, "shop", t0), Err(NOT_DRIVER));
        assert_eq!(lock(&car, &mut q, passenger, never), Err(NOT_DRIVER));
    }

    #[test]
    fn a_lock_after_an_unlock_drops_the_clears_for_that_car_only() {
        let car = Fake::with(&[(7, true), (8, true)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        unlock(&car, &mut q, driver(7), ok, "shop", t0).unwrap();
        // Another car's clears (a seat we have since left is dropped at the
        // tick, so put it in the queue by hand).
        q.0.push(Pending {
            owner: "shop".into(),
            seat: seat(8),
            due: t0 + Duration::from_secs(1),
        });
        lock(&car, &mut q, driver(7), ok).unwrap();
        assert_eq!(q.0.len(), 1);
        assert_eq!(q.0[0].seat.veh, g(8), "the other car's clear stays");
        // Held to the end: nothing clears car 7 and the lock stands.
        assert!(
            q.due(Some(seat(7)), t0 + Duration::from_secs(10))
                .is_empty()
        );
        assert!(car.is_locked(7));
    }

    #[test]
    fn a_second_unlock_replaces_the_first_ones_clears() {
        let car = Fake::with(&[(7, true)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        unlock(&car, &mut q, driver(7), ok, "shop", t0).unwrap();
        // The game locked it again; the script unlocks a second later.
        car.set(g(7), true);
        unlock(&car, &mut q, driver(7), ok, "shop", t0 + Duration::from_secs(2)).unwrap();
        assert_eq!(q.0.len(), 2);
        assert!(
            q.0.iter().all(|p| p.due >= t0 + Duration::from_secs(3)),
            "the first unlock's clears are gone"
        );
    }

    #[test]
    fn clears_end_when_the_seat_is_left_or_the_character_changes() {
        let car = Fake::with(&[(7, true)]);
        let (mut q, t0) = (Queue::default(), Instant::now());
        unlock(&car, &mut q, driver(7), ok, "shop", t0).unwrap();
        let later = t0 + Duration::from_secs(5);
        assert!(q.due(None, later).is_empty(), "out of the car");
        assert!(q.0.is_empty());
        car.set(g(7), true);
        unlock(&car, &mut q, driver(7), ok, "shop", t0).unwrap();
        let other = Seat {
            ped: g(101),
            veh: g(7),
        };
        assert!(q.due(Some(other), later).is_empty(), "a new character");
        car.set(g(7), true);
        unlock(&car, &mut q, driver(7), ok, "shop", t0).unwrap();
        assert!(q.due(Some(seat(9)), later).is_empty(), "another car");
        assert!(q.0.is_empty());
    }

    #[test]
    fn a_resource_that_stops_takes_back_its_own_clears_only() {
        let (mut q, t0) = (Queue::default(), Instant::now());
        q.unlocked("shop", seat(7), t0);
        q.0.push(Pending {
            owner: "garage".into(),
            seat: seat(7),
            due: t0 + Duration::from_secs(1),
        });
        q.release("shop");
        assert_eq!(q.0.len(), 1);
        assert_eq!(q.0[0].owner, "garage");
        q.release("garage");
        assert!(q.0.is_empty());
        q.release("nobody");
    }
}
