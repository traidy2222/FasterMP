//! The game's own HUD notices: the banner, the big message, the tip, the
//! toast and the card, posted through the title's message manager.
//!
//! A notice is a record the title allocates and builds with its type's own
//! constructor; the header and the words are filled in, and the manager's
//! queue takes it (it runs the type's filter, gives it an id and frees a
//! refused one). All of it runs under the scripts' UI command lock, the lock
//! natives run under. `HUD::_CLEAR_MESSAGE_REQUEST` (`028F05B3DB4CB0FA`,
//! type and id) takes one down early.
//!
//! The addresses, record sizes and field offsets are for build 1.0.2.1 and
//! come from VISE's native Game UI bridge (github.com/letilav0/VISE,
//! Copyright (c) 2026 letilav0, MIT: `mods/sixm/VISE-LICENSE`). They were
//! seen drawing in this game, all five kinds, from the `notice` command.
//! Every function is compared with its bytes before the first call; a build
//! whose bytes differ posts nothing.

use std::ffi::CString;
use std::sync::OnceLock;

use larp_mod_api::{Args, Mod};

/// The record header: category, buttons, two sounds, type, seconds.
const CATEGORY: usize = 0x34;
const BUTTONS: usize = 0x38;
const SOUND_A: usize = 0x3C;
const SOUND_B: usize = 0x40;
const TYPE: usize = 0x48;
const SECONDS: usize = 0x4C;

const CLEAR: u64 = 0x028F_05B3_DB4C_B0FA;

/// The longest time a notice is asked to stay.
const MOST_SECONDS: f32 = 30.0;
/// Bytes of words a field takes.
const MOST_TEXT: usize = 200;

/// A function of the title, and the bytes it starts with (`None`: any).
pub(crate) struct Code {
    pub(crate) rva: usize,
    pub(crate) bytes: &'static str,
}

const MANAGER: Code = Code { rva: 0x139_0610, bytes: "48 8B 05 ?? ?? ?? ?? C3" };
const POST: Code = Code { rva: 0x1CA_1CD0, bytes: "56 57 55 53 48 83 EC 38 4C 89 C6 45 8B 40 34" };
const ALLOCATE: Code = Code { rva: 0x4F9_7130, bytes: "BA 10 00 00 00 E9" };
const SET_STRING: Code = Code { rva: 0xC1_B970, bytes: "56 57 48 83 EC 28 48 89 CE 48 89 D1 BA FF FF FF FF" };

/// A kind of notice: its type, record size, default seconds, category, its
/// constructor and where its words go (the first line, and the one under it).
pub(crate) struct Kind {
    pub(crate) name: &'static str,
    ty: u32,
    size: u64,
    seconds: f32,
    category: u32,
    ctor: Code,
    title_at: usize,
    line_at: Option<usize>,
}

pub(crate) const KINDS: [Kind; 5] = [
    // The wide band across the screen, with a title.
    Kind {
        name: "banner",
        ty: 0,
        size: 0xD8,
        seconds: 4.0,
        category: 0xB603_BEDA,
        ctor: Code { rva: 0x587_B1A0, bytes: "56 48 83 EC 20 31 D2 48 89 CE E8" },
        title_at: 0xD0,
        line_at: None,
    },
    // The big headline in the middle, with a line under it.
    Kind {
        name: "big",
        ty: 1,
        size: 0x70,
        seconds: 4.0,
        category: 0,
        ctor: Code { rva: 0x237_E6E0, bytes: "56 48 83 EC 20 BA 01 00 00 00 48 89 CE E8" },
        title_at: 0x60,
        line_at: Some(0x58),
    },
    Kind {
        name: "tip",
        ty: 4,
        size: 0x68,
        seconds: 7.5,
        category: 0xEDE1_1BCF,
        ctor: Code { rva: 0x237_EA50, bytes: "56 48 83 EC 20 BA 04 00 00 00 48 89 CE E8" },
        title_at: 0x60,
        line_at: None,
    },
    Kind {
        name: "toast",
        ty: 11,
        size: 0x68,
        seconds: 5.0,
        category: 0,
        ctor: Code { rva: 0x5A7_A130, bytes: "56 48 83 EC 20 BA 0B 00 00 00 48 89 CE E8" },
        title_at: 0x60,
        line_at: None,
    },
    Kind {
        name: "card",
        ty: 12,
        size: 0xC8,
        seconds: 5.0,
        category: 0x3310_4E7C,
        ctor: Code { rva: 0x237_F0E0, bytes: "56 48 83 EC 20 BA 0C 00 00 00 48 89 CE E8" },
        title_at: 0x98,
        line_at: Some(0xA8),
    },
];

pub(crate) fn kind(name: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == name)
}

/// A pattern's fixed runs: (offset, bytes). Bad tokens make it empty.
fn runs(pattern: &str) -> Vec<(usize, Vec<u8>)> {
    let mut out: Vec<(usize, Vec<u8>)> = Vec::new();
    let mut open = false;
    for (i, token) in pattern.split_whitespace().enumerate() {
        if token == "??" {
            open = false;
            continue;
        }
        let Ok(b) = u8::from_str_radix(token, 16) else { return Vec::new() };
        match out.last_mut() {
            Some((_, run)) if open => run.push(b),
            _ => out.push((i, vec![b])),
        }
        open = true;
    }
    out
}

pub(crate) fn holds(code: &Code) -> bool {
    let runs = runs(code.bytes);
    !runs.is_empty() && runs.iter().all(|(off, bytes)| crate::pool::matches_code(code.rva + off, bytes))
}

/// Whether this build's notice functions are where they are expected.
pub(crate) fn supported() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| {
        crate::pool::title().is_some()
            && [&MANAGER, &POST, &ALLOCATE, &SET_STRING].into_iter().all(holds)
            && KINDS.iter().all(|k| holds(&k.ctor))
    })
}

/// Words the title can take: no NULs, at most [`MOST_TEXT`] bytes.
fn words(text: &str) -> Option<CString> {
    let mut s: String = text.chars().filter(|&c| c != '\0').collect();
    if s.len() > MOST_TEXT {
        let mut end = MOST_TEXT;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    CString::new(s).ok()
}

/// Posts a notice; its id, or None when the title has no manager or refused it.
/// Call on the game's thread (a tick).
pub(crate) fn post(kind: &Kind, title: &str, line: &str, seconds: Option<f32>) -> Option<u32> {
    if !supported() {
        return None;
    }
    let (title, line) = (words(title)?, words(line)?);
    let (title, line) = if title.is_empty() { (line, CString::default()) } else { (title, line) };
    if title.is_empty() {
        return None;
    }
    let seconds = seconds.filter(|s| s.is_finite() && *s > 0.0).map_or(kind.seconds, |s| s.min(MOST_SECONDS));
    crate::pool::with_native_lock(|base| {
        // SAFETY: every function was checked against its bytes for this build;
        // the record is the title's own, of its type's size, built by its own
        // constructor before any field is written; the strings outlive the calls.
        unsafe {
            let manager: extern "system" fn() -> usize = std::mem::transmute(base + MANAGER.rva);
            let allocate: extern "system" fn(u64) -> usize = std::mem::transmute(base + ALLOCATE.rva);
            let construct: extern "system" fn(usize) -> usize = std::mem::transmute(base + kind.ctor.rva);
            let set_string: extern "system" fn(usize, *const std::ffi::c_char) = std::mem::transmute(base + SET_STRING.rva);
            let post: extern "system" fn(usize, u32, usize) -> u32 = std::mem::transmute(base + POST.rva);
            let m = manager();
            if m == 0 {
                return None;
            }
            let record = allocate(kind.size);
            if record == 0 {
                return None;
            }
            construct(record);
            let put = |at: usize, v: u32| ((record + at) as *mut u32).write_unaligned(v);
            put(CATEGORY, kind.category);
            put(BUTTONS, 0);
            put(SOUND_A, 0);
            put(SOUND_B, 0);
            put(TYPE, kind.ty);
            ((record + SECONDS) as *mut f32).write_unaligned(seconds);
            set_string(record + kind.title_at, title.as_ptr());
            if let Some(at) = kind.line_at
                && !line.is_empty()
            {
                set_string(record + at, line.as_ptr());
            }
            // The queue owns the record from here, and frees it if refused.
            let id = post(m, kind.ty, record);
            (id != 0).then_some(id)
        }
    })
    .flatten()
}

/// Takes a posted notice down.
pub(crate) fn clear(m: &Mod, kind: &Kind, id: u32) {
    let _ = m.call(CLEAR, &Args::new().int(kind.ty as i32).int(id as i32));
}

/// The console's `notice` command: `notice <kind> <title> [| line]`.
pub(crate) fn command<'a>(w: impl Iterator<Item = &'a str>) -> Result<String, String> {
    let all: Vec<&str> = w.collect();
    let names = KINDS.iter().map(|k| k.name).collect::<Vec<_>>().join(", ");
    let (Some(first), rest) = (all.first(), all.get(1..).unwrap_or_default()) else {
        return Err(format!("notice <{names}> <title> [| line]"));
    };
    let kind = kind(first).ok_or_else(|| format!("kind is one of {names}"))?;
    if !supported() {
        return Err("this build's notice functions do not match (1.0.2.1 only)".into());
    }
    let text = rest.join(" ");
    let (title, line) = text.split_once('|').map_or((text.as_str(), ""), |(a, b)| (a.trim(), b.trim()));
    match post(kind, title, line, None) {
        Some(id) => Ok(format!("{} posted: id {id}", kind.name)),
        None => Err(format!("the game did not take the {}", kind.name)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pattern_is_its_fixed_runs() {
        assert_eq!(runs("48 8B 05 ?? ?? ?? ?? C3"), vec![(0, vec![0x48, 0x8B, 0x05]), (7, vec![0xC3])]);
        assert_eq!(runs("BA 10 00 00 00 E9"), vec![(0, vec![0xBA, 0x10, 0, 0, 0, 0xE9])]);
        assert!(runs("zz").is_empty());
    }

    #[test]
    fn every_kind_has_a_working_pattern_and_words_inside_its_record() {
        for k in &KINDS {
            assert!(!runs(k.ctor.bytes).is_empty(), "{}", k.name);
            // A string field is 8 bytes (the title's string setter fills it).
            assert!(k.title_at + 8 <= k.size as usize, "{}", k.name);
            assert!(k.line_at.is_none_or(|a| a + 8 <= k.size as usize), "{}", k.name);
        }
        for c in [&MANAGER, &POST, &ALLOCATE, &SET_STRING] {
            assert!(!runs(c.bytes).is_empty());
        }
    }

    #[test]
    fn words_lose_nuls_and_stop_at_a_character() {
        assert_eq!(words("GO\0!").unwrap().to_str().unwrap(), "GO!");
        let long = "é".repeat(150);
        assert!(words(&long).unwrap().as_bytes().len() <= MOST_TEXT);
    }
}
