//! `ped.set`: what a resource asks of the player's own character. Held
//! still, hurt-proof, or a different walking pace.
//!
//! A call only keeps the request ([`Asks`], per resource); nothing is sent
//! to the game from the script's side, so calling it every frame costs
//! nothing. The tick does the rest: it holds the character still once, holds
//! it again each second and right after a teleport (a teleport, a cutscene or
//! a new character can let it go), sets the pace on every tick (the game
//! reads it per frame, as `walk` sets it for the copies), and gives it back
//! when no resource asks for it any more, which includes a resource that
//! stops, fails to start, or a server that is left.
//!
//! Only what this set is given back. A character the game had already held
//! still is left as the game had it, and so is our own character while
//! [`crate::skin`] hides it (it holds it there itself). One whose undoing
//! failed is tried again until it works or the character is gone. A dead
//! character is not held. The invincible part is [`crate::god`]'s, not a
//! second copy: it is on while the `god` resource or any resource here wants
//! it.
//!
//! `walk` sets the same pace only on the copies of other players and on
//! traffic, never on our own character, so the two never meet.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, game, natives as n, script::entity};

/// The slowest and fastest pace `ped.set` takes (1 is the game's own). The
/// fastest is the game's ceiling for it, as `walk` knows; the slowest is the
/// card's own choice, not a number the game was seen to stop at. `walk` only
/// ever sends 1 to 1.15, so below 1 is not yet checked in the game.
pub const PACE_LEAST: f32 = 0.5;
pub const PACE_MOST: f32 = crate::walk::SPRINT_RATE_ENGINE_MAX;
/// How often the hold is made again on the same character.
const REFRESH: Duration = Duration::from_secs(1);

/// A pace a script gave: a number from [`PACE_LEAST`] to [`PACE_MOST`].
pub fn pace(v: f64) -> Option<f32> {
    let v = v as f32;
    (v.is_finite() && (PACE_LEAST..=PACE_MOST).contains(&v)).then_some(v)
}

/// One `ped.set` call: what it names, and nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Change {
    pub frozen: Option<bool>,
    pub invincible: Option<bool>,
    pub pace: Option<f32>,
}

/// What is wanted of the character, all resources together.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Want {
    pub frozen: bool,
    pub invincible: bool,
    /// None: the game's own pace.
    pub pace: Option<f32>,
}

#[derive(Default)]
struct Ask {
    want: Want,
    /// Which call last set the pace, so the latest of the resources wins.
    pace_at: u64,
}

/// What each resource asks, until it gives it back or stops.
#[derive(Default)]
pub struct Asks {
    by: BTreeMap<String, Ask>,
    calls: u64,
}

impl Asks {
    /// What `owner` named is now as asked; what it did not name stays.
    pub fn set(&mut self, owner: &str, c: Change) {
        self.calls += 1;
        let at = self.calls;
        let ask = self.by.entry(owner.to_owned()).or_default();
        if let Some(on) = c.frozen {
            ask.want.frozen = on;
        }
        if let Some(on) = c.invincible {
            ask.want.invincible = on;
        }
        if let Some(rate) = c.pace {
            // The game's own pace is nothing to hold.
            ask.want.pace = (rate != 1.0).then_some(rate);
            ask.pace_at = at;
        }
        if ask.want == Want::default() {
            self.by.remove(owner);
        }
    }

    /// `owner` asks for nothing now.
    pub fn forget(&mut self, owner: &str) {
        self.by.remove(owner);
    }

    pub fn clear(&mut self) {
        self.by.clear();
    }

    /// Held still or hurt-proof while any resource asks; of the paces, the
    /// one asked last.
    pub fn want(&self) -> Want {
        let last = self
            .by
            .values()
            .filter(|a| a.want.pace.is_some())
            .max_by_key(|a| a.pace_at);
        Want {
            frozen: self.by.values().any(|a| a.want.frozen),
            invincible: self.by.values().any(|a| a.want.invincible),
            pace: last.and_then(|a| a.want.pace),
        }
    }
}

/// What the flags need of the game.
trait Game {
    /// Whether `ped` is held still: None if it could not be read.
    fn frozen(&mut self, ped: Guid) -> Option<bool>;
    /// Holds it still or lets it go, and says whether the game took it.
    fn freeze(&mut self, ped: Guid, on: bool) -> bool;
    /// Whether it is on foot: None if it could not be read.
    fn on_foot(&mut self, ped: Guid) -> Option<bool>;
    /// Whether it is dead or dying (false if it could not be read).
    fn dead(&mut self, ped: Guid) -> bool;
    /// Whether it is our own character hidden by [`crate::skin`] while we
    /// play another: skin holds it still itself, so it is not let go.
    fn hidden(&mut self, ped: Guid) -> bool;
    /// Sets its pace and says whether the call worked.
    fn pace(&mut self, ped: Guid, rate: f32) -> bool;
    /// Whether it is still there: None if it could not be read.
    fn exists(&mut self, ped: Guid) -> Option<bool>;
    /// Whether a teleport has the character: it holds and lets go of it
    /// itself, so it is left alone meanwhile.
    fn moving(&mut self) -> bool;
}

/// The character held still.
struct Hold {
    ped: Guid,
    /// Whether this froze it: false while the game held it itself.
    ours: bool,
}

/// The character whose pace is set.
struct Paced {
    ped: Guid,
}

#[derive(Default)]
pub struct Flags {
    hold: Option<Hold>,
    /// When the character was last looked at for the hold; None: look now.
    looked: Option<Instant>,
    /// A teleport had the character at the last step.
    moving: bool,
    /// Characters held by this whose letting go hasn't worked yet.
    thaw: Vec<Guid>,
    paced: Option<Paced>,
    /// Characters given a pace whose giving back hasn't worked yet.
    level: Vec<Guid>,
}

impl Flags {
    fn step(
        &mut self,
        g: &mut impl Game,
        frozen: bool,
        pace: Option<f32>,
        ped: Option<Guid>,
        now: Instant,
    ) {
        let moving = g.moving();
        // A teleport just let go of the character: looked at again at once.
        if self.moving && !moving {
            self.looked = None;
        }
        self.moving = moving;
        self.hold_step(g, frozen, ped, now, moving);
        self.pace_step(g, pace, ped);
    }

    /// `h` is not held by this any more: let go of it if this held it,
    /// unless skin hides it (it holds our own character still itself).
    fn release(&mut self, g: &mut impl Game, h: Hold) {
        if h.ours && !g.hidden(h.ped) {
            self.thaw.push(h.ped);
        }
    }

    fn hold_step(
        &mut self,
        g: &mut impl Game,
        want: bool,
        ped: Option<Guid>,
        now: Instant,
        moving: bool,
    ) {
        // The last character is someone else's now, or it is off.
        if let Some(h) = self
            .hold
            .take_if(|h| !want || ped.is_some_and(|p| p != h.ped))
        {
            self.release(g, h);
            self.looked = None;
        }
        // A character back before its letting go worked: still ours.
        if want
            && self.hold.is_none()
            && let Some(p) = ped
            && let Some(i) = self.thaw.iter().position(|&t| t == p)
        {
            self.thaw.remove(i);
            self.hold = Some(Hold { ped: p, ours: true });
            self.looked = None;
        }
        if moving {
            return;
        }
        self.let_go(g);
        let (true, Some(ped)) = (want, ped) else {
            return;
        };
        if self
            .looked
            .is_some_and(|at| now.saturating_duration_since(at) < REFRESH)
        {
            return;
        }
        // On foot and alive only: a frozen character in a moving car is not
        // what is meant, and the car is not the character; a dead one is let
        // fall and come back, and held again after. Unreadable: it waits.
        let free_to_hold = match g.on_foot(ped) {
            Some(true) => Some(!g.dead(ped)),
            other => other,
        };
        match free_to_hold {
            Some(true) => match g.frozen(ped) {
                // Free, or set free by a teleport or the game: held again.
                Some(false) => {
                    if g.freeze(ped, true) {
                        self.hold = Some(Hold { ped, ours: true });
                        self.looked = Some(now);
                    }
                }
                // Held already: ours if we held it, else the game's own.
                Some(true) => {
                    self.hold.get_or_insert(Hold { ped, ours: false });
                    self.looked = Some(now);
                }
                // Unreadable for now: it waits, so it never takes what the
                // game held for its own.
                None => {}
            },
            Some(false) => {
                if let Some(h) = self.hold.take() {
                    self.release(g, h);
                    self.let_go(g);
                }
                self.looked = Some(now);
            }
            None => {}
        }
    }

    /// Lets go of the characters held by this that are still to be let
    /// go; one that is gone, or that skin hides now, is no longer asked
    /// anything.
    fn let_go(&mut self, g: &mut impl Game) {
        self.thaw
            .retain(|&p| !g.hidden(p) && g.exists(p) != Some(false) && !g.freeze(p, false));
    }

    /// The pace is a per-frame setting (`walk` sets it each frame on the
    /// copies too), so it is set on every step while asked: one call.
    fn pace_step(&mut self, g: &mut impl Game, want: Option<f32>, ped: Option<Guid>) {
        if let Some(p) = self
            .paced
            .take_if(|p| want.is_none() || ped.is_some_and(|x| x != p.ped))
        {
            self.level.push(p.ped);
        }
        self.level
            .retain(|&p| g.exists(p) != Some(false) && !g.pace(p, 1.0));
        let (Some(rate), Some(ped)) = (want, ped) else {
            return;
        };
        if g.pace(ped, rate) {
            // Set again: no giving back is left to do for it.
            self.level.retain(|&p| p != ped);
            self.paced = Some(Paced { ped });
        }
    }

    /// Whether anything is held or still to be given back.
    fn busy(&self) -> bool {
        self.hold.is_some()
            || self.paced.is_some()
            || !self.thaw.is_empty()
            || !self.level.is_empty()
    }

    pub fn tick(&mut self, m: &Mod, want: &Want) {
        if want.frozen || want.pace.is_some() || self.busy() {
            let (was, was_paced) = (self.hold.is_some(), self.paced.is_some());
            self.step(
                &mut Live(m),
                want.frozen,
                want.pace,
                game::player_ped(m),
                Instant::now(),
            );
            if was != self.hold.is_some() {
                m.log(&format!(
                    "ped.set: frozen {}",
                    if was { "off" } else { "on" }
                ));
            }
            if was_paced != self.paced.is_some() {
                m.log(&format!(
                    "ped.set: move {}",
                    if was_paced { "off" } else { "on" }
                ));
            }
        }
    }

    /// Nothing is asked now (the resources stopped, or the game is being
    /// left): given back now, and tried again on later ticks if that failed.
    pub fn clear(&mut self, m: &Mod) {
        self.step(&mut Live(m), false, None, None, Instant::now());
    }
}

struct Live<'a>(&'a Mod);

impl Game for Live<'_> {
    fn frozen(&mut self, ped: Guid) -> Option<bool> {
        entity::is_entity_frozen(self.0, ped)
    }
    fn freeze(&mut self, ped: Guid, on: bool) -> bool {
        self.0
            .call(n::FREEZE_ENTITY_POSITION, &Args::new().guid(ped).bool(on))
            .is_some()
            && entity::is_entity_frozen(self.0, ped) == Some(on)
    }
    fn on_foot(&mut self, ped: Guid) -> Option<bool> {
        game::in_any_vehicle(self.0, ped).map(|in_car| !in_car)
    }
    fn dead(&mut self, ped: Guid) -> bool {
        crate::world::is_dead(self.0, ped)
    }
    fn hidden(&mut self, ped: Guid) -> bool {
        crate::skin::hides(self.0, ped)
    }
    fn pace(&mut self, ped: Guid, rate: f32) -> bool {
        self.0
            .call(
                n::SET_PED_MOVE_RATE_OVERRIDE,
                &Args::new().guid(ped).float(rate),
            )
            .is_some()
    }
    fn exists(&mut self, ped: Guid) -> Option<bool> {
        crate::world::existence(self.0, ped)
    }
    fn moving(&mut self) -> bool {
        crate::tp::busy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};

    const A: Guid = Guid { low: 1, high: 2 };
    const B: Guid = Guid { low: 3, high: 4 };

    /// A game of characters: who is held still and who walks at what pace,
    /// who is in a car, who is gone, and calls that fail for now.
    #[derive(Default)]
    struct Fake {
        held: BTreeSet<u64>,
        paces: BTreeMap<u64, f32>,
        in_car: BTreeSet<u64>,
        dead: BTreeSet<u64>,
        /// Hidden by skin: our own character while we play another.
        hidden: BTreeSet<u64>,
        gone: BTreeSet<u64>,
        failing: bool,
        unreadable: bool,
        moving: bool,
        freezes: usize,
        paces_set: usize,
    }

    impl Game for Fake {
        fn frozen(&mut self, ped: Guid) -> Option<bool> {
            (!self.unreadable).then(|| self.held.contains(&ped.low))
        }
        fn freeze(&mut self, ped: Guid, on: bool) -> bool {
            if self.failing {
                return false;
            }
            self.freezes += 1;
            if on {
                self.held.insert(ped.low);
            } else {
                self.held.remove(&ped.low);
            }
            true
        }
        fn on_foot(&mut self, ped: Guid) -> Option<bool> {
            (!self.unreadable).then(|| !self.in_car.contains(&ped.low))
        }
        fn dead(&mut self, ped: Guid) -> bool {
            self.dead.contains(&ped.low)
        }
        fn hidden(&mut self, ped: Guid) -> bool {
            self.hidden.contains(&ped.low)
        }
        fn pace(&mut self, ped: Guid, rate: f32) -> bool {
            if self.failing {
                return false;
            }
            self.paces_set += 1;
            self.paces.insert(ped.low, rate);
            true
        }
        fn exists(&mut self, ped: Guid) -> Option<bool> {
            (!self.failing).then(|| !self.gone.contains(&ped.low))
        }
        fn moving(&mut self) -> bool {
            self.moving
        }
    }

    impl Fake {
        fn pace_of(&self, ped: Guid) -> f32 {
            self.paces.get(&ped.low).copied().unwrap_or(1.0)
        }
    }

    fn change(frozen: Option<bool>, invincible: Option<bool>, pace: Option<f32>) -> Change {
        Change {
            frozen,
            invincible,
            pace,
        }
    }

    #[test]
    fn a_pace_is_in_range_and_a_number() {
        assert_eq!(pace(0.5), Some(0.5));
        assert_eq!(pace(1.0), Some(1.0));
        assert_eq!(pace(1.15), Some(1.15));
        for bad in [
            0.49,
            1.16,
            0.0,
            -1.0,
            100.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(pace(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_call_changes_only_what_it_names() {
        let mut a = Asks::default();
        a.set("cuffs", change(Some(true), None, None));
        a.set("cuffs", change(None, Some(true), Some(0.7)));
        assert_eq!(
            a.want(),
            Want {
                frozen: true,
                invincible: true,
                pace: Some(0.7)
            }
        );
        a.set("cuffs", change(Some(false), None, None));
        assert_eq!(
            a.want(),
            Want {
                frozen: false,
                invincible: true,
                pace: Some(0.7)
            }
        );
        // The game's own pace is nothing to hold; an empty ask leaves no row.
        a.set("cuffs", change(None, Some(false), Some(1.0)));
        assert_eq!(a.want(), Want::default());
        assert!(a.by.is_empty());
    }

    #[test]
    fn it_is_wanted_while_any_resource_asks_and_the_last_pace_wins() {
        let mut a = Asks::default();
        a.set("cuffs", change(Some(true), Some(true), Some(0.6)));
        a.set("zone", change(None, Some(true), Some(1.1)));
        assert_eq!(
            a.want(),
            Want {
                frozen: true,
                invincible: true,
                pace: Some(1.1)
            }
        );
        // The one that asked the pace last gives it back: the other's shows.
        a.set("zone", change(None, None, Some(1.0)));
        assert_eq!(a.want().pace, Some(0.6));
        a.forget("cuffs");
        assert_eq!(
            a.want(),
            Want {
                frozen: false,
                invincible: true,
                pace: None
            }
        );
        a.forget("zone");
        assert_eq!(a.want(), Want::default());
        a.set("zone", change(Some(true), None, None));
        a.clear();
        assert_eq!(a.want(), Want::default());
    }

    #[test]
    fn it_is_held_and_given_back_and_set_again_each_second() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, false, None, Some(A), t);
        assert_eq!(game.freezes, 0, "nothing until asked");
        f.step(&mut game, true, None, Some(A), t);
        assert!(game.held.contains(&A.low));
        f.step(
            &mut game,
            true,
            None,
            Some(A),
            t + Duration::from_millis(500),
        );
        assert_eq!(game.freezes, 1, "once, not every frame");
        // A teleport let it go: held again at the next look.
        game.held.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH);
        assert!(game.held.contains(&A.low));
        f.step(&mut game, false, None, Some(A), t + REFRESH);
        assert!(!game.held.contains(&A.low));
        let freezes = game.freezes;
        f.step(&mut game, false, None, Some(A), t + REFRESH * 2);
        assert_eq!(game.freezes, freezes, "given back once");
        assert!(!f.busy());
    }

    #[test]
    fn a_new_character_gets_it_and_the_last_one_is_let_go() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, Some(0.6), Some(A), t);
        f.step(&mut game, true, Some(0.6), None, t);
        assert!(game.held.contains(&A.low), "no character for now: it stays");
        f.step(&mut game, true, Some(0.6), Some(B), t);
        assert!(!game.held.contains(&A.low) && game.held.contains(&B.low));
        assert_eq!((game.pace_of(A), game.pace_of(B)), (1.0, 0.6));
        f.step(&mut game, false, None, None, t);
        assert!(
            !game.held.contains(&B.low),
            "off even with no character in view"
        );
        assert_eq!(game.pace_of(B), 1.0);
        assert!(!f.busy());
    }

    #[test]
    fn a_failed_letting_go_is_tried_again_until_it_works_or_the_character_is_gone() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, Some(0.8), Some(A), t);
        // A switch while the game's calls fail: A is not forgotten.
        game.failing = true;
        f.step(&mut game, true, Some(0.8), Some(B), t);
        assert!(game.held.contains(&A.low));
        assert_eq!(game.pace_of(A), 0.8);
        assert!(f.busy());
        game.failing = false;
        f.step(&mut game, true, Some(0.8), Some(B), t);
        assert!(!game.held.contains(&A.low) && game.held.contains(&B.low));
        assert_eq!(game.pace_of(A), 1.0);
        // Off while failing, then B is gone: nothing more is asked of it.
        game.failing = true;
        f.step(&mut game, false, None, Some(B), t);
        assert!(game.held.contains(&B.low) && f.busy());
        game.failing = false;
        game.gone.insert(B.low);
        let (freezes, paces) = (game.freezes, game.paces_set);
        f.step(&mut game, false, None, None, t);
        assert_eq!((game.freezes, game.paces_set), (freezes, paces));
        assert!(!f.busy());
    }

    #[test]
    fn it_is_given_back_when_the_resource_is_gone_whatever_the_character() {
        // The stop of a resource: asks are empty, no character in view.
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, Some(1.1), Some(A), t);
        f.step(&mut game, false, None, None, t);
        assert!(game.held.is_empty());
        assert_eq!(game.pace_of(A), 1.0);
        assert!(!f.busy());
    }

    #[test]
    fn what_the_game_held_itself_is_left_as_it_was() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        game.held.insert(A.low);
        f.step(&mut game, true, None, Some(A), t);
        assert_eq!(game.freezes, 0, "already held by the game");
        f.step(&mut game, false, None, Some(A), t);
        assert_eq!(game.freezes, 0, "and not let go");
        assert!(game.held.contains(&A.low));
        // The game's hold ends while it is asked: it takes over, then gives back.
        f.step(&mut game, true, None, Some(A), t);
        game.held.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH);
        assert!(game.held.contains(&A.low));
        f.step(&mut game, false, None, Some(A), t + REFRESH);
        assert!(!game.held.contains(&A.low));
    }

    #[test]
    fn an_unreadable_character_waits_until_the_game_can_say() {
        let mut game = Fake {
            unreadable: true,
            ..Fake::default()
        };
        let (mut f, t) = (Flags::default(), Instant::now());
        f.step(&mut game, true, None, Some(A), t);
        assert_eq!(game.freezes, 0, "not taken while it can't be read");
        game.unreadable = false;
        f.step(&mut game, true, None, Some(A), t);
        assert!(game.held.contains(&A.low));
        // Held by the game but unreadable at first: never taken.
        let mut game = Fake {
            unreadable: true,
            ..Fake::default()
        };
        game.held.insert(B.low);
        let mut f = Flags::default();
        f.step(&mut game, true, None, Some(B), t);
        game.unreadable = false;
        f.step(&mut game, true, None, Some(B), t);
        f.step(&mut game, false, None, Some(B), t);
        assert_eq!(game.freezes, 0);
        assert!(game.held.contains(&B.low));
    }

    #[test]
    fn a_character_in_a_car_is_not_held_and_is_let_go_when_it_gets_in() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        game.in_car.insert(A.low);
        f.step(&mut game, true, None, Some(A), t);
        assert!(game.held.is_empty(), "the car is not the character");
        game.in_car.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH);
        assert!(game.held.contains(&A.low));
        game.in_car.insert(A.low);
        f.step(&mut game, true, None, Some(A), t + REFRESH * 2);
        assert!(game.held.is_empty(), "let go in the car");
        game.in_car.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH * 3);
        assert!(game.held.contains(&A.low), "held again on foot");
    }

    #[test]
    fn a_teleport_is_left_alone_and_the_hold_is_made_again_after() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, None, Some(A), t);
        // The teleport holds and lets go of the character itself.
        game.moving = true;
        game.held.insert(A.low);
        let freezes = game.freezes;
        f.step(&mut game, true, None, Some(A), t + REFRESH);
        assert_eq!(game.freezes, freezes, "not touched during the move");
        game.held.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH * 2);
        assert_eq!(game.freezes, freezes);
        // Asked off during the move: the letting go waits for its end.
        f.step(&mut game, false, None, Some(A), t + REFRESH * 2);
        assert_eq!(game.freezes, freezes);
        assert!(f.busy());
        game.held.insert(A.low);
        game.moving = false;
        f.step(&mut game, false, None, Some(A), t + REFRESH * 3);
        assert!(!game.held.contains(&A.low));
        assert!(!f.busy());
    }

    #[test]
    fn a_character_back_before_its_letting_go_worked_keeps_it() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, None, Some(A), t);
        game.failing = true;
        f.step(&mut game, true, None, Some(B), t);
        // Back to A while its letting go is still waiting.
        f.step(&mut game, true, None, Some(A), t);
        game.failing = false;
        for later in [t, t + REFRESH, t + REFRESH * 2] {
            f.step(&mut game, true, None, Some(A), later);
            assert!(game.held.contains(&A.low));
        }
        f.step(&mut game, false, None, Some(A), t + REFRESH * 2);
        assert!(!game.held.contains(&A.low), "and A is let go when off");
    }

    #[test]
    fn the_pace_is_set_on_every_step_while_asked() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, false, Some(0.6), Some(A), t);
        assert_eq!(game.pace_of(A), 0.6);
        // A per-frame setting: the game is told again on every step.
        game.paces.clear();
        f.step(
            &mut game,
            false,
            Some(0.6),
            Some(A),
            t + Duration::from_millis(16),
        );
        assert_eq!(game.pace_of(A), 0.6);
        assert_eq!(game.paces_set, 2, "once per step, one call");
        f.step(
            &mut game,
            false,
            Some(0.9),
            Some(A),
            t + Duration::from_millis(32),
        );
        assert_eq!(game.pace_of(A), 0.9, "a new pace is set at once");
        assert_eq!(game.paces_set, 3);
        f.step(&mut game, false, None, Some(A), t + REFRESH);
        assert_eq!(game.pace_of(A), 1.0);
        assert!(!f.busy());
        let paces = game.paces_set;
        f.step(&mut game, false, None, Some(A), t + REFRESH * 2);
        assert_eq!(game.paces_set, paces, "given back once");
    }

    #[test]
    fn a_pace_that_failed_is_tried_again_and_a_character_back_is_not_given_back() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        game.failing = true;
        f.step(&mut game, false, Some(0.6), Some(A), t);
        assert!(!f.busy(), "nothing was set: nothing to give back");
        game.failing = false;
        f.step(&mut game, false, Some(0.6), Some(A), t);
        assert_eq!(game.pace_of(A), 0.6);
        // A switch while failing: A keeps its pace until it can be given back.
        game.failing = true;
        f.step(&mut game, false, Some(0.6), Some(B), t);
        assert_eq!(game.pace_of(A), 0.6);
        // Back to A first: it is given back, then set again at once.
        f.step(&mut game, false, Some(0.6), Some(A), t);
        game.failing = false;
        f.step(&mut game, false, Some(0.6), Some(A), t);
        assert_eq!(game.pace_of(A), 0.6);
        assert!(f.level.is_empty());
    }

    #[test]
    fn our_own_character_hidden_by_skin_is_not_let_go() {
        // Held on foot as A; skin.set moves us into B and hides A, holding
        // it still itself so it does not fall through the ground.
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, None, Some(A), t);
        assert!(game.held.contains(&A.low));
        let freezes = game.freezes;
        game.hidden.insert(A.low);
        f.step(&mut game, true, None, Some(B), t);
        assert!(game.held.contains(&A.low), "A stays as skin holds it");
        assert!(game.held.contains(&B.low), "and B is held now");
        assert_eq!(game.freezes, freezes + 1, "no letting go of A");
        assert!(f.thaw.is_empty());
        // Nor when it is asked off while A is hidden.
        f.step(&mut game, false, None, Some(B), t + REFRESH);
        assert!(game.held.contains(&A.low) && !game.held.contains(&B.low));
        // A switch in a failing moment left A to let go, then skin hid it:
        // it is dropped, not let go later.
        let (mut f, mut game) = (Flags::default(), Fake::default());
        f.step(&mut game, true, None, Some(A), t);
        game.failing = true;
        f.step(&mut game, true, None, Some(B), t);
        game.failing = false;
        game.hidden.insert(A.low);
        f.step(&mut game, true, None, Some(B), t + REFRESH);
        assert!(game.held.contains(&A.low) && f.thaw.is_empty());
    }

    #[test]
    fn a_dead_character_is_let_go_and_held_again_when_it_is_back() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        game.dead.insert(A.low);
        f.step(&mut game, true, None, Some(A), t);
        assert!(game.held.is_empty(), "not held while dead");
        game.dead.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH);
        assert!(game.held.contains(&A.low));
        game.dead.insert(A.low);
        f.step(&mut game, true, None, Some(A), t + REFRESH * 2);
        assert!(game.held.is_empty(), "let go when it dies");
        game.dead.clear();
        f.step(&mut game, true, None, Some(A), t + REFRESH * 3);
        assert!(game.held.contains(&A.low), "held again when back");
    }

    #[test]
    fn the_hold_is_looked_at_again_on_the_first_step_after_a_teleport() {
        let (mut f, mut game, t) = (Flags::default(), Fake::default(), Instant::now());
        f.step(&mut game, true, None, Some(A), t);
        game.moving = true;
        f.step(
            &mut game,
            true,
            None,
            Some(A),
            t + Duration::from_millis(100),
        );
        // The teleport let it go at its end; no waiting out the second.
        game.held.clear();
        game.moving = false;
        f.step(
            &mut game,
            true,
            None,
            Some(A),
            t + Duration::from_millis(200),
        );
        assert!(game.held.contains(&A.low));
    }
}
