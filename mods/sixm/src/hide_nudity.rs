//! Nude characters kept off this player's screen (the settings): off unless
//! `hide-nudity.txt` is kept. Nothing is sent: other players see what each
//! player chose.
//!
//! The game's nude models are the ones named `_nude_` in the bundled ped
//! list. A player or shared character on one is drawn here on a clothed
//! model of the same sex and age group instead, in that model's own
//! clothes (their outfit belongs to the nude model, so it is left off). The
//! game's own crowd can't be given another model, so a nudist in it is
//! hidden. A change shows at once: puppets ask for their model every tick,
//! and the crowd is looked over once a second.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use larp_mod_api::{Args, Guid, Mod, game, natives as n};

const ON_FILE: &str = "hide-nudity.txt";
static ON: AtomicBool = AtomicBool::new(false);

/// Model names in the bundled list are from Kerosene (MIT).
const PEDS: &str = include_str!("../../../apps/sixm-server/resources/peds/peds.txt");

/// The clothed model standing in for each sex and age group's nude ones, by
/// the start of their names: men or women (`m`, `f`), then middle-aged,
/// old, young or any (`m`, `o`, `y`, `x`). There are no clothed `a_?_m_`
/// walkers to match the middle-aged nudists: theirs is the any-age one.
const STAND_INS: [(&str, &str); 8] = [
    ("a_m_m_", "a_m_x_aa_activewear_casual_mixed_mid_00"),
    ("a_m_o_", "a_m_o_aa_activewear_casual_mixed_mid_00"),
    ("a_m_x_", "a_m_x_aa_activewear_casual_mixed_mid_00"),
    ("a_m_y_", "a_m_y_aa_genpop_casual_mixed_mid_00"),
    ("a_f_m_", "a_f_x_aa_activewear_casual_mixed_mid_00"),
    ("a_f_o_", "a_f_o_aa_activewear_casual_mixed_mid_00"),
    ("a_f_x_", "a_f_x_aa_activewear_casual_mixed_mid_00"),
    ("a_f_y_", "a_f_y_aa_genpop_casual_mixed_mid_00"),
];

/// Each nude model's clothed stand-in.
static CLOTHED: LazyLock<HashMap<u64, u64>> = LazyLock::new(|| {
    let models: Vec<(&str, u64)> = PEDS
        .lines()
        .filter_map(|line| {
            let (_, rest) = line.split_once('|')?;
            let (name, hash) = rest.split_once('|')?;
            Some((name, u64::from_str_radix(hash.trim(), 16).ok()?))
        })
        .collect();
    let named = |want: &str| models.iter().find(|(name, _)| *name == want).map(|(_, h)| *h);
    models
        .iter()
        .filter(|(name, _)| name.contains("_nude_"))
        .filter_map(|(name, nude)| {
            let (_, stand_in) = STAND_INS.iter().find(|(start, _)| name.starts_with(start))?;
            Some((*nude, named(stand_in)?))
        })
        .collect()
});

/// Reads whether nudity is hidden; once, at load.
pub fn load(m: &Mod) {
    ON.store(m.data_dir().join(ON_FILE).exists(), Ordering::Relaxed);
}

/// Whether nude characters are kept off this player's screen.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Whether `model` is one of the game's nude ones.
pub fn nude(model: u64) -> bool {
    CLOTHED.contains_key(&model)
}

/// The model to draw a character on that is on `model`: its clothed stand-in
/// while nudity is hidden, else the model itself.
pub fn shown(model: u64) -> u64 {
    if on() { CLOTHED.get(&model).copied().unwrap_or(model) } else { model }
}

/// Hides nudity or stops, and keeps the choice.
pub fn set_on(m: &Mod, on: bool) -> Result<String, String> {
    keep(&m.data_dir(), on).map_err(|e| format!("couldn't save that: {e}"))?;
    ON.store(on, Ordering::Relaxed);
    Ok(if on {
        "Nude characters show clothed, or not at all, on your screen."
    } else {
        "Characters show as their players chose."
    }
    .into())
}

fn keep(dir: &std::path::Path, on: bool) -> std::io::Result<()> {
    let file = dir.join(ON_FILE);
    if on {
        std::fs::create_dir_all(dir)?;
        std::fs::write(file, "Nudity hidden in FasterMP's settings.\n")
    } else {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

const LOOK_AGAIN: Duration = Duration::from_secs(1);

struct Crowd {
    /// The game's own people hidden here, to show again.
    hidden: HashSet<Guid>,
    looked: Option<Instant>,
}

static CROWD: LazyLock<Mutex<Crowd>> =
    LazyLock::new(|| Mutex::new(Crowd { hidden: HashSet::new(), looked: None }));

fn crowd() -> MutexGuard<'static, Crowd> {
    CROWD.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Once a second: nudists in the game's own crowd hidden while nudity is,
/// and shown again once it isn't.
pub(crate) fn tick(m: &Mod) {
    let now = Instant::now();
    let mut c = crowd();
    if c.looked.is_some_and(|at| now.saturating_duration_since(at) < LOOK_AGAIN) {
        return;
    }
    c.looked = Some(now);
    if !on() {
        let was: Vec<Guid> = c.hidden.drain().collect();
        drop(c);
        was.into_iter().for_each(|g| show(m, g));
        return;
    }
    let Some(all) = crate::pool::peds() else { return };
    // Gone since: nothing to show again.
    let here: HashSet<Guid> = all.iter().copied().collect();
    c.hidden.retain(|g| here.contains(g));
    let player = game::player_ped(m);
    for g in all {
        if c.hidden.contains(&g)
            || Some(g) == player
            || !crate::world::model_of(m, g).is_some_and(nude)
            || !crowds(m, g)
        {
            continue;
        }
        if m.call(n::SET_ENTITY_VISIBLE, &Args::new().guid(g).bool(false).bool(false)).is_some() {
            c.hidden.insert(g);
        }
    }
}

/// One of the game's own passers-by: its crowd (population type 4 or 6, as
/// `npcs` reads it), not anyone sixm, a script or a mission made.
fn crowds(m: &Mod, g: Guid) -> bool {
    !crate::puppets::is_puppet(g)
        && !crate::skin::is_own(g)
        && !crate::is_ours(g)
        && m.call(n::GET_ENTITY_POPULATION_TYPE, &Args::new().guid(g))
            .is_some_and(|r| matches!(r.int(), 4 | 6))
}

fn show(m: &Mod, g: Guid) {
    if crate::world::existence(m, g) != Some(false) {
        let _ = m.call(n::SET_ENTITY_VISIBLE, &Args::new().guid(g).bool(true).bool(false));
    }
}

/// FasterMP unloading: the crowd as the game made it.
pub(crate) fn unload(m: &Mod) {
    let was: Vec<Guid> = crowd().hidden.drain().collect();
    was.into_iter().for_each(|g| show(m, g));
}

/// For the `nudity` command: what is hidden and stood in for here.
pub(crate) fn report() -> String {
    format!(
        "hide nudity {}: {} nude models known, {} of the crowd hidden",
        if on() { "on" } else { "off" },
        CLOTHED.len(),
        crowd().hidden.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_nude_model_has_a_clothed_stand_in() {
        let nudes = PEDS.lines().filter(|l| l.contains("_nude_")).count();
        assert_eq!(nudes, 16, "the bundled list changed: look over STAND_INS");
        assert_eq!(CLOTHED.len(), nudes);
        for clothed in CLOTHED.values() {
            assert!(!nude(*clothed));
        }
        // Same sex: a man's stand-in is a man's.
        let name = |hash: u64| {
            PEDS.lines()
                .find(|l| l.ends_with(&format!("{hash:016x}")))
                .and_then(|l| l.split('|').nth(1))
                .unwrap()
        };
        for (nude, clothed) in CLOTHED.iter() {
            assert_eq!(name(*nude)[..4], name(*clothed)[..4], "{}", name(*nude));
        }
    }

    #[test]
    fn hiding_is_kept_in_a_file() {
        let dir = std::env::temp_dir().join(format!("sixm-hide-nudity-{}", std::process::id()));
        keep(&dir, false).unwrap();
        keep(&dir, true).unwrap();
        assert!(dir.join(ON_FILE).exists());
        keep(&dir, false).unwrap();
        assert!(!dir.join(ON_FILE).exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
