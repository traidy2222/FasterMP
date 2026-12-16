//! A different script creating the same model at our exact XY bits during the wait
//! can accidentally match; this is an arrival hint, never authority to delete.
use super::PLAYER_SPAWN_PROOF;
use larp_mod_api::{Guid, Vector3};
use std::{collections::HashSet, sync::{LazyLock, Mutex}, time::Instant};

type Bits = (u32, u32);
fn bits(p: Vector3) -> Bits { (p.x.to_bits(), p.y.to_bits()) }

// Reserve actual rounded coordinates, not the intended deltas. Never recycle
// within the module lifetime, even across retries and reconnects.
static USED: LazyLock<Mutex<HashSet<Bits>>> = LazyLock::new(Default::default);

fn reserve(used: &mut HashSet<Bits>, at: Vector3) -> Option<Vector3> {
    if used.len() >= 65536 || !at.x.is_finite() || !at.y.is_finite() { return None; }
    let delta = |i: usize| (1. + (i / 2) as f32 * 0.25) * if i % 2 == 0 { 0.001 } else { -0.001 };
    for k in 0..1024 {
        let n = (used.len() + k) % 1024;
        let x = at.x + delta(n % 32);
        let y = at.y + delta(n / 32);
        if x == at.x || y == at.y || (x-at.x).abs().max((y-at.y).abs()) > 0.006 { continue; }
        let p = Vector3::new(x, y, at.z);
        if used.insert(bits(p)) { return Some(p); }
    }
    None
}

#[derive(Debug)]
pub(super) struct Request {
    xy: Bits,
    model: u64,
    _heading: u32,
    since: Instant,
    seen: HashSet<Guid>,
}

pub(super) fn issue(at: Vector3, model: u64, heading: f32) -> (Vector3, Option<Request>) {
    let Some(p) = USED.lock().ok().and_then(|mut used| reserve(&mut used, at))
        else { return (at, None) };
    (p, Some(Request::new(p, model, heading)))
}

#[derive(Default)]
pub(super) struct Scan {
    hit: Option<Guid>,
    uncertain: bool,
}

impl Request {
    fn new(p: Vector3, model: u64, heading: f32) -> Self {
        Self { xy: bits(p), model, _heading: heading.to_bits(), since: Instant::now(), seen: HashSet::new() }
    }

    pub(super) fn expired(&self, now: Instant) -> bool {
        now.duration_since(self.since) >= PLAYER_SPAWN_PROOF
    }

    // Count twins even if one is unavailable. Walking onto a mark later never wins.
    // A sighting that can't be read (no model or place yet, as for a ped the game
    // is still making on a slow PC) isn't a first sighting: it says nowhere the ped
    // was. Counting it spoiled the receipt for good, and the body waited 5 s.
    pub(super) fn observe(&mut self, scan: &mut Scan, g: Guid, model: Option<u64>,
                          pos: Option<Vector3>, eligible: bool) {
        let pos = pos.filter(|p| p.x.is_finite() && p.y.is_finite());
        let first = if model.is_some() && pos.is_some() { self.seen.insert(g) } else { !self.seen.contains(&g) };
        if model.is_some_and(|v| v != self.model) { self.seen.insert(g); return; }
        let Some(p) = pos else { scan.uncertain = true; return };
        if bits(p) != self.xy { return; }
        if !first || !eligible || model != Some(self.model) || scan.hit.is_some() {
            scan.uncertain = true;
        } else {
            scan.hit = Some(g);
        }
    }
}

impl Scan {
    pub(super) fn unique(self) -> Option<Guid> {
        self.hit.filter(|_| !self.uncertain)
    }
}

pub(super) fn label(saved: Option<Guid>, live: Option<Guid>) -> &'static str {
    if saved.is_some() && saved == live { "receipt" } else { "guess" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::Choice;
    use std::time::Duration;
    const A: Guid = Guid { low: 1, high: 2 };
    const B: Guid = Guid { low: 1, high: 3 };

    #[test]
    fn stranger_first_then_our_receipt_even_during_stall() {
        let mut proof = super::super::PlayerSpawnProof::default();
        let p = Vector3::new(1., 2., 3.);
        let mut r = Request::new(p, 9, 0.);
        let stranger = Vector3::new(1.1, 2., 3.);
        proof.mark = Some(Request::new(p, 9, 0.));
        let mut scan = Scan::default();
        r.observe(&mut scan, A, Some(9), Some(stranger), true);
        assert_eq!(proof.finish_probe(scan.unique(), Choice::Unique(A), true, Duration::from_secs(1), || Some(false)), None);
        assert!(!proof.empty_probe && !proof.ambiguous);
        let mut next = Scan::default();
        r.observe(&mut next, A, Some(9), Some(stranger), true);
        r.observe(&mut next, B, Some(9), Some(p), true);
        assert_eq!(proof.finish_probe(next.unique(), Choice::Ambiguous, true, Duration::from_millis(3400), || Some(true)), Some(B));
        assert_eq!(proof.received, Some(B));
    }

    #[test]
    fn no_receipt_waits_for_five_seconds_and_known_stall_to_clear() {
        let mut proof = super::super::PlayerSpawnProof::default();
        proof.mark = Some(Request::new(Vector3::new(1., 2., 3.), 9, 0.));
        let mut probe = |ms, stall| proof.finish_probe(None, Choice::Unique(A), true,
            Duration::from_millis(ms), || stall);
        assert_eq!(probe(4999, Some(false)), None);
        assert_eq!(probe(5000, Some(false)), Some(A));
        assert_eq!(probe(5000, None), Some(A));
        assert_eq!(probe(5000, Some(true)), None);
        assert_eq!(probe(13999, Some(true)), None);
        assert_eq!(probe(14000, Some(true)), Some(A)); // already script-checked late candidate
        assert_eq!(proof.received, None);
    }

    #[test]
    fn a_request_that_can_get_no_receipt_does_not_wait_for_one() {
        let mut proof = super::super::PlayerSpawnProof::default();
        assert_eq!(proof.finish_probe(None, Choice::Unique(A), true, Duration::ZERO, || Some(true)), Some(A));
    }

    #[test]
    fn same_model_players_only_take_their_own_marks() {
        let mut used = HashSet::new();
        let at = Vector3::new(1., 2., 3.);
        let a = reserve(&mut used, at).unwrap();
        let b = reserve(&mut used, at).unwrap();
        for (p, expected) in [(a, A), (b, B)] {
            let mut proof = super::super::PlayerSpawnProof::default();
            let mut r = Request::new(p, 9, 0.);
            let mut scan = Scan::default();
            r.observe(&mut scan, A, Some(9), Some(a), true);
            r.observe(&mut scan, B, Some(9), Some(b), true);
            assert_eq!(proof.finish_probe(scan.unique(), Choice::Ambiguous, true, Duration::ZERO, || None), Some(expected));
        }
    }

    #[test]
    fn rounded_sites_are_distinct_or_unmarked() {
        let at = Vector3::new(8192., -8192., 7.);
        let mut used = HashSet::new();
        let a = reserve(&mut used, at).unwrap();
        let b = reserve(&mut used, at).unwrap();
        assert_ne!(bits(a), bits(b));
        assert_ne!(a.x, at.x);
        assert_ne!(a.y, at.y);
        assert_eq!(b.z, at.z);
        while reserve(&mut used, at).is_some() {}
        assert!(reserve(&mut used, at).is_none());
    }

    #[test]
    fn only_first_sighting_and_full_handle_count() {
        let at = Vector3::new(1., 2., 3.);
        let p = reserve(&mut HashSet::new(), at).unwrap();
        let mut r = Request::new(p, 9, 0.);
        let mut scan = Scan::default();
        r.observe(&mut scan, A, Some(9), Some(at), true);
        r.observe(&mut scan, B, Some(9), Some(Vector3::new(p.x, p.y, 3.03)), true);
        assert_eq!(scan.unique(), Some(B));
        assert_eq!(label(Some(B), Some(A)), "guess");
        assert_eq!(label(Some(B), None), "guess");
        assert_eq!(label(Some(B), Some(B)), "receipt");
        let mut next = Scan::default();
        r.observe(&mut next, A, Some(9), Some(p), true);
        assert_eq!(next.unique(), None);
        assert!(r.expired(r.since + PLAYER_SPAWN_PROOF));
    }

    #[test]
    fn an_unreadable_first_sighting_does_not_spoil_the_receipt() {
        let p = Vector3::new(1., 2., 3.);
        let mut r = Request::new(p, 9, 0.);
        // Made but not readable yet: no receipt this round, and none lost.
        let mut scan = Scan::default();
        r.observe(&mut scan, A, None, Some(p), true);
        assert_eq!(scan.unique(), None);
        let mut scan = Scan::default();
        r.observe(&mut scan, A, Some(9), None, true);
        assert_eq!(scan.unique(), None);
        let mut next = Scan::default();
        r.observe(&mut next, A, Some(9), Some(p), true);
        assert_eq!(next.unique(), Some(A));
        // Seen readable somewhere else first: walking onto the mark still never wins.
        let mut r = Request::new(p, 9, 0.);
        let mut scan = Scan::default();
        r.observe(&mut scan, B, Some(9), Some(Vector3::new(5., 5., 3.)), true);
        let mut next = Scan::default();
        r.observe(&mut next, B, Some(9), Some(p), true);
        assert_eq!(next.unique(), None);
        // Another character is never ours, readable place or not.
        let mut r = Request::new(p, 9, 0.);
        let mut scan = Scan::default();
        r.observe(&mut scan, B, Some(8), None, true);
        let mut next = Scan::default();
        r.observe(&mut next, B, Some(9), Some(p), true);
        assert_eq!(next.unique(), None);
    }

    #[test]
    fn twins_or_wrong_model_have_no_receipt() {
        let p = Vector3::new(1., 2., 3.);
        let mut r = Request::new(p, 9, 0.);
        let mut scan = Scan::default();
        r.observe(&mut scan, A, Some(9), Some(p), true);
        r.observe(&mut scan, B, Some(9), Some(p), true);
        assert_eq!(scan.unique(), None);
        let mut wrong = Scan::default();
        Request::new(p, 9, 0.).observe(&mut wrong, A, Some(8), Some(p), true);
        assert_eq!(wrong.unique(), None);
    }
}
