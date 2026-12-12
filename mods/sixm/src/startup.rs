//! Whether sixm draws into the game's frames (`ui`) this run.
//!
//! Build 183's menus were drawn from the wrong queue with frame generation
//! on: the first one, the note that sixm is loaded, ended the game at every
//! start, before the player could update or turn anything off (2026-12-13).
//! Should drawing ever end it again, a note in the data folder counts the
//! runs of this build that ended within [`SETTLED`] of their first tick;
//! after [`MOST`] of them sixm starts with the menus it had before egui,
//! and the start after that tries again.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_mod_api::Mod;

const NOTE: &str = "menus-starting.txt";
const MOST: u32 = 2;
const SETTLED: Duration = Duration::from_secs(15);

enum Step {
    /// No tick yet.
    Loaded,
    /// The first tick was then; the note goes once the game lived on.
    Ticking(Instant),
    /// With the older menus: once this run lives on, the next tries again.
    Older(Option<Instant>),
    Done,
}
static STEP: Mutex<Step> = Mutex::new(Step::Loaded);

/// The starts of `build` the note counts that never settled.
fn unsettled(note: &str, build: u32) -> u32 {
    let mut words = note.split_whitespace().map(str::parse::<u32>);
    match (words.next(), words.next()) {
        (Some(Ok(b)), Some(Ok(n))) if b == build => n,
        _ => 0,
    }
}

fn counted(dir: &Path, build: u32) -> u32 {
    std::fs::read_to_string(dir.join(NOTE)).map_or(0, |t| unsettled(&t, build))
}

/// At load: false if this build's starts keep ending the game.
pub fn may_draw(m: &Mod) -> bool {
    let may = counted(&m.data_dir(), crate::update::BUILD) < MOST;
    if !may {
        *STEP.lock().unwrap_or_else(|e| e.into_inner()) = Step::Older(None);
        m.log(&format!("ui: the game ended {MOST} times right after it started: the older menus this time; the next start tries the new ones again"));
    }
    may
}

/// First in each tick.
pub fn tick(m: &Mod) {
    let mut step = STEP.lock().unwrap_or_else(|e| e.into_inner());
    match *step {
        Step::Done => {}
        Step::Older(None) => *step = Step::Older(Some(Instant::now())),
        Step::Older(Some(since)) => {
            // One more that ends early brings the older menus back.
            if since.elapsed() >= SETTLED {
                let _ = std::fs::write(m.data_dir().join(NOTE), format!("{} {}", crate::update::BUILD, MOST - 1));
                *step = Step::Done;
            }
        }
        Step::Loaded => {
            let (dir, build) = (m.data_dir(), crate::update::BUILD);
            let _ = std::fs::write(dir.join(NOTE), format!("{build} {}", counted(&dir, build) + 1));
            *step = Step::Ticking(Instant::now());
        }
        Step::Ticking(since) => {
            if since.elapsed() >= SETTLED {
                let _ = std::fs::remove_file(m.data_dir().join(NOTE));
                *step = Step::Done;
            }
        }
    }
}

/// On unload: a reload is no crash.
pub fn stop(m: &Mod) {
    if matches!(*STEP.lock().unwrap_or_else(|e| e.into_inner()), Step::Ticking(_)) {
        let _ = std::fs::remove_file(m.data_dir().join(NOTE));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_note_counts_only_this_builds_starts() {
        assert_eq!(["", "x 2", "184 2", "183 2", "184"].map(|t| unsettled(t, 184)), [0, 0, 2, 0, 0]);
    }
}
