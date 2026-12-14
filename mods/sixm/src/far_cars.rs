//! One retained entry per far copy, not per network id. All writers run on
//! the game tick. Only successful flag writes change the charged count.
use crate::world;
use larp_net::{EntityRef, View};
use larp_mod_api::{Args, Guid, Mod, Vector3, game, natives as n};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const LIMIT: usize = 12;
const CHOOSE: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_secs(1);
const HOLD: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Tier { Player, Driven, Traffic }

struct CopyState {
    car: Guid,
    model: u64,
    tier: Tier,
    binding: (EntityRef, u32),
    distance: f32,
    moved: Instant,
    fresh_motion: bool,
    on: bool,
    releasing: bool,
    retry: Option<Instant>,
    selected: bool,
}

impl CopyState {
    fn eligible(&self, now: Instant) -> bool {
        !self.releasing && self.distance.is_finite() && if self.on {
            self.distance >= 90. && now.saturating_duration_since(self.moved) < HOLD
        } else {
            self.distance > 110. && self.fresh_motion
                && now.saturating_duration_since(self.moved) <= Duration::from_millis(250)
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.retry.is_none_or(|until| now >= until)
    }

    fn result(&mut self, now: Instant, want: bool, ok: bool) {
        if ok {
            self.on = want;
            self.retry = None;
        } else {
            self.retry = Some(now + RETRY);
        }
    }

    fn switch(&mut self, m: &Mod, now: Instant, want: bool) {
        if self.on == want || !self.due(now) { return; }
        if !crate::story::free(m) && !crate::puppets::story_car(m,self.car) {
            self.on = false;
            self.releasing = true;
            return;
        }
        match world::existence(m, self.car) {
            Some(false) => { self.on = false; self.releasing = true; return; }
            None => { self.result(now, want, false); return; }
            Some(true) => {}
        }
        match world::model_of(m, self.car) {
            Some(model) if model != 0 && model != self.model => {
                // Not the original entity: never write to its replacement.
                self.on = false;
                self.releasing = true;
                return;
            }
            Some(model) if model == self.model => {}
            _ => { self.result(now, want, false); return; }
        }
        if want && crate::drive::local_driver_now(m, self.car) != Some(false) { return; }
        let ok = m.call(n::SET_ENTITY_LOAD_COLLISION_FLAG, &Args::new().guid(self.car).bool(want)).is_some();
        self.result(now, want, ok);
    }

    // No next tick at unload. Permit one final identity-checked off even if
    // disconnect just tried and failed. Never bypass backoff for an enable.
    fn terminal_release(&mut self) {
        self.release();
        if self.on { self.retry = None; }
    }

    fn release(&mut self) {
        self.releasing = true;
        self.fresh_motion = false;
        self.selected = false;
    }
}

// No temporary candidate list. Effective distance gives incumbents a 20 m
// advantage only within their tier. At exactly 20 m the challenger wins.
fn choose(cars: &mut [CopyState], now: Instant) {
    cars.sort_unstable_by(|a, b| {
        let score = |c: &CopyState| c.distance - if c.on { 20. } else { 0. };
        a.tier.cmp(&b.tier).then_with(|| score(a).total_cmp(&score(b)))
            .then(a.on.cmp(&b.on)).then(a.car.low.cmp(&b.car.low)).then(a.car.high.cmp(&b.car.high))
    });
    let mut left = LIMIT;
    for c in cars {
        c.selected = left > 0 && c.eligible(now);
        if c.selected { left -= 1; }
    }
}

struct Fleet {
    cars: Vec<CopyState>,
    last: Option<Instant>,
    here: Option<Option<Vector3>>,
}

static FLEET: Mutex<Fleet> = Mutex::new(Fleet { cars: Vec::new(), last: None, here: None });
fn fleet() -> MutexGuard<'static, Fleet> { FLEET.lock().unwrap_or_else(|e| e.into_inner()) }

pub(crate) fn count() -> usize { fleet().cars.iter().filter(|c| c.on).count() }
/// How far `at` is from our player, once a car was observed in this frame.
pub(crate) fn from_us(at: Vector3) -> Option<f32> { fleet().here.flatten().map(|here| here.distance(at)) }
pub(crate) fn active(car: Guid) -> bool { fleet().cars.iter().any(|c| c.car == car && c.on) }

pub(crate) fn forget_session() { fleet().cars.clear(); }

pub(crate) fn forget(m: &Mod, car: Guid) {
    let mut f = fleet();
    if let Some(i) = f.cars.iter().position(|c| c.car == car) {
        let c = &mut f.cars[i];
        c.release();
        c.switch(m, Instant::now(), false);
        if !c.on && c.due(Instant::now()) { f.cars.swap_remove(i); }
    }
}

// Authoritative removals can precede entity cleanup (fades, zone changes,
// ownership grants and NPC handoff while the ordinary passes are paused).
fn still_remote(entity: EntityRef, owner: u32, me: Option<u32>, present: bool, object_owner: Option<u32>) -> bool {
    me.is_some() && me != Some(owner) && present && match entity {
        EntityRef::Player(id) => id == owner,
        EntityRef::Object(_) => object_owner == Some(owner),
    }
}

pub(crate) fn reconcile(m: &Mod, view: &View) {
    let now = Instant::now();
    let mut f = fleet();
    for c in &mut f.cars {
        let (entity, owner) = c.binding;
        let current = match entity {
            EntityRef::Player(_) => None,
            EntityRef::Object(id) => view.objects.get(&id).map(|o| o.owner),
        };
        if !still_remote(entity, owner, view.id, view.players.contains_key(&owner), current) {
            c.release();
            c.switch(m, now, false);
        }
    }
}

pub(crate) fn finish_unload(m: &Mod) {
    let mut f = fleet();
    let now = Instant::now();
    for c in &mut f.cars {
        c.terminal_release();
        c.switch(m, now, false);
    }
}

pub(crate) fn clear(m: &Mod) {
    let mut f = fleet();
    f.here = None;
    let now = Instant::now();
    f.cars.retain_mut(|c| {
        c.release();
        c.switch(m, now, false);
        c.on || !c.due(now)
    });
}

// Called only from remote steering. Use the newest packet, not interpolated
// speed or the copy's velocity (which is zero precisely when frozen).
pub(crate) fn observe(m: &Mod, car: Guid, model: u64, at: Vector3, binding: (EntityRef, u32), tier: Tier, motion: Option<Instant>) {
    if crate::scene::alone() { return; }
    let mut f = fleet();
    let Some(here) = *f.here.get_or_insert_with(|| game::player_ped(m).and_then(|p| game::coords(m, p))) else { return };
    let distance = here.distance(at);
    if let Some(c) = f.cars.iter_mut().find(|c| c.car == car) {
        if c.model != model || c.binding != binding {
            c.release();
            c.switch(m, Instant::now(), false);
            return;
        }
        if c.releasing { return; }
        c.tier = tier;
        c.distance = distance;
        c.fresh_motion = motion.is_some();
        if let Some(rx) = motion { c.moved = rx; }
        return;
    }
    let Some(rx) = motion else { return };
    if model == 0 || !distance.is_finite() || distance <= 110. { return; }
    // Positive car proof only; Ground is also the fallback on failed reads.
    if !m.call(n::IS_THIS_MODEL_A_CAR, &Args::new().u64(model)).is_some_and(|r| r.bool()) { return; }
    f.cars.push(CopyState {
        car, model, tier, binding, distance, moved: rx, fresh_motion: true,
        on: false, releasing: false, retry: None, selected: false,
    });
}

// After all three steering passes, including on offline ticks for failed offs.
pub(crate) fn finish_frame(m: &Mod) {
    let mut f = fleet();
    f.here = None;
    let now = Instant::now();
    if f.last.is_none_or(|last| now.saturating_duration_since(last) >= CHOOSE) {
        f.last = Some(now);
        choose(&mut f.cars, now);
        // A failed off still consumes a slot. Never transiently exceed LIMIT.
        for c in &mut f.cars {
            if !c.selected { c.switch(m, now, false); }
        }
        let mut used = f.cars.iter().filter(|c| c.on).count();
        for c in &mut f.cars {
            if used == LIMIT { break; }
            if c.selected && !c.on {
                c.switch(m, now, true);
                if c.on { used += 1; }
            }
        }
        f.cars.retain(|c| c.on || !c.due(now) || (!c.releasing && c.fresh_motion));
    }
    for c in &mut f.cars { c.fresh_motion = false; }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn car(high: u64, now: Instant) -> CopyState {
        CopyState {
            car: Guid { low: 7, high }, model: 3, tier: Tier::Traffic,
            binding: (EntityRef::Object(4), 8),
            distance: 150., moved: now, fresh_motion: true, on: false,
            releasing: false, retry: None, selected: false,
        }
    }

    #[test]
    fn both_edges_and_stop_or_packet_loss() {
        let now = Instant::now();
        let mut c = car(1, now);
        c.distance = 110.;
        assert!(!c.eligible(now));
        c.distance = 110.01;
        assert!(c.eligible(now));
        assert!(!c.eligible(now + Duration::from_millis(251)));
        c.fresh_motion = false;
        assert!(!c.eligible(now));
        c.on = true;
        c.distance = 90.;
        assert!(c.eligible(now + Duration::from_millis(4999)));
        assert!(!c.eligible(now + HOLD));
        c.distance = 89.99;
        assert!(!c.eligible(now));
    }

    #[test]
    fn twenty_ranked_by_tier_then_distance_with_incumbent_margin() {
        let now = Instant::now();
        let mut cars: Vec<_> = (0..20).map(|id| car(id, now)).collect();
        for c in &mut cars[..10] { c.tier = Tier::Player; c.distance = 260.; }
        cars[10].tier = Tier::Driven;
        cars[10].distance = 240.;
        cars[11].on = true;
        for d in [131., 130.] {
            cars.iter_mut().find(|c| c.car.high == 12).unwrap().distance = d;
            choose(&mut cars, now);
            assert_eq!(cars.iter().filter(|c| c.selected).count(), LIMIT);
            assert!(cars.iter().filter(|c| c.car.high < 11).all(|c| c.selected));
            assert_eq!(cars.iter().find(|c| c.car.high == 12).unwrap().selected, d == 130.);
        }
    }

    #[test]
    fn failed_writes_keep_the_actual_charge_and_delay_retry() {
        let now = Instant::now();
        let mut c = car(1, now);
        c.result(now, true, false);
        assert!(!c.on && !c.due(now + CHOOSE));
        assert!(c.due(now + RETRY));
        c.result(now + RETRY, true, true);
        c.release();
        c.result(now + RETRY, false, false);
        assert!(c.on && !c.eligible(now + RETRY) && !c.due(now + RETRY + CHOOSE));
        c.result(now + RETRY + RETRY, false, true);
        assert!(!c.on);
    }

    #[test]
    fn failed_disconnect_off_is_due_once_at_unload_even_during_backoff() {
        let now = Instant::now();
        let mut c = car(1, now);
        c.on = true;
        c.release();
        c.result(now, false, false);
        let unloading = now + Duration::from_millis(10);
        c.release(); // ordinary repeated purge preserves the timer
        assert!(c.on && !c.due(unloading));
        c.terminal_release();
        assert!(c.on && c.due(unloading) && !c.eligible(unloading));
        c.result(unloading, false, false);
        assert!(c.on && !c.due(unloading)); // no fabricated success
        let mut pending = car(2, now);
        pending.result(now, true, false);
        pending.terminal_release();
        assert!(!pending.on && !pending.due(unloading) && !pending.eligible(unloading));
    }

    #[test]
    fn deleted_left_granted_reassigned_or_disconnected() {
        let player = EntityRef::Player(8);
        let object = EntityRef::Object(4);
        assert!(still_remote(player, 8, Some(1), true, None));
        assert!(!still_remote(player, 8, Some(1), false, None));
        assert!(!still_remote(player, 8, None, true, None));
        assert!(!still_remote(player, 8, Some(8), true, None));
        assert!(still_remote(object, 8, Some(1), true, Some(8)));
        for owner in [None, Some(1), Some(9)] {
            assert!(!still_remote(object, 8, Some(1), true, owner));
        }
        assert!(!still_remote(object, 8, Some(1), false, Some(8)));
    }

    #[test]
    fn release_invalidates_both_pending_admission_and_active_copy() {
        let now = Instant::now();
        for on in [false, true] {
            let mut old = car(1, now);
            old.on = on;
            old.selected = true;
            old.release();
            let mut pair = [old, car(2, now)];
            choose(&mut pair, now);
            assert_eq!(pair.iter().find(|c| c.selected).unwrap().car.high, 2);
            assert_eq!(pair.iter().filter(|c| c.selected).count(), 1);
        }
    }
}
