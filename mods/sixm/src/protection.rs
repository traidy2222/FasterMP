//! One receipt per full body GUID. Only the bit we changed is ours.
use std::{sync::Mutex, time::Instant};
use larp_mod_api::{Guid, Mod, game};
use crate::{world, story, puppets::SWING_HOLD};

#[derive(Clone, Copy, PartialEq)]
enum Mode { Free, Story, Unknown, Missing }

#[derive(Default)]
struct Receipt {
    checked: Option<Instant>,
    proof: bool,
    mask: bool,
    swing: Option<Instant>,
}

static OWNED: Mutex<Vec<(Guid, Receipt)>> = Mutex::new(Vec::new());

fn receipts() -> std::sync::MutexGuard<'static, Vec<(Guid, Receipt)>> {
    OWNED.lock().unwrap_or_else(|e| e.into_inner())
}

// TASK_MELEE is void: only a successful dispatch to our own body counts.
// Never change permissions for another player's fight, even provisionally.
fn local_target(me: Option<Guid>, target: Guid, peer: bool) -> bool {
    !peer && me == Some(target)
}

pub(crate) fn accepted(me: Option<Guid>, target: Guid, peer: bool) {
    if !local_target(me, target, peer) { return; }
    let mut all = receipts();
    if let Some((_, r)) = all.iter_mut().find(|(g, _)| *g == target) {
        r.swing = Some(Instant::now());
    } else {
        all.push((target, Receipt { swing: Some(Instant::now()), ..Default::default() }));
    }
}

impl Receipt {
    // Some(true) means our write changed the bit; Some(false) is already
    // in the desired state. None means retry, never discard a receipt.
    fn update(&mut self, now: Instant, current: bool, mode: Mode,
              mut proof: impl FnMut(bool) -> Option<bool>, mask: impl FnOnce(bool) -> bool) {
        self.swing = self.swing.filter(|t| (current || mode == Mode::Missing)
            && now.saturating_duration_since(*t) < SWING_HOLD);
        // A transient miss is not a body change. Do not acquire anything
        // when uncertain, or drop existing cover before the swing expires.
        if self.swing.is_some() && matches!(mode, Mode::Missing | Mode::Unknown) { return; }
        let free = current && mode == Mode::Free;
        self.checked = None;
        if free {
            // Acquire before dropping a story mask. On failure keep the
            // existing mask only while its original swing is still live.
            match proof(true) {
                Some(changed) => {
                    self.proof |= changed;
                    self.checked = Some(now);
                }
                None if self.swing.is_some() => return,
                None => {}
            }
        }
        let want = mode == Mode::Story && self.swing.is_some();
        if want != self.mask && mask(want) { self.mask = want; }
        // Keep the old cover only for the unexpired swing if handoff failed.
        if want && !self.mask { return; }
        if !free && self.proof && proof(false).is_some() {
            self.proof = false;
        }
    }
}

fn reconcile(m: &Mod, current: Option<Guid>, mode: Mode) -> bool {
    let mut all = receipts();
    if mode == Mode::Free && let Some(g) = current && !all.iter().any(|(id, _)| *id == g) {
        all.push((g, Receipt::default()));
    }
    let now = Instant::now();
    all.retain_mut(|(g, r)| {
        let active = current == Some(*g);
        if active && mode == Mode::Free && !r.mask
            && r.checked.is_some_and(|at| now.saturating_duration_since(at).as_secs() == 0) {
            return true;
        }
        r.checked = None;
        if !active && mode != Mode::Missing {
            r.swing = None;
            if !r.mask && !r.proof { return false; }
        }
        match world::existence(m, *g) {
            Some(false) => return false,
            None => return true,
            Some(true) => {}
        }
        r.update(now, active, mode,
            |on| world::blow_proof(m, *g, on),
            |blocked| world::puppets_can_hurt(m, *g, !blocked));
        r.checked.is_some() || r.proof || r.mask || r.swing.is_some()
    });
    all.is_empty()
}

// The ordinary tick already retires old bodies after skin::tick. Do not
// drain the new player's live swing just to tidy up the previous body.
fn pending(all: &[(Guid, Receipt)], body: Guid) -> bool {
    all.iter().any(|(g, r)| *g == body && (r.proof || r.mask))
}

pub(crate) fn pending_for(body: Guid) -> bool {
    pending(&receipts(), body)
}

pub(crate) fn tick(m: &Mod) {
    if !world::screen_faded_in(m) { return; }
    let joined = crate::net::joined();
    let player = joined.then(|| game::player_ped(m)).flatten();
    let mode = if !joined { Mode::Unknown }
        else if player.is_none() { Mode::Missing }
        else if story::free(m) { Mode::Free }
        else if story::active(m) { Mode::Story }
        else { Mode::Unknown };
    reconcile(m, player, mode);
}

// Also runs on teardown, while the old skin still exists. No further tick
// is guaranteed. Never drop failed receipts just because the player changed.
pub(crate) fn drain(m: &Mod) -> bool {
    for _ in 0..3 {
        if reconcile(m, None, Mode::Unknown) { return true; }
    }
    m.log("melee protection: body cleanup still pending");
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn home_cleanup_waits_for_old_writes_only() {
        let old = Guid { low: 1, high: 0 };
        let home = Guid { low: 1, high: 1 };
        let t = Instant::now();
        let mut all = [
            (old, Receipt { proof: true, mask: true, ..Default::default() }),
            (home, Receipt { mask: true, swing: Some(t), ..Default::default() }),
        ];
        assert!(pending(&all, old));
        all[0].1.update(t, false, Mode::Free, |_| None, |_| true);
        assert!(pending(&all, old));
        all[0].1.update(t, false, Mode::Free, |_| Some(true), |_| unreachable!());
        assert!(!pending(&all, old));
        assert!(pending(&all, home));
        assert_eq!(all[1].1.swing, Some(t));
    }

    #[test]
    fn only_local_target() {
        let a = Guid { low: 1, high: 0 };
        let b = Guid { low: 2, high: 0 };
        assert!(local_target(Some(a), a, false));
        assert!(!local_target(Some(a), a, true));
        assert!(!local_target(Some(a), b, false));
        assert!(!local_target(None, a, false));
    }

    #[test]
    fn owned_per_body_and_retry() {
        let now = Instant::now();
        let mut a = Receipt::default();
        let mut b = Receipt::default();
        a.update(now, true, Mode::Free, |_| Some(true), |_| unreachable!());
        a.update(now, false, Mode::Free, |_| None, |_| unreachable!());
        b.update(now, true, Mode::Free, |_| Some(false), |_| unreachable!());
        assert!(a.proof && !b.proof);
        b.update(now, false, Mode::Story, |_| unreachable!(), |_| unreachable!());
        a.update(now, false, Mode::Story, |on| { assert!(!on); Some(false) }, |_| unreachable!());
        assert!(!a.proof);
    }

    #[test]
    fn failed_handoff_only_keeps_cover_for_original_swing() {
        let t = Instant::now();
        let mut r = Receipt { proof: true, swing: Some(t), ..Default::default() };
        r.update(t, true, Mode::Story, |_| unreachable!(), |_| false);
        assert!(r.proof && !r.mask);
        r.update(t + SWING_HOLD, true, Mode::Story, |on| Some(!on), |_| unreachable!());
        assert!(!r.proof && !r.mask);
        r.swing = Some(t);
        r.update(t, true, Mode::Unknown, |_| unreachable!(), |_| unreachable!());
        assert!(!r.mask);
    }

    #[test]
    fn swing_survives_mode_not_body_or_expiry() {
        let t = Instant::now();
        let mut r = Receipt { swing: Some(t), ..Default::default() };
        r.update(t, true, Mode::Free, |_| Some(true), |_| unreachable!());
        r.update(t, true, Mode::Story, |_| Some(true), |on| on);
        assert!(r.mask && !r.proof);
        r.update(t, false, Mode::Missing, |_| unreachable!(), |_| unreachable!());
        assert!(r.mask && r.swing == Some(t));
        r.update(t, true, Mode::Free, |_| None, |_| unreachable!());
        assert!(r.mask);
        r.update(t, true, Mode::Free, |_| Some(true), |on| !on);
        assert!(!r.mask && r.proof);
        r.update(t, true, Mode::Story, |_| Some(true), |on| on);
        r.update(t + SWING_HOLD, true, Mode::Story, |_| unreachable!(), |_| false);
        assert!(r.mask && r.swing.is_none());
        r.update(t + SWING_HOLD, false, Mode::Story, |_| unreachable!(), |on| !on);
        assert!(!r.mask);
        r.swing = Some(t);
        r.update(t, false, Mode::Story, |_| unreachable!(), |_| unreachable!());
        assert!(r.swing.is_none());
    }
}
