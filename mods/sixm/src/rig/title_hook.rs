//! Where the title reads each gamepad: a place to add the wheel to it, and to
//! keep buttons from it that a server has no use for (`input.hide_pad`).
//!
//! The title's input update (title+0x7A4150, once per receiver) asks every
//! device for its gamepad reading into a copy on its own stack, keeps the
//! strongest value of each channel and publishes them. The one call of that
//! getter, title+0x7A4249 to 0x7A425A, is hooked. The hook makes the same
//! call; after a good reading it lets [`Merge`] change the copy, and goes on
//! at title+0x7A425B. Everything after it is the title's own. Nothing of the
//! runner is touched, so it is the same on every one, with or without a pad.
//!
//! The whole piece is replaced and the call is made from the hook's own
//! code, so no call ever returns into patched bytes. The hook stays in for
//! the process, as the pause menu's does; unloading clears [`Merge`] and
//! waits until nobody is in it, and a new copy of sixm finds the hook again.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// The gamepad as the title reads it (GameInput's layout).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Pad {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
}
const _: () = assert!(size_of::<Pad>() == 28);

/// After a good reading: the receiver's address, the copy to change, and
/// whether an earlier device gave this receiver a good one in this pass (the
/// title's own mark, `r13b`: cleared before the devices, set at +7A4273).
/// Runs in the title's input update: no waiting, no natives, no panic.
pub type Merge = extern "system" fn(receiver: usize, pad: *mut Pad, again: bool);

const IMAGE: &[u8] = b"larp-image-b99f876b74d4a77f.dll\0";
const SITE_AT: usize = 0x7A_4249;
/// `mov rcx, r12; lea rdx, [rsp+30h]; mov rax, [r12]; call [rax+0B0h]`.
/// No jump in the title lands inside it.
const SITE: [u8; 18] = [
    0x4C, 0x89, 0xE1, 0x48, 0x8D, 0x54, 0x24, 0x30, 0x49, 0x8B, 0x04, 0x24, 0xFF, 0x90, 0xB0, 0, 0,
    0,
];
/// What follows: `test al, al; je`, and the read of the copy.
const AFTER: [u8; 10] = [0x84, 0xC0, 0x74, 0x53, 0xC5, 0xFB, 0x10, 0x4C, 0x24, 0x34];

/// In the hook's page: how many are in [`Merge`] now, and its address.
const INSIDE: usize = 0;
const MERGE: usize = 0x40;

/// The hook's page, 0 before it is in.
static PAGE: AtomicUsize = AtomicUsize::new(0);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const u8) -> usize;
    fn VirtualAlloc(at: *const core::ffi::c_void, len: usize, kind: u32, protect: u32) -> *mut u8;
    fn RtlAddFunctionTable(table: usize, count: u32, base: usize) -> u8;
}

/// How Windows gets out of the hook's code, should anything called from it
/// raise an exception: the code runs in the frame of the title's function,
/// so this says what that one's start did (+7A4150 to +7A417E).
#[rustfmt::skip]
const FRAME: [u8; 40] = [
    1, 0, 18, 0, // version 1, no start of its own, 18 slots
    0, 0x68, 0x0B, 0, 0, 0x78, 0x0C, 0, // xmm6 at rsp+0B0h, xmm7 at +0C0h
    0, 0x88, 0x0D, 0, 0, 0x98, 0x0E, 0, // xmm8 at +0D0h, xmm9 at +0E0h
    0, 0x01, 0x1F, 0, // sub rsp, 0F8h
    0, 0x30, 0, 0x50, 0, 0x70, 0, 0x60, // pushed: rbx, rbp, rdi, rsi,
    0, 0xC0, 0, 0xD0, 0, 0xE0, 0, 0xF0, // r12, r13, r14, r15
];

/// Where the hook's entry for Windows (begin, end, `FRAME`) starts: after
/// the code, at the next multiple of 4.
fn entry_at(code: usize) -> usize {
    code.next_multiple_of(4)
}

/// The hook's code. The stack is as the title left it, with the room a call
/// needs, so both calls are made as the title makes its own; a call may
/// change `rax`, `rcx`, `rdx` and `r8` to `r11` there anyway.
fn stub(page: usize, back: usize) -> Vec<u8> {
    let mut s = SITE.to_vec(); // the title's own call
    s.extend_from_slice(&[0x84, 0xC0]); // test al, al
    s.extend_from_slice(&[0x74, 0]); // je out: no reading
    let out = s.len();
    s.extend_from_slice(&[0x49, 0xBB]); // mov r11, page
    s.extend_from_slice(&(page as u64).to_le_bytes());
    s.extend_from_slice(&[0xF0, 0x41, 0xFF, 0x03]); // lock inc dword [r11]: inside
    s.extend_from_slice(&[0x4D, 0x8B, 0x53, MERGE as u8]); // mov r10, [r11+MERGE]
    s.extend_from_slice(&[0x4D, 0x85, 0xD2]); // test r10, r10
    s.extend_from_slice(&[0x74, 0]); // je none
    let none = s.len();
    s.extend_from_slice(&[0x48, 0x89, 0xF1]); // mov rcx, rsi: the receiver
    s.extend_from_slice(&[0x48, 0x8D, 0x54, 0x24, 0x30]); // lea rdx, [rsp+30h]: the copy
    s.extend_from_slice(&[0x45, 0x0F, 0xB6, 0xC5]); // movzx r8d, r13b: again
    s.extend_from_slice(&[0x41, 0xFF, 0xD2]); // call r10
    s[none - 1] = (s.len() - none) as u8; // none:
    s.extend_from_slice(&[0x49, 0xBB]); // mov r11, page
    s.extend_from_slice(&(page as u64).to_le_bytes());
    s.extend_from_slice(&[0xF0, 0x41, 0xFF, 0x0B]); // lock dec dword [r11]: out again
    s.extend_from_slice(&[0xB0, 0x01]); // mov al, 1: a good reading
    s[out - 1] = (s.len() - out) as u8; // out:
    s.extend_from_slice(&crate::crashfix::jump(back));
    let end = s.len();
    let entry = entry_at(end);
    s.resize(entry, 0xCC);
    for at in [0, end, entry + 12] {
        s.extend_from_slice(&(at as u32).to_le_bytes());
    }
    s.extend_from_slice(&FRAME);
    s
}

/// Tells Windows about the hook's code at `code`, which stays for good.
fn describe(code: usize, len: usize) -> bool {
    // SAFETY: the entry inside the hook's own memory, made by `stub`.
    unsafe { RtlAddFunctionTable(code + len - FRAME.len() - 12, 1, code) != 0 }
}

/// The page of the hook at `at`, if it is this one (after a reload it is the
/// copy before's).
fn ours(at: usize, back: usize) -> Option<usize> {
    let mut head = [0; 14];
    if !crate::pool::copy(at, &mut head) || head[..6] != crate::crashfix::jump(0)[..6] {
        return None;
    }
    let code = usize::from_le_bytes(head[6..].try_into().ok()?);
    let mut there = vec![0; stub(0, back).len()];
    if !crate::pool::copy(code, &mut there) {
        return None;
    }
    // The page: the first `mov r11`, after the call, the test and the jump.
    let page = usize::from_le_bytes(there[24..32].try_into().ok()?);
    (page != 0 && there == stub(page, back) && crate::pool::readable(page, 4096)).then_some(page)
}

/// Puts the hook in at `at`, or finds the one that is in: its page.
fn hook(at: usize) -> Result<usize, String> {
    let back = at + SITE.len();
    if let Some(page) = ours(at, back) {
        return Ok(page);
    }
    let mut now = [0; SITE.len() + AFTER.len()];
    if !crate::pool::copy(at, &mut now) || now[..18] != SITE || now[18..] != AFTER {
        return Err("the code is not as expected".into());
    }
    // SAFETY: a new page of our own.
    let page = unsafe { VirtualAlloc(std::ptr::null(), 4096, 0x3000, 0x04) } as usize;
    if page == 0 {
        return Err("no memory".into());
    }
    let code = stub(page, back);
    let mut put = String::new();
    // Putting it in stops every other thread for a moment, and is refused
    // while one of them is just ending or stands there: then a little later.
    for _ in 0..10 {
        put = crate::crashfix::install("wheel input", at, &SITE, SITE.len(), &code);
        if !put.starts_with("peer ") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // Only a hook that reads this page counts. If it can't be told, the page
    // is kept: the hook may be in. It calls nothing of ours before `set`.
    if ours(at, back) != Some(page) {
        return Err(format!("cannot verify the hook ({put})"));
    }
    let mut to = [0; 8];
    if !crate::pool::copy(at + 6, &mut to) || !describe(usize::from_le_bytes(to), code.len()) {
        return Err("Windows does not take the hook's frame".into());
    }
    Ok(page)
}

/// Puts the hook in (once; again after a reload finds it). It does nothing
/// until [`set`].
pub fn start() -> Result<(), String> {
    if PAGE.load(Ordering::Acquire) != 0 {
        return Ok(());
    }
    // SAFETY: a lookup of a loaded module by a NUL-terminated name.
    let base = unsafe { GetModuleHandleA(IMAGE.as_ptr()) };
    if base == 0 {
        return Err("another build of the game".into());
    }
    let page = hook(base + SITE_AT)?;
    // A copy before this one cleared its own on unload; never call an old one.
    give(page, None);
    PAGE.store(page, Ordering::Release);
    Ok(())
}

/// The wheel's [`Merge`] ([`set`]), 0 for none.
static WHEEL: AtomicUsize = AtomicUsize::new(0);
/// Buttons the title is not to see ([`hide`]), GameInput's bits.
static HIDDEN: AtomicU32 = AtomicU32::new(0);

/// The one [`Merge`] the hook calls: the wheel's, then the hidden buttons
/// taken out of every reading, so no device (a pad, or the runner's keyboard
/// stand-in) gives them to the title.
extern "system" fn merged(receiver: usize, pad: *mut Pad, again: bool) {
    let wheel = WHEEL.load(Ordering::Acquire);
    if wheel != 0 {
        // SAFETY: a `Merge` given to `set`, which stays while it is stored.
        unsafe { std::mem::transmute::<usize, Merge>(wheel)(receiver, pad, again) };
    }
    let hidden = HIDDEN.load(Ordering::Acquire);
    if hidden != 0 && !pad.is_null() {
        // SAFETY: the copy on the title's stack the hook hands over.
        unsafe { (*pad).buttons &= !hidden };
    }
}

/// Gives the hook `merged` while it has something to do, else nothing.
fn refresh(page: usize) {
    let busy = WHEEL.load(Ordering::Acquire) != 0 || HIDDEN.load(Ordering::Acquire) != 0;
    give(page, busy.then_some(merged as Merge));
}

/// What changes the readings from now on; `None`: nothing. False without a hook.
pub fn set(merge: Option<Merge>) -> bool {
    WHEEL.store(merge.map_or(0, |f| f as usize), Ordering::Release);
    let page = PAGE.load(Ordering::Acquire);
    if page != 0 {
        refresh(page);
    }
    page != 0
}

/// Keeps `buttons` (GameInput's bits) from the title from now on, from
/// every device; 0 gives them all back. Puts the hook in when first asked.
pub fn hide(buttons: u32) -> Result<(), String> {
    HIDDEN.store(buttons, Ordering::Release);
    if buttons != 0 {
        start()?;
    }
    let page = PAGE.load(Ordering::Acquire);
    if page != 0 {
        refresh(page);
    }
    Ok(())
}

fn give(page: usize, merge: Option<Merge>) {
    // SAFETY: the hook's page, which stays for the process.
    unsafe { &*((page + MERGE) as *const AtomicUsize) }
        .store(merge.map_or(0, |f| f as usize), Ordering::SeqCst);
}

/// On unload, before the DLL goes: nothing is called any more, and nobody is
/// in there. False if somebody still was after a second.
pub fn stop() -> bool {
    let page = PAGE.swap(0, Ordering::AcqRel);
    page == 0 || {
        give(page, None);
        drained(page, Duration::from_secs(1))
    }
}

fn drained(page: usize, within: Duration) -> bool {
    // SAFETY: as in `give`.
    let inside = unsafe { &*((page + INSIDE) as *const AtomicU32) };
    let from = Instant::now();
    while inside.load(Ordering::SeqCst) != 0 {
        if from.elapsed() >= within {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in for the title's function: the reading in `rcx`, the
    /// receiver in `rdx`, the mark in `r9`; the copy ends up at `r8`, the
    /// getter's answer in `al`.
    const BEFORE: [u8; 22] = [
        0x41, 0x55, 0x41, 0x54, 0x56, 0x57, // push r13; push r12; push rsi; push rdi
        0x48, 0x83, 0xEC, 0x68, // sub rsp, 68h
        0x4D, 0x89, 0xCD, // mov r13, r9
        0x49, 0x89, 0xCC, // mov r12, rcx
        0x48, 0x89, 0xD6, // mov rsi, rdx
        0x4C, 0x89, 0xC7, // mov rdi, r8
    ];
    const REST: [u8; 28] = [
        0x0F, 0x10, 0x44, 0x24, 0x30, // movups xmm0, [rsp+30h]
        0x0F, 0x11, 0x07, // movups [rdi], xmm0
        0x0F, 0x10, 0x44, 0x24, 0x3C, // movups xmm0, [rsp+3Ch]
        0x0F, 0x11, 0x47, 0x0C, // movups [rdi+0Ch], xmm0
        0x48, 0x83, 0xC4, 0x68, // add rsp, 68h
        0x5F, 0x5E, 0x41, 0x5C, 0x41, 0x5D, 0xC3, // pop rdi; pop rsi; pop r12; pop r13; ret
    ];
    type Update = extern "system" fn(*const Reading, usize, *mut Pad, usize) -> bool;

    #[repr(C)]
    struct Reading {
        table: *const [usize; 23],
        pad: Pad,
        good: bool,
    }
    extern "system" fn getter(this: *const Reading, out: *mut Pad) -> bool {
        // SAFETY: the test's reading, and the copy on the stand-in's stack.
        unsafe {
            if (*this).good {
                *out = (*this).pad;
            }
            (*this).good
        }
    }

    static SEEN: AtomicUsize = AtomicUsize::new(0);
    extern "system" fn gas(receiver: usize, pad: *mut Pad, again: bool) {
        SEEN.store(receiver + again as usize, Ordering::SeqCst);
        // SAFETY: the copy on the stand-in's stack.
        unsafe { (*pad).right_trigger = 1.0 };
    }

    /// A plain hook, a reload and an unload, all on one stand-in.
    #[test]
    fn only_a_good_reading_is_changed_and_only_while_asked_to() {
        // SAFETY: executable memory of our own for the stand-in.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 4096, 0x3000, 0x40) };
        assert!(!at.is_null());
        // The bytes after the place are checked too: the stand-in jumps over them.
        let mut code = BEFORE.to_vec();
        let site = at as usize + code.len();
        code.extend_from_slice(&SITE);
        let rest = at as usize + 0x200;
        let update: Update = unsafe { std::mem::transmute(at) };
        // SAFETY: inside the page.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len());
            std::ptr::copy_nonoverlapping(AFTER.as_ptr(), at.add(code.len()), AFTER.len());
            std::ptr::copy_nonoverlapping(REST.as_ptr(), rest as *mut u8, REST.len());
        }
        let page = hook(site).expect("the hook goes in");
        assert_eq!(hook(site), Ok(page), "found again after a reload");
        // From here the stand-in's own end follows instead of `AFTER`.
        let end = crate::crashfix::jump(rest);
        unsafe { std::ptr::copy_nonoverlapping(end.as_ptr(), at.add(code.len()), end.len()) };

        let mut table = [0; 23];
        table[22] = getter as *const () as usize;
        let stock = Pad {
            buttons: 5,
            left_trigger: 0.25,
            left_x: -0.5,
            right_y: 0.75,
            ..Pad::default()
        };
        let mut reading = Reading {
            table: &table,
            pad: stock,
            good: true,
        };
        let run_as = |r: &Reading, again: usize| {
            let mut out = Pad::default();
            let good = update(r, 0x1234, &mut out, again);
            (good, out)
        };
        let run = |r: &Reading| run_as(r, 0);
        assert_eq!(run(&reading), (true, stock), "nothing asked: stock");
        give(page, Some(gas));
        let wheel = Pad {
            right_trigger: 1.0,
            ..stock
        };
        assert_eq!(run(&reading), (true, wheel));
        assert_eq!(SEEN.swap(0, Ordering::SeqCst), 0x1234, "the receiver");
        run_as(&reading, 1);
        assert_eq!(SEEN.swap(0, Ordering::SeqCst), 0x1235, "not the first");
        reading.good = false;
        assert!(!run(&reading).0, "no reading stays no reading");
        assert_eq!(SEEN.load(Ordering::SeqCst), 0, "and is never changed");
        reading.good = true;
        give(page, None);
        assert_eq!(run(&reading), (true, stock), "after unloading: stock");
        assert!(drained(page, Duration::ZERO), "nobody left inside");
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn RtlLookupFunctionEntry(pc: usize, base: *mut usize, history: usize) -> usize;
        fn RtlVirtualUnwind(
            kind: u32,
            base: usize,
            pc: usize,
            entry: usize,
            context: *mut Context,
            data: *mut usize,
            frame: *mut usize,
            pointers: usize,
        ) -> usize;
    }
    /// Windows' CONTEXT (1232 bytes): `rbx` at 90h, `rsp` at 98h, `r15` at
    /// 0F0h, `rip` at 0F8h.
    #[repr(C, align(16))]
    struct Context([usize; 154]);

    /// From inside the hook's code Windows gets to the caller of the title's
    /// function, with the registers it had.
    #[test]
    fn windows_finds_the_way_out_of_the_hook() {
        // SAFETY: memory of our own that stays, as the hook's does.
        unsafe {
            let at = VirtualAlloc(std::ptr::null(), 4096, 0x3000, 0x40);
            let code = stub(0x1000, 0x2000);
            std::ptr::copy_nonoverlapping(code.as_ptr(), at, code.len());
            assert!(describe(at as usize, code.len()));
            let pc = at as usize + SITE.len(); // where the getter returns to
            let mut base = 0;
            let entry = RtlLookupFunctionEntry(pc, &mut base, 0);
            assert!(entry != 0 && base == at as usize);
            let mut stack = [0usize; 64];
            stack[0xF8 / 8] = 11; // rbx, pushed last
            stack[0xF8 / 8 + 7] = 22; // r15, pushed first
            stack[0xF8 / 8 + 8] = 0x1234; // where the function returns to
            let mut c = Context([0; 154]);
            c.0[0x98 / 8] = stack.as_ptr() as usize;
            c.0[0xF8 / 8] = pc;
            let (mut data, mut frame) = (0, 0);
            RtlVirtualUnwind(0, base, pc, entry, &mut c, &mut data, &mut frame, 0);
            assert_eq!(c.0[0xF8 / 8], 0x1234, "the caller");
            assert_eq!((c.0[0x90 / 8], c.0[0xF0 / 8]), (11, 22), "its registers");
            assert_eq!(c.0[0x98 / 8], stack.as_ptr() as usize + 0xF8 + 9 * 8);
        }
    }

    /// Hidden buttons leave every reading, after the wheel's, and only those.
    #[test]
    fn hidden_buttons_leave_the_reading() {
        let mut pad = Pad { buttons: 0x0040 | 0x0004, left_x: 0.5, ..Pad::default() };
        HIDDEN.store(0x0040, Ordering::SeqCst);
        merged(0, &mut pad, false);
        assert_eq!(pad.buttons, 0x0004, "D-pad up gone, A kept");
        assert_eq!(pad.left_x, 0.5, "the sticks untouched");
        HIDDEN.store(0, Ordering::SeqCst);
        pad.buttons = 0x0040;
        merged(0, &mut pad, false);
        assert_eq!(pad.buttons, 0x0040, "given back");
    }

    #[test]
    fn other_code_is_left_alone() {
        let mut code = [SITE.as_slice(), AFTER.as_slice()].concat();
        code[20] = 0x75;
        let was = code.clone();
        assert!(hook(code.as_ptr() as usize).is_err());
        assert_eq!(code, was);
    }

    #[test]
    fn unloading_waits_for_the_one_inside() {
        let page = Box::leak(Box::new([0u64; 16]));
        let at = page.as_ptr() as usize;
        page[0] = 1;
        assert!(!drained(at, Duration::from_millis(5)));
    }
}
