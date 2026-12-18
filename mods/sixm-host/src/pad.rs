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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
use windows_sys::Win32::UI::Input::XboxController::{XINPUT_GAMEPAD, XINPUT_STATE};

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

type GetState = unsafe extern "system" fn(u32, *mut XINPUT_STATE) -> u32;

/// A `pad`, `stick` or `trigger` line (its words after `mod`), as an answer.
pub(crate) fn command(line: &str) -> Result<String, String> {
    let (press, ms) = parse(line)?;
    hook()?;
    HELD.lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((press, Instant::now() + Duration::from_millis(ms)));
    Ok(format!("{press:?} for {ms} ms on pad 0"))
}

fn parse(line: &str) -> Result<(Press, u64), String> {
    const USAGE: &str = "pad <a|b|x|y|menu|view|up|down|left|right|lb|rb|ls|rs> [ms] | stick <l|r> <x> <y> [ms] | trigger <l|r> <0..1> [ms]";
    let w: Vec<&str> = line.split_whitespace().collect();
    let num = |s: &str| {
        s.parse::<f32>()
            .ok()
            .filter(|v| v.is_finite() && (-1.0..=1.0).contains(v))
            .ok_or(USAGE.to_string())
    };
    let side = |s: &str| match s {
        "l" => Ok(0),
        "r" => Ok(1),
        _ => Err(USAGE.to_string()),
    };
    let ms = |s: Option<&&str>, default: u64| match s {
        None => Ok(default),
        Some(s) => s
            .parse::<u64>()
            .ok()
            .filter(|&m| (1..=60_000).contains(&m))
            .ok_or(USAGE.to_string()),
    };
    match w.as_slice() {
        ["pad", b, rest @ ..] if rest.len() <= 1 => {
            let bit = BUTTONS
                .iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(b))
                .ok_or(USAGE)?
                .1;
            Ok((Press::Button(bit), ms(rest.first(), 150)?))
        }
        ["stick", s, x, y, rest @ ..] if rest.len() <= 1 => Ok((
            Press::Stick(side(s)?, num(x)?, num(y)?),
            ms(rest.first(), 1000)?,
        )),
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
    // SAFETY: the image's headers (the first page is always mapped); SizeOfImage bounds the rest.
    let pe = unsafe { (base as *const u32).add(0x3C / 4).read_unaligned() } as usize;
    if pe > 0x1000 - 0x108 {
        return Err("the main image's headers are out of place".into());
    }
    let size = unsafe { ((base + pe + 0x18 + 0x38) as *const u32).read_unaligned() } as usize;
    // SAFETY: the main image, mapped whole by the loader for SizeOfImage bytes.
    let image = unsafe { std::slice::from_raw_parts(base as *const u8, size) };
    let slot = import_slot(image, b"xinput1_4.dll", b"XInputGetState")?;
    let slot = base + slot;
    let mut old = 0;
    // SAFETY: one import slot of our process, made writable for the write.
    if unsafe { VirtualProtect(slot as _, 8, PAGE_READWRITE, &mut old) } == 0 {
        return Err("the import slot can't be made writable".into());
    }
    unsafe {
        REAL.store((slot as *const usize).read_unaligned(), Ordering::Release);
        (slot as *mut usize).write_unaligned(get_state as *const () as usize);
        VirtualProtect(slot as _, 8, old, &mut old);
    }
    Ok(())
}

/// The image offset of `dll`'s import slot for `function` in a loaded PE32+ image, every
/// read bounds-checked. Descriptors without a name table (OriginalFirstThunk) are refused:
/// their live slots hold addresses, not names.
fn import_slot(image: &[u8], dll: &[u8], function: &[u8]) -> Result<usize, String> {
    let u32_at = |a: usize| {
        image
            .get(a..a + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
            .ok_or(format!("image read past its end at {a:#x}"))
    };
    let u64_at = |a: usize| {
        image
            .get(a..a + 8)
            .map(|b| u64::from_le_bytes(b.try_into().unwrap()))
            .ok_or(format!("image read past its end at {a:#x}"))
    };
    let cstr = |a: usize| -> Result<&[u8], String> {
        let tail = image
            .get(a..)
            .ok_or(format!("name past the image at {a:#x}"))?;
        let end = tail
            .iter()
            .take(256)
            .position(|&c| c == 0)
            .ok_or(format!("unterminated name at {a:#x}"))?;
        Ok(&tail[..end])
    };
    let pe = u32_at(0x3C)?;
    if u32_at(pe)? != 0x4550 || image.get(pe + 0x18..pe + 0x1A) != Some(&[0x0B, 0x02][..]) {
        return Err("the main image isn't PE32+".into());
    }
    // Import directory: data directory 1 of the PE32+ optional header.
    let (rva, len) = (u32_at(pe + 0x18 + 0x78)?, u32_at(pe + 0x18 + 0x7C)?);
    if rva == 0 || len < 20 {
        return Err("the main image imports nothing".into());
    }
    for d in (rva..rva + len - 19).step_by(20) {
        let name = u32_at(d + 12)?;
        if name == 0 {
            break;
        }
        if !cstr(name)?.eq_ignore_ascii_case(dll) {
            continue;
        }
        let (names, slots) = (u32_at(d)?, u32_at(d + 16)?);
        if names == 0 || slots == 0 {
            return Err(format!(
                "{} is imported without a name table",
                String::from_utf8_lossy(dll)
            ));
        }
        for i in 0..4096 {
            let entry = u64_at(names + i * 8)?;
            if entry == 0 {
                break;
            }
            if entry >> 63 == 0
                && entry < image.len() as u64
                && cstr(entry as usize + 2)? == function
            {
                let slot = slots + i * 8;
                u64_at(slot)?;
                return Ok(slot);
            }
        }
        return Err(format!(
            "{} is imported without {}",
            String::from_utf8_lossy(dll),
            String::from_utf8_lossy(function)
        ));
    }
    Err("the runner doesn't import xinput1_4.dll (it reads pads another way)".into())
}

/// What is held at `now`; expired presses dropped.
fn held(now: Instant) -> Vec<Press> {
    let mut h = HELD.lock().unwrap_or_else(|e| e.into_inner());
    h.retain(|(_, until)| *until > now);
    h.iter().map(|(p, _)| *p).collect()
}

/// The pad as the runner sees it: the real one (or an idle one when none) with the presses laid
/// on, and one packet sequence of our own that moves exactly when what we hand out changes,
/// whether a press starts, a real input changes or a press ends.
struct Overlay {
    last: Option<XINPUT_GAMEPAD>,
    packet: u32,
}

impl Overlay {
    fn apply(&mut self, real: Option<XINPUT_GAMEPAD>, presses: &[Press]) -> XINPUT_STATE {
        let mut g = real.unwrap_or_default();
        let axis = |v: f32| (v * 32767.0).round() as i16;
        for p in presses {
            match *p {
                Press::Button(b) => g.wButtons |= b,
                Press::Stick(0, x, y) => (g.sThumbLX, g.sThumbLY) = (axis(x), axis(y)),
                Press::Stick(_, x, y) => (g.sThumbRX, g.sThumbRY) = (axis(x), axis(y)),
                Press::Trigger(0, v) => g.bLeftTrigger = (v * 255.0).round() as u8,
                Press::Trigger(_, v) => g.bRightTrigger = (v * 255.0).round() as u8,
            }
        }
        if self.last.is_none_or(|l| !same(&l, &g)) {
            self.packet = self.packet.wrapping_add(1);
            self.last = Some(g);
        }
        XINPUT_STATE {
            dwPacketNumber: self.packet,
            Gamepad: g,
        }
    }
}

fn same(a: &XINPUT_GAMEPAD, b: &XINPUT_GAMEPAD) -> bool {
    (
        a.wButtons,
        a.bLeftTrigger,
        a.bRightTrigger,
        a.sThumbLX,
        a.sThumbLY,
        a.sThumbRX,
        a.sThumbRY,
    ) == (
        b.wButtons,
        b.bLeftTrigger,
        b.bRightTrigger,
        b.sThumbLX,
        b.sThumbLY,
        b.sThumbRX,
        b.sThumbRY,
    )
}

static OVERLAY: Mutex<Overlay> = Mutex::new(Overlay {
    last: None,
    packet: 0,
});

unsafe extern "system" fn get_state(slot: u32, state: *mut XINPUT_STATE) -> u32 {
    let real = REAL.load(Ordering::Acquire);
    // SAFETY: the runner's own XInputGetState, as it would have called it.
    let r = if real == 0 {
        1167
    } else {
        unsafe { std::mem::transmute::<usize, GetState>(real)(slot, state) }
    };
    if slot != 0 || state.is_null() {
        return r;
    }
    // SAFETY: the caller's state buffer, filled by the real call when it returned 0.
    let real_pad = (r == 0).then(|| unsafe { (*state).Gamepad });
    let presses = held(Instant::now());
    let out = OVERLAY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .apply(real_pad, &presses);
    // SAFETY: as above. No real pad: ours, connected from the first line on.
    unsafe { *state = out };
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_read_as_presses() {
        assert_eq!(parse("pad a"), Ok((Press::Button(0x1000), 150)));
        assert_eq!(parse("pad MENU 300"), Ok((Press::Button(0x10), 300)));
        assert_eq!(
            parse("stick l 0 1 2000"),
            Ok((Press::Stick(0, 0.0, 1.0), 2000))
        );
        assert_eq!(parse("trigger r 1"), Ok((Press::Trigger(1, 1.0), 1000)));
        for bad in [
            "pad",
            "pad q",
            "pad a 0",
            "pad a 70000",
            "stick l 2 0",
            "stick x 0 0",
            "trigger r -1",
            "pad a 1 2",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn presses_lay_over_the_real_pad_and_every_change_moves_the_packet() {
        let mut o = Overlay {
            last: None,
            packet: 0,
        };
        let real = XINPUT_GAMEPAD {
            wButtons: 0x0001,
            sThumbLX: 500,
            ..Default::default()
        };
        let idle = o.apply(Some(real), &[]);
        assert_eq!((idle.Gamepad.wButtons, idle.dwPacketNumber), (0x0001, 1));
        assert_eq!(
            o.apply(Some(real), &[]).dwPacketNumber,
            1,
            "nothing changed"
        );
        let held = o.apply(
            Some(real),
            &[Press::Button(0x1000), Press::Stick(0, 0.0, 1.0)],
        );
        assert_eq!(
            (
                held.Gamepad.wButtons,
                held.Gamepad.sThumbLX,
                held.Gamepad.sThumbLY
            ),
            (0x1001, 0, 32767)
        );
        assert_eq!(held.dwPacketNumber, 2);
        // The real pad moves while ours is held: a change, a new packet.
        let moved = XINPUT_GAMEPAD {
            bRightTrigger: 9,
            ..real
        };
        assert_eq!(
            o.apply(Some(moved), &[Press::Button(0x1000)])
                .dwPacketNumber,
            3
        );
        // The release is a change of its own, never the packet the press had.
        let released = o.apply(Some(moved), &[]);
        assert_eq!(
            (released.Gamepad.wButtons, released.dwPacketNumber),
            (0x0001, 4)
        );
        // No real pad: an idle one, same sequence.
        let none = o.apply(None, &[Press::Trigger(1, 1.0)]);
        assert_eq!((none.Gamepad.bRightTrigger, none.dwPacketNumber), (255, 5));
    }

    #[test]
    fn presses_end_when_their_time_is_up() {
        let t = Instant::now();
        HELD.lock()
            .unwrap()
            .push((Press::Button(0x2000), t + Duration::from_millis(100)));
        assert_eq!(
            held(t + Duration::from_millis(50)),
            vec![Press::Button(0x2000)]
        );
        assert!(held(t + Duration::from_millis(100)).is_empty());
    }

    /// A minimal PE32+ image: one descriptor for xinput1_4.dll importing two names.
    fn image(name_table: bool) -> Vec<u8> {
        let mut b = vec![0u8; 0x400];
        let put32 =
            |b: &mut Vec<u8>, a: usize, v: u32| b[a..a + 4].copy_from_slice(&v.to_le_bytes());
        let put64 =
            |b: &mut Vec<u8>, a: usize, v: u64| b[a..a + 8].copy_from_slice(&v.to_le_bytes());
        put32(&mut b, 0x3C, 0x80);
        put32(&mut b, 0x80, 0x4550);
        b[0x98] = 0x0B;
        b[0x99] = 0x02;
        put32(&mut b, 0x80 + 0x18 + 0x78, 0x200);
        put32(&mut b, 0x80 + 0x18 + 0x7C, 40);
        put32(&mut b, 0x200, if name_table { 0x260 } else { 0 });
        put32(&mut b, 0x20C, 0x300);
        put32(&mut b, 0x210, 0x280);
        b[0x300..0x30D].copy_from_slice(b"XINPUT1_4.dll");
        put64(&mut b, 0x260, 0x320);
        put64(&mut b, 0x268, 0x340);
        b[0x322..0x330].copy_from_slice(b"XInputSetState");
        b[0x342..0x350].copy_from_slice(b"XInputGetState");
        // The live slots hold addresses (here far outside the image).
        put64(&mut b, 0x280, 0x7FF0_1234_5678);
        put64(&mut b, 0x288, 0x7FF0_1234_9999);
        b
    }

    #[test]
    fn the_import_walk_finds_the_slot_and_refuses_what_it_cant_read() {
        assert_eq!(
            import_slot(&image(true), b"xinput1_4.dll", b"XInputGetState"),
            Ok(0x288)
        );
        assert!(
            import_slot(&image(false), b"xinput1_4.dll", b"XInputGetState")
                .unwrap_err()
                .contains("name table")
        );
        assert!(import_slot(&image(true), b"xinput1_4.dll", b"Nothing").is_err());
        assert!(import_slot(&image(true), b"sdl3.dll", b"XInputGetState").is_err());
        let mut short = image(true);
        short.truncate(0x290);
        assert!(
            import_slot(&short, b"xinput1_4.dll", b"XInputGetState").is_err(),
            "names past the end"
        );
        assert!(import_slot(&[0u8; 16], b"xinput1_4.dll", b"XInputGetState").is_err());
    }
}
