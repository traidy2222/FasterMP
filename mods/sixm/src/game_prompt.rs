//! The game's own button prompts (the button and its words at the bottom
//! right), with a mod's own words.
//!
//! A prompt is registered through the `_UI_PROMPT_*` natives as the title's
//! own "Leave" prompt is (types 7 and 17: shown anywhere, no context), and
//! its words are written with the prompt builder's plain-text setter under
//! the natives' lock. The recipe, addresses and bytes are for build 1.0.2.1
//! and come from VISE (github.com/letilav0/VISE, Copyright (c) 2026
//! letilav0, MIT: `mods/sixm/VISE-LICENSE`). Every function is compared with
//! its bytes before the first call.

use std::ffi::CString;
use std::sync::OnceLock;

use larp_mod_api::{Args, Mod};

use crate::game_notice::{holds, Code};

const LOOKUP: Code = Code { rva: 0x29E_8D30, bytes: "56 48 83 EC 20 E8" };
const SET_TEXT: Code = Code { rva: 0x50_8D30, bytes: "48 85 C9 74 12 4D 85 C0 75 05 E9" };

const REGISTER_BEGIN: u64 = 0xA5AE_6BE6_FB06_821B;
const SET_CONTROL_ACTION: u64 = 0x6B5F_7DA7_4ACA_D48B;
const SET_TYPE: u64 = 0x6406_DC4E_0B5A_3BAF;
const SET_STANDARD_MODE: u64 = 0x6688_8BE4_3399_A986;
const REGISTER_END: u64 = 0x5DD5_2746_0855_D969;
const IS_JUST_PRESSED: u64 = 0xE2C0_533A_D878_339E;
const DELETE: u64 = 0xB2EC_30A6_FF12_1772;

/// `INPUT_CONTEXT_A`: the game's "use" button.
pub(crate) const USE: u32 = 0x5181_713D;
/// `INPUT_AIM`: aiming, which on foot unarmed focuses on a person.
pub(crate) const FOCUS: u32 = 0xF84F_A74F;
/// Bytes of words a prompt takes.
const MOST_WORDS: usize = 60;

pub(crate) fn supported() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| crate::pool::title().is_some() && holds(&LOOKUP) && holds(&SET_TEXT))
}

/// A prompt of these words on this control action; its handle.
pub(crate) fn create(m: &Mod, words: &str, action: u32) -> Option<i32> {
    if !supported() {
        return None;
    }
    let mut text: String = words.chars().filter(|c| !c.is_control()).collect();
    while text.len() > MOST_WORDS {
        text.pop();
    }
    let text = CString::new(text).ok()?;
    let handle = m.call(REGISTER_BEGIN, &Args::new())?.int();
    if handle == 0 {
        return None;
    }
    let ok = m.call(SET_TYPE, &Args::new().int(handle).int(7)).is_some()
        && m.call(SET_TYPE, &Args::new().int(handle).int(17)).is_some()
        && m.call(SET_CONTROL_ACTION, &Args::new().int(handle).int(action as i32)).is_some()
        && m.call(SET_STANDARD_MODE, &Args::new().int(handle).int(0)).is_some()
        && crate::pool::with_native_lock(|base| {
            // SAFETY: both functions were checked against their bytes for
            // this build; the prompt is the game's, found by its handle; the
            // words outlive the call (the setter copies them).
            unsafe {
                let lookup: extern "system" fn(i32) -> usize = std::mem::transmute(base + LOOKUP.rva);
                let set_text: extern "system" fn(usize, u32, *const std::ffi::c_char) = std::mem::transmute(base + SET_TEXT.rva);
                let prompt = lookup(handle);
                if prompt == 0 {
                    return false;
                }
                set_text(prompt, 0, text.as_ptr());
                true
            }
        })
        .unwrap_or(false)
        && m.call(REGISTER_END, &Args::new().int(handle)).is_some();
    if !ok {
        delete(m, handle);
        return None;
    }
    Some(handle)
}

/// Whether its button went down this frame.
pub(crate) fn pressed(m: &Mod, handle: i32) -> bool {
    m.call(IS_JUST_PRESSED, &Args::new().int(handle)).is_some_and(|r| r.bool())
}

pub(crate) fn delete(m: &Mod, handle: i32) {
    m.call(DELETE, &Args::new().int(handle));
}
