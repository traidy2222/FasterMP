//! Online, the game's menus, scripts, focus and the camera no longer slow time: holding
//! down on the D-pad (the quick menu for the cinematic view, markers and
//! the camera), right on the D-pad, any script's `SET_TIME_SCALE` below
//! 1.0, the focus ability (L3 and R3), which otherwise still works, and the
//! camera's slow motion, as when you die (Wasted). Offline and in Story
//! Mode they slow it as before.
//!
//! The title keeps seven speeds at title+0x6DD88F0, one for each system
//! that can slow time, and runs at the slowest of them (kept at
//! title+0x6DF5B80, worked out again wherever one is set). Traced
//! 2026-12-14 by holding each menu open: down on the D-pad moved only the
//! third speed (title+0x6DD88F8), right on the D-pad only the second
//! (title+0x6DD88F4), each to 0.1 while open and back to 1.0.
//!
//! The down menu's code (title+0x2259160) sets the third speed two ways:
//! - as it opens, it writes 0.1 straight in (title+0x22592D5), and works
//!   out the slowest speed with a 0.1 of its own (title+0x5FC7020), not
//!   with the one it wrote;
//! - its easing (title+0x1F68ED0) moves it from where it was (+4 in its
//!   caller's object) towards 0.1 or 1.0 (the pair at title+0x615A1E0)
//!   and stores it (title+0x1F68F75).
//!
//! The second speed is the scripts': `SET_TIME_SCALE` (title+0x3E91720)
//! hands its value to title+0x3E957B0, which stores it (title+0x3E957C2)
//! and works out the slowest speed from it. Its only other caller asks for
//! 1.0. Nothing in sixm or its server scripts sets it.
//!
//! Focus eases the fourth speed (title+0x6DD88FC) towards what the ability
//! asks for (title+0xC4A7F0) and stores it (title+0xC4A8DC); the ability's
//! own timing is kept apart from the speed (+50h to +58h in its object).
//!
//! The camera's slow motion, as when you die, sets the first speed
//! (title+0x6DD88F0) from what it asks for (+5Ch in its object), in
//! title+0xF51CB0 (title+0xF52134).
//!
//! All five stores are hooked. While online, each stores 1.0 where it
//! would have slowed time, and the slowest speed is worked out from that,
//! as before. Only the menu's opening skips that step, as the title itself
//! does when it doesn't slow time there: its own 0.1 would win. A script
//! can still ask for time to run faster. The other two
//! speeds, and these offline, are left alone.
//!
//! sixm can be replaced while the game runs (`update now`, a reload). The
//! hooks stay and keep reading the page the copy before made, so a new copy
//! finds that page in them and goes on with it; a copy unloading clears its
//! answer, so the menu slows time again if none comes back.

use larp_mod_api::Mod;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const IMAGE: &[u8] = b"larp-image-b99f876b74d4a77f.dll\0";
/// As the menu opens: `mov dword [title+0x6DD88F8], 0.1`, then `cmp dword
/// [title+0xAB778B0], 0`, whose flags the title reads after. Nothing jumps
/// into these 17 bytes.
const OPENS_AT: usize = 0x225_92D5;
const OPENS_EXPECT: [u8; 17] = [
    0xC7, 0x05, 0x19, 0xF6, 0xB7, 0x04, 0xCD, 0xCC, 0xCC, 0x3D, 0x83, 0x3D, 0xCA, 0xE5, 0x91, 0x08,
    0x00,
];
/// Where the title goes on when the menu opens without slowing time (the
/// `jnz` right before [`OPENS_AT`] goes here too): past the 0.1 and past
/// working out the slowest speed, which would use 0.1 whatever is stored.
const OPENS_SKIP: usize = 0x225_94AC;
/// The flag that `cmp` reads: whether the slowest or the fastest speed wins.
const FASTEST_WINS: usize = 0xAB7_78B0;
/// The easing's last steps: `vmovss xmm2,[rsi+4]; vsubss xmm1,xmm1,xmm2;
/// vfmadd213ss xmm1,xmm0,xmm2` (the eased speed, into `xmm1`), then `vmovss
/// [title+0x6DD88F8],xmm1`. The flags of a `cmp` before them are read after
/// them; nothing jumps into these 22 bytes.
const EASES_AT: usize = 0x1F6_8F75;
const EASES_EXPECT: [u8; 22] = [
    0xC5, 0xFA, 0x10, 0x56, 0x04, 0xC5, 0xF2, 0x5C, 0xCA, 0xC4, 0xE2, 0x79, 0xA9, 0xCA, 0xC5, 0xFA,
    0x11, 0x0D, 0x6D, 0xF9, 0xE6, 0x04,
];
/// The speed the menu sets.
const SPEED: usize = 0x6DD_88F8;
/// `SET_TIME_SCALE`'s setter: `vmovss [title+0x6DD88F4], xmm0` (the
/// script's value), then `cmp dword [title+0xAB778B0], 0`, whose flags the
/// title reads after; it works out the slowest speed from `xmm0`. Nothing
/// jumps into these 15 bytes.
const SCRIPTS_AT: usize = 0x3E9_57C2;
const SCRIPTS_EXPECT: [u8; 15] = [
    0xC5, 0xFA, 0x11, 0x05, 0x2A, 0x31, 0xF4, 0x02, 0x83, 0x3D, 0xDF, 0x20, 0xCE, 0x06, 0x00,
];
/// The speed scripts set.
const SCRIPT_SPEED: usize = 0x6DD_88F4;
/// Focus's easing: `vmovss [title+0x6DD88FC], xmm0` (the eased speed), then
/// `cmp dword [title+0xAB778B0], 0`, as in `SET_TIME_SCALE`'s setter. The
/// title jumps to the first; nothing jumps into the rest of these 15 bytes.
const FOCUS_AT: usize = 0x0C4_A8DC;
const FOCUS_EXPECT: [u8; 15] = [
    0xC5, 0xFA, 0x11, 0x05, 0x18, 0xE0, 0x18, 0x06, 0x83, 0x3D, 0xC5, 0xCF, 0xF2, 0x09, 0x00,
];
/// The speed focus sets.
const FOCUS_SPEED: usize = 0x6DD_88FC;
/// The camera's slow motion, as when you die (Wasted): `vmovss xmm2,
/// [rsi+5Ch]` (the speed it asks for), `cmp dword [title+0xAB778B0], 0`,
/// then `vmovss [title+0x6DD88F0], xmm2`; the title works out the slowest
/// speed from `xmm2`, with the compare's flags. The title jumps to the
/// first; nothing jumps into the rest of these 20 bytes.
const CAMERA_AT: usize = 0x0F5_2134;
const CAMERA_EXPECT: [u8; 20] = [
    0xC5, 0xFA, 0x10, 0x56, 0x5C, 0x83, 0x3D, 0x70, 0x57, 0xC2, 0x09, 0x00, 0xC5, 0xFA, 0x11, 0x15,
    0xA8, 0x67, 0xE8, 0x05,
];
/// The speed the camera sets.
const CAMERA_SPEED: usize = 0x6DD_88F0;
/// The speeds the menu writes as it opens, and otherwise.
const SLOW: u32 = 0x3DCC_CCCD;
const FULL: u32 = 0x3F80_0000;

/// In the hooks' page: times a slower speed was kept off, a 1.0 for the
/// easing's and the scripts' hooks to compare with and store, and the byte that says to keep
/// it off.
const KEPT_OFF: usize = 0;
const ONE: usize = 0x10;
const KEEP: usize = 0x800;

/// The page the hooks count in and read `KEEP` from (0 before they are in).
static PAGE: AtomicUsize = AtomicUsize::new(0);
/// Times kept off as of the last tick, to log each hold once.
static SEEN: AtomicUsize = AtomicUsize::new(0);
/// When a slower speed was last kept off.
static LAST: Mutex<Option<Instant>> = Mutex::new(None);
/// One kept off after this long without one starts another hold.
const APART: Duration = Duration::from_secs(1);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const u8) -> usize;
    fn VirtualAlloc(at: *const core::ffi::c_void, len: usize, kind: u32, protect: u32) -> *mut u8;
    fn VirtualFree(at: *mut u8, len: usize, kind: u32) -> i32;
}

fn base() -> Option<usize> {
    // SAFETY: a lookup of a loaded module by a NUL-terminated name.
    Some(unsafe { GetModuleHandleA(IMAGE.as_ptr()) }).filter(|&b| b != 0)
}

/// Whether menus, scripts, focus and the camera are kept from slowing time: online, in free roam, and
/// not while the game is switching mode or loading the save again.
pub fn keeps_full_speed(joined: bool, story: bool, switching: bool) -> bool {
    joined && !story && !switching
}

/// Whether a slower speed kept off now starts a hold, `since` the last one.
fn starts_a_hold(since: Option<Duration>) -> bool {
    since.is_none_or(|gap| gap >= APART)
}

/// How each hook's code starts: `pushfq; push rcx; mov rcx, page`.
fn head(s: &mut Vec<u8>, page: usize) {
    s.push(0x9C); // pushfq
    s.push(0x51); // push rcx
    s.extend_from_slice(&[0x48, 0xB9]); // mov rcx, page
    s.extend_from_slice(&(page as u64).to_le_bytes());
}

/// `cmp byte [rcx+KEEP], 0; je`: the jump's offset, for `land`.
fn unless_kept(s: &mut Vec<u8>) -> usize {
    s.extend_from_slice(&[0x80, 0xB9]);
    s.extend_from_slice(&(KEEP as u32).to_le_bytes());
    s.push(0x00);
    jump_from(s, 0x74)
}

/// The hook as the menu opens. If the byte at `page + KEEP` is set, it
/// writes 1.0 to `speed`, counts it and goes on at `skip`. Else it writes
/// 0.1 as the title does, makes the title's compare of the dword at `flag`
/// with 0 and goes on at `back`. Every register is kept.
fn opens(page: usize, speed: usize, flag: usize, back: usize, skip: usize) -> Vec<u8> {
    let mut s = Vec::new();
    head(&mut s, page);
    let slow = unless_kept(&mut s);
    s.extend_from_slice(&[0xF0, 0xFF, 0x01]); // lock inc dword [rcx+KEPT_OFF]
    store(&mut s, speed, FULL);
    s.extend_from_slice(&crate::crashfix::jump(skip));
    land(&mut s, slow); // slow:
    store(&mut s, speed, SLOW);
    compare(&mut s, flag);
    s.extend_from_slice(&crate::crashfix::jump(back));
    s
}

/// `mov dword [speed], value` by way of `rcx`, then what `head` pushed back.
fn store(s: &mut Vec<u8>, speed: usize, value: u32) {
    s.extend_from_slice(&[0x48, 0xB9]); // mov rcx, speed
    s.extend_from_slice(&(speed as u64).to_le_bytes());
    s.extend_from_slice(&[0xC7, 0x01]); // mov dword [rcx], value
    s.extend_from_slice(&value.to_le_bytes());
    s.push(0x59); // pop rcx
    s.push(0x9D); // popfq
}

/// The title's `cmp dword [flag], 0`, keeping `rax`.
fn compare(s: &mut Vec<u8>, flag: usize) {
    s.push(0x50); // push rax
    s.extend_from_slice(&[0x48, 0xB8]); // mov rax, flag
    s.extend_from_slice(&(flag as u64).to_le_bytes());
    s.extend_from_slice(&[0x83, 0x38, 0x00]); // cmp dword [rax], 0
    s.push(0x58); // pop rax
}

/// The hook on the camera's slow motion. It loads the speed the camera asks
/// for from `rsi + 5Ch` into `xmm2`, as the title does; if the byte at
/// `page + KEEP` is set and it is below 1.0, makes it 1.0 and counts it;
/// then stores it at `speed`, makes the title's compare of the dword at
/// `flag` with 0 and goes on at `back` with it in `xmm2`. Every other
/// register is kept.
fn camera(page: usize, speed: usize, flag: usize, back: usize) -> Vec<u8> {
    let mut s = Vec::new();
    head(&mut s, page);
    s.extend_from_slice(&CAMERA_EXPECT[..5]); // vmovss xmm2, [rsi+5Ch]
    let off = unless_kept(&mut s);
    s.extend_from_slice(&[0xC5, 0xF8, 0x2E, 0x51, ONE as u8]); // vucomiss xmm2, [rcx+ONE]
    let full = jump_from(&mut s, 0x73); // jae store: not slower
    s.extend_from_slice(&[0xC5, 0xFA, 0x10, 0x51, ONE as u8]); // vmovss xmm2, [rcx+ONE]
    s.extend_from_slice(&[0xF0, 0xFF, 0x01]); // lock inc dword [rcx+KEPT_OFF]
    land(&mut s, off); // store:
    land(&mut s, full);
    s.extend_from_slice(&[0x48, 0xB9]); // mov rcx, speed
    s.extend_from_slice(&(speed as u64).to_le_bytes());
    s.extend_from_slice(&[0xC5, 0xFA, 0x11, 0x11]); // vmovss [rcx], xmm2
    s.push(0x59); // pop rcx
    s.push(0x9D); // popfq
    compare(&mut s, flag);
    s.extend_from_slice(&crate::crashfix::jump(back));
    s
}

/// The hook where a speed is stored from `xmm0` (scripts' `SET_TIME_SCALE`,
/// focus). If the byte at `page + KEEP` is set and `xmm0` is below 1.0,
/// makes it 1.0 and counts it; then stores it at `speed`, makes the title's compare of the dword at
/// `flag` with 0 and goes on at `back` with it in `xmm0`. Every other
/// register is kept.
fn from_xmm0(page: usize, speed: usize, flag: usize, back: usize) -> Vec<u8> {
    let mut s = Vec::new();
    head(&mut s, page);
    let off = unless_kept(&mut s);
    s.extend_from_slice(&[0xC5, 0xF8, 0x2E, 0x41, ONE as u8]); // vucomiss xmm0, [rcx+ONE]
    let full = jump_from(&mut s, 0x73); // jae store: not slower
    s.extend_from_slice(&[0xC5, 0xFA, 0x10, 0x41, ONE as u8]); // vmovss xmm0, [rcx+ONE]
    s.extend_from_slice(&[0xF0, 0xFF, 0x01]); // lock inc dword [rcx+KEPT_OFF]
    land(&mut s, off); // store:
    land(&mut s, full);
    s.extend_from_slice(&[0x48, 0xB9]); // mov rcx, speed
    s.extend_from_slice(&(speed as u64).to_le_bytes());
    s.extend_from_slice(&[0xC5, 0xFA, 0x11, 0x01]); // vmovss [rcx], xmm0
    s.push(0x59); // pop rcx
    s.push(0x9D); // popfq
    compare(&mut s, flag);
    s.extend_from_slice(&crate::crashfix::jump(back));
    s
}

/// The hook on the easing. It works out the eased speed as the title does,
/// and if the byte at `page + KEEP` is set and the speed is below 1.0,
/// makes it 1.0 and counts it; then stores it at `speed` and goes on at
/// `back`. The title reads the flags of a compare made before these steps
/// after them, so they are kept, and so are `rax` and `rcx`.
fn eases(page: usize, speed: usize, back: usize) -> Vec<u8> {
    let mut s = Vec::new();
    head(&mut s, page);
    s.extend_from_slice(&EASES_EXPECT[..14]); // the easing, as the title has it
    let off = unless_kept(&mut s);
    s.extend_from_slice(&[0xC5, 0xF8, 0x2E, 0x49, ONE as u8]); // vucomiss xmm1, [rcx+ONE]
    let full = jump_from(&mut s, 0x73); // jae store: not slower
    s.extend_from_slice(&[0xC5, 0xFA, 0x10, 0x49, ONE as u8]); // vmovss xmm1, [rcx+ONE]
    s.extend_from_slice(&[0xF0, 0xFF, 0x01]); // lock inc dword [rcx+KEPT_OFF]
    land(&mut s, off); // store:
    land(&mut s, full);
    s.extend_from_slice(&[0x48, 0xB9]); // mov rcx, speed
    s.extend_from_slice(&(speed as u64).to_le_bytes());
    s.extend_from_slice(&[0xC5, 0xFA, 0x11, 0x09]); // vmovss [rcx], xmm1
    s.push(0x59); // pop rcx
    s.push(0x9D); // popfq
    s.extend_from_slice(&crate::crashfix::jump(back));
    s
}

/// A short jump (`op`) whose target is set by `land`; where its offset is.
fn jump_from(s: &mut Vec<u8>, op: u8) -> usize {
    s.extend_from_slice(&[op, 0]);
    s.len() - 1
}

/// The short jump at `at` lands here.
fn land(s: &mut [u8], at: usize) {
    let distance = s.len() - (at + 1);
    s[at] = u8::try_from(distance)
        .ok()
        .filter(|&d| d < 0x80)
        .expect("a short jump");
}

/// One place hooked: where, the bytes it replaces, and its code for a page.
struct Site {
    name: &'static str,
    at: usize,
    expect: &'static [u8],
    code: Box<dyn Fn(usize) -> Vec<u8>>,
}

fn sites(base: usize) -> [Site; 5] {
    let speed = base + SPEED;
    let opens_at = base + OPENS_AT;
    let eases_at = base + EASES_AT;
    let scripts_at = base + SCRIPTS_AT;
    let script_speed = base + SCRIPT_SPEED;
    let focus_at = base + FOCUS_AT;
    let focus_speed = base + FOCUS_SPEED;
    let camera_at = base + CAMERA_AT;
    let camera_speed = base + CAMERA_SPEED;
    let flag = base + FASTEST_WINS;
    [
        Site {
            name: "as the menu opens",
            at: opens_at,
            expect: &OPENS_EXPECT,
            code: Box::new(move |page| {
                let back = opens_at + OPENS_EXPECT.len();
                opens(page, speed, flag, back, base + OPENS_SKIP)
            }),
        },
        Site {
            name: "the menu's easing",
            at: eases_at,
            expect: &EASES_EXPECT,
            code: Box::new(move |page| eases(page, speed, eases_at + EASES_EXPECT.len())),
        },
        Site {
            name: "scripts' SET_TIME_SCALE",
            at: scripts_at,
            expect: &SCRIPTS_EXPECT,
            code: Box::new(move |page| {
                from_xmm0(page, script_speed, flag, scripts_at + SCRIPTS_EXPECT.len())
            }),
        },
        Site {
            name: "focus",
            at: focus_at,
            expect: &FOCUS_EXPECT,
            code: Box::new(move |page| {
                from_xmm0(page, focus_speed, flag, focus_at + FOCUS_EXPECT.len())
            }),
        },
        Site {
            name: "the camera's slow motion (Wasted)",
            at: camera_at,
            expect: &CAMERA_EXPECT,
            code: Box::new(move |page| {
                camera(page, camera_speed, flag, camera_at + CAMERA_EXPECT.len())
            }),
        },
    ]
}

/// The page of the hook at `site`, if it is this one: a jump to code that
/// is the code made for that page. After a reload it is the copy before's.
fn ours(site: &Site) -> Option<usize> {
    let mut code = [0u8; 14];
    if !crate::pool::copy(site.at, &mut code) || code[..6] != [0xFF, 0x25, 0, 0, 0, 0] {
        return None;
    }
    let to = u64::from_le_bytes(code[6..].try_into().ok()?) as usize;
    let mut head = [0u8; 12];
    if !crate::pool::copy(to, &mut head) || head[..4] != [0x9C, 0x51, 0x48, 0xB9] {
        return None;
    }
    let page = u64::from_le_bytes(head[4..].try_into().ok()?) as usize;
    let want = (site.code)(page);
    let mut now = vec![0u8; want.len()];
    (crate::pool::copy(to, &mut now) && now == want && crate::pool::readable(page, 4096))
        .then_some(page)
}

/// Puts the hook in at `site` reading `page`, unless it is in already: whether
/// it was put in now, or why it is not in.
fn hook(site: &Site, page: usize) -> Result<bool, String> {
    match ours(site) {
        Some(read) if read == page => return Ok(false),
        Some(_) => return Err("a hook reading another page is in there".into()),
        None => {}
    }
    let mut head = [0u8; 2];
    if crate::pool::copy(site.at, &mut head) && head == [0xFF, 0x25] {
        return Err("another hook is in there (from an older sixm?)".into());
    }
    let put = crate::crashfix::install(
        "slow time",
        site.at,
        site.expect,
        site.expect.len(),
        &(site.code)(page),
    );
    // Only a hook that reads this page counts as in.
    match ours(site) {
        Some(read) if read == page => Ok(true),
        _ => Err(put),
    }
}

/// A new page for the hooks: their count, their 1.0 and their byte.
fn new_page() -> Option<usize> {
    // SAFETY: a new page of our own.
    let page = unsafe { VirtualAlloc(std::ptr::null(), 4096, 0x3000, 0x04) } as usize;
    if page == 0 {
        return None;
    }
    // SAFETY: the page is ours, new and writable.
    unsafe { std::ptr::write_volatile((page + ONE) as *mut f32, 1.0) };
    Some(page)
}

/// Puts the hooks in, once, on this build of the title only.
pub fn start(m: &Mod) {
    let Some(base) = base() else {
        return m.log(
            "slowtime: another build of the title; menus, scripts, focus and the camera slow time online",
        );
    };
    let sites = sites(base);
    let found = sites.iter().find_map(ours);
    let Some(page) = found.or_else(new_page) else {
        return m
            .log("slowtime: menus, scripts, focus and the camera slow time online: no memory for the hooks");
    };
    let mut any = false;
    for site in &sites {
        match hook(site, page) {
            Ok(new) => m.log(&format!(
                "slowtime: {}: {}",
                site.name,
                if new {
                    "the hook is in"
                } else {
                    "the hook from before the reload is in, and used again"
                }
            )),
            Err(why) => {
                m.log(&format!("slowtime: {}: not hooked: {why}", site.name));
                continue;
            }
        }
        any = true;
    }
    if !any {
        if found.is_none() {
            // SAFETY: the page is ours, and no code reads it.
            unsafe { VirtualFree(page as *mut u8, 0, 0x8000) };
        }
        return m.log("slowtime: menus, scripts, focus and the camera slow time online");
    }
    SEEN.store(kept_off(page), Ordering::Relaxed);
    PAGE.store(page, Ordering::Release);
    m.log("slowtime: menus, scripts, focus and the camera don't slow time online");
}

/// On unload: menus, scripts, focus and the camera slow time again, unless a new copy says otherwise.
pub fn stop() {
    let page = PAGE.swap(0, Ordering::AcqRel);
    if page != 0 {
        keep(page, false);
    }
}

/// Sets whether the hooks keep the speed at 1.0.
fn keep(page: usize, on: bool) {
    // SAFETY: a byte of the hooks' page, which stays; they only read it.
    unsafe { std::ptr::write_volatile((page + KEEP) as *mut u8, on as u8) };
}

fn keeping(page: usize) -> bool {
    // SAFETY: as above.
    unsafe { std::ptr::read_volatile((page + KEEP) as *const u8) != 0 }
}

/// The times the hooks kept a slower speed off.
fn kept_off(page: usize) -> usize {
    // SAFETY: the hooks' page, which stays.
    unsafe { std::ptr::read_volatile((page + KEPT_OFF) as *const u32) as usize }
}

/// Each frame: says whether to keep the speed at 1.0, and logs each hold it
/// kept from slowing time, once, as it starts.
pub fn tick(m: &Mod) {
    let page = PAGE.load(Ordering::Acquire);
    if page == 0 {
        return;
    }
    keep(
        page,
        keeps_full_speed(
            crate::net::joined(),
            crate::story::active(m),
            crate::modeswitch::busy(),
        ),
    );
    let now = kept_off(page);
    if SEEN.swap(now, Ordering::Relaxed) == now {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if starts_a_hold(last.map(|at| at.elapsed())) {
        m.log("slowtime: a menu, script, focus or the camera would have slowed time; kept at full speed");
    }
    *last = Some(Instant::now());
}

/// `slowtime`: whether the hooks are in, keep time at full speed now, and
/// how often they have.
pub fn command(m: &Mod) -> Result<String, String> {
    let page = PAGE.load(Ordering::Acquire);
    let line = if page == 0 {
        "slowtime: the hooks are not in; menus, scripts, focus and the camera slow time".to_owned()
    } else {
        format!(
            "slowtime: hooks in; keeping time at full speed now {} (online only); times kept from slowing so far {}",
            keeping(page),
            kept_off(page)
        )
    };
    m.log(&line);
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_game_online_in_free_roam_keeps_full_speed() {
        assert!(keeps_full_speed(true, false, false));
        assert!(!keeps_full_speed(false, false, false), "not joined");
        assert!(!keeps_full_speed(true, true, false), "story mode");
        assert!(!keeps_full_speed(true, false, true), "switching mode");
    }

    #[test]
    fn a_hold_is_logged_once_however_long_it_lasts() {
        assert!(starts_a_hold(None), "the first");
        assert!(
            !starts_a_hold(Some(Duration::from_millis(33))),
            "the same hold"
        );
        assert!(starts_a_hold(Some(Duration::from_secs(5))), "another");
    }

    /// Runs `hook` (made to go back to the `ret` it is given) as the title
    /// would: `xmm0`, `xmm1` and `rsi` set, and the zero flag set or not
    /// before it. Whether the zero flag was set after, and `xmm0` after.
    fn run(
        hook: impl Fn(usize) -> Vec<u8>,
        xmm0: f32,
        xmm1: f32,
        rsi: usize,
        zero: bool,
    ) -> (bool, f32) {
        run_reading(hook, xmm0, xmm1, rsi, zero, 0)
    }

    /// The same, with register `xmm` read back instead of `xmm0`.
    fn run_reading(
        hook: impl Fn(usize) -> Vec<u8>,
        xmm0: f32,
        xmm1: f32,
        rsi: usize,
        zero: bool,
        xmm: u8,
    ) -> (bool, f32) {
        // SAFETY: executable memory of our own for the hook, a `ret` it goes
        // back to, and a caller that sets rsi and the zero flag around it.
        unsafe {
            let code = VirtualAlloc(std::ptr::null(), 4096, 0x3000, 0x40);
            assert!(!code.is_null());
            let base = code as usize;
            *code.add(0x800) = 0xC3; // ret
            // Where the opening menu skips to: vmovaps xmm0, xmm1; ret
            let skip = [0xC5u8, 0xF8, 0x28, 0xC1, 0xC3];
            std::ptr::copy_nonoverlapping(skip.as_ptr(), code.add(0x800 + SKIP), skip.len());
            let hook = hook(base + 0x800);
            assert!(hook.len() < 0x700);
            std::ptr::copy_nonoverlapping(hook.as_ptr(), code.add(0x100), hook.len());
            // push rsi; mov rsi, r8; cmp r9, 0; mov rax, hook; call rax;
            // setz al; movzx eax, al; vmovd ecx, xmm; shl rcx, 32;
            // or rax, rcx; pop rsi; ret
            let mut caller = vec![0x56, 0x4C, 0x89, 0xC6, 0x49, 0x83, 0xF9, 0x00, 0x48, 0xB8];
            caller.extend_from_slice(&((base + 0x100) as u64).to_le_bytes());
            caller.extend_from_slice(&[
                0xFF,
                0xD0,
                0x0F,
                0x94,
                0xC0,
                0x0F,
                0xB6,
                0xC0,
                0xC5,
                0xF9,
                0x7E,
                0xC1 | xmm << 3,
                0x48,
                0xC1,
                0xE1,
                0x20,
                0x48,
                0x09,
                0xC8,
                0x5E,
                0xC3,
            ]);
            std::ptr::copy_nonoverlapping(caller.as_ptr(), code, caller.len());
            let call = std::mem::transmute::<
                *mut u8,
                extern "system" fn(f32, f32, usize, usize) -> u64,
            >(code);
            let after = call(xmm0, xmm1, rsi, usize::from(!zero));
            VirtualFree(code, 0, 0x8000);
            (after & 1 != 0, f32::from_bits((after >> 32) as u32))
        }
    }

    /// From where `run` has a hook go back to, to where one skips to.
    const SKIP: usize = 0x10;

    fn page() -> Vec<u8> {
        let mut page = vec![0u8; 4096];
        page[ONE..ONE + 4].copy_from_slice(&1.0f32.to_le_bytes());
        page
    }

    /// The menu opening: what it wrote, the zero flag after, for the title's
    /// flag `fastest`, and whether it skipped working out the slowest speed.
    fn open(page: &mut [u8], fastest: u32) -> (f32, bool, bool) {
        let mut speed = 0.5f32;
        let p = page.as_mut_ptr() as usize;
        let s = &mut speed as *mut f32 as usize;
        let f = &fastest as *const u32 as usize;
        // xmm0 is 0.0 unless it skipped, which makes it xmm1's 1.0.
        let (zero, xmm0) = run(
            |back| opens(p, s, f, back, back + SKIP),
            0.0,
            1.0,
            0,
            fastest != 0,
        );
        (speed, zero, xmm0 == 1.0)
    }

    /// The easing from `from` towards `to`, `along` of the way: what it
    /// stored, and whether the zero flag set before it was still set after.
    fn ease(page: &mut [u8], from: f32, to: f32, along: f32, zero: bool) -> (f32, bool) {
        let object = [0.0f32, from, 0.0, 0.0];
        let mut stored = f32::NAN;
        let p = page.as_mut_ptr() as usize;
        let s = &mut stored as *mut f32 as usize;
        let (zero, _) = run(
            |back| eases(p, s, back),
            along,
            to,
            object.as_ptr() as usize,
            zero,
        );
        (stored, zero)
    }

    /// A script asking for `value`: what was stored, what the title goes on
    /// with in `xmm0`, and the zero flag after, for the title's flag
    /// `fastest`.
    fn script(page: &mut [u8], value: f32, fastest: u32) -> (f32, f32, bool) {
        let mut stored = f32::NAN;
        let p = page.as_mut_ptr() as usize;
        let s = &mut stored as *mut f32 as usize;
        let f = &fastest as *const u32 as usize;
        let (zero, xmm0) = run(|back| from_xmm0(p, s, f, back), value, 0.0, 0, fastest != 0);
        (stored, xmm0, zero)
    }

    #[test]
    fn scripts_keep_time_at_full_speed_only_when_asked() {
        let mut page = page();
        // Offline: as the script asked, and the title's compare.
        assert_eq!(script(&mut page, 0.1, 0), (0.1, 0.1, true));
        assert_eq!(script(&mut page, 0.1, 1), (0.1, 0.1, false));
        assert_eq!(page[KEPT_OFF], 0);
        page[KEEP] = 1;
        // Online: 1.0, stored and gone on with, counted, the same compare.
        assert_eq!(script(&mut page, 0.1, 0), (1.0, 1.0, true));
        assert_eq!(script(&mut page, 0.0, 3), (1.0, 1.0, false));
        assert_eq!(page[KEPT_OFF], 2);
        // Full speed or faster: as asked, not counted.
        assert_eq!(script(&mut page, 1.0, 0), (1.0, 1.0, true));
        assert_eq!(script(&mut page, 2.0, 0), (2.0, 2.0, true));
        assert_eq!(page[KEPT_OFF], 2);
    }

    /// The camera asking for `value`: what was stored, what the title goes
    /// on with in `xmm2`, and the zero flag after, for the title's flag
    /// `fastest`.
    fn slow_camera(page: &mut [u8], value: f32, fastest: u32) -> (f32, f32, bool) {
        let mut object = [0.0f32; 24];
        object[0x5C / 4] = value;
        let mut stored = f32::NAN;
        let p = page.as_mut_ptr() as usize;
        let s = &mut stored as *mut f32 as usize;
        let f = &fastest as *const u32 as usize;
        let o = object.as_ptr() as usize;
        let (zero, xmm2) = run_reading(|back| camera(p, s, f, back), 0.0, 0.0, o, fastest != 0, 2);
        (stored, xmm2, zero)
    }

    #[test]
    fn the_camera_keeps_time_at_full_speed_only_when_asked() {
        let mut page = page();
        // Offline: as the camera asked, and the title's compare.
        assert_eq!(slow_camera(&mut page, 0.25, 0), (0.25, 0.25, true));
        assert_eq!(slow_camera(&mut page, 0.25, 1), (0.25, 0.25, false));
        assert_eq!(page[KEPT_OFF], 0);
        page[KEEP] = 1;
        // Online: 1.0, stored and gone on with, counted, the same compare.
        assert_eq!(slow_camera(&mut page, 0.25, 0), (1.0, 1.0, true));
        assert_eq!(slow_camera(&mut page, 0.0, 5), (1.0, 1.0, false));
        assert_eq!(page[KEPT_OFF], 2);
        // Full speed: as asked, not counted.
        assert_eq!(slow_camera(&mut page, 1.0, 0), (1.0, 1.0, true));
        assert_eq!(page[KEPT_OFF], 2);
    }

    #[test]
    fn opening_the_menu_keeps_time_at_full_speed_only_when_asked() {
        let mut page = page();
        // Offline: 0.1, as the title writes it, and the title's compare.
        assert_eq!(open(&mut page, 0), (0.1, true, false));
        assert_eq!(open(&mut page, 1), (0.1, false, false));
        assert_eq!(page[KEPT_OFF], 0);
        page[KEEP] = 1;
        // Online: 1.0, counted, and past the title's own 0.1.
        let (speed, _, skipped) = open(&mut page, 0);
        assert_eq!((speed, skipped), (1.0, true));
        let (speed, _, skipped) = open(&mut page, 7);
        assert_eq!((speed, skipped), (1.0, true));
        assert_eq!(page[KEPT_OFF], 2);
    }

    #[test]
    fn the_easing_keeps_time_at_full_speed_only_when_asked() {
        let mut page = page();
        // Offline: halfway from 1.0 to 0.1, as the title works it out.
        assert_eq!(ease(&mut page, 1.0, 0.1, 0.5, true), (0.55, true));
        assert_eq!(page[KEPT_OFF], 0);
        page[KEEP] = 1;
        // Online: kept at 1.0, and counted.
        assert_eq!(ease(&mut page, 1.0, 0.1, 0.5, true), (1.0, true));
        assert_eq!(ease(&mut page, 0.1, 0.1, 1.0, false), (1.0, false));
        assert_eq!(page[KEPT_OFF], 2);
        // Full speed already: stored as it is, not counted.
        assert_eq!(ease(&mut page, 1.0, 1.0, 1.0, false), (1.0, false));
        assert_eq!(page[KEPT_OFF], 2);
    }

    #[test]
    fn the_hooks_are_the_bytes_they_replace_on_this_build() {
        assert_eq!(
            &OPENS_EXPECT[..2],
            &[0xC7, 0x05],
            "mov dword [rip+...], imm32"
        );
        assert_eq!(&OPENS_EXPECT[6..10], &SLOW.to_le_bytes(), "0.1");
        assert_eq!(f32::from_bits(SLOW), 0.1);
        assert_eq!(f32::from_bits(FULL), 1.0);
        // Both write the speed: the displacement, from the end of each
        // instruction, lands on it.
        let rel = |at: usize, end: usize, d: &[u8]| {
            at + end + i32::from_le_bytes(d.try_into().unwrap()) as usize
        };
        assert_eq!(rel(OPENS_AT, 10, &OPENS_EXPECT[2..6]), SPEED);
        assert_eq!(rel(OPENS_AT, 17, &OPENS_EXPECT[12..16]), FASTEST_WINS);
        assert_eq!(
            &EASES_EXPECT[14..18],
            &[0xC5, 0xFA, 0x11, 0x0D],
            "vmovss [rip+...], xmm1"
        );
        assert_eq!(rel(EASES_AT, 22, &EASES_EXPECT[18..22]), SPEED);
        assert_eq!(
            &SCRIPTS_EXPECT[..4],
            &[0xC5, 0xFA, 0x11, 0x05],
            "vmovss [rip+...], xmm0"
        );
        assert_eq!(rel(SCRIPTS_AT, 8, &SCRIPTS_EXPECT[4..8]), SCRIPT_SPEED);
        assert_eq!(rel(SCRIPTS_AT, 15, &SCRIPTS_EXPECT[10..14]), FASTEST_WINS);
        assert_eq!(
            &FOCUS_EXPECT[..4],
            &SCRIPTS_EXPECT[..4],
            "vmovss [rip+...], xmm0"
        );
        assert_eq!(rel(FOCUS_AT, 8, &FOCUS_EXPECT[4..8]), FOCUS_SPEED);
        assert_eq!(rel(FOCUS_AT, 15, &FOCUS_EXPECT[10..14]), FASTEST_WINS);
        assert_eq!(
            &CAMERA_EXPECT[..5],
            &[0xC5, 0xFA, 0x10, 0x56, 0x5C],
            "vmovss xmm2, [rsi+5Ch]"
        );
        assert_eq!(rel(CAMERA_AT, 12, &CAMERA_EXPECT[7..11]), FASTEST_WINS);
        assert_eq!(
            &CAMERA_EXPECT[12..16],
            &[0xC5, 0xFA, 0x11, 0x15],
            "vmovss [rip+...], xmm2"
        );
        assert_eq!(rel(CAMERA_AT, 20, &CAMERA_EXPECT[16..20]), CAMERA_SPEED);
        for site in sites(0x1_4000_0000) {
            assert!(
                site.expect.len() >= 14,
                "{}: room for the 14-byte jump",
                site.name
            );
            let s = (site.code)(0x1234_5678);
            assert_eq!(
                &s[..4],
                &[0x9C, 0x51, 0x48, 0xB9],
                "{}: what ours() reads",
                site.name
            );
            assert_eq!(&s[4..12], &0x1234_5678u64.to_le_bytes());
        }
    }
}
