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

/// Whether to put the server's weather back: the guard is on, FasterMP
/// applied a weather (`last`, the game's reading right after it did), and the
/// game now reads another one. A reading that failed (`None`) is no reason.
pub(crate) fn should_reapply(last: Option<(u32, u32)>, current: Option<(u32, u32)>, enabled: bool) -> bool {
    match (enabled, last, current) {
        (true, Some(l), Some(c)) => l != c,
        _ => false,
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

    #[test]
    fn weather_guard_reapplies_only_a_changed_server_weather() {
        let ours = Some((1, 1));
        assert!(should_reapply(ours, Some((2, 2)), true));
        assert!(should_reapply(ours, Some((1, 2)), true));
        assert!(!should_reapply(ours, ours, true));
        // Off: never.
        assert!(!should_reapply(ours, Some((2, 2)), false));
        // Nothing applied by FasterMP (story, no server weather): never.
        assert!(!should_reapply(None, Some((2, 2)), true));
        // A failed reading: never.
        assert!(!should_reapply(ours, None, true));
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
