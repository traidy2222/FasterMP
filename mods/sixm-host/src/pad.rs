//! A virtual pad for runs nobody plays: control-file lines (`mod pad a 300`,
//! `mod stick l 0 1 2000`, `mod trigger r 1 1500`) press pad 0 through the
//! runner's own XInput reads, whatever window has focus (runners read pads
//! without it; keys only with it).
//!
//! The runner's import of `XInputGetState` from `xinput1_4.dll` is pointed
//! at [`get_state`], which asks the real one and lays the virtual presses on
//! top: buttons added, a stick or trigger set while it is held. From the first
//! line on, slot 0 reads as connected even with no real pad there (a pad that
//! appears only while pressed is too late for the game's first press). Nothing
//! changes until the first line: the import is only rewritten then.
//!
//! Runners that read pads through SDL3 (VODKA by default) don't call this
//! import: start them with their XInput reader (VODKA: `LARP_SDL=0`).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
use windows_sys::Win32::UI::Input::XboxController::XINPUT_STATE;

/// XInput's button bits.
const BUTTONS: [(&str, u16); 14] = [
    ("a", 0x1000),
    ("b", 0x2000),
    ("x", 0x4000),
    ("y", 0x8000),
    ("menu", 0x0010),
    ("view", 0x0020),
    ("up", 0x0001),
    ("down", 0x0002),
    ("left", 0x0004),
    ("right", 0x0008),
    ("lb", 0x0100),
    ("rb", 0x0200),
    ("ls", 0x0040),
    ("rs", 0x0080),
];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Press {
    Button(u16),
    /// Left (0) or right (1) stick, x and y from -1 to 1 (up positive).
    Stick(usize, f32, f32),
    /// Left (0) or right (1) trigger, 0 to 1.
    Trigger(usize, f32),
}

static HELD: Mutex<Vec<(Press, Instant)>> = Mutex::new(Vec::new());
/// The runner's `XInputGetState`, once its import points at ours.
static REAL: AtomicUsize = AtomicUsize::new(0);
static PACKET: AtomicU32 = AtomicU32::new(0);

type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;

/// A `pad`, `stick` or `trigger` line (its words after `mod`), as an answer.
pub(crate) fn command(line: &str) -> Result<String, String> {
    let (press, ms) = parse(line)?;
    hook()?;
    HELD.lock().unwrap_or_else(|e| e.into_inner()).push((press, Instant::now() + Duration::from_millis(ms)));
    Ok(format!("{press:?} for {ms} ms on pad 0"))
}

fn parse(line: &str) -> Result<(Press, u64), String> {
    const USAGE: &str = "pad <a|b|x|y|menu|view|up|down|left|right|lb|rb|ls|rs> [ms] | stick <l|r> <x> <y> [ms] | trigger <l|r> <0..1> [ms]";
    let w: Vec<&str> = line.split_whitespace().collect();
    let num = |s: &str| s.parse::<f32>().ok().filter(|v| v.is_finite() && (-1.0..=1.0).contains(v)).ok_or(USAGE.to_string());
    let side = |s: &str| match s {
        "l" => Ok(0),
        "r" => Ok(1),
        _ => Err(USAGE.to_string()),
    };
    let ms = |s: Option<&&str>, default: u64| match s {
        None => Ok(default),
        Some(s) => s.parse::<u64>().ok().filter(|&m| (1..=60_000).contains(&m)).ok_or(USAGE.to_string()),
    };
    match w.as_slice() {
        ["pad", b, rest @ ..] if rest.len() <= 1 => {
            let bit = BUTTONS.iter().find(|(n, _)| n.eq_ignore_ascii_case(b)).ok_or(USAGE)?.1;
            Ok((Press::Button(bit), ms(rest.first(), 150)?))
        }
        ["stick", s, x, y, rest @ ..] if rest.len() <= 1 => Ok((Press::Stick(side(s)?, num(x)?, num(y)?), ms(rest.first(), 1000)?)),
        ["trigger", s, v, rest @ ..] if rest.len() <= 1 => {
            let v = num(v)?;
            if v < 0.0 {
                return Err(USAGE.into());
            }
            Ok((Press::Trigger(side(s)?, v), ms(rest.first(), 1000)?))
        }
        _ => Err(USAGE.into()),
    }
}

/// Points the runner's `XInputGetState` import at [`get_state`] (once).
fn hook() -> Result<(), String> {
    static DONE: Mutex<Option<Result<(), String>>> = Mutex::new(None);
    let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(r) = done.as_ref() {
        return r.clone();
    }
    // SAFETY: the process's own image, read as the loader laid it out.
    let r = unsafe { rewrite_import() };
    match &r {
        Ok(()) => tracing::info!("pad: the runner's XInputGetState now carries the virtual pad"),
        Err(e) => tracing::warn!("pad: not hooked: {e}"),
    }
    *done = Some(r.clone());
    r
}

/// # Safety
/// Reads the main image's import directory; writes one import slot.
unsafe fn rewrite_import() -> Result<(), String> {
    // SAFETY: the main module's handle is its base.
    let base = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
    if base == 0 {
        return Err("no main module".into());
    }
    let read32 = |a: usize| unsafe { (a as *const u32).read_unaligned() };
    let read64 = |a: usize| unsafe { (a as *const u64).read_unaligned() };
    let pe = base + read32(base + 0x3C) as usize;
    if read32(pe) != 0x4550 {
        return Err("the main image isn't a PE".into());
    }
    // PE32+ optional header at +0x18; import directory = data directory 1 at +0x70+8.
    let (rva, size) = (read32(pe + 0x18 + 0x78) as usize, read32(pe + 0x18 + 0x7C) as usize);
    if rva == 0 || size == 0 {
        return Err("the main image imports nothing".into());
    }
    let mut d = base + rva;
    while read32(d + 12) != 0 {
        let name = unsafe { std::ffi::CStr::from_ptr((base + read32(d + 12) as usize) as *const i8) };
        if name.to_bytes().eq_ignore_ascii_case(b"xinput1_4.dll") {
            let (names, slots) = (read32(d) as usize, read32(d + 16) as usize);
            let names = if names == 0 { slots } else { names };
            let mut i = 0;
            loop {
                let entry = read64(base + names + i * 8);
                if entry == 0 {
                    break;
                }
                if entry >> 63 == 0 {
                    let fname = unsafe { std::ffi::CStr::from_ptr((base + entry as usize + 2) as *const i8) };
                    if fname.to_bytes() == b"XInputGetState" {
                        let slot = base + slots + i * 8;
                        let mut old = 0;
                        // SAFETY: one import slot of our process, made writable for the write.
                        if unsafe { VirtualProtect(slot as _, 8, PAGE_READWRITE, &mut old) } == 0 {
                            return Err("the import slot can't be made writable".into());
                        }
                        REAL.store(read64(slot) as usize, Ordering::Release);
                        unsafe { (slot as *mut usize).write_unaligned(get_state as usize) };
                        unsafe { VirtualProtect(slot as _, 8, old, &mut old) };
                        return Ok(());
                    }
                }
                i += 1;
            }
            return Err("xinput1_4.dll is imported without XInputGetState".into());
        }
        d += 20;
    }
    Err("the runner doesn't import xinput1_4.dll (it reads pads another way)".into())
}

/// What is held now; expired presses dropped.
fn held() -> Vec<Press> {
    let mut h = HELD.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    h.retain(|(_, until)| *until > now);
    h.iter().map(|(p, _)| *p).collect()
}

unsafe extern "system" fn get_state(slot: u32, state: *mut XINPUT_STATE) -> u32 {
    let real = REAL.load(Ordering::Acquire);
    // SAFETY: the runner's own XInputGetState, as it would have called it.
    let mut r = if real == 0 { 1167 } else { unsafe { std::mem::transmute::<usize, GetState>(real)(slot, state) } };
    if slot != 0 || state.is_null() {
        return r;
    }
    let presses = held();
    // SAFETY: the caller's state buffer.
    let s = unsafe { &mut *state };
    if r != 0 {
        // No real pad: ours, connected from the first line on (idle when nothing is held).
        *s = XINPUT_STATE::default();
        r = 0;
    }
    if presses.is_empty() {
        return r;
    }
    s.dwPacketNumber = s.dwPacketNumber.wrapping_add(PACKET.fetch_add(1, Ordering::Relaxed).wrapping_add(1));
    let axis = |v: f32| (v * 32767.0).round() as i16;
    for p in presses {
        match p {
            Press::Button(b) => s.Gamepad.wButtons |= b,
            Press::Stick(0, x, y) => (s.Gamepad.sThumbLX, s.Gamepad.sThumbLY) = (axis(x), axis(y)),
            Press::Stick(_, x, y) => (s.Gamepad.sThumbRX, s.Gamepad.sThumbRY) = (axis(x), axis(y)),
            Press::Trigger(0, v) => s.Gamepad.bLeftTrigger = (v * 255.0).round() as u8,
            Press::Trigger(_, v) => s.Gamepad.bRightTrigger = (v * 255.0).round() as u8,
        }
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_read_as_presses() {
        assert_eq!(parse("pad a"), Ok((Press::Button(0x1000), 150)));
        assert_eq!(parse("pad MENU 300"), Ok((Press::Button(0x10), 300)));
        assert_eq!(parse("stick l 0 1 2000"), Ok((Press::Stick(0, 0.0, 1.0), 2000)));
        assert_eq!(parse("trigger r 1"), Ok((Press::Trigger(1, 1.0), 1000)));
        for bad in ["pad", "pad q", "pad a 0", "pad a 70000", "stick l 2 0", "stick x 0 0", "trigger r -1", "pad a 1 2"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
