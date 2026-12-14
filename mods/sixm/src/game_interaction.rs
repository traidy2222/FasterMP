//! The game's own interactions on a person (the world prompt the game puts
//! on someone or something, as "Y  BUY GUMBALL"), with a mod's own words.
//!
//! An interaction is registered on an entity with
//! `_REGISTER_STANDALONE_INTERACTION` and the plain press definition, and
//! granted; the game's interaction manager then shows it when the player is
//! near and turned to the entity, as with its own people. Its words are
//! handed to the game function that `_SET_PLAYER_ACTION_PROMPT_LABEL_TEXT`
//! gives its string to, under the natives' lock. The recipe, addresses and
//! bytes are for build 1.0.2.1 and come from VISE
//! (github.com/letilav0/VISE, Copyright (c) 2026 letilav0, MIT:
//! `mods/sixm/VISE-LICENSE`). The function is compared with its bytes
//! before the first call.

use std::ffi::CString;
use std::sync::OnceLock;

use larp_mod_api::{Args, Guid, Mod, Vector3};

use crate::game_notice::{holds, Code};

/// (interaction, words): copies the words into a command queued on the
/// interaction; nothing for an id that is not a live interaction.
const SET_TEXT: Code = Code { rva: 0x20F_48D0, bytes: "41 56 56 57 53 48 83 EC 38 48 89 D3 E8" };

const REGISTER: u64 = 0x8035_4D9F_D1E3_C19F;
const GRANT: u64 = 0x1E21_83CF_A847_6A5B;
const COMPLETED: u64 = 0xBBCA_C00C_33D6_CC3C;
const UNREGISTER: u64 = 0x00F6_E261_8E1D_85F7;
/// Named `IS_PLAYER_CONTROL_ON`; is "is this interaction live".
const LIVE: u64 = 0xBF30_72E0_CFFA_E89E;
/// The plain press interaction.
const PLAIN: u32 = 0x8646_6347;
/// Bytes of words an interaction takes.
const MOST_WORDS: usize = 60;

pub(crate) fn supported() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| crate::pool::title().is_some() && holds(&SET_TEXT))
}

fn words_of(words: &str) -> Option<CString> {
    let mut text: String = words.chars().filter(|c| !c.is_control()).collect();
    while text.len() > MOST_WORDS {
        text.pop();
    }
    CString::new(text).ok()
}

/// An interaction with these words on `entity`; its id.
pub(crate) fn on(m: &Mod, entity: Guid, words: &str) -> Option<i32> {
    if !supported() {
        return None;
    }
    let text = words_of(words)?;
    let zero = Vector3::new(0.0, 0.0, 0.0);
    let id = m
        .call(
            REGISTER,
            &Args::new().int(PLAIN as i32).vector(zero).guid(entity).vector(zero).bool(false).bool(false).int(0).bool(false),
        )?
        .int();
    if id == 0 {
        return None;
    }
    if !set_words(m, id, &text) || m.call(GRANT, &Args::new().int(id)).is_none() {
        remove(m, id);
        return None;
    }
    Some(id)
}

fn set_words(_m: &Mod, id: i32, text: &CString) -> bool {
    crate::pool::with_native_lock(|base| {
        // SAFETY: the function was checked against its bytes for this build;
        // it ignores an id that is not a live interaction, and copies the
        // words (which outlive the call).
        unsafe {
            let set_text: extern "system" fn(i32, *const std::ffi::c_char) = std::mem::transmute(base + SET_TEXT.rva);
            set_text(id, text.as_ptr());
        }
    })
    .is_some()
}

/// Whether the game still has it (it goes when the game script it was made
/// in ends).
pub(crate) fn live(m: &Mod, id: i32) -> bool {
    m.call(LIVE, &Args::new().int(id)).is_some_and(|r| r.bool())
}

/// Whether the player has pressed it: true while the press is held.
pub(crate) fn completed(m: &Mod, id: i32) -> bool {
    m.call(COMPLETED, &Args::new().int(id)).is_some_and(|r| r.bool())
}

pub(crate) fn remove(m: &Mod, id: i32) {
    if live(m, id) {
        m.call(UNREGISTER, &Args::new().int(id));
    }
}
