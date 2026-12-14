//! Per-owner contact windows. No timers or extra delivery on the network.
use super::*;
const WINDOW: Duration = Duration::from_millis(400);
/// A blow's samples come together; it goes out soon, so that the one hit
/// reacts to this blow and not to the next.
const BLOW: Duration = Duration::from_millis(120);
/// The game keeps one melee action for a whole combo. Its blows are told
/// apart by the pause between them (540 ms and more, live 2026-12-14).
pub(super) const PAUSE: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(super) struct Contacts {
    action: Option<u64>,
    sent: bool,
    pub(super) seen: bool,
    interrupted: bool,
    wait_fall: bool,
    last: Option<Instant>,
    melee: Option<Sum>,
    car: Option<Sum>,
}

struct Sum {
    at: Instant,
    hit: Impact,
    strongest: i32,
}

fn add(slot: &mut Option<Sum>, now: Instant, mut hit: Impact, hp: i32) {
    hit.damage = hit.damage.min(hp);
    if let Some(s) = slot {
        let total = s.hit.damage.saturating_add(hit.damage).min(hp);
        let fall = if s.hit.ragdoll { Some(s.hit.impulse) } else { hit.ragdoll.then_some(hit.impulse) };
        if hit.damage > s.strongest {
            s.strongest = hit.damage;
            s.hit = hit;
        }
        s.hit.damage = total;
        if let Some(delta) = fall {
            s.hit.ragdoll = true;
            s.hit.impulse = delta;
        }
    } else {
        *slot = Some(Sum {
            at: now,
            strongest: hit.damage,
            hit,
        });
    }
}

fn drain(slot: &mut Option<Sum>, hits: &mut Vec<Impact>) -> bool {
    if let Some(s) = slot.take() {
        // A 189 recipient would still execute its damage event and
        // update last_hit for zero. Keep a shove only with real damage.
        if s.hit.damage > 0 {
            hits.push(s.hit);
            return true;
        }
    }
    false
}

impl Contacts {
    // Only after record() accepted the start of a new contact. A positive
    // puppet loss is attributed to our body in local_source/struck. Do not
    // promote proximity-only fallback, a fall hint or a replaced puppet.
    pub(super) fn own_blow(&self, action: Option<u64>, hit: Impact, peer: u32) -> bool {
        self.seen && action.is_some() && hit.kind == ImpactKind::Melee && hit.damage > 0
            && matches!(hit.target, EntityRef::Player(id) if id == peer)
    }

    pub(super) fn missing(&mut self) {
        self.interrupted |= self.last.is_some();
        self.wait_fall = false;
    }

    pub(super) fn finish_frame(&mut self, now: Instant, action: Option<u64>, hp: i32, hits: &mut Vec<Impact>) {
        if !std::mem::take(&mut self.seen) { self.missing(); }
        self.record(now, action, hp, None, false, hits);
    }

    #[cfg(test)]
    fn tick(&mut self, now: Instant, action: Option<u64>, hp: i32, sample: Option<Impact>, hits: &mut Vec<Impact>) {
        self.record(now, action, hp, sample, false, hits);
    }

    // Return true exactly when a new player melee reaction starts.
    pub(super) fn record(&mut self, now: Instant, action: Option<u64>, hp: i32,
        sample: Option<Impact>, eligible: bool, hits: &mut Vec<Impact>) -> bool {
        if hp <= 0 {
            *self = Self::default();
            return false;
        }
        let mut start = false;
        if self.action != action {
            drain(&mut self.melee, hits);
            self.action = action;
            self.sent = false;
            self.last = None;
            self.interrupted = false;
            self.wait_fall = false;
        }
        let age = |s: &Sum| now.saturating_duration_since(s.at);
        if self.car.as_ref().is_some_and(|s| age(s) >= WINDOW || s.hit.damage >= hp) {
            drain(&mut self.car, hits);
        }
        if self.melee.as_ref().is_some_and(|s| s.hit.damage == 0 && s.at != now) { self.melee = None; }
        let horizon = Duration::from_millis(250);
        if let Some(i) = sample.filter(|i| i.damage >= 0) {
            match i.kind {
                ImpactKind::Melee if action.is_some() && i.damage > 0 => {
                    let quiet = self.last.is_some_and(|at| now.saturating_duration_since(at) >= PAUSE);
                    if quiet && !self.interrupted {
                        drain(&mut self.melee, hits);
                        self.sent = false;
                    }
                    self.last = Some(now);
                    if !self.sent && !self.interrupted && self.melee.as_ref().is_none_or(|s| age(s) < BLOW) {
                        start = self.melee.as_ref().is_none_or(|s| s.hit.damage == 0);
                        if start { self.wait_fall = eligible; }
                        add(&mut self.melee, now, i, hp);
                    } else if i.ragdoll && self.wait_fall
                        && let Some(s) = self.melee.as_mut().filter(|s| age(s) <= horizon)
                    {
                        // A simultaneous late loss is outside the damage sum;
                        // still attach its confirmed fall to the pending blow.
                        s.hit.ragdoll = true;
                        s.hit.impulse = i.impulse;
                    }
                }
                ImpactKind::Melee if i.damage == 0 && i.ragdoll && action.is_some() && !self.sent && !self.interrupted => {
                    if self.wait_fall && self.melee.as_ref().is_some_and(|s| age(s) <= horizon) {
                        add(&mut self.melee, now, i, hp);
                    } else if self.last.is_none() && self.melee.is_none() {
                        // Only a same-tick leading proposal can accompany a first loss.
                        add(&mut self.melee, now, i, hp);
                    }
                }
                _ if i.damage == 0 => (),
                ImpactKind::Vehicle => add(&mut self.car, now, i, hp),
                _ => { start = i.kind == ImpactKind::Melee; hits.push(i); }
            }
        }
        if self.melee.as_ref().is_some_and(|s| (s.hit.damage > 0 && s.hit.ragdoll)
            || age(s) >= if self.wait_fall { horizon } else { BLOW }) {
            self.sent |= drain(&mut self.melee, hits);
        }
        let total = self
            .melee
            .as_ref()
            .map_or(0, |s| s.hit.damage)
            .saturating_add(self.car.as_ref().map_or(0, |s| s.hit.damage));
        if total >= hp {
            self.sent |= drain(&mut self.melee, hits);
            drain(&mut self.car, hits);
        }
        start
    }
}

// Called only after attribution to our ped or vehicle. A sampled shot
// takes priority over an overlapping action. Without either signal retain
// the old label and immediate delivery, never invent an action window.
pub(super) fn source(ours: bool, car: bool, active: bool, shot: bool, far: bool) -> Option<ImpactKind> {
    if !ours { return None; }
    if car { return Some(ImpactKind::Vehicle); }
    if shot { return Some(ImpactKind::Bullet); }
    if active { return Some(ImpactKind::Melee); }
    Some(if far { ImpactKind::Bullet } else { ImpactKind::Melee })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hit(kind: ImpactKind, damage: i32) -> Impact {
        Impact::hit(2, kind, damage, 0, [0.; 3])
    }
    // Exercise both continuous and separate local tasks. A received hit may start a
    // reaction but is not attributed damage on the other player's copy.
    fn emitted(frames: &[(Option<u64>, Option<Impact>)]) -> Vec<usize> {
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let mut throws = Vec::new();
        let t = Instant::now();
        for (frame, (action, sample)) in frames.iter().copied().enumerate() {
            let now = t + Duration::from_millis(16 * frame as u64);
            c.seen = true;
            if let Some(i) = sample
                && c.record(now, action, 200, Some(i), false, &mut out)
                && c.own_blow(action, i, 2)
            {
                assert!(out.is_empty()); // no wait for the damage/fall sum
                throws.push(frame);
            }
            c.finish_frame(now, action, 200, &mut out);
        }
        throws
    }
    #[test]
    fn received_only_never_throws() {
        assert!(emitted(&[(Some(7), None), (Some(7), None)]).is_empty());
    }
    #[test]
    fn received_then_counter_throws_on_contact() {
        assert_eq!(emitted(&[(Some(7), None), (Some(7), Some(hit(ImpactKind::Melee, 13)))]), [1]);
    }
    #[test]
    fn own_punch_then_received_does_not_echo() {
        assert_eq!(emitted(&[(Some(7), Some(hit(ImpactKind::Melee, 13))), (Some(8), None)]), [0]);
    }
    #[test]
    fn consecutive_received_hits_never_throw() {
        assert!(emitted(&[(Some(7), None), (None, None), (Some(8), None), (Some(8), None)]).is_empty());
    }
    #[test]
    fn throw_requires_one_positive_matching_melee_start() {
        let i = hit(ImpactKind::Melee, 13);
        assert_eq!(emitted(&[(Some(7), Some(i)), (Some(7), Some(i))]), [0]);
        let mut c = Contacts::default();
        assert!(!c.own_blow(Some(1), i, 2));
        c.seen = true;
        assert!(!c.own_blow(None, i, 2));
        assert!(!c.own_blow(Some(1), i, 3));
        assert!(!c.own_blow(Some(1), hit(ImpactKind::Melee, 0), 2));
        assert!(!c.own_blow(Some(1), hit(ImpactKind::Bullet, 13), 2));
        assert!(!c.own_blow(Some(1), hit(ImpactKind::Vehicle, 13), 2));
    }

    #[test]
    fn contact_one_per_action_miss_distinct_actions_and_lethal() {
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let t = Instant::now();
        c.tick(t, Some(1), 200, None, &mut out);
        c.tick(t, Some(2), 200, Some(hit(ImpactKind::Melee, 2)), &mut out);
        c.tick(t, Some(2), 200, Some(hit(ImpactKind::Melee, 4)), &mut out);
        assert!(out.is_empty());
        c.tick(t, Some(3), 12, Some(hit(ImpactKind::Melee, 12)), &mut out);
        c.tick(t, Some(3), 12, Some(hit(ImpactKind::Melee, 1)), &mut out);
        c.tick(t, None, 12, None, &mut out);
        assert_eq!(out, [hit(ImpactKind::Melee, 6), hit(ImpactKind::Melee, 12)]);
    }
    #[test]
    fn contact_deadline_is_not_a_new_blow_and_cars_are_separate() {
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let t = Instant::now();
        for i in 0..52 {
            let at = t + Duration::from_millis(10 * i);
            for k in [ImpactKind::Melee, ImpactKind::Vehicle] {
                c.tick(at, Some(1), 200, Some(hit(k, 1)), &mut out);
            }
        }
        c.tick(t + Duration::from_secs(1), None, 200, None, &mut out);
        assert_eq!(
            out,
            [
                hit(ImpactKind::Melee, 12),
                hit(ImpactKind::Vehicle, 40),
                hit(ImpactKind::Vehicle, 12)
            ]
        );
    }
    #[test]
    fn every_blow_of_a_combo_counts_once() {
        let t = Instant::now();
        let mut c = Contacts::default();
        let mut out = Vec::new();
        for (ms, damage) in [(0, 13), (10, 1), (640, 13), (1400, 9), (1950, 30)] {
            c.tick(t + Duration::from_millis(ms), Some(1), 200, Some(hit(ImpactKind::Melee, damage)), &mut out);
            if ms != 0 { c.tick(t + Duration::from_millis(ms + 120), Some(1), 200, None, &mut out); }
        }
        assert_eq!(out.iter().map(|h| h.damage).collect::<Vec<_>>(), [14, 13, 9, 30]);
    }
    #[test]
    fn fall_is_part_of_one_positive_hit() {
        for delay in [125, 250, 251] {
            let t = Instant::now();
            let mut c = Contacts::default();
            let mut out = Vec::new();
            let loss = hit(ImpactKind::Melee, 9);
            c.record(t, Some(2), 80, Some(loss), true, &mut out);
            c.tick(t + BLOW, Some(2), 80, None, &mut out);
            assert!(out.is_empty());
            let mut fall = hit(ImpactKind::Melee, 0);
            fall.ragdoll = true;
            c.tick(t + Duration::from_millis(delay), Some(2), 80, Some(fall), &mut out);
            assert_eq!(out.len(), 1);
            assert_eq!((out[0].damage,out[0].ragdoll), (9,delay <= 250));
            c.tick(t + Duration::from_millis(320), Some(2), 80, Some(loss), &mut out);
            c.tick(t + Duration::from_millis(340), None, 80, None, &mut out);
            assert_eq!(&out[1..], &[loss]);
        }
    }

    #[test]
    fn late_loss_carries_fall_without_inflating_damage() {
        let t = Instant::now();
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let mut i = hit(ImpactKind::Melee, 8);
        c.record(t, Some(1), 80, Some(i), true, &mut out);
        i.ragdoll = true;
        c.record(t+BLOW, Some(1), 80, Some(i), true, &mut out);
        assert_eq!(out,[i]);
    }

    #[test]
    fn confirmed_fatal_second_blow_does_not_wait() {
        let t = Instant::now();
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let i = hit(ImpactKind::Melee, 8);
        c.record(t,Some(1),16,Some(i),true,&mut out);
        c.seen = true;
        c.finish_frame(t+BLOW,Some(1),16,&mut out);
        let now = t + Duration::from_millis(540);
        c.seen = true;
        c.record(now,Some(1),8,Some(i),false,&mut out);
        assert_eq!(out,[i,i]);
        c.finish_frame(now,Some(1),8,&mut out);
        assert_eq!(out.len(),2);
    }

    #[test]
    fn pause_is_since_the_last_positive_sample() {
        let t = Instant::now();
        let mut c = Contacts::default();
        let mut out = Vec::new();
        for (ms, first) in [(0,true),(199,false),(399,true)] {
            assert_eq!(c.record(t+Duration::from_millis(ms),Some(1),80,Some(hit(ImpactKind::Melee,8)),true,&mut out),first);
        }
        assert_eq!(out.len(),1);
        c.tick(t+Duration::from_millis(400),None,80,None,&mut out);
        assert_eq!(out.len(),2);
    }
    #[test]
    fn vehicle_attribution_precedes_swing_and_shot_and_flushes_lethal_once() {
        let now = Instant::now();
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let car = source(true, true, true, true, false).unwrap();
        assert_eq!(car, ImpactKind::Vehicle);
        c.tick(now, Some(1), 8, Some(hit(car, 3)), &mut out);
        c.tick(now, None, 8, Some(hit(car, 5)), &mut out);
        assert_eq!(out, [hit(car, 8)]);
        c.tick(now + WINDOW, None, 8, None, &mut out);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn owner_window_survives_missing_and_replaced_replica() {
        let now = Instant::now();
        let mut c = Contacts::default();
        let mut out = Vec::new();
        c.tick(now, Some(9), 20, Some(hit(ImpactKind::Melee, 8)), &mut out);
        c.missing();
        c.tick(now + WINDOW, Some(9), 20, None, &mut out);
        c.tick(now + WINDOW, Some(9), 20, Some(hit(ImpactKind::Melee, 8)), &mut out);
        c.tick(now + WINDOW, None, 20, None, &mut out);
        assert_eq!(out, [hit(ImpactKind::Melee, 8)]);
    }

    #[test]
    fn zero_proposal_does_not_consume_later_lethal_same_action() {
        for car_lethal in [false, true] {
            let t = Instant::now();
            let mut c = Contacts::default();
            let mut out = Vec::new();
            let mut shove = hit(ImpactKind::Melee, 0);
            shove.ragdoll = true;
            c.tick(t, Some(7), 20, Some(shove), &mut out);
            if car_lethal {
                let car = hit(ImpactKind::Vehicle, 20);
                c.tick(t, Some(7), 20, Some(car), &mut out);
                assert_eq!(out, [car]);
                out.clear();
            }
            let later = t + Duration::from_millis(401);
            let lethal = hit(ImpactKind::Melee, 20);
            c.tick(later, Some(7), 20, Some(lethal), &mut out);
            c.tick(later, Some(7), 20, Some(lethal), &mut out);
            assert_eq!(out, [lethal]);
        }
    }

    #[test]
    fn zero_damage_shove_and_later_delta_share_one_contact() {
        for damage in [0, 8] {
            let now = Instant::now();
            let mut c = Contacts::default();
            let mut out = Vec::new();
            let mut shove = hit(ImpactKind::Melee, 0);
            shove.impulse = [1., 0., 0.];
            shove.ragdoll = true;
            c.tick(now, Some(1), 20, Some(shove), &mut out);
            c.tick(now, Some(1), 20, Some(hit(ImpactKind::Melee, damage)), &mut out);
            c.tick(now, None, 20, None, &mut out);
            shove.damage = damage;
            if damage > 0 { assert_eq!(out, [shove]); } else { assert!(out.is_empty()); }
        }
    }

    #[test]
    fn contact_attribution_equipped_blows_shots_and_environment() {
        // Item identity is metadata, never a reason to discard a melee loss.
        for held in [world::UNARMED, 1, 2, 3] { // fists, bat, knife, gun butt (symbolic fixtures)
            let mut c = Contacts::default();
            let mut out = Vec::new();
            let mut blow = hit(source(true,false,true,false,false).unwrap(), 8);
            blow.weapon = held;
            assert_eq!(blow.kind, ImpactKind::Melee);
            let now = Instant::now();
            c.tick(now, Some(1), 50, Some(blow), &mut out);
            c.tick(now, None, 50, None, &mut out);
            assert_eq!(out, [blow]);
        }
        assert_eq!(source(true,false,true,true,false), Some(ImpactKind::Bullet));
        assert_eq!(source(true,false,false,false,true), Some(ImpactKind::Bullet));
        assert_eq!(source(false,false,true,false,false), None); // fire without local attribution
        let mut c = Contacts::default();
        let mut out = Vec::new();
        let uncertain = hit(source(true,false,false,false,false).unwrap(),3);
        c.tick(Instant::now(),None,20,Some(uncertain),&mut out);
        assert_eq!(out,[uncertain]); // 189 fallback without a shot hint
    }
}
