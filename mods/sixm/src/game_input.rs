//! Keeps the runner's own input from the game while sixm holds it.
//!
//! On the stock runner with `sixm_host`, `capture_input` lets mods see the
//! keys but cannot keep them from the title. The runner (`larp.exe`) reads
//! the keyboard and mouse as raw input, keys with `GetAsyncKeyState` and
//! the pad with `XInputGetState`, and holds the cursor in the middle of the
//! window (`SetCursorPos`, `ClipCursor`) for mouse look. While sixm holds
//! the input those calls of the runner's, and only the runner's (its import
//! table is patched), see nothing pressed, and the cursor is left free in
//! the window. sixm's own reads go through its own imports and see all.
//!
//! The runner also takes keys from the window's messages (`WM_KEYDOWN`),
//! as GotTwoApples found (TideOPL, GPL-3.0-or-later: its HookHub blocks
//! them in the window procedure while its menu or a text box is open).
//! `sixm_host` stands its own procedure before the game's, to read typing
//! from those messages, and hands each on with `CallWindowProcW`: that one
//! import of the host's is patched, so the host still sees every key (a
//! chat box gets its text) and only the game's procedure misses the key
//! presses and characters.
//!
//! The runner's procedure also hands mouse messages (`WM_LBUTTONDOWN` and
//! the other buttons) to a pointer of its own, which clicks the game's own
//! screens. So the buttons are kept from it as well: a click in a sixm menu
//! is the menu's alone, and does not also press what is behind it.
//!
//! Releases still reach the game, so a key held when a menu opens is not
//! left down. Everything is put back when the mod is unloaded.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Whether the game is kept from the input now.
static BLOCKED: AtomicBool = AtomicBool::new(false);
/// Hooked calls in flight.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// What each patched import held: (entry, ours, theirs).
static PATCHES: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

static RAW_INPUT: AtomicUsize = AtomicUsize::new(0);
static ASYNC_KEY: AtomicUsize = AtomicUsize::new(0);
static XINPUT: AtomicUsize = AtomicUsize::new(0);
static SET_CURSOR: AtomicUsize = AtomicUsize::new(0);
static CLIP_CURSOR: AtomicUsize = AtomicUsize::new(0);
static CALL_PROC: AtomicUsize = AtomicUsize::new(0);

/// The clip the game last asked for, while it was not given: whether it
/// asked, whether it was none (`ClipCursor(NULL)`), and the rectangle.
static CLIP: Mutex<Option<Option<[i32; 4]>>> = Mutex::new(None);

struct Call;

impl Call {
    fn enter() -> Self {
        ACTIVE.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// `RAWINPUTHEADER` is 24 bytes on 64-bit Windows; the device's data follows.
const HEADER: usize = 24;
const RIM_TYPEMOUSE: u32 = 0;
const RIM_TYPEKEYBOARD: u32 = 1;
const RID_INPUT: u32 = 0x1000_0003;
const RI_KEY_BREAK: u16 = 1;
const WM_KEYUP: u32 = 0x0101;
const WM_SYSKEYUP: u32 = 0x0105;
const WM_SYSKEYDOWN: u32 = 0x0104;
const WM_KEYDOWN: u32 = 0x0100;
const WM_CHAR: u32 = 0x0102;
const WM_DEADCHAR: u32 = 0x0103;
const WM_SYSCHAR: u32 = 0x0106;
const WM_SYSDEADCHAR: u32 = 0x0107;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_MOUSEHWHEEL: u32 = 0x020E;
const VK_F4: usize = 0x73;

/// The mouse buttons' presses and double clicks, as window messages: left,
/// right, middle, and 4 and 5 (`WM_XBUTTON*`).
const BUTTON_PRESSES: [u32; 8] = [
    0x0201, 0x0203, 0x0204, 0x0206, 0x0207, 0x0209, 0x020B, 0x020D,
];

/// Whether the game's window procedure is not to see `message` while the
/// input is held: key presses, the characters they make, mouse button
/// presses and the wheel, but not releases, and not Alt+F4 (Windows closes
/// the game with it).
fn kept_from_game(message: u32, key: usize) -> bool {
    match message {
        WM_KEYDOWN | WM_CHAR | WM_DEADCHAR | WM_SYSCHAR | WM_SYSDEADCHAR | WM_MOUSEWHEEL
        | WM_MOUSEHWHEEL => true,
        WM_SYSKEYDOWN => key != VK_F4,
        _ => BUTTON_PRESSES.contains(&message),
    }
}

/// The mouse buttons' "up" flags: left, right, middle, 4 and 5.
const BUTTONS_UP: u16 = 0x0002 | 0x0008 | 0x0020 | 0x0080 | 0x0200;

/// One raw input as the game is to see it while blocked: mouse movement,
/// presses and the wheel gone, key presses made into releases.
fn quieten(data: &mut [u8]) {
    if data.len() < HEADER {
        return;
    }
    let kind = u32::from_le_bytes(data[0..4].try_into().unwrap());
    let get16 = |d: &[u8], at: usize| u16::from_le_bytes([d[at], d[at + 1]]);
    match kind {
        RIM_TYPEMOUSE if data.len() >= HEADER + 24 => {
            // usFlags: relative movement of nothing.
            data[HEADER..HEADER + 2].copy_from_slice(&0u16.to_le_bytes());
            let flags = get16(data, HEADER + 4) & BUTTONS_UP;
            data[HEADER + 4..HEADER + 6].copy_from_slice(&flags.to_le_bytes());
            data[HEADER + 6..HEADER + 8].copy_from_slice(&0u16.to_le_bytes());
            // lLastX, lLastY.
            data[HEADER + 12..HEADER + 20].fill(0);
        }
        RIM_TYPEKEYBOARD if data.len() >= HEADER + 16 => {
            let flags = get16(data, HEADER + 2);
            if flags & RI_KEY_BREAK == 0 {
                data[HEADER + 2..HEADER + 4].copy_from_slice(&(flags | RI_KEY_BREAK).to_le_bytes());
                let message = u32::from_le_bytes(data[HEADER + 8..HEADER + 12].try_into().unwrap());
                let up = if message == WM_SYSKEYDOWN {
                    WM_SYSKEYUP
                } else {
                    WM_KEYUP
                };
                data[HEADER + 8..HEADER + 12].copy_from_slice(&up.to_le_bytes());
            }
        }
        _ => {}
    }
}

/// Whether the game is kept from the input now.
pub fn blocked() -> bool {
    BLOCKED.load(Ordering::Acquire)
}

/// Keeps the game from the input (true) or gives it back (false).
pub fn set_blocked(on: bool) {
    #[cfg(windows)]
    if on && !blocked() { crate::rig::drive::revoke(); }
    if BLOCKED.swap(on, Ordering::AcqRel) == on {
        return;
    }
    #[cfg(windows)]
    {
        if on { crate::pad_keys::release(); }
        win::blocked_changed(on);
    }
}

#[cfg(windows)]
pub use win::{install, uninstall};

#[cfg(not(windows))]
pub fn install() -> Result<usize, String> {
    Ok(0)
}

#[cfg(not(windows))]
pub fn uninstall() {}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
        GetModuleHandleW,
    };
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetClientRect, GetForegroundWindow, GetWindowThreadProcessId,
    };

    type RawInputFn =
        unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut u32, u32) -> u32;
    type AsyncKeyFn = unsafe extern "system" fn(i32) -> i16;
    type XInputFn = unsafe extern "system" fn(u32, *mut u8) -> u32;
    type SetCursorFn = unsafe extern "system" fn(i32, i32) -> i32;
    type ClipCursorFn = unsafe extern "system" fn(*const RECT) -> i32;
    type CallProcFn = unsafe extern "system" fn(usize, HWND, u32, usize, isize) -> isize;

    unsafe extern "system" fn call_window_proc(
        procedure: usize,
        window: HWND,
        message: u32,
        w: usize,
        l: isize,
    ) -> isize {
        let _call = Call::enter();
        if BLOCKED.load(Ordering::Acquire) && kept_from_game(message, w) {
            return 0;
        }
        // SAFETY: the method as it was, with the host's own arguments.
        unsafe {
            std::mem::transmute::<usize, CallProcFn>(CALL_PROC.load(Ordering::Acquire))(
                procedure, window, message, w, l,
            )
        }
    }

    unsafe extern "system" fn raw_input(
        input: *mut c_void,
        command: u32,
        data: *mut c_void,
        size: *mut u32,
        header: u32,
    ) -> u32 {
        let _call = Call::enter();
        // SAFETY: the method as it was, then the data it wrote, at most `got` bytes.
        unsafe {
            let real: RawInputFn = std::mem::transmute(RAW_INPUT.load(Ordering::Acquire));
            let got = real(input, command, data, size, header);
            if BLOCKED.load(Ordering::Acquire)
                && command == RID_INPUT
                && !data.is_null()
                && got != u32::MAX
                && got > 0
            {
                quieten(std::slice::from_raw_parts_mut(
                    data.cast::<u8>(),
                    got as usize,
                ));
            }
            got
        }
    }

    unsafe extern "system" fn async_key(key: i32) -> i16 {
        let _call = Call::enter();
        if BLOCKED.load(Ordering::Acquire) {
            return 0;
        }
        // SAFETY: the method as it was.
        unsafe { std::mem::transmute::<usize, AsyncKeyFn>(ASYNC_KEY.load(Ordering::Acquire))(key) }
    }

    unsafe extern "system" fn xinput(pad: u32, state: *mut u8) -> u32 {
        let _call = Call::enter();
        // SAFETY: the method as it was; then XINPUT_STATE's gamepad (12 bytes after the packet number) at rest.
        unsafe {
            let got =
                std::mem::transmute::<usize, XInputFn>(XINPUT.load(Ordering::Acquire))(pad, state);
            if got == 0 && !state.is_null() {
                // The successful call filled this caller-owned XINPUT_STATE.
                // Mix only into this return value, never the physical reader.
                let slot = state.cast::<windows_sys::Win32::UI::Input::XboxController::XINPUT_STATE>();
                let mut value = slot.read_unaligned();
                crate::pad_keys::xbox(pad, &mut value);
                slot.write_unaligned(value);
            } else {
                crate::pad_keys::disconnected(pad);
            }
            got
        }
    }

    unsafe extern "system" fn set_cursor(x: i32, y: i32) -> i32 {
        let _call = Call::enter();
        if BLOCKED.load(Ordering::Acquire) {
            return 1;
        }
        // SAFETY: the method as it was.
        unsafe {
            std::mem::transmute::<usize, SetCursorFn>(SET_CURSOR.load(Ordering::Acquire))(x, y)
        }
    }

    unsafe extern "system" fn clip_cursor(rect: *const RECT) -> i32 {
        let _call = Call::enter();
        if BLOCKED.load(Ordering::Acquire) {
            // Kept for when the game has the input back.
            // SAFETY: the game's rectangle, if any.
            let asked = (!rect.is_null())
                .then(|| unsafe { [(*rect).left, (*rect).top, (*rect).right, (*rect).bottom] });
            *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = Some(asked);
            return 1;
        }
        // SAFETY: the method as it was.
        unsafe {
            std::mem::transmute::<usize, ClipCursorFn>(CLIP_CURSOR.load(Ordering::Acquire))(rect)
        }
    }

    /// The window in front, if it is this process's.
    fn our_window() -> Option<HWND> {
        // SAFETY: plain queries.
        unsafe {
            let window = GetForegroundWindow();
            let mut process = 0;
            GetWindowThreadProcessId(window, &mut process);
            (!window.is_null() && process == std::process::id()).then_some(window)
        }
    }

    fn clip(rect: Option<&RECT>) {
        let real = CLIP_CURSOR.load(Ordering::Acquire);
        if real == 0 {
            return;
        }
        // SAFETY: the real ClipCursor, with a rectangle or none.
        unsafe {
            std::mem::transmute::<usize, ClipCursorFn>(real)(
                rect.map_or(std::ptr::null(), |r| r as *const RECT),
            )
        };
    }

    pub(super) fn blocked_changed(on: bool) {
        if on {
            *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = None;
            // The cursor stays in the game's window, free to move in it.
            let Some(window) = our_window() else {
                return clip(None);
            };
            // SAFETY: the client area of our window, in screen coordinates.
            unsafe {
                let mut area = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                let mut corner = POINT { x: 0, y: 0 };
                if GetClientRect(window, &mut area) != 0 && ClientToScreen(window, &mut corner) != 0
                {
                    let rect = RECT {
                        left: corner.x,
                        top: corner.y,
                        right: corner.x + area.right,
                        bottom: corner.y + area.bottom,
                    };
                    return clip(Some(&rect));
                }
            }
            clip(None);
        } else {
            // The clip the game asked for while it was held.
            match CLIP.lock().unwrap_or_else(|e| e.into_inner()).take() {
                Some(Some([left, top, right, bottom])) => clip(Some(&RECT {
                    left,
                    top,
                    right,
                    bottom,
                })),
                _ => clip(None),
            }
        }
    }

    /// Writes `hook` into an import entry, keeping what it held in `real`.
    unsafe fn patch(entry: *mut usize, hook: usize, real: &AtomicUsize) -> bool {
        // SAFETY: an entry of a loaded module's import address table.
        unsafe {
            let was = entry.read_volatile();
            if was == hook || was == 0 {
                return was == hook;
            }
            let mut old = 0;
            if VirtualProtect(entry.cast(), 8, PAGE_READWRITE, &mut old) == 0 {
                return false;
            }
            // Two entries for one method (the runner imports user32 twice) share one original.
            if real.load(Ordering::Acquire) == 0 {
                real.store(was, Ordering::Release);
            }
            entry.write_volatile(hook);
            VirtualProtect(entry.cast(), 8, old, &mut old);
            PATCHES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((entry as usize, hook, was));
            true
        }
    }

    fn hooks() -> [(&'static str, &'static [u8], usize, &'static AtomicUsize); 5] {
        [
            (
                "user32.dll",
                b"GetRawInputData",
                raw_input as *const () as usize,
                &RAW_INPUT,
            ),
            (
                "user32.dll",
                b"GetAsyncKeyState",
                async_key as *const () as usize,
                &ASYNC_KEY,
            ),
            (
                "user32.dll",
                b"SetCursorPos",
                set_cursor as *const () as usize,
                &SET_CURSOR,
            ),
            (
                "user32.dll",
                b"ClipCursor",
                clip_cursor as *const () as usize,
                &CLIP_CURSOR,
            ),
            (
                "xinput1_4.dll",
                b"XInputGetState",
                xinput as *const () as usize,
                &XINPUT,
            ),
        ]
    }

    /// Patches the runner's imports, and the host's hand-on of window
    /// messages; how many entries were patched.
    pub fn install() -> Result<usize, String> {
        // SAFETY: the main module, as loaded.
        let main = unsafe { GetModuleHandleW(std::ptr::null()) } as usize;
        if main == 0 {
            return Err("no main module".into());
        }
        let mut patched = patch_imports(main, &hooks())?;
        let host: Vec<u16> = "sixm_host.dll\0".encode_utf16().collect();
        // SAFETY: a module by name, if loaded.
        let host = unsafe { GetModuleHandleW(host.as_ptr()) } as usize;
        if host != 0 {
            patched += patch_imports(
                host,
                &[(
                    "user32.dll",
                    b"CallWindowProcW",
                    call_window_proc as *const () as usize,
                    &CALL_PROC,
                )],
            )?;
        }
        Ok(patched)
    }

    /// Patches `hooks` into the imports of the module at `base`.
    fn patch_imports(
        base: usize,
        hooks: &[(&str, &[u8], usize, &'static AtomicUsize)],
    ) -> Result<usize, String> {
        // SAFETY: the module's headers and import tables, as the loader laid them out.
        unsafe {
            let at = |offset: usize| base + offset;
            let u16_at = |offset: usize| (at(offset) as *const u16).read_unaligned();
            let u32_at = |offset: usize| (at(offset) as *const u32).read_unaligned() as usize;
            if u16_at(0) != 0x5A4D {
                return Err("a module is not a PE image".into());
            }
            let pe = u32_at(0x3C);
            let optional = pe + 24;
            if u16_at(optional) != 0x20B {
                return Err("a module is not 64-bit".into());
            }
            let imports = u32_at(optional + 112 + 8);
            if imports == 0 {
                return Ok(0);
            }
            let mut patched = 0;
            let mut descriptor = imports;
            loop {
                let names = u32_at(descriptor);
                let dll = u32_at(descriptor + 12);
                let entries = u32_at(descriptor + 16);
                if dll == 0 || entries == 0 {
                    break;
                }
                let dll_name = std::ffi::CStr::from_ptr(at(dll) as *const _)
                    .to_string_lossy()
                    .to_ascii_lowercase();
                let names = if names == 0 { entries } else { names };
                for i in 0.. {
                    let thunk = (at(names + i * 8) as *const u64).read_unaligned();
                    if thunk == 0 {
                        break;
                    }
                    // By ordinal: no name to match.
                    if thunk & (1 << 63) != 0 {
                        continue;
                    }
                    let name =
                        std::ffi::CStr::from_ptr(at(thunk as usize + 2) as *const _).to_bytes();
                    for &(wanted_dll, wanted, hook, real) in hooks {
                        if dll_name == wanted_dll
                            && name == wanted
                            && patch(at(entries + i * 8) as *mut usize, hook, real)
                        {
                            patched += 1;
                        }
                    }
                }
                descriptor += 20;
            }
            Ok(patched)
        }
    }

    /// Puts the imports back and waits for calls in our hooks to leave.
    pub fn uninstall() {
        crate::pad_keys::release();
        super::set_blocked(false);
        let mut kept = false;
        for (entry, hook, was) in PATCHES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .rev()
        {
            let entry = entry as *mut usize;
            // SAFETY: an entry we patched, in a module that stays loaded.
            unsafe {
                if entry.read_volatile() != hook {
                    // Something patched over us and still calls us.
                    kept = true;
                    continue;
                }
                let mut old = 0;
                if VirtualProtect(entry.cast(), 8, PAGE_READWRITE, &mut old) != 0 {
                    entry.write_volatile(was);
                    VirtualProtect(entry.cast(), 8, old, &mut old);
                } else {
                    kept = true;
                }
            }
        }
        if kept {
            // Our hooks stay reachable: this copy of the mod stays loaded.
            let mut module = std::ptr::null_mut();
            // SAFETY: pins the module our hooks are in.
            unsafe {
                GetModuleHandleExW(
                    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                    raw_input as *const () as *const u16,
                    &mut module,
                )
            };
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while ACTIVE.load(Ordering::Acquire) != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(flags: u16, buttons: u16, x: i32, y: i32) -> Vec<u8> {
        let mut d = vec![0u8; HEADER + 24];
        d[0..4].copy_from_slice(&RIM_TYPEMOUSE.to_le_bytes());
        d[HEADER..HEADER + 2].copy_from_slice(&flags.to_le_bytes());
        d[HEADER + 4..HEADER + 6].copy_from_slice(&buttons.to_le_bytes());
        d[HEADER + 6..HEADER + 8].copy_from_slice(&120u16.to_le_bytes());
        d[HEADER + 12..HEADER + 16].copy_from_slice(&x.to_le_bytes());
        d[HEADER + 16..HEADER + 20].copy_from_slice(&y.to_le_bytes());
        d
    }

    fn keyboard(flags: u16, message: u32) -> Vec<u8> {
        let mut d = vec![0u8; HEADER + 16];
        d[0..4].copy_from_slice(&RIM_TYPEKEYBOARD.to_le_bytes());
        d[HEADER..HEADER + 2].copy_from_slice(&0x11u16.to_le_bytes());
        d[HEADER + 2..HEADER + 4].copy_from_slice(&flags.to_le_bytes());
        d[HEADER + 6..HEADER + 8].copy_from_slice(&(b'W' as u16).to_le_bytes());
        d[HEADER + 8..HEADER + 12].copy_from_slice(&message.to_le_bytes());
        d
    }

    #[test]
    fn the_mouse_moves_nothing_and_only_lets_go() {
        // Moved, left down, wheel turned: nothing.
        let mut d = mouse(0, 0x0001 | 0x0400, 40, -7);
        quieten(&mut d);
        assert_eq!(&d[HEADER..HEADER + 8], &[0; 8], "no presses, no wheel");
        assert_eq!(&d[HEADER + 12..HEADER + 20], &[0; 8], "no movement");
        // Right let go while moving: the release stays.
        let mut d = mouse(1, 0x0008, 30000, 30000);
        quieten(&mut d);
        assert_eq!(
            u16::from_le_bytes([d[HEADER], d[HEADER + 1]]),
            0,
            "absolute movement becomes none"
        );
        assert_eq!(u16::from_le_bytes([d[HEADER + 4], d[HEADER + 5]]), 0x0008);
        assert_eq!(&d[HEADER + 12..HEADER + 20], &[0; 8]);
    }

    #[test]
    fn the_games_window_misses_presses_and_characters_only() {
        for message in [WM_KEYDOWN, WM_CHAR, WM_SYSCHAR, WM_DEADCHAR] {
            assert!(kept_from_game(message, b'W' as usize));
        }
        assert!(kept_from_game(WM_SYSKEYDOWN, b'W' as usize));
        assert!(
            !kept_from_game(WM_SYSKEYDOWN, VK_F4),
            "Alt+F4 still closes the game"
        );
        assert!(
            !kept_from_game(WM_KEYUP, b'W' as usize),
            "a key let go reaches the game"
        );
        assert!(!kept_from_game(WM_SYSKEYUP, b'W' as usize));
        assert!(
            kept_from_game(WM_MOUSEWHEEL, 0),
            "the wheel scrolls the chat, not the game"
        );
        assert!(
            !kept_from_game(0x0200, 0),
            "moving the mouse still reaches it"
        );
    }

    #[test]
    fn a_click_in_a_menu_is_not_also_the_games() {
        // Left, right, middle, 4 and 5: pressed and double-clicked.
        for message in BUTTON_PRESSES {
            assert!(
                kept_from_game(message, 0),
                "{message:#x} kept from the game"
            );
        }
        // Let go: the game hears it, so no button is left down.
        for message in [0x0202, 0x0205, 0x0208, 0x020C] {
            assert!(!kept_from_game(message, 0), "{message:#x} reaches the game");
        }
        assert!(
            kept_from_game(WM_MOUSEHWHEEL, 0),
            "the wheel tilted sideways"
        );
    }

    #[test]
    fn a_key_pressed_reaches_the_game_as_let_go() {
        let mut d = keyboard(0, 0x0100);
        quieten(&mut d);
        assert_eq!(d, keyboard(RI_KEY_BREAK, WM_KEYUP));
        let mut d = keyboard(2, WM_SYSKEYDOWN);
        quieten(&mut d);
        assert_eq!(d, keyboard(2 | RI_KEY_BREAK, WM_SYSKEYUP));
        // Let go already: as it was.
        let mut d = keyboard(RI_KEY_BREAK, WM_KEYUP);
        quieten(&mut d);
        assert_eq!(d, keyboard(RI_KEY_BREAK, WM_KEYUP));
        // Too short to be what it says: untouched.
        let mut short = keyboard(0, 0x0100);
        short.truncate(HEADER + 4);
        let before = short.clone();
        quieten(&mut short);
        assert_eq!(short, before);
    }
}
