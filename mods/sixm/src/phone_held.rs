//! The phone in the player's hand, as the MOBILE natives report it: a
//! read-only probe (`gamephone held`). The natives' layouts are from the
//! disassembly only; what their state numbers mean is still to be learnt,
//! which is what the log here is for. Nothing is written to the game.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use larp_mod_api::{Mod, game, script::mobile};

/// What the natives say about one ped's phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub state: Option<i32>,
    pub active: Option<bool>,
    pub mode: Option<i32>,
    pub model: Option<u64>,
    pub can_use: Option<bool>,
    pub can_camera: Option<bool>,
    pub lens: Option<i32>,
    pub filter: Option<i32>,
}

static LOGGING: AtomicBool = AtomicBool::new(false);
static LAST: Mutex<Option<Held>> = Mutex::new(None);

fn read(m: &Mod) -> Option<Held> {
    let ped = game::player_ped(m)?;
    Some(Held {
        state: mobile::get_mobile_phone_state_for_ped(m, ped),
        active: mobile::is_ped_mobile_phone_active(m, ped),
        mode: mobile::get_player_mobile_phone_mode(m, ped),
        model: mobile::get_mobile_phone_model_for_ped(m, ped),
        can_use: mobile::can_ped_use_mobile_phone(m, ped),
        can_camera: mobile::can_ped_use_phone_camera(m, ped),
        lens: mobile::get_cell_cam_lens_index(m, ped),
        filter: mobile::get_cell_cam_filter_index(m, ped),
    })
}

fn show<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or_else(|| "?".into(), |v| v.to_string())
}

pub fn line(h: &Held) -> String {
    format!(
        "phone held: state {} active {} mode {} model {} can_use {} can_camera {} lens {} filter {}",
        show(h.state),
        show(h.active),
        show(h.mode),
        h.model.map_or_else(|| "?".into(), |v| format!("{v:016x}")),
        show(h.can_use),
        show(h.can_camera),
        show(h.lens),
        show(h.filter),
    )
}

/// Each tick while logging: a line in the log when anything changed.
pub fn tick(m: &Mod) {
    if !LOGGING.load(Ordering::Acquire) {
        return;
    }
    let Some(now) = read(m) else { return };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last != Some(now) {
        *last = Some(now);
        m.log(&line(&now));
    }
}

/// `gamephone held [log on|off]`.
pub fn command(m: &Mod, args: &[&str]) -> Result<String, String> {
    match args {
        [] => read(m).map(|h| line(&h)).ok_or_else(|| "no player".into()),
        ["log", on @ ("on" | "off")] => {
            LOGGING.store(*on == "on", Ordering::Release);
            *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
            Ok(format!("phone held: changes to the log {on}"))
        }
        _ => Err("gamephone held [log on|off]".into()),
    }
}
