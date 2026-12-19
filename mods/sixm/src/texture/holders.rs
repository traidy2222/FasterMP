//! Who holds each texture's override: a resource, the F9 console or the
//! pick. Every paint and every give-back goes through one [`Book`], so one
//! holder's cleanup never takes away a newer holder's picture, a request
//! that fails part way puts back what was there, and a give-back or a
//! put-back the runner failed is kept and tried again. The pictures the
//! book keeps for that are capped in bytes, for all holders together.
//!
//! The book keeps two records per texture: who holds it and with which
//! picture (what should show), and the picture the runner last confirmed
//! it shows. A failed runner call changes neither; only a confirmed paint
//! or clear moves the second. What waits on the runner is where the two
//! differ, and the bytes counted are both records' pictures.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A texture by the runner's id: its store's path hash and its index there.
pub(crate) type Id = (u32, u32);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Holder {
    Console,
    Pick,
    Resource(String),
}

/// The runner's override exports, as the book uses them.
pub(crate) trait Runner {
    /// Paints all of `ids` with one picture, or none of them: the textures
    /// painted now, below 0 when refused.
    fn replace(&mut self, ids: &[Id], width: u32, height: u32, rgba: &[u8]) -> Result<i32, String>;
    /// Takes the overrides of `ids` away: how many had one.
    fn clear(&mut self, ids: &[Id]) -> Result<i32, String>;
}

/// RGBA rows, `width` x `height`. The book keeps each held texture's
/// picture, so a failed request can paint it back.
pub(crate) struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One picture and the textures it goes on.
pub(crate) struct Paint {
    pub ids: Vec<Id>,
    pub picture: Arc<Picture>,
}

/// What putting back a failed call left on the runner.
struct Undone {
    /// Earlier pictures the runner refused to paint back.
    unshown: usize,
    /// Of those, whether this call's picture was cleared from them.
    shown: bool,
    /// Textures nobody held before whose clear the runner refused.
    unclear: usize,
}

/// How long the book waits between tries of what the runner refused.
const RETRY: Duration = Duration::from_secs(1);

/// The decoded pictures the book may keep, all holders together, counting
/// a picture shared by several textures once: one 8192 a side picture.
pub(crate) const MOST_BYTES: usize = 8192 * 8192 * 4;

/// How often [`Book::retire`] asks the runner before the mod goes.
const RETIRE_TRIES: usize = 3;

pub(crate) struct Book {
    /// Who holds each texture, and the picture that should show there.
    held: HashMap<Id, (Holder, Arc<Picture>)>,
    /// The picture the runner last confirmed on each texture. Moved only by
    /// a paint or clear the runner accepted, never by a refusal. A texture
    /// here that nobody holds is an owed clear; a held texture whose
    /// picture is not this one waits to be painted back. Counted in
    /// [`Book::kept_bytes`] until the runner confirms it is gone.
    shown: HashMap<Id, Arc<Picture>>,
    /// Whether the runner refused something since the records last agreed:
    /// `retry` looks only then, not every frame.
    refused: bool,
    /// When `retry` tries again next.
    next_try: Option<Instant>,
    most_bytes: usize,
}

impl Default for Book {
    fn default() -> Self {
        Book {
            held: HashMap::new(),
            shown: HashMap::new(),
            refused: false,
            next_try: None,
            most_bytes: MOST_BYTES,
        }
    }
}

fn mb(bytes: usize) -> String {
    format!("{:.1} MB", bytes as f64 / (1 << 20) as f64)
}

fn accepted(answer: Result<i32, String>) -> bool {
    answer.is_ok_and(|n| n >= 0)
}

impl Book {
    pub(crate) fn holder(&self, id: Id) -> Option<&Holder> {
        self.held.get(&id).map(|(h, _)| h)
    }

    /// What `who` holds, sorted.
    pub(crate) fn held_by(&self, who: &Holder) -> Vec<Id> {
        let mut ids: Vec<Id> = self
            .held
            .iter()
            .filter(|(_, (h, _))| h == who)
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Owed clears: textures the runner still shows a picture on that
    /// nobody holds.
    fn owed(&self) -> Vec<Id> {
        let mut ids: Vec<Id> = self
            .shown
            .keys()
            .filter(|id| !self.held.contains_key(id))
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Held textures the runner doesn't show their holder's picture on.
    fn unshown(&self) -> Vec<Id> {
        let mut ids: Vec<Id> = self
            .held
            .iter()
            .filter(|(id, (_, p))| !self.shown.get(id).is_some_and(|s| Arc::ptr_eq(s, p)))
            .map(|(id, _)| *id)
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Asks the runner to clear `ids`; on its yes they show nothing of ours.
    fn clear(&mut self, r: &mut dyn Runner, ids: &[Id]) -> Result<i32, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        let answer = r.clear(ids);
        if accepted(answer.clone()) {
            for id in ids {
                self.shown.remove(id);
            }
        } else {
            self.refused = true;
        }
        answer
    }

    /// Asks the runner to paint `ids` with `pic`; on its yes they show it.
    fn show(&mut self, r: &mut dyn Runner, ids: &[Id], pic: &Arc<Picture>) -> Result<i32, String> {
        let answer = r.replace(ids, pic.width, pic.height, &pic.rgba);
        if accepted(answer.clone()) {
            for id in ids {
                self.shown.insert(*id, pic.clone());
            }
        } else {
            self.refused = true;
        }
        answer
    }

    /// Tries the owed clears again.
    fn settle(&mut self, r: &mut dyn Runner) {
        let ids = self.owed();
        let _ = self.clear(r, &ids);
    }

    /// Paints the unshown textures with their holder's picture again.
    fn repaint(&mut self, r: &mut dyn Runner) {
        let mut groups: Vec<(Arc<Picture>, Vec<Id>)> = Vec::new();
        for id in self.unshown() {
            let pic = &self.held[&id].1;
            match groups.iter_mut().find(|(p, _)| Arc::ptr_eq(p, pic)) {
                Some((_, ids)) => ids.push(id),
                None => groups.push((pic.clone(), vec![id])),
            }
        }
        for (pic, ids) in groups {
            let _ = self.show(r, &ids, &pic);
        }
    }

    /// How many textures someone holds.
    pub(crate) fn held_count(&self) -> usize {
        self.held.len()
    }

    /// Every picture the book keeps or the runner may still show: the held
    /// ones and the shown ones.
    fn pictures(&self) -> impl Iterator<Item = &Arc<Picture>> {
        let held = self.held.values().map(|(_, p)| p);
        held.chain(self.shown.values())
    }

    /// The bytes of the pictures the book keeps now, each once, with those
    /// the runner may still show.
    pub(crate) fn kept_bytes(&self) -> usize {
        let mut seen: HashSet<*const Picture> = HashSet::new();
        self.pictures()
            .filter(|p| seen.insert(Arc::as_ptr(p)))
            .map(|p| p.rgba.len())
            .sum()
    }

    /// What waits on the runner: (clears owed, earlier pictures not yet
    /// painted back).
    pub(crate) fn pending(&self) -> (usize, usize) {
        (self.owed().len(), self.unshown().len())
    }

    /// Tries what the runner refused again, at most once a [`RETRY`]:
    /// called every frame, so a failed give-back (a stopped resource's) is
    /// not left until someone paints or clears again.
    pub(crate) fn retry(&mut self, r: &mut dyn Runner, now: Instant) {
        if !self.refused || self.next_try.is_some_and(|t| now < t) {
            return;
        }
        if self.pending() == (0, 0) {
            (self.refused, self.next_try) = (false, None);
            return;
        }
        self.next_try = Some(now + RETRY);
        self.settle(r);
        self.repaint(r);
    }

    /// Paints for `who`, one runner call per picture. A texture another
    /// holder has is taken over, except by the pick, which leaves it. If a
    /// later picture fails, what this call painted is put back as it was
    /// (the earlier holder's picture, or none) and the error says so. A
    /// request whose pictures would take the book past its bytes (with the
    /// pictures it keeps now, which stay until the request is done) is
    /// refused before anything is painted. The textures painted now.
    pub(crate) fn paint(
        &mut self,
        r: &mut dyn Runner,
        who: &Holder,
        paints: &[Paint],
    ) -> Result<i32, String> {
        self.settle(r);
        let kept = self.kept_bytes();
        let mut seen: HashSet<*const Picture> = self.pictures().map(Arc::as_ptr).collect();
        let more: usize = paints
            .iter()
            .filter(|p| seen.insert(Arc::as_ptr(&p.picture)))
            .map(|p| p.picture.rgba.len())
            .sum();
        if kept + more > self.most_bytes {
            return Err(format!(
                "the pictures need {} more; overrides keep at most {} together and {} is in use",
                mb(more),
                mb(self.most_bytes),
                mb(kept)
            ));
        }
        // What each texture this call painted had before it, first touch.
        let mut before: Vec<(Id, Option<(Holder, Arc<Picture>)>)> = Vec::new();
        let mut painted = 0;
        for p in paints {
            let ids: Vec<Id> = p
                .ids
                .iter()
                .copied()
                .filter(|id| {
                    *who != Holder::Pick || matches!(self.holder(*id), None | Some(Holder::Pick))
                })
                .collect();
            if ids.is_empty() {
                continue;
            }
            let why = match self.show(r, &ids, &p.picture) {
                Ok(n) if n >= 0 => {
                    for id in &ids {
                        let old = self.held.insert(*id, (who.clone(), p.picture.clone()));
                        if !before.iter().any(|(b, _)| b == id) {
                            before.push((*id, old));
                        }
                    }
                    painted += n;
                    continue;
                }
                Ok(n) => format!("the runner refused {} ({n})", list(&ids)),
                Err(why) => why,
            };
            if before.is_empty() {
                return Err(why);
            }
            let n = before.len();
            let u = self.undo(r, before);
            let mut why = format!(
                "{why}; {} of the {n} texture(s) this call had painted are put back",
                n - u.unshown - u.unclear
            );
            if u.unclear > 0 {
                why += &format!(
                    "; the runner refused to clear {}, which show this call's picture until a clear tried every second works",
                    u.unclear
                );
            }
            if u.unshown > 0 {
                why += &format!(
                    "; the runner refused to paint back {} earlier picture(s), which stay their holder's and are tried again every second (meanwhile {})",
                    u.unshown,
                    if u.shown {
                        "those textures show their own picture"
                    } else {
                        "this call's picture shows there until the runner clears it"
                    }
                );
            }
            return Err(why);
        }
        Ok(painted)
    }

    /// Puts back what a failed call painted over: the earlier holder's
    /// picture (the pick's colour too, so the pick still follows it), or
    /// none. An earlier picture the runner refuses stays its holder's: this
    /// call's picture is cleared from it if the runner lets it, and
    /// [`Book::retry`] paints it back. A texture nobody held before whose
    /// clear the runner refuses keeps this call's picture counted until a
    /// retried clear works.
    fn undo(
        &mut self,
        r: &mut dyn Runner,
        before: Vec<(Id, Option<(Holder, Arc<Picture>)>)>,
    ) -> Undone {
        let mut clear: Vec<Id> = Vec::new();
        // The earlier pictures, one runner call each.
        let mut back: Vec<(Arc<Picture>, Vec<Id>)> = Vec::new();
        for (id, old) in before {
            match old {
                None => {
                    self.held.remove(&id);
                    clear.push(id);
                }
                Some((h, pic)) => {
                    self.held.insert(id, (h, pic.clone()));
                    match back.iter_mut().find(|(bp, _)| Arc::ptr_eq(bp, &pic)) {
                        Some((_, ids)) => ids.push(id),
                        None => back.push((pic, vec![id])),
                    }
                }
            }
        }
        let mut waiting: Vec<Id> = Vec::new();
        for (pic, ids) in back {
            if !accepted(self.show(r, &ids, &pic)) {
                waiting.extend(ids);
            }
        }
        let unclear = if accepted(self.clear(r, &clear)) {
            0
        } else {
            clear.len()
        };
        let shown = waiting.is_empty() || accepted(self.clear(r, &waiting));
        Undone {
            unshown: waiting.len(),
            unclear,
            shown,
        }
    }

    /// Gives back those of `ids` that `who` holds; with no `who` (the F9
    /// console's clear), all of them, whoever holds them. How many had an
    /// override. What the runner then still shows of ours is owed, and
    /// tried again every second.
    pub(crate) fn give_back(
        &mut self,
        r: &mut dyn Runner,
        ids: &[Id],
        who: Option<&Holder>,
    ) -> Result<usize, String> {
        self.settle(r);
        let mine: Vec<Id> = ids
            .iter()
            .copied()
            .filter(|id| match (self.holder(*id), who) {
                (Some(h), Some(w)) => h == w,
                (_, None) => true,
                (None, Some(_)) => false,
            })
            .collect();
        if mine.is_empty() {
            return Ok(0);
        }
        for id in &mine {
            self.held.remove(id);
        }
        let why = match self.clear(r, &mine) {
            Ok(n) if n >= 0 => return Ok(n as usize),
            Ok(n) => format!("the runner refused to give back {} ({n})", list(&mine)),
            Err(why) => why,
        };
        let owed = mine.iter().filter(|id| self.shown.contains_key(id)).count();
        if owed > 0 {
            Err(format!("{why} ({owed} tried again every second)"))
        } else {
            Err(why)
        }
    }

    /// The mod is going: nothing will tick again, so every override the
    /// book knows of (held, or still on the runner) is cleared now, asked a
    /// few times. The textures the runner still shows a picture of ours on
    /// after that, which stay until the game ends.
    pub(crate) fn retire(&mut self, r: &mut dyn Runner) -> usize {
        self.held.clear();
        (self.refused, self.next_try) = (false, None);
        for _ in 0..RETIRE_TRIES {
            let ids = self.owed();
            if ids.is_empty() || accepted(self.clear(r, &ids)) {
                break;
            }
        }
        self.shown.len()
    }
}

fn list(ids: &[Id]) -> String {
    let mut s: Vec<String> = ids
        .iter()
        .take(4)
        .map(|(p, i)| format!("{p:08x}:{i}"))
        .collect();
    if ids.len() > 4 {
        s.push(format!("and {} more", ids.len() - 4));
    }
    s.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A runner that keeps what is painted (by the picture's first byte),
    /// and fails when told to.
    #[derive(Default)]
    struct Fake {
        painted: HashMap<Id, u8>,
        fail_replace_after: Option<usize>,
        fail_clear: bool,
        replaces: usize,
        clears: usize,
    }
    impl Runner for Fake {
        fn replace(&mut self, ids: &[Id], _: u32, _: u32, rgba: &[u8]) -> Result<i32, String> {
            if self.fail_replace_after.is_some_and(|k| self.replaces >= k) {
                return Ok(-1);
            }
            self.replaces += 1;
            for id in ids {
                self.painted.insert(*id, rgba[0]);
            }
            Ok(ids.len() as i32)
        }
        fn clear(&mut self, ids: &[Id]) -> Result<i32, String> {
            self.clears += 1;
            if self.fail_clear {
                return Err("no runner".into());
            }
            Ok(ids
                .iter()
                .filter(|id| self.painted.remove(id).is_some())
                .count() as i32)
        }
    }

    const X: Id = (1, 1);
    const Y: Id = (1, 2);

    fn pic(colour: u8) -> Arc<Picture> {
        Arc::new(Picture {
            width: 1,
            height: 1,
            rgba: vec![colour, 0, 0, 255],
        })
    }
    fn with(colour: u8, ids: &[Id]) -> Paint {
        Paint {
            ids: ids.to_vec(),
            picture: pic(colour),
        }
    }
    fn on(ids: &[Id]) -> Vec<Paint> {
        vec![with(1, ids)]
    }
    fn res(name: &str) -> Holder {
        Holder::Resource(name.into())
    }

    #[test]
    fn a_stopping_resource_leaves_a_newer_picture() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &on(&[X])).unwrap();
        b.paint(&mut r, &Holder::Console, &on(&[X])).unwrap();
        let a = b.held_by(&res("a"));
        assert_eq!(b.give_back(&mut r, &a, Some(&res("a"))), Ok(0));
        assert!(r.painted.contains_key(&X), "the console's picture stays");
        assert_eq!(b.holder(X), Some(&Holder::Console));
        // Another resource can't clear it either; the console can.
        assert_eq!(b.give_back(&mut r, &[X], Some(&res("b"))), Ok(0));
        assert_eq!(b.give_back(&mut r, &[X], None), Ok(1));
        assert!(r.painted.is_empty() && b.holder(X).is_none());
    }

    #[test]
    fn a_failed_give_back_is_kept_and_tried_again() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &on(&[X, Y])).unwrap();
        r.fail_clear = true;
        assert!(b.give_back(&mut r, &[X, Y], Some(&res("a"))).is_err());
        assert_eq!(b.owed().len(), 2);
        assert!(b.held_by(&res("a")).is_empty());
        // Painted again meanwhile: that one is no longer owed.
        r.fail_clear = false;
        b.paint(&mut r, &res("b"), &on(&[Y])).unwrap();
        assert_eq!(b.owed().len(), 0);
        assert!(!r.painted.contains_key(&X) && r.painted.contains_key(&Y));
    }

    #[test]
    fn a_failed_give_back_is_tried_again_on_its_own() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &on(&[X])).unwrap();
        r.fail_clear = true;
        assert!(b.give_back(&mut r, &[X], Some(&res("a"))).is_err());
        let t = Instant::now();
        b.retry(&mut r, t);
        assert_eq!((r.clears, b.owed().len()), (2, 1), "tried, still failing");
        // Not again within the second, however often the frame asks.
        b.retry(&mut r, t + RETRY / 2);
        assert_eq!(r.clears, 2);
        // The runner works again: the next try clears it, with no one
        // painting or clearing meanwhile.
        r.fail_clear = false;
        b.retry(&mut r, t + RETRY);
        assert_eq!((r.clears, b.owed().len()), (3, 0));
        assert!(r.painted.is_empty());
        // Nothing owed: no runner calls.
        b.retry(&mut r, t + RETRY * 5);
        assert_eq!(r.clears, 3);
    }

    #[test]
    fn the_pick_leaves_what_others_hold() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &on(&[X])).unwrap();
        assert_eq!(b.paint(&mut r, &Holder::Pick, &on(&[X, Y])), Ok(1));
        assert_eq!(b.holder(X), Some(&res("a")));
        // The pick ending gives back only its own.
        assert_eq!(b.give_back(&mut r, &[X, Y], Some(&Holder::Pick)), Ok(1));
        assert!(r.painted.contains_key(&X) && !r.painted.contains_key(&Y));
        // A resource may take over a picked texture.
        b.paint(&mut r, &Holder::Pick, &on(&[Y])).unwrap();
        b.paint(&mut r, &res("a"), &on(&[Y])).unwrap();
        assert_eq!(b.give_back(&mut r, &[Y], Some(&Holder::Pick)), Ok(0));
        assert!(r.painted.contains_key(&Y));
    }

    #[test]
    fn a_failing_second_picture_gives_the_first_back() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        r.fail_replace_after = Some(1);
        let why = b
            .paint(&mut r, &res("a"), &[with(1, &[X]), with(2, &[Y])])
            .unwrap_err();
        assert!(why.contains("put back"), "{why}");
        assert!(r.painted.is_empty());
        assert!(b.held_by(&res("a")).is_empty());
        // Refused on the first picture: nothing changed, no note.
        let why = b.paint(&mut r, &res("a"), &on(&[X])).unwrap_err();
        assert!(!why.contains("put back"), "{why}");
    }

    #[test]
    fn a_failed_request_puts_back_the_earlier_picture() {
        // a painted X with picture 7. b paints X, then fails on Y: X shows
        // a's picture again, and a holds it.
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(7, &[X])]).unwrap();
        struct FailY<'a>(&'a mut Fake);
        impl Runner for FailY<'_> {
            fn replace(&mut self, ids: &[Id], w: u32, h: u32, p: &[u8]) -> Result<i32, String> {
                if ids.contains(&Y) {
                    return Ok(-1);
                }
                self.0.replace(ids, w, h, p)
            }
            fn clear(&mut self, ids: &[Id]) -> Result<i32, String> {
                self.0.clear(ids)
            }
        }
        let why = b
            .paint(
                &mut FailY(&mut r),
                &res("b"),
                &[with(1, &[X]), with(2, &[Y])],
            )
            .unwrap_err();
        assert!(
            why.contains("put back") && !why.contains("could not"),
            "{why}"
        );
        assert_eq!(r.painted.get(&X), Some(&7), "a's picture is back");
        assert_eq!(b.holder(X), Some(&res("a")));
        assert!(b.held_by(&res("b")).is_empty());
        // a stopping still gives it back.
        assert_eq!(b.give_back(&mut r, &[X], Some(&res("a"))), Ok(1));
        assert!(r.painted.is_empty());
    }

    #[test]
    fn a_refused_put_back_stays_its_holders_and_is_tried_again() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(7, &[X])]).unwrap();
        // The second picture and the repaint both refused.
        r.fail_replace_after = Some(2);
        let why = b
            .paint(&mut r, &res("b"), &[with(1, &[X]), with(2, &[Y])])
            .unwrap_err();
        assert!(why.contains("refused to paint back 1 earlier"), "{why}");
        assert!(why.contains("show their own picture"), "{why}");
        // b's picture is gone, X stays a's, waiting to be painted back.
        assert!(r.painted.is_empty());
        assert_eq!(b.holder(X), Some(&res("a")));
        assert_eq!(b.pending(), (0, 1));
        // Still refused: kept, tried again a second later.
        let t = Instant::now();
        b.retry(&mut r, t);
        assert_eq!(b.pending(), (0, 1));
        r.fail_replace_after = None;
        b.retry(&mut r, t + RETRY / 2);
        assert_eq!(b.pending(), (0, 1), "not within the second");
        b.retry(&mut r, t + RETRY);
        assert_eq!(b.pending(), (0, 0));
        assert_eq!(r.painted.get(&X), Some(&7), "a's picture is back");
        // And a stopping still gives it back.
        assert_eq!(b.give_back(&mut r, &[X], Some(&res("a"))), Ok(1));
        assert!(r.painted.is_empty());
    }

    #[test]
    fn a_waiting_put_back_ends_with_a_newer_paint_or_its_holder() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(7, &[X])]).unwrap();
        r.fail_replace_after = Some(2);
        let _ = b.paint(&mut r, &res("b"), &[with(1, &[X]), with(2, &[Y])]);
        r.fail_replace_after = None;
        // The console paints X meanwhile: a's put-back is over.
        b.paint(&mut r, &Holder::Console, &[with(9, &[X])]).unwrap();
        assert_eq!(b.pending(), (0, 0));
        b.retry(&mut r, Instant::now());
        assert_eq!(r.painted.get(&X), Some(&9));
        // Again, and a stops while waiting: nothing is painted back.
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(7, &[X])]).unwrap();
        r.fail_replace_after = Some(2);
        let _ = b.paint(&mut r, &res("b"), &[with(1, &[X]), with(2, &[Y])]);
        r.fail_replace_after = None;
        let a = b.held_by(&res("a"));
        assert_eq!(a, vec![X]);
        b.give_back(&mut r, &a, Some(&res("a"))).unwrap();
        b.retry(&mut r, Instant::now());
        assert_eq!(b.pending(), (0, 0));
        assert!(r.painted.is_empty() && b.holder(X).is_none());
    }

    #[test]
    fn the_pictures_kept_are_capped_for_everyone_together() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.most_bytes = 12;
        // One 4-byte picture on two textures counts once.
        let shared = with(1, &[X, Y]);
        b.paint(&mut r, &res("a"), &[shared]).unwrap();
        assert_eq!(b.kept_bytes(), 4);
        b.paint(&mut r, &res("b"), &[with(2, &[(2, 1)])]).unwrap();
        assert_eq!(b.kept_bytes(), 8);
        // A third resource's two pictures would make 16: refused before
        // any paint.
        let before = r.replaces;
        let why = b
            .paint(&mut r, &res("c"), &[with(3, &[(3, 1)]), with(4, &[(3, 2)])])
            .unwrap_err();
        assert!(why.contains("at most"), "{why}");
        assert_eq!(r.replaces, before);
        // The peak counts a picture being replaced: b's new picture fits
        // only once b's old one is given back.
        b.most_bytes = 8;
        assert!(b.paint(&mut r, &res("b"), &[with(5, &[(2, 1)])]).is_err());
        b.give_back(&mut r, &[(2, 1)], Some(&res("b"))).unwrap();
        b.paint(&mut r, &res("b"), &[with(5, &[(2, 1)])]).unwrap();
        assert_eq!(b.kept_bytes(), 8);
    }

    #[test]
    fn a_refused_clear_after_a_failed_request_is_owed_and_counted() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.most_bytes = 8;
        // X held by nobody before; the second picture is refused, and so
        // is the clear that should take X's new picture away.
        r.fail_replace_after = Some(1);
        r.fail_clear = true;
        let why = b
            .paint(&mut r, &res("a"), &[with(1, &[X]), with(2, &[Y])])
            .unwrap_err();
        assert!(why.contains("0 of the 1 texture(s)"), "{why}");
        assert!(why.contains("refused to clear 1"), "{why}");
        // Nobody holds X, the clear is owed, and its picture still counts.
        assert_eq!(b.holder(X), None);
        assert_eq!(b.pending(), (1, 0));
        assert_eq!(b.kept_bytes(), 4);
        assert_eq!(r.painted.get(&X), Some(&1));
        // So a request that fits only without it is refused meanwhile.
        r.fail_replace_after = None;
        let big = Paint {
            ids: vec![(4, 1)],
            picture: Arc::new(Picture {
                width: 2,
                height: 1,
                rgba: vec![5; 8],
            }),
        };
        let before = r.replaces;
        assert!(b.paint(&mut r, &res("b"), &[big]).is_err());
        assert_eq!(r.replaces, before);
        // The runner recovers: the retry clears X and frees its bytes.
        r.fail_clear = false;
        b.retry(&mut r, Instant::now());
        assert_eq!(b.pending(), (0, 0));
        assert_eq!(b.kept_bytes(), 0);
        assert!(r.painted.is_empty());
        let big = Paint {
            ids: vec![(4, 1)],
            picture: Arc::new(Picture {
                width: 2,
                height: 1,
                rgba: vec![5; 8],
            }),
        };
        assert_eq!(b.paint(&mut r, &res("b"), &[big]), Ok(1));
    }

    #[test]
    fn a_refused_give_back_keeps_its_bytes_counted() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(1, &[X])]).unwrap();
        r.fail_clear = true;
        assert!(b.give_back(&mut r, &[X], Some(&res("a"))).is_err());
        assert_eq!((b.holder(X), b.kept_bytes()), (None, 4));
        r.fail_clear = false;
        b.retry(&mut r, Instant::now());
        assert_eq!(b.kept_bytes(), 0);
    }

    #[test]
    fn a_second_failed_clear_on_an_owed_texture_keeps_its_picture_counted() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.most_bytes = 8;
        b.paint(&mut r, &res("a"), &[with(1, &[X])]).unwrap();
        r.fail_clear = true;
        assert!(b.give_back(&mut r, &[X], Some(&res("a"))).is_err());
        assert_eq!((b.pending(), b.kept_bytes()), ((1, 0), 4));
        // The F9 console clears it again, and that fails too: the picture
        // still on the runner stays counted and owed.
        assert!(b.give_back(&mut r, &[X], None).is_err());
        assert_eq!((b.pending(), b.kept_bytes()), ((1, 0), 4));
        let t = Instant::now();
        b.retry(&mut r, t);
        assert_eq!((b.pending(), b.kept_bytes()), ((1, 0), 4));
        assert_eq!(r.painted.get(&X), Some(&1));
        // Meanwhile a request that fits only without it is refused.
        let big = || Paint {
            ids: vec![Y],
            picture: Arc::new(Picture {
                width: 2,
                height: 1,
                rgba: vec![5; 8],
            }),
        };
        assert!(b.paint(&mut r, &res("b"), &[big()]).is_err());
        // The runner recovers: the retry clears it and frees its bytes.
        r.fail_clear = false;
        b.retry(&mut r, t + RETRY);
        assert_eq!((b.pending(), b.kept_bytes()), ((0, 0), 0));
        assert!(r.painted.is_empty());
        assert_eq!(b.paint(&mut r, &res("b"), &[big()]), Ok(1));
    }

    #[test]
    fn stopping_during_a_failed_put_back_keeps_the_picture_left_on_the_runner() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(7, &[X])]).unwrap();
        // b's second picture, a's repaint and the clear of b's picture are
        // all refused: X stays a's, and b's picture is what shows there.
        r.fail_replace_after = Some(2);
        r.fail_clear = true;
        let why = b
            .paint(&mut r, &res("b"), &[with(1, &[X]), with(2, &[Y])])
            .unwrap_err();
        assert!(why.contains("this call's picture shows there"), "{why}");
        assert_eq!(b.holder(X), Some(&res("a")));
        assert_eq!(r.painted.get(&X), Some(&1));
        assert_eq!((b.pending(), b.kept_bytes()), ((0, 1), 8));
        // a stops while waiting, and its clear is refused too: b's picture,
        // the one on the runner, stays owed and counted, not a's.
        assert!(b.give_back(&mut r, &[X], Some(&res("a"))).is_err());
        assert_eq!(b.holder(X), None);
        assert_eq!((b.pending(), b.kept_bytes()), ((1, 0), 4));
        assert_eq!(b.shown[&X].rgba[0], 1, "b's picture is the one counted");
        // Nothing paints a's picture back; the retry clears X once it can.
        r.fail_replace_after = None;
        r.fail_clear = false;
        b.retry(&mut r, Instant::now());
        assert_eq!((b.pending(), b.kept_bytes()), ((0, 0), 0));
        assert!(r.painted.is_empty());
    }

    #[test]
    fn a_failed_request_paints_the_picks_colour_back() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &Holder::Pick, &[with(3, &[X])]).unwrap();
        // Only Y is refused.
        struct FailY<'a>(&'a mut Fake);
        impl Runner for FailY<'_> {
            fn replace(&mut self, ids: &[Id], w: u32, h: u32, p: &[u8]) -> Result<i32, String> {
                if ids.contains(&Y) {
                    return Ok(-1);
                }
                self.0.replace(ids, w, h, p)
            }
            fn clear(&mut self, ids: &[Id]) -> Result<i32, String> {
                self.0.clear(ids)
            }
        }
        let paints = [with(1, &[X]), with(2, &[Y])];
        assert!(
            b.paint(&mut FailY(&mut r), &Holder::Console, &paints)
                .is_err()
        );
        // Still the pick's, in its colour: the pick's stop gives it back.
        assert_eq!(b.holder(X), Some(&Holder::Pick));
        assert_eq!(r.painted.get(&X), Some(&3));
        assert_eq!(b.give_back(&mut r, &[X], Some(&Holder::Pick)), Ok(1));
        assert!(r.painted.is_empty());
    }

    #[test]
    fn retiring_clears_everything_and_says_what_stays() {
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(1, &[X])]).unwrap();
        b.paint(&mut r, &Holder::Console, &[with(2, &[Y])]).unwrap();
        r.fail_clear = true;
        assert_eq!(b.retire(&mut r), 2);
        assert_eq!(r.clears, RETIRE_TRIES);
        r.fail_clear = false;
        let (mut b, mut r) = (Book::default(), Fake::default());
        b.paint(&mut r, &res("a"), &[with(1, &[X])]).unwrap();
        b.paint(&mut r, &Holder::Pick, &[with(2, &[Y])]).unwrap();
        assert_eq!(b.retire(&mut r), 0);
        assert!(r.painted.is_empty() && b.held_count() == 0);
    }
}
