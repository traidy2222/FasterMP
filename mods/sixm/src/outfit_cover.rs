//! Nude characters dressed on this player's screen ([`crate::hide_nudity`]).
//!
//! A person is drawn from pieces, each in a category (see `variants`): a
//! body under the clothes (`bodyuppers` and `bodylowers`, or `basetops` and
//! `basebottoms`), then shirts, pants and the rest. A nude one has the body
//! and nothing over it: the game's nudist models, and anyone whose clothes
//! were taken off. Whether a clothing item fits is the game's to say per body
//! context (the two kinds of body), not per model: a nudist took a t-shirt
//! and shorts off another model's passer-by and kept their own skin, face
//! and hair (checked live 2026-12-17). The body context isn't the sex,
//! though: a woman took a man's clothes and they clipped through her. So a
//! nude person here gets the t-shirt and bottoms of someone clothed of the
//! same body context and sex, one of several seen in the crowd and picked by
//! who they are, so a crowd isn't dressed alike. A man gets the pair checked
//! live until one is seen.
//!
//! Nothing is sent: only this game's copy of them is dressed. What is put on
//! is taken off again when the setting is, and once they wear clothes of
//! their own in its place.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, game, natives as n};

use super::{BASE_VARIANT, base, ped_object, put_on, variants};

/// The hash the game names a category by.
const fn joaat(name: &str) -> u32 {
    let b = name.as_bytes();
    let mut h: u32 = 0;
    let mut i = 0;
    while i < b.len() {
        h = h.wrapping_add(b[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

/// The two layers of body under the clothes, in either of the two ways models
/// have them (as `strip` reads them).
const BODY: [[u32; 2]; 2] = [
    [joaat("basetops"), joaat("basebottoms")],
    [joaat("bodyuppers"), joaat("bodylowers")],
];

/// What covers the chest, and what covers the hips, each also as its `alt`
/// version. A dress or costume covers both. A woman in a bra isn't nude: the
/// crowd has some (seen live 2026-12-17).
const TOPS: [&str; 10] = [
    "shirts", "tshirts", "tanktops", "sweatshirts", "hoodies", "jackets", "coats", "dress", "costume", "bras",
];
const BOTTOMS: [&str; 5] = ["pants", "shorts", "skirts", "dress", "costume"];
/// A nude man's genitals are a piece of their own (a nudist had one in it,
/// men in clothes none; seen live 2026-12-17). Under lent bottoms it clips
/// through them, so it comes off with them on. It can't be put back: put on
/// like clothes, as described or as for clothes, at once or a second after
/// the lent clothes came off, the game takes it and never draws it again
/// (2026-12-17). So it comes back only with the person, made again.
const GENITALS: u32 = joaat("bodygenitals");

/// What may be lent: plain everyday pieces, never an `alt` version.
const LEND_TOPS: [&str; 3] = ["tshirts", "tanktops", "shirts"];
const LEND_BOTTOMS: [&str; 2] = ["shorts", "pants"];

fn among(category: u32, names: &[&str], alt: bool) -> bool {
    names.iter().any(|n| {
        joaat(n) == category || (alt && joaat(&format!("alt{n}")) == category)
    })
}

/// An item and the variant (its colour and cut) it was seen in.
type Piece = (u32, Option<u32>);
/// A top and bottoms, off one person.
type Outfit = (Piece, Piece);

/// A t-shirt and shorts that went on a male nudist of body context 0, both
/// taken off a passer-by of another model (checked live 2026-12-17).
const CHECKED: Outfit = ((0xd6f1_faf5, None), (0xf39b_537b, None));

/// How many outfits are kept for each kind of body.
const OUTFITS: usize = 12;

/// The sex a model's name says: `a_f_y_…`, `s_m_m_…`, `…_player02_f_00`.
/// None when it doesn't say (story characters, some named ones).
fn sex_in_name(name: &str) -> Option<bool> {
    let parts: Vec<&str> = name.split('_').collect();
    let at = |i: usize| parts.get(i).copied();
    let said = |p: Option<&str>| match p {
        Some("m") => Some(true),
        Some("f") => Some(false),
        _ => None,
    };
    // A one-letter kind first (a, g, s, u...), then the sex.
    if at(0).is_some_and(|k| k.len() == 1) && let Some(male) = said(at(1)) {
        return Some(male);
    }
    // Or the sex just before a number at the end.
    let n = parts.len();
    if n >= 2 && parts[n - 1].chars().all(|c| c.is_ascii_digit()) {
        return said(at(n - 2));
    }
    None
}

/// Every model in the ped list whose name says its sex: true for men.
static SEXES: LazyLock<HashMap<u64, bool>> = LazyLock::new(|| {
    include_str!("../../../apps/sixm-server/resources/peds/peds.txt")
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| {
            let mut f = l.split('|');
            let (_, name, hex) = (f.next()?, f.next()?, f.next()?);
            Some((u64::from_str_radix(hex.trim(), 16).ok()?, sex_in_name(name)?))
        })
        .collect()
});

/// Whether `ped` is a man: by its model's name, else by asking the game.
fn male(m: &Mod, ped: Guid) -> Option<bool> {
    let model = crate::world::model_of(m, ped)?;
    if let Some(&male) = SEXES.get(&model) {
        return Some(male);
    }
    m.call(n::IS_PED_MALE, &Args::new().guid(ped)).map(|r| r.bool())
}

/// The outfit of `outfits` that `ped` wears, the same each time: the next
/// one along on each later try, in case one won't go on them.
fn pick<T: Copy>(outfits: &[T], ped: Guid, attempt: u8) -> Option<T> {
    if outfits.is_empty() {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ped.hash(&mut h);
    let at = h.finish().wrapping_add(u64::from(attempt));
    Some(outfits[(at % outfits.len() as u64) as usize])
}

/// The outfit for `ped`: one the fewest of `others` wear, the one [`pick`]
/// gives among those, so two people seen together aren't dressed alike while
/// there are outfits enough.
fn choose(outfits: &[Outfit], others: &[Outfit], ped: Guid, attempt: u8) -> Option<Outfit> {
    let used = |o: &Outfit| others.iter().filter(|w| *w == o).count();
    let least = outfits.iter().map(used).min()?;
    let free: Vec<Outfit> = outfits.iter().copied().filter(|o| used(o) == least).collect();
    pick(&free, ped, attempt)
}

/// How `piece` goes on `ped`: in its lender's variant where that fits their
/// body, else the base one, as remote players' clothes are put on (`dress`).
/// A woman's t-shirt asked for without either never took (2026-12-17).
fn keyed(ped: Guid, (item, variant): Piece) -> Option<(u32, u32)> {
    variant
        .and_then(|v| variants::variant_context(ped, item, v).map(|ctx| (ctx, v)))
        .or_else(|| variants::variant_context(ped, item, BASE_VARIANT).map(|ctx| (ctx, BASE_VARIANT)))
}

/// What a person drawn with `worn` lacks: a top, bottoms. None when they
/// have no body under their clothes (a model whose clothes are its skin:
/// nothing can be told or put on) or lack neither.
fn lacks(worn: &[(u32, u32)]) -> Option<(bool, bool)> {
    let has = |c: u32| worn.iter().any(|&(_, cat)| cat == c);
    if !BODY.iter().any(|[up, down]| has(*up) && has(*down)) {
        return None;
    }
    let top = worn.iter().any(|&(_, c)| among(c, &TOPS, true));
    let bottom = worn.iter().any(|&(_, c)| among(c, &BOTTOMS, true));
    (!top || !bottom).then_some((!top, !bottom))
}

/// A top and bottoms this clothed person could lend, both theirs.
fn lendable(worn: &[(u32, u32)]) -> Option<(u32, u32)> {
    let find = |names: &[&str]| {
        names.iter().find_map(|n| worn.iter().find(|&&(item, c)| item != 0 && c == joaat(n)).map(|&(i, _)| i))
    };
    Some((find(&LEND_TOPS)?, find(&LEND_BOTTOMS)?))
}

/// Tries at one person before waiting, and the wait before trying again
/// (with other outfits).
const TRIES: u8 = 3;
const TRY_AGAIN: Duration = Duration::from_secs(15);
/// How long someone covered isn't read again.
const SETTLED: Duration = Duration::from_secs(10);
/// How long someone waits for an outfit for their kind of body to be seen.
const NO_OUTFIT: Duration = Duration::from_secs(2);
/// How long after asking the game for clothes to read whether they went on.
const APPLIED: Duration = Duration::from_secs(1);
/// How far from this player people are looked at.
const NEAR: f32 = 120.0;

#[derive(Default)]
struct Dressed {
    /// What was put on them here, and in which part (true: the top).
    items: Vec<(u32, bool)>,
    /// Tries since the last wait, and when the last was.
    tries: u8,
    last_try: Option<Instant>,
    /// Every try so far: each picks the next outfit along.
    attempt: u8,
    /// The outfit they were given, and the kind of body it was for.
    outfit: Option<((u32, bool), Outfit)>,
    /// Re-dressed once already, to wear something no one else here does.
    changed: bool,
}

#[derive(Default)]
struct Cover {
    /// Per body context and sex (true: men), tops and bottoms seen on
    /// someone clothed, each pair off one person.
    lent: HashMap<(u32, bool), Vec<Outfit>>,
    dressed: HashMap<Guid, Dressed>,
    /// People not read again before then: covered, or waiting.
    later: HashMap<Guid, Instant>,
    /// Why someone nude isn't dressed yet, for the `nudity` command.
    waiting: HashMap<Guid, &'static str>,
}

static COVER: LazyLock<Mutex<Cover>> = LazyLock::new(Default::default);

fn cover() -> MutexGuard<'static, Cover> {
    COVER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `ped` left nude for now, and why, read again at `until`.
fn hold(c: &mut Cover, ped: Guid, why: &'static str, until: Instant) {
    c.waiting.insert(ped, why);
    c.later.insert(ped, until);
}

/// What to do for one person, from what they wear and what was put on here.
#[derive(Debug, PartialEq)]
enum Step {
    Nothing,
    /// Take these of ours off: their own clothes cover that part now.
    Off(Vec<u32>),
    /// Put a top on, bottoms, or both.
    On { top: bool, bottom: bool },
}

fn step(worn: &[(u32, u32)], ours: &[(u32, bool)]) -> Step {
    let mine = |item: u32| ours.iter().any(|&(i, _)| i == item);
    let theirs: Vec<(u32, u32)> = worn.iter().copied().filter(|&(i, _)| !mine(i)).collect();
    let own_top = theirs.iter().any(|&(_, c)| among(c, &TOPS, true));
    let own_bottom = theirs.iter().any(|&(_, c)| among(c, &BOTTOMS, true));
    let off: Vec<u32> = ours
        .iter()
        .filter(|&&(_, top)| if top { own_top } else { own_bottom })
        .map(|&(i, _)| i)
        .collect();
    if !off.is_empty() {
        return Step::Off(off);
    }
    match lacks(worn) {
        Some((top, bottom)) => Step::On { top, bottom },
        None => Step::Nothing,
    }
}

/// The most people dressed in one look round: each costs the game a redraw.
const AT_ONCE: usize = 4;
/// The most people read in one round, each under the game's lock.
const LOOKED_AT: usize = 16;

/// One look round: the nearest people in `peds` but `skip` dressed where
/// they are nude, and what was put on taken off where it is no longer needed.
/// The covered aren't read again for a while, so the nude near this player
/// are got to first.
pub(crate) fn tick(m: &Mod, peds: &[Guid], skip: &[Guid]) {
    let Some(b) = base() else { return };
    let now = Instant::now();
    let mut c = cover();
    c.dressed.retain(|g, _| peds.contains(g));
    c.later.retain(|g, at| peds.contains(g) && *at > now);
    c.waiting.retain(|g, _| peds.contains(g));
    let Some(me) = game::player_ped(m).and_then(|p| game::coords(m, p)) else { return };
    let mut near: Vec<(f32, Guid)> = peds
        .iter()
        .copied()
        .filter(|g| !skip.contains(g) && !c.later.contains_key(g))
        .filter_map(|g| Some((game::coords(m, g)?.distance(me), g)))
        .filter(|&(d, _)| d < NEAR)
        .collect();
    near.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut asked = 0;
    let mut changed = false;
    for (_, g) in near.into_iter().take(LOOKED_AT) {
        let Some(worn) = variants::with_drawn_categories(g, |_, _, worn| Some(worn.to_vec())) else {
            c.later.insert(g, now + SETTLED);
            continue;
        };
        let ours = c.dressed.get(&g).map(|d| d.items.clone()).unwrap_or_default();
        // Enough outfits for both sexes: no need to read who could lend.
        let full = c.lent.len() >= 2 && c.lent.values().all(|o| o.len() >= OUTFITS);
        if !full
            && ours.is_empty()
            && lacks(&worn).is_none()
            && let Some(pair) = lendable(&worn)
            && let Some(context) = variants::context_of(g)
            && let Some(sex) = male(m, g)
        {
            let outfits = c.lent.entry((context, sex)).or_default();
            if outfits.len() < OUTFITS && !outfits.iter().any(|((t, _), (b, _))| (*t, *b) == pair) {
                let seen = variants::active_variants(g, &[pair.0, pair.1]).unwrap_or_default();
                let variant = |item: u32| seen.iter().find(|&&(i, _)| i == item).map(|&(_, v)| v);
                outfits.push(((pair.0, variant(pair.0)), (pair.1, variant(pair.1))));
            }
        }
        match step(&worn, &ours) {
            Step::Nothing => {
                c.waiting.remove(&g);
                c.later.insert(g, now + SETTLED);
                // Dressed like someone else here while an outfit no one wears
                // has been seen since: once, and one person a round, changed.
                let Some(d) = c.dressed.get(&g) else { continue };
                let Some((key, outfit)) = d.outfit else { continue };
                if changed || d.changed || d.items.is_empty() {
                    continue;
                }
                let others = worn_by_others(&c, g, key);
                let free = c.lent.get(&key).is_some_and(|o| o.iter().any(|x| !others.contains(x)));
                if !others.contains(&outfit) || !free {
                    continue;
                }
                changed = true;
                let d = c.dressed.get_mut(&g).expect("read above");
                for &(item, _) in &d.items {
                    take_off(m, g, item);
                }
                *d = Dressed { changed: true, ..Dressed::default() };
                c.later.insert(g, now + APPLIED);
            }
            Step::Off(items) => {
                for item in &items {
                    take_off(m, g, *item);
                }
                if let Some(d) = c.dressed.get_mut(&g) {
                    d.items.retain(|(i, _)| !items.contains(i));
                }
                c.later.insert(g, now + APPLIED);
            }
            Step::On { top, bottom } => {
                if asked >= AT_ONCE {
                    continue;
                }
                let Some(context) = variants::context_of(g) else {
                    hold(&mut c, g, "body can't be read", now + SETTLED);
                    continue;
                };
                let Some(sex) = male(m, g) else {
                    hold(&mut c, g, "sex unknown", now + SETTLED);
                    continue;
                };
                let (tries, last, attempt) =
                    c.dressed.get(&g).map_or((0, None, 0), |d| (d.tries, d.last_try, d.attempt));
                if tries >= TRIES && let Some(last) = last {
                    if now.saturating_duration_since(last) < TRY_AGAIN {
                        hold(&mut c, g, "clothes didn't go on, trying others soon", last + TRY_AGAIN);
                        continue;
                    }
                    if let Some(d) = c.dressed.get_mut(&g) {
                        d.tries = 0;
                    }
                }
                let key = (context, sex);
                let others = worn_by_others(&c, g, key);
                let seen = c.lent.get(&key).and_then(|o| choose(o, &others, g, attempt));
                let Some(outfit) = seen.or((context == 0 && sex).then_some(CHECKED)) else {
                    let why = if sex { "no men's outfit seen yet" } else { "no women's outfit seen yet" };
                    hold(&mut c, g, why, now + NO_OUTFIT);
                    continue;
                };
                let (t, bt) = outfit;
                let d = c.dressed.entry(g).or_default();
                d.tries += 1;
                d.attempt = d.attempt.wrapping_add(1);
                d.last_try = Some(now);
                d.outfit = Some((key, outfit));
                asked += 1;
                if let Some(object) = ped_object(b, g) {
                    for (want, piece, is_top) in [(top, t, true), (bottom, bt, false)] {
                        // Asked again on a later try if it didn't take.
                        if want && put_on(b, object, piece.0, keyed(g, piece)) && !d.items.iter().any(|&(i, _)| i == piece.0) {
                            d.items.push((piece.0, is_top));
                        }
                    }
                }
                if bottom {
                    for &(item, _) in worn.iter().filter(|&&(i, c)| c == GENITALS && i != 0) {
                        take_off(m, g, item);
                    }
                }
                hold(&mut c, g, "being dressed", now + APPLIED);
            }
        }
    }
}

/// The outfits given to everyone but `ped` with the same kind of body.
fn worn_by_others(c: &Cover, ped: Guid, key: (u32, bool)) -> Vec<Outfit> {
    c.dressed
        .iter()
        .filter(|(g, d)| **g != ped && !d.items.is_empty())
        .filter_map(|(_, d)| d.outfit.filter(|(k, _)| *k == key).map(|(_, o)| o))
        .collect()
}

fn take_off(m: &Mod, ped: Guid, item: u32) {
    let _ = m.call(n::_REMOVE_CLOTHING_ITEM_FROM_PED, &Args::new().guid(ped).hash(item));
}

/// Everything put on here taken off again (the setting turned off, or
/// FasterMP unloading).
pub(crate) fn undo(m: &Mod) {
    let all: Vec<(Guid, Dressed)> = {
        let mut c = cover();
        c.later.clear();
        c.waiting.clear();
        c.dressed.drain().collect()
    };
    for (g, d) in all {
        if crate::world::existence(m, g) != Some(false) {
            for (item, _) in d.items {
                take_off(m, g, item);
            }
        }
    }
}

/// For the `nudity` command.
pub(crate) fn report() -> String {
    let c = cover();
    let dressed = c.dressed.values().filter(|d| !d.items.is_empty()).count();
    let mut lent: Vec<String> = c
        .lent
        .iter()
        .map(|((ctx, male), o)| format!("{} (context {ctx}): {} outfits", if *male { "men" } else { "women" }, o.len()))
        .collect();
    lent.sort();
    let mut why: Vec<(&str, usize)> = Vec::new();
    for reason in c.waiting.values() {
        match why.iter_mut().find(|(r, _)| r == reason) {
            Some((_, n)) => *n += 1,
            None => why.push((reason, 1)),
        }
    }
    why.sort();
    let waiting = if why.is_empty() {
        "nobody nearby".to_owned()
    } else {
        why.iter().map(|(r, n)| format!("{n} {r}")).collect::<Vec<_>>().join(", ")
    };
    format!(
        "{dressed} people dressed here; still nude: {waiting}; clothes lent: {}",
        if lent.is_empty() { "none seen yet".to_owned() } else { lent.join(", ") }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worn(names: &[&str]) -> Vec<(u32, u32)> {
        names.iter().enumerate().map(|(i, n)| (i as u32 + 1, joaat(n))).collect()
    }

    #[test]
    fn the_nude_lack_what_covers_them() {
        // The nudist checked live: a body, shoes and shades, nothing over it.
        let nudist = worn(&["heads", "bodyuppers", "bodylowers", "skintone", "shoes", "shades", "watches"]);
        assert_eq!(lacks(&nudist), Some((true, true)));
        assert_eq!(lacks(&worn(&["basetops", "basebottoms", "tshirts"])), Some((false, true)));
        assert_eq!(lacks(&worn(&["basetops", "basebottoms", "altpants"])), Some((true, false)));
        assert_eq!(lacks(&worn(&["bodyuppers", "bodylowers", "tshirts", "shorts"])), None);
        assert_eq!(lacks(&worn(&["bodyuppers", "bodylowers", "dress"])), None);
        // A woman in a bra and pants, as the crowd has some.
        assert_eq!(lacks(&worn(&["bodyuppers", "bodylowers", "bras", "pants"])), None);
        // No body under the clothes: nothing can be told.
        assert_eq!(lacks(&worn(&["heads", "skintone"])), None);
    }

    #[test]
    fn only_plain_tops_and_bottoms_are_lent() {
        let clothed = worn(&["bodyuppers", "bodylowers", "hats", "tshirts", "shorts"]);
        assert_eq!(lendable(&clothed), Some((4, 5)));
        assert_eq!(lendable(&worn(&["bodyuppers", "bodylowers", "alttshirts", "shorts"])), None);
        assert_eq!(lendable(&worn(&["bodyuppers", "bodylowers", "jackets", "pants"])), None);
    }

    #[test]
    fn a_nude_person_is_dressed_and_undressed_once_they_wear_their_own() {
        let nudist = worn(&["bodyuppers", "bodylowers"]);
        assert_eq!(step(&nudist, &[]), Step::On { top: true, bottom: true });
        // Ours went on: nothing more to do.
        let mut dressed = nudist.clone();
        dressed.extend([(100, joaat("tshirts")), (101, joaat("shorts"))]);
        let ours = [(100, true), (101, false)];
        assert_eq!(step(&dressed, &ours), Step::Nothing);
        // Their own pants came back: our shorts come off, the t-shirt stays.
        dressed.push((7, joaat("pants")));
        assert_eq!(step(&dressed, &ours), Step::Off(vec![101]));
        // A top of theirs too: ours comes off.
        dressed.push((8, joaat("altshirts")));
        assert_eq!(step(&dressed, &ours), Step::Off(vec![100, 101]));
    }

    #[test]
    fn the_sex_is_read_from_the_model_name() {
        assert_eq!(sex_in_name("a_f_y_aa_nudist_nude_mixed_mid_00"), Some(false));
        assert_eq!(sex_in_name("a_m_m_aa_nudist_nude_mixed_mid_00"), Some(true));
        assert_eq!(sex_in_name("s_f_m_dirtycops_00"), Some(false));
        assert_eq!(sex_in_name("ag_beu_player02_f_00"), Some(false));
        assert_eq!(sex_in_name("ag_beu_player01_m_00"), Some(true));
        assert_eq!(sex_in_name("player_story000_00"), None);
        assert_eq!(sex_in_name("cs_deputy_giordano"), None);
        // The nudists checked live, from the list itself.
        assert_eq!(SEXES.get(&0x0c33_6006_df26_28f4), Some(&false));
        assert_eq!(SEXES.get(&0xeff0_471e_cd97_c00e), Some(&true));
    }

    #[test]
    fn each_person_keeps_one_outfit_and_a_crowd_gets_several() {
        let outfits: Vec<(u32, u32)> = (0..OUTFITS as u32).map(|i| (i, i + 100)).collect();
        let guid = |n: u64| Guid { low: n, high: 0 };
        assert_eq!(pick(&outfits, guid(7), 0), pick(&outfits, guid(7), 0));
        let worn: std::collections::HashSet<_> = (0..40).map(|n| pick(&outfits, guid(n), 0)).collect();
        assert!(worn.len() > 4, "{worn:?}");
        assert_eq!(pick::<(u32, u32)>(&[], guid(1), 0), None);
        // A later try is another outfit.
        assert_ne!(pick(&outfits, guid(7), 0), pick(&outfits, guid(7), 1));
    }

    #[test]
    fn two_people_seen_together_get_different_outfits() {
        let outfit = |n: u32| ((n, None), (n + 100, None));
        let outfits = [outfit(1), outfit(2), outfit(3)];
        let (a, b) = (Guid { low: 1, high: 0 }, Guid { low: 2, high: 0 });
        let first = choose(&outfits, &[], a, 0).unwrap();
        let second = choose(&outfits, &[first], b, 0).unwrap();
        assert_ne!(first, second);
        let third = choose(&outfits, &[first, second], b, 0).unwrap();
        assert!(third != first && third != second);
        // All worn once: any, but still one of them.
        assert!(choose(&outfits, &outfits, a, 0).is_some_and(|o| outfits.contains(&o)));
        assert_eq!(choose(&[], &[first], a, 0), None);
    }

    #[test]
    fn categories_are_named_as_the_game_names_them() {
        // As `strip`'s own check of the hashes.
        assert_eq!(joaat("shirts"), 0x1b3e_549c);
        assert_eq!(joaat("bodyuppers"), 0x3817_131d);
        // The category the nudist's own piece was in, unnamed in the readout.
        assert_eq!(GENITALS, 0x2a7a_13a4);
    }
}
