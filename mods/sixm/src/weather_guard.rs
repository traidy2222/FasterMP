//! Keeps the server's weather (the settings, on unless `weather-guard-off.txt`
//! is kept). Another mod on this player's game (a trainer or a menu) that sets
//! the weather fights the server's, and the sky flickers between the two.
//! With this on, FasterMP reads the weather about once a second and puts the
//! server's back when something else changed it. Only where a server sets a
//! weather: story mode and servers without one are left alone. Only on this
//! player's game, so nothing is sent anywhere.
use larp_mod_api::Mod;
use std::sync::atomic::{AtomicBool, Ordering};

const OFF_FILE: &str = "weather-guard-off.txt";
static ON: AtomicBool = AtomicBool::new(true);

/// Reads whether the guard is on; once, at load.
pub fn load(m: &Mod) {
    ON.store(!m.data_dir().join(OFF_FILE).exists(), Ordering::Relaxed);
}

/// Whether the server's weather is put back when something else changes it.
pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Turns the guard on or off, and keeps the choice.
pub fn set_on(m: &Mod, on: bool) -> Result<String, String> {
    keep(&m.data_dir(), on).map_err(|e| format!("couldn't save that: {e}"))?;
    ON.store(on, Ordering::Relaxed);
    Ok(if on {
        "The server's weather is kept, whatever other mods set."
    } else {
        "Other mods may change the weather."
    }
    .into())
}

/// The weather the server asked for and FasterMP applied, with what the game
/// read back after the last set (only when it was that weather). The target is kept even when that read
/// failed, so the guard can still repair it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Target {
    pub weather: u32,
    /// The game's reading right after our last set; `None` until one worked.
    pub seen: Option<(u32, u32)>,
    /// Sets in a row whose read-back failed (for the retry backoff).
    pub misses: u32,
}

impl Target {
    pub fn new(weather: u32) -> Self {
        Self { weather, seen: None, misses: 0 }
    }

    /// Takes the reading after a set. Only a reading of the requested
    /// weather (`is_target`, the caller's canonical-key comparison) verifies
    /// the target; a failed reading or another weather (another mod won the
    /// read) is a miss: the guard sets it again, with the backoff.
    pub fn read_back(&mut self, read: Option<(u32, u32)>, is_target: impl Fn((u32, u32)) -> bool) {
        match read.filter(|&r| is_target(r)) {
            Some(r) => { self.seen = Some(r); self.misses = 0; }
            None => { self.seen = None; self.misses = self.misses.saturating_add(1); }
        }
    }

    /// How long to wait before the next check: 1 s once verified; while
    /// the read-back is missing, 1 s doubling up to 5 s.
    pub fn interval(&self) -> std::time::Duration {
        let s = if self.seen.is_some() { 1 } else { (1u64 << self.misses.min(3)).min(5) };
        std::time::Duration::from_secs(s)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step { Wait, Reapply }

/// What the guard does on a check. Off, or no server weather: wait. No
/// verified reading of ours yet: set again and read back (a bounded retry,
/// see `Target::interval`). Verified: set again only when the game now reads
/// another weather; a failed reading is no reason.
pub(crate) fn decide(target: Option<&Target>, current: Option<(u32, u32)>, enabled: bool) -> Step {
    match (enabled, target) {
        (true, Some(t)) => match (t.seen, current) {
            (None, _) => Step::Reapply,
            (Some(s), Some(c)) if s != c => Step::Reapply,
            _ => Step::Wait,
        },
        _ => Step::Wait,
    }
}

fn keep(dir: &std::path::Path, on: bool) -> std::io::Result<()> {
    let file = dir.join(OFF_FILE);
    if on {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(dir)?;
        std::fs::write(file, "Weather guard turned off in FasterMP's settings.\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn any(_: (u32, u32)) -> bool { true }

    fn verified(r: (u32, u32)) -> Target {
        let mut t = Target::new(7);
        t.read_back(Some(r), any);
        t
    }

    #[test]
    fn weather_guard_wrong_but_readable_is_a_miss() {
        // Target A = (1, 1); another mod wins the read with B = (3, 3).
        let is_a = |r: (u32, u32)| r == (1, 1);
        let mut t = Target::new(7);
        t.read_back(Some((3, 3)), is_a);
        assert_eq!(t.seen, None, "B never confirms A");
        assert_eq!(t.misses, 1);
        assert_eq!(t.interval().as_secs(), 2);
        assert_eq!(decide(Some(&t), Some((3, 3)), true), Step::Reapply);
        // The reapply reads A: confirmed.
        t.read_back(Some((1, 1)), is_a);
        assert_eq!(t.seen, Some((1, 1)));
        assert_eq!(t.misses, 0);
        assert_eq!(decide(Some(&t), Some((1, 1)), true), Step::Wait);
        assert_eq!(decide(Some(&t), Some((3, 3)), true), Step::Reapply);
    }

    #[test]
    fn weather_guard_mismatch_reapplies() {
        let t = verified((1, 1));
        assert_eq!(decide(Some(&t), Some((2, 2)), true), Step::Reapply);
        assert_eq!(decide(Some(&t), Some((1, 2)), true), Step::Reapply);
        assert_eq!(decide(Some(&t), Some((1, 1)), true), Step::Wait);
        // A failed reading once verified: no reason.
        assert_eq!(decide(Some(&t), None, true), Step::Wait);
        // No server weather: never.
        assert_eq!(decide(None, Some((2, 2)), true), Step::Wait);
    }

    #[test]
    fn weather_guard_off_does_nothing() {
        let t = verified((1, 1));
        assert_eq!(decide(Some(&t), Some((2, 2)), false), Step::Wait);
        assert_eq!(decide(Some(&Target::new(7)), None, false), Step::Wait);
    }

    #[test]
    fn weather_guard_failed_first_read_recovers_with_the_same_server_weather() {
        // The set's read-back failed: the target stays, unverified.
        let mut t = Target::new(7);
        t.read_back(None, any);
        assert_eq!(t.weather, 7);
        assert_eq!(t.interval().as_secs(), 2);
        // Next tick (server weather unchanged): retry, and the read fails again.
        assert_eq!(decide(Some(&t), None, true), Step::Reapply);
        t.read_back(None, any);
        assert_eq!(t.interval().as_secs(), 4);
        t.read_back(None, any);
        t.read_back(None, any);
        assert_eq!(t.interval().as_secs(), 5, "backoff is bounded");
        // A later tick retries and the read works: verified.
        assert_eq!(decide(Some(&t), Some((3, 3)), true), Step::Reapply);
        t.read_back(Some((1, 1)), any);
        assert_eq!(t.interval().as_secs(), 1);
        assert_eq!(decide(Some(&t), Some((1, 1)), true), Step::Wait);
        // Another mod changes it later: repaired.
        assert_eq!(decide(Some(&t), Some((3, 3)), true), Step::Reapply);
    }

    #[test]
    fn weather_guard_off_is_kept_in_a_file() {
        let own = tempfile::tempdir().unwrap();
        let dir = own.path().to_path_buf();
        keep(&dir, false).unwrap();
        assert!(dir.join(OFF_FILE).exists());
        keep(&dir, true).unwrap();
        assert!(!dir.join(OFF_FILE).exists());
        keep(&dir, true).unwrap();
    }
}
