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

use larp_mod_api::{Args, Guid, Mod, natives as n};

use super::{base, ped_object, put_on, variants};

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
/// version. A dress or costume covers both.
const TOPS: [&str; 9] = [
    "shirts", "tshirts", "tanktops", "sweatshirts", "hoodies", "jackets", "coats", "dress", "costume",
];
const BOTTOMS: [&str; 5] = ["pants", "shorts", "skirts", "dress", "costume"];
/// What may be lent: plain everyday pieces, never an `alt` version.
const LEND_TOPS: [&str; 2] = ["tshirts", "shirts"];
const LEND_BOTTOMS: [&str; 2] = ["shorts", "pants"];

fn among(category: u32, names: &[&str], alt: bool) -> bool {
    names.iter().any(|n| {
        joaat(n) == category || (alt && joaat(&format!("alt{n}")) == category)
    })
}

/// A t-shirt and shorts that went on a male nudist of body context 0, both
/// taken off a passer-by of another model (checked live 2026-12-17).
const CHECKED: (u32, u32) = (0xd6f1_faf5, 0xf39b_537b);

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

/// The outfit of `outfits` that `ped` wears, the same each time.
fn pick(outfits: &[(u32, u32)], ped: Guid) -> Option<(u32, u32)> {
    if outfits.is_empty() {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    ped.hash(&mut h);
    Some(outfits[(h.finish() % outfits.len() as u64) as usize])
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

/// How often one person is tried before they are left as they are.
const TRIES: u8 = 3;

#[derive(Default)]
struct Dressed {
    /// What was put on them here, and in which part (true: the top).
    items: Vec<(u32, bool)>,
    tries: u8,
}

#[derive(Default)]
struct Cover {
    /// Per body context and sex (true: men), tops and bottoms seen on
    /// someone clothed, each pair off one person.
    lent: HashMap<(u32, bool), Vec<(u32, u32)>>,
    dressed: HashMap<Guid, Dressed>,
    /// Where the next look round starts in the pool.
    next: usize,
}

static COVER: LazyLock<Mutex<Cover>> = LazyLock::new(Default::default);

fn cover() -> MutexGuard<'static, Cover> {
    COVER.lock().unwrap_or_else(PoisonError::into_inner)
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
/// The most people looked at in one round, each read under the game's lock:
/// a crowd is looked over across several rounds, not in one go.
const LOOKED_AT: usize = 24;

/// One look round: everyone in `peds` but `skip` dressed where they are nude,
/// and what was put on taken off where it is no longer needed.
pub(crate) fn tick(m: &Mod, peds: &[Guid], skip: &[Guid]) {
    let Some(b) = base() else { return };
    let mut c = cover();
    c.dressed.retain(|g, _| peds.contains(g));
    if peds.is_empty() {
        return;
    }
    let start = c.next % peds.len();
    let round: Vec<Guid> = peds.iter().cycle().skip(start).take(peds.len().min(LOOKED_AT)).copied().collect();
    c.next = start + round.len();
    let mut asked = 0;
    for g in round {
        if skip.contains(&g) {
            continue;
        }
        let Some(worn) = variants::with_drawn_categories(g, |_, _, worn| Some(worn.to_vec())) else { continue };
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
            if outfits.len() < OUTFITS && !outfits.contains(&pair) {
                outfits.push(pair);
            }
        }
        match step(&worn, &ours) {
            Step::Nothing => {}
            Step::Off(items) => {
                for item in &items {
                    take_off(m, g, *item);
                }
                if let Some(d) = c.dressed.get_mut(&g) {
                    d.items.retain(|(i, _)| !items.contains(i));
                }
            }
            Step::On { top, bottom } => {
                if asked >= AT_ONCE {
                    continue;
                }
                let Some(context) = variants::context_of(g) else { continue };
                let Some(sex) = male(m, g) else { continue };
                let seen = c.lent.get(&(context, sex)).and_then(|o| pick(o, g));
                let Some((t, bt)) = seen.or((context == 0 && sex).then_some(CHECKED)) else {
                    continue;
                };
                let d = c.dressed.entry(g).or_default();
                if d.tries >= TRIES {
                    continue;
                }
                d.tries += 1;
                asked += 1;
                let Some(object) = ped_object(b, g) else { continue };
                for (want, item, is_top) in [(top, t, true), (bottom, bt, false)] {
                    // Asked again on a later try if it didn't take.
                    if want && put_on(b, object, item, None) && !d.items.iter().any(|&(i, _)| i == item) {
                        d.items.push((item, is_top));
                    }
                }
            }
        }
    }
}

fn take_off(m: &Mod, ped: Guid, item: u32) {
    let _ = m.call(n::_REMOVE_CLOTHING_ITEM_FROM_PED, &Args::new().guid(ped).hash(item));
}

/// Everything put on here taken off again (the setting turned off, or
/// FasterMP unloading).
pub(crate) fn undo(m: &Mod) {
    let all: Vec<(Guid, Vec<(u32, bool)>)> =
        cover().dressed.drain().map(|(g, d)| (g, d.items)).collect();
    for (g, items) in all {
        if crate::world::existence(m, g) != Some(false) {
            for (item, _) in items {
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
    format!(
        "{dressed} people dressed here; clothes lent: {}",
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
        assert_eq!(pick(&outfits, guid(7)), pick(&outfits, guid(7)));
        let worn: std::collections::HashSet<_> = (0..40).map(|n| pick(&outfits, guid(n))).collect();
        assert!(worn.len() > 4, "{worn:?}");
        assert_eq!(pick(&[], guid(1)), None);
    }

    #[test]
    fn categories_are_named_as_the_game_names_them() {
        // As `strip`'s own check of the hashes.
        assert_eq!(joaat("shirts"), 0x1b3e_549c);
        assert_eq!(joaat("bodyuppers"), 0x3817_131d);
    }
}
