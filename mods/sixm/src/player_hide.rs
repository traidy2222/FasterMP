//! `NetworkConcealPlayer(id, on)`: another player's copy out of sight on this
//! screen only, for a server script that makes an admin invisible to others.
//! Nothing goes over the network: each game hides its own copy of that player.
//!
//! The wish is kept per player id, not per copy, because the game's copy of a
//! player is made again all the time (a respawn, a car, a zone change, back in
//! range) and each new one is seen until told otherwise. So the puppet tick
//! asks [`apply`] for every copy it steps, and a new copy is hidden the tick
//! it is bound. A driver's car goes with them: a car driving itself would give
//! them away. Their name and map marker are left out as well (see
//! [`wanted`]).
//!
//! Asked per resource, and given back when it stops or fails to start. The
//! game is told when the copy or its car changes, then once a second, as a
//! model swap or a respawn can undo it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, natives as n};

use crate::world;

const AGAIN: Duration = Duration::from_secs(1);
/// Players one resource may keep hidden: more than any server has players.
pub(crate) const MOST: usize = 256;

static ASKED: Mutex<BTreeMap<String, BTreeSet<u32>>> = Mutex::new(BTreeMap::new());
static TOLD: Mutex<BTreeMap<u32, Told>> = Mutex::new(BTreeMap::new());

fn asked() -> MutexGuard<'static, BTreeMap<String, BTreeSet<u32>>> {
    ASKED.lock().unwrap_or_else(PoisonError::into_inner)
}

fn told() -> MutexGuard<'static, BTreeMap<u32, Told>> {
    TOLD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the game was last told about one player: their copy, the car hidden
/// with them, and when.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Told {
    ped: Option<Guid>,
    car: Option<Guid>,
    at: Option<Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Do {
    Hide(Guid),
    Show(Guid),
}

/// What to tell the game for one player now. `ped` is their copy and `car`
/// the car they drive, as they are this tick.
fn plan(
    wish: bool,
    ped: Option<Guid>,
    car: Option<Guid>,
    was: &mut Option<Told>,
    now: Instant,
) -> Vec<Do> {
    let mut out = Vec::new();
    if !wish {
        // Given back: show what was hidden. The copy before this one was
        // taken away by the puppets, hidden on purpose: leave it be.
        if let Some(t) = was.take() {
            out.extend(t.ped.into_iter().chain(t.car).map(Do::Show));
        }
        return out;
    }
    let t = was.get_or_insert_with(Told::default);
    let due =
        t.at.is_none_or(|at| now.saturating_duration_since(at) >= AGAIN);
    if let Some(old) = t.car.filter(|&old| Some(old) != car) {
        out.push(Do::Show(old));
    }
    out.extend(ped.filter(|&g| due || t.ped != Some(g)).map(Do::Hide));
    out.extend(car.filter(|&g| due || t.car != Some(g)).map(Do::Hide));
    if out.iter().any(|d| matches!(d, Do::Hide(_))) {
        t.at = Some(now);
    }
    (t.ped, t.car) = (ped, car);
    out
}

/// `NetworkConcealPlayer(id, on)` from `owner`'s script. The same call again
/// keeps nothing more. Refused when `owner` already hides [`MOST`] others.
pub(crate) fn ask(owner: &str, id: u32, on: bool) -> Result<(), String> {
    let mut all = asked();
    if !on {
        if let Some(mine) = all.get_mut(owner) {
            mine.remove(&id);
            if mine.is_empty() {
                all.remove(owner);
            }
        }
        return Ok(());
    }
    let mine = all.entry(owner.to_owned()).or_default();
    if mine.len() >= MOST && !mine.contains(&id) {
        return Err(format!("at most {MOST} players hidden at once"));
    }
    mine.insert(id);
    Ok(())
}

/// `owner` stopped, or failed to start.
pub(crate) fn release(owner: &str) {
    asked().remove(owner);
}

/// Whether any resource asks for player `id` to be out of sight. The names
/// and map markers of those players are not drawn either: a name floating
/// where nobody stands would give them away.
pub(crate) fn wanted(id: u32) -> bool {
    asked().values().any(|mine| mine.contains(&id))
}

/// A new connection: ids mean other players now, and nothing is kept.
pub(crate) fn forget_connection() {
    asked().clear();
    told().clear();
}

/// Called with each player's copy as the puppets are stepped. Cheap when
/// nobody is hidden: two short locks.
pub(crate) fn apply(m: &Mod, id: u32, ped: Option<Guid>, car: Option<Guid>) {
    let wish = wanted(id);
    let now = Instant::now();
    let todo = {
        let mut all = told();
        if !wish && !all.contains_key(&id) {
            return;
        }
        let mut was = all.remove(&id);
        let todo = plan(wish, ped, car, &mut was, now);
        if let Some(t) = was {
            all.insert(id, t);
        }
        todo
    };
    for d in todo {
        match d {
            Do::Hide(g) => seen(m, g, false),
            // A body or car the puppets took away is theirs to show or not.
            Do::Show(g) => {
                if !crate::puppets::retired(g) && world::existence(m, g) != Some(false) {
                    seen(m, g, true);
                }
            }
        }
    }
}

fn seen(m: &Mod, g: Guid, on: bool) {
    m.call(
        n::SET_ENTITY_VISIBLE,
        &Args::new().guid(g).bool(on).bool(false),
    );
}

/// The tests, here and in `resources`, share the two lists above. Their ids
/// start at `FAR`, where no other test has a player.
#[cfg(test)]
pub(crate) static OWN_TESTS: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    const FAR: u32 = 4_000_000_000;
    const A: Guid = Guid { low: 1, high: 1 };
    const B: Guid = Guid { low: 2, high: 1 };
    const CAR: Guid = Guid { low: 3, high: 1 };
    const CAR2: Guid = Guid { low: 4, high: 1 };

    #[test]
    fn a_copy_made_again_is_hidden_at_once_not_in_a_second() {
        let (mut was, t) = (None, Instant::now());
        assert_eq!(plan(true, Some(A), None, &mut was, t), [Do::Hide(A)]);
        assert_eq!(plan(true, Some(A), None, &mut was, t), []);
        // A respawn, a car or a zone change: the game made another body.
        assert_eq!(plan(true, Some(B), None, &mut was, t), [Do::Hide(B)]);
        assert_eq!(plan(true, Some(B), None, &mut was, t), []);
    }

    #[test]
    fn the_game_is_told_again_each_second_and_no_oftener() {
        let (mut was, t) = (None, Instant::now());
        plan(true, Some(A), None, &mut was, t);
        assert_eq!(plan(true, Some(A), None, &mut was, t + AGAIN / 2), []);
        assert_eq!(
            plan(true, Some(A), None, &mut was, t + AGAIN),
            [Do::Hide(A)]
        );
        assert_eq!(plan(true, Some(A), None, &mut was, t + AGAIN), []);
    }

    #[test]
    fn a_copy_not_there_yet_is_hidden_when_it_comes() {
        let (mut was, t) = (None, Instant::now());
        assert_eq!(plan(true, None, None, &mut was, t), []);
        assert_eq!(plan(true, Some(A), None, &mut was, t), [Do::Hide(A)]);
        // Out of range and back in: gone for a while, then another body.
        assert_eq!(plan(true, None, None, &mut was, t), []);
        assert_eq!(plan(true, Some(B), None, &mut was, t), [Do::Hide(B)]);
    }

    #[test]
    fn a_drivers_car_is_hidden_with_them_and_shown_when_they_get_out() {
        let (mut was, t) = (None, Instant::now());
        assert_eq!(
            plan(true, Some(A), Some(CAR), &mut was, t),
            [Do::Hide(A), Do::Hide(CAR)]
        );
        assert_eq!(plan(true, Some(A), Some(CAR), &mut was, t), []);
        // Another car: the first one is given back, the second hidden.
        assert_eq!(
            plan(true, Some(A), Some(CAR2), &mut was, t),
            [Do::Show(CAR), Do::Hide(CAR2)]
        );
        assert_eq!(plan(true, Some(A), None, &mut was, t), [Do::Show(CAR2)]);
        assert_eq!(plan(true, Some(A), None, &mut was, t), []);
    }

    #[test]
    fn given_back_shows_the_copy_and_car_once() {
        let (mut was, t) = (None, Instant::now());
        plan(true, Some(A), Some(CAR), &mut was, t);
        assert_eq!(
            plan(false, Some(A), Some(CAR), &mut was, t),
            [Do::Show(A), Do::Show(CAR)]
        );
        assert_eq!(was, None);
        assert_eq!(plan(false, Some(A), Some(CAR), &mut was, t), []);
    }

    #[test]
    fn a_body_taken_away_is_not_shown_when_given_back() {
        let (mut was, t) = (None, Instant::now());
        plan(true, Some(A), None, &mut was, t);
        plan(true, Some(B), None, &mut was, t);
        // A was retired by the puppets, hidden on purpose: only B is shown.
        assert_eq!(plan(false, Some(B), None, &mut was, t), [Do::Show(B)]);
    }

    #[test]
    fn asking_again_keeps_nothing_more_and_a_resource_gives_back_its_own() {
        let _turn = OWN_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        forget_connection();
        for _ in 0..10_000 {
            ask("admin", FAR + 7, true).unwrap();
        }
        assert_eq!(asked().get("admin").map(BTreeSet::len), Some(1));
        ask("other", FAR + 7, true).unwrap();
        release("admin");
        assert!(wanted(FAR + 7), "another resource still asks");
        ask("other", FAR + 7, false).unwrap();
        assert!(!wanted(FAR + 7));
        assert!(
            asked().is_empty(),
            "nothing kept for a resource that asks for no one"
        );
        // Not asked at all: no record is made for it.
        ask("never", FAR + 9, false).unwrap();
        assert!(asked().is_empty());
    }

    #[test]
    fn one_resource_hides_a_limited_number() {
        let _turn = OWN_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        forget_connection();
        for id in FAR..FAR + MOST as u32 {
            ask("admin", id, true).unwrap();
        }
        assert!(ask("admin", FAR + MOST as u32, true).is_err());
        ask("admin", FAR, true).unwrap();
        ask("admin", FAR, false).unwrap();
        ask("admin", FAR + MOST as u32, true).unwrap();
        forget_connection();
        assert!(!wanted(FAR + MOST as u32));
    }
}
