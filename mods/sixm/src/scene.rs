//! Cutscenes are watched alone. In story mode, while the game shows one (its
//! own camera is off the screen, or the screen is faded out), the server keeps
//! us in a zone of our own: no one else's character or car is in it, and ours
//! is in no one else's. Two players froze together at a mission's failure
//! cutscene (2026-12-08), which this is meant to keep apart.

use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Mod, natives as n};
use larp_net::Client;

use crate::{story, world};

/// How long the game has to be back to normal before we are.
const BACK: Duration = Duration::from_secs(5);

pub(crate) fn scene_age() -> Option<Duration> {
    SCENE.lock().unwrap_or_else(PoisonError::into_inner).grace.clear.map(|at| at.elapsed())
}

fn hold(age: Option<Duration>) -> bool {
    age.is_some_and(|t| t < Duration::from_secs(10))
}

pub(crate) fn hold_cars() -> bool {
    let s = SCENE.lock().unwrap_or_else(PoisonError::into_inner);
    !s.grace.ready(Instant::now())
}

#[test]
fn car_hold_outlasts_zone() {
    assert!(!hold(None));
    assert!(hold(Some(Duration::ZERO)));
    assert!(hold(Some(BACK)));
    assert!(hold(Some(Duration::from_millis(9999))));
    assert!(!hold(Some(Duration::from_secs(10))));
}

#[derive(Default)]
struct Grace { last: Option<Instant>, clear: Option<Instant> }
impl Grace {
    fn fresh(&self, now: Instant) -> bool {
        self.last.is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(1))
    }
    fn observe(&mut self, now: Instant, clear: bool) -> bool {
        let reset = !self.fresh(now) || !clear;
        if reset { self.clear = None; }
        if clear { self.clear.get_or_insert(now); }
        self.last = Some(now);
        reset
    }
    fn ready(&self, now: Instant) -> bool {
        self.fresh(now) && self.clear.is_some_and(|at| !hold(Some(now.saturating_duration_since(at))))
    }
}

#[test]
fn a_long_tick_and_reconnect_need_ten_verified_seconds() {
    let mut g = Grace::default();
    let at = |s| Instant::now() + Duration::from_secs(s);
    let base = at(0);
    let t = |s| base + Duration::from_secs(s);
    g.observe(base,false);
    for n in 20..30 { g.observe(t(n),true); assert!(!g.ready(t(n))); }
    g.observe(t(30),true);
    assert!(g.ready(t(30)));
    assert!(!g.ready(t(32)));
    g.observe(t(32),true);
    assert!(!g.ready(t(32)));
    assert!(!Grace::default().ready(t(32)));
}

#[derive(Default)]
struct Scene {
    alone: bool,
    grace: Grace,
    last_seen: Option<Instant>,
}

static SCENE: Mutex<Scene> = Mutex::new(Scene { alone: false, grace: Grace { last: None, clear: None }, last_seen: None });

/// A new connection starts with the others.
pub fn reset() {
    // A reconnect does not end the title's handover.
    *SCENE.lock().unwrap_or_else(PoisonError::into_inner) = Scene::default();
    crate::puppets::forget_requests();
}

fn is(m: &Mod, native: u64) -> Option<bool> {
    m.call(native, &Args::new()).map(|r| r.bool())
}

pub(crate) fn alone() -> bool {
    SCENE.lock().unwrap_or_else(PoisonError::into_inner).alone
}

pub fn tick(m: &Mod, client: &Client) {
    if !story::active(m) {
        return;
    }
    let faded = !world::screen_faded_in(m);
    let playing = is(m, n::IS_GAMEPLAY_CAM_RENDERING);
    let cinematic = is(m, n::IS_CINEMATIC_CAM_RENDERING);
    let watching = faded || (playing == Some(false) && cinematic == Some(false));
    let clear = !faded && (playing == Some(true) || cinematic == Some(true));
    let mut s = SCENE.lock().unwrap_or_else(PoisonError::into_inner);
    if s.grace.observe(Instant::now(),clear) { crate::puppets::forget_requests(); }
    if watching { s.last_seen = Some(Instant::now()); }
    let alone = s.last_seen.is_some_and(|at| at.elapsed() < BACK);
    if alone != s.alone {
        s.alone = alone;
        drop(s);
        crate::far_cars::clear(m);
        client.emit("sixm:scene", vec![alone.into()]);
        m.log(if alone { "scene: a cutscene; on our own" } else { "scene: over; back with the others" });
    }
}
