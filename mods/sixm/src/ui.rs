//! The interface drawn with egui into the game's frames (`crates/sixm-egui`):
//! the server browser and the name prompt, built here each tick from what
//! `menu` knows, and the keys, mouse and typed text they are given.
//!
//! `no-egui.txt` in the mod's data folder keeps it off: the browser is then
//! the one shown before (the page, or the panel of text).

pub mod browser;
pub mod console;
pub mod list;
pub mod panels;
pub mod settings;
pub mod store;

use std::sync::Mutex;

use larp_mod_api::{Mod, vk};
use sixm_egui::egui;

/// Virtual keys `larp_mod_api::vk` has no names for.
/// Shift and Ctrl, either side: larp reports the left and right keys, not
/// these (see [`either_down`]).
const SHIFT: u32 = 0x10;
const CONTROL: u32 = 0x11;
const PAGE_UP: u32 = 0x21;
const PAGE_DOWN: u32 = 0x22;
const LEFT_BUTTON: u32 = 0x01;
const RIGHT_BUTTON: u32 = 0x02;

struct Ui {
    context: egui::Context,
    /// Typed since the last frame built (see [`typed`]).
    typed: String,
    /// The mouse buttons as last seen: left, right.
    held: [bool; 2],
    said_error: bool,
    browser: browser::State,
    settings: settings::State,
    console: console::State,
    /// The resources' panels: left (`Surface::Menu`) and top right (`Surface::Hud`).
    panels: [Option<larp_mod_api::Panel>; 2],
    /// A frame was built this tick.
    drew: bool,
    /// Something is drawn (not hidden).
    shown: bool,
    /// The note that sixm is loaded: its key, and until when it shows.
    notice: Option<(String, std::time::Instant)>,
    /// The note was shown once (the runner's own text taken away).
    greeted: bool,
    /// Notifications shown now, oldest first.
    toasts: Vec<panels::Toast>,
}

static UI: Mutex<Option<Ui>> = Mutex::new(None);

fn ui() -> std::sync::MutexGuard<'static, Option<Ui>> {
    UI.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hooks the game's frames, unless `no-egui.txt` says not to.
pub fn start(m: &Mod) {
    let dir = m.data_dir();
    if dir.join("no-egui.txt").exists() {
        return m.log("ui: no-egui.txt: the browser is the one shown before");
    }
    match sixm_egui::install() {
        Ok(()) => {
            clear_host_note_soon(m);
            let context = egui::Context::default();
            browser::style(&context);
            *ui() = Some(Ui {
                context,
                typed: String::new(),
                held: [false; 2],
                said_error: false,
                browser: browser::State::load(&dir),
                settings: settings::State::default(),
                console: console::State::default(),
                panels: [None, None],
                drew: false,
                shown: false,
                notice: None,
                greeted: false,
                toasts: Vec::new(),
            });
            m.log("ui: the game's frames are hooked for egui");
        }
        Err(e) => m.log(&format!("ui: {e}; the browser is the one shown before")),
    }
}

/// Before the mod is unloaded: the frames are the game's alone again.
pub fn stop() {
    if let Some(clearing) = CLEARING.lock().unwrap_or_else(|e| e.into_inner()).take() {
        let _ = clearing.join();
    }
    mouse::stop();
    sixm_egui::uninstall();
    *ui() = None;
}

/// Whether the interface can be drawn: the frames are hooked, one has been
/// seen and nothing has failed.
pub fn usable(m: &Mod) -> bool {
    let mut held = ui();
    let Some(u) = held.as_mut() else { return false };
    let status = sixm_egui::status();
    if let Some(error) = &status.error {
        if !std::mem::replace(&mut u.said_error, true) {
            m.log(&format!("ui: {error}; the browser is the one shown before"));
        }
        return false;
    }
    status.hooked && status.size.is_some()
}

/// Text typed while the interface has the keys (from `menu::typed`).
pub fn typed(text: &str) {
    if let Some(u) = ui().as_mut() {
        u.typed.push_str(text);
        // Never more than a paste's worth waiting.
        if u.typed.len() > 4096 {
            u.typed.clear();
        }
    }
}

/// Draws nothing from the next frame on.
pub fn hide() {
    if let Some(u) = ui().as_mut() {
        u.shown = false;
    }
    sixm_egui::hide();
}

/// Shows a resource's panel with egui; false where egui is not drawing
/// (the runner shows it then).
pub fn show_panel(m: &Mod, surface: larp_mod_api::Surface, panel: &larp_mod_api::Panel) -> bool {
    if !usable(m) {
        return false;
    }
    if let Some(u) = ui().as_mut() {
        u.panels[surface as usize] = Some(panel.clone());
    }
    true
}

pub fn hide_panel(surface: larp_mod_api::Surface) {
    if let Some(u) = ui().as_mut() {
        u.panels[surface as usize] = None;
    }
}

/// The thread that clears sixm_host's note, joined on unload.
static CLEARING: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

/// Set in the game's environment once the host's note was cleared, so a
/// reload (whose host shows no note) leaves the left panel alone.
const HOST_NOTE_CLEARED: &str = "SIXM_HOST_NOTE_CLEARED";

/// sixm_host (p11.185 and before) puts a text note that sixm is loaded on
/// the runner's left panel just after it loads sixm, and leaves it there
/// through the whole loading screen, long before sixm's first tick. egui
/// shows its own note once the game runs (F8 does nothing before then), so
/// the host's goes at once: a few tries over the first two seconds, from a
/// thread of its own, as sixm loads before the host shows it.
fn clear_host_note_soon(m: &Mod) {
    if std::env::var_os(HOST_NOTE_CLEARED).is_some() {
        return;
    }
    // SAFETY: at load, on the thread loading the mods; no thread of sixm's
    // reads the environment now.
    unsafe { std::env::set_var(HOST_NOTE_CLEARED, "1") };
    let m = m.clone();
    let clearing = std::thread::spawn(move || {
        for wait in [50, 100, 250, 500, 1000] {
            std::thread::sleep(std::time::Duration::from_millis(wait));
            clear_host_banner(&m);
        }
    });
    *CLEARING.lock().unwrap_or_else(|e| e.into_inner()) = Some(clearing);
}

/// Takes away sixm_host's own text note that sixm is loaded. The host
/// puts it straight on the runner's left panel, not as a mod's panel, so a
/// mod's `hide_panel` alone leaves it: a blank panel of ours takes the
/// place, then goes.
fn clear_host_banner(m: &Mod) {
    let mut blank = larp_mod_api::Panel::new(4);
    blank.row(
        larp_mod_api::Band::Plain,
        [(0, " ".to_owned(), larp_mod_api::Tone::Dim)],
    );
    if m.show_panel(larp_mod_api::Surface::Menu, &blank) {
        m.hide_panel(larp_mod_api::Surface::Menu);
    }
}

/// Tells the player something for `ms` milliseconds: a card drawn with
/// egui, or the runner's text where egui does not draw.
pub fn notify(m: &Mod, text: &str, ms: u32) {
    if !usable(m) {
        return m.notify(text, ms);
    }
    if let Some(u) = ui().as_mut() {
        panels::add_toast(&mut u.toasts, text, ms);
    }
}

/// Whole wheel notches turned since the last tick, up positive.
pub fn take_wheel_notches() -> i32 {
    mouse::take_tick_wheel()
}

/// How long the note that sixm is loaded shows.
const NOTICE: std::time::Duration = std::time::Duration::from_secs(15);

/// After everything else in the tick: the resources' panels drawn when no
/// screen was, or nothing drawn when there is nothing to draw.
pub fn end_tick(m: &Mod) {
    // Once egui draws: the note that sixm is loaded, in its look (the
    // host's text one was taken away at load). Where egui failed, the
    // runner's text says it instead.
    let greeting = ui().as_ref().is_some_and(|u| !u.greeted);
    if greeting && sixm_egui::status().error.is_some() {
        if let Some(u) = ui().as_mut() {
            u.greeted = true;
        }
        let key = crate::keys::name(m, crate::keys::Action::Menu);
        m.notify(
            &format!("sixm is loaded - press {key} (on a laptop it may be Fn+{key})"),
            15_000,
        );
    }
    let greet = greeting && usable(m);
    if greet {
        let key = crate::keys::name(m, crate::keys::Action::Menu);
        if let Some(u) = ui().as_mut() {
            u.greeted = true;
            u.notice = Some((key, std::time::Instant::now() + NOTICE));
        }
    }
    let (drew, panels, shown) = {
        let mut held = ui();
        let Some(u) = held.as_mut() else { return };
        if u.notice
            .as_ref()
            .is_some_and(|(_, until)| std::time::Instant::now() >= *until)
        {
            u.notice = None;
        }
        let now = std::time::Instant::now();
        u.toasts.retain(|t| !t.over(now));
        (
            std::mem::take(&mut u.drew),
            u.panels.iter().any(Option::is_some) || u.notice.is_some() || !u.toasts.is_empty(),
            u.shown,
        )
    };
    if drew {
        return;
    }
    if panels && usable(m) {
        frame(m, false, |_, _, _| {});
        if let Some(u) = ui().as_mut() {
            u.drew = false;
        }
    } else if shown {
        hide();
    }
}

/// A server joined: it goes first in the browser's history.
pub fn joined(m: &Mod, visit: store::Visit) {
    if let Some(u) = ui().as_mut() {
        u.browser.joined(&m.data_dir(), visit);
    }
}

fn key(
    m: &Mod,
    events: &mut Vec<egui::Event>,
    modifiers: egui::Modifiers,
    virtual_key: u32,
    key: egui::Key,
) {
    if m.key_pressed(virtual_key) {
        for pressed in [true, false] {
            events.push(egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers,
            });
        }
    }
}

/// Whether [`SHIFT`] or [`CONTROL`] is held, by the left or the right key.
/// Not Ctrl while the right Alt is: Windows reports AltGr as both, and it
/// types characters (`@` on a German keyboard).
fn either_down(m: &Mod, virtual_key: u32) -> bool {
    held(virtual_key, |k| m.key_down(k))
}

fn held(virtual_key: u32, down: impl Fn(u32) -> bool) -> bool {
    const RIGHT_ALT: u32 = 0xA5;
    let left = 0xA0 + (virtual_key - SHIFT) * 2;
    !(virtual_key == CONTROL && down(RIGHT_ALT)) && [virtual_key, left, left + 1].into_iter().any(down)
}

/// What the player did since the last frame, as egui takes it.
fn input(m: &Mod, u: &mut Ui, size: (u32, u32), window: usize, points: f32) -> egui::RawInput {
    let mut events = Vec::new();
    let modifiers = egui::Modifiers {
        ctrl: either_down(m, CONTROL),
        shift: either_down(m, SHIFT),
        command: either_down(m, CONTROL),
        ..Default::default()
    };
    events.push(egui::Event::ModifiersChanged(modifiers));
    for ch in std::mem::take(&mut u.typed).chars() {
        let named = match ch {
            '\r' | '\n' => Some(egui::Key::Enter),
            '\u{8}' => Some(egui::Key::Backspace),
            '\u{1b}' => Some(egui::Key::Escape),
            '\t' => Some(egui::Key::Tab),
            _ => None,
        };
        match named {
            Some(key) => {
                for pressed in [true, false] {
                    events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers,
                    });
                }
            }
            None if !ch.is_control() && !modifiers.ctrl => {
                events.push(egui::Event::Text(ch.to_string()))
            }
            None => {}
        }
    }
    for (virtual_key, named) in [
        (vk::LEFT, egui::Key::ArrowLeft),
        (vk::RIGHT, egui::Key::ArrowRight),
        (vk::UP, egui::Key::ArrowUp),
        (vk::DOWN, egui::Key::ArrowDown),
        (vk::DELETE, egui::Key::Delete),
        (vk::HOME, egui::Key::Home),
        (vk::END, egui::Key::End),
        (PAGE_UP, egui::Key::PageUp),
        (PAGE_DOWN, egui::Key::PageDown),
    ] {
        key(m, &mut events, modifiers, virtual_key, named);
    }
    if modifiers.ctrl {
        if m.key_pressed(b'V' as u32)
            && let Some(text) = mouse::clipboard()
        {
            events.push(egui::Event::Paste(text));
        }
        key(m, &mut events, modifiers, b'A' as u32, egui::Key::A);
    }
    if let Some((x, y)) = mouse::position(window) {
        let at = egui::pos2(x as f32 / points, y as f32 / points);
        events.push(egui::Event::PointerMoved(at));
        for (i, (virtual_key, button)) in [
            (LEFT_BUTTON, egui::PointerButton::Primary),
            (RIGHT_BUTTON, egui::PointerButton::Secondary),
        ]
        .into_iter()
        .enumerate()
        {
            let down = mouse::down(virtual_key);
            if down != u.held[i] {
                u.held[i] = down;
                events.push(egui::Event::PointerButton {
                    pos: at,
                    button,
                    pressed: down,
                    modifiers,
                });
            }
        }
        let wheel = mouse::take_wheel();
        if wheel != 0.0 {
            events.push(egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, wheel),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Wheel,
                modifiers,
            });
        }
    } else {
        events.push(egui::Event::PointerGone);
    }
    egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(size.0 as f32 / points, size.1 as f32 / points),
        )),
        time: Some(m.seconds()),
        events,
        focused: true,
        // Text is drawn at the screen's own pixels, so at 4K and at large
        // sizes the glyphs need room.
        max_texture_side: Some(8192),
        ..Default::default()
    }
}

/// Pixels per point: the interface is laid out for a 1920 by 1080 screen
/// and drawn at the screen's own resolution, so it is as sharp at 1440 or
/// 2160 lines as at 1080. `percent` makes it larger or smaller, but never
/// so large that less than 1000 by 600 points fit.
fn points_per_pixel(size: (u32, u32), percent: u32) -> f32 {
    let (w, h) = (size.0.max(1) as f32, size.1.max(1) as f32);
    let fit = (w / 1920.0).min(h / 1080.0);
    let most = (w / 1000.0).min(h / 600.0);
    (fit * percent as f32 / 100.0).min(most).max(0.5)
}

/// `ui size [percent]` from the console.
pub fn command(m: &Mod, what: Option<&str>, value: Option<&str>) -> Result<String, String> {
    match what {
        Some("size") => {
            let mut held = ui();
            let u = held
                .as_mut()
                .ok_or("ui: egui is not in use (no-egui.txt, or the frames could not be hooked)")?;
            if let Some(value) = value {
                let percent = value
                    .trim_end_matches('%')
                    .parse::<u32>()
                    .map_err(|_| "ui size <percent>, for example ui size 125")?;
                u.browser.set_size(&m.data_dir(), percent);
            }
            Ok(format!("ui size: {}%", u.browser.size()))
        }
        _ => Err("ui size [percent]".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::points_per_pixel;

    #[test]
    fn either_ctrl_is_ctrl_but_altgr_is_not() {
        use super::{CONTROL, SHIFT, held};
        let with = |keys: &'static [u32]| move |k| keys.contains(&k);
        assert!(held(CONTROL, with(&[0xA2])) && held(CONTROL, with(&[0xA3])) && held(CONTROL, with(&[0x11])));
        assert!(held(SHIFT, with(&[0xA1])) && !held(SHIFT, with(&[0xA2])));
        assert!(!held(CONTROL, with(&[0xA2, 0xA5])), "AltGr");
    }

    #[test]
    fn the_interface_follows_the_resolution_and_the_size_chosen() {
        let near = |size, percent, want: f32| {
            let got = points_per_pixel(size, percent);
            assert!(
                (got - want).abs() < 1e-4,
                "{size:?} at {percent}%: {got}, not {want}"
            );
        };
        near((1920, 1080), 100, 1.0);
        near((2560, 1440), 100, 1440.0 / 1080.0);
        near((3840, 2160), 100, 2.0);
        near((1280, 720), 100, 720.0 / 1080.0);
        // Ultrawide: laid out by its height, not stretched.
        near((3440, 1440), 100, 1440.0 / 1080.0);
        near((1920, 1080), 150, 1.5);
        // Never so large it does not fit.
        near((1920, 1080), 250, 1.8);
        near((800, 600), 50, 0.5);
    }
}

/// Builds the browser for this frame from `view` and hands it to be drawn.
/// What the player asked for comes back.
pub fn browse(m: &Mod, view: &browser::View) -> Vec<browser::Action> {
    let mut actions = Vec::new();
    if let Some(u) = ui().as_mut() {
        u.notice = None;
    }
    frame(m, true, |ui, u, dir| {
        actions.clear();
        u.browser.show(ui, view, dir, &mut actions);
    });
    actions
}

/// Builds the key settings for this frame; what the player changed comes back.
pub fn settings(m: &Mod, view: &settings::View) -> Vec<settings::Action> {
    let mut actions = Vec::new();
    // A key being chosen is taken before anything else sees it.
    let chosen = with_settings(|s| s.waiting())
        .flatten()
        .and_then(|id| settings::pressed_key(m, id));
    frame(m, true, |ui, u, dir| {
        actions.clear();
        u.settings
            .show(ui, view, &mut u.browser, dir, chosen, &mut actions);
    });
    CHOOSING.store(
        with_settings(|s| s.waiting().is_some()).unwrap_or(false),
        std::sync::atomic::Ordering::Relaxed,
    );
    actions
}

/// Builds the console for this frame; a line to run comes back.
pub fn console(m: &Mod, view: &console::View) -> Vec<console::Action> {
    let mut actions = Vec::new();
    frame(m, true, |ui, u, _| {
        actions.clear();
        u.console.show(ui, view, &mut actions);
    });
    actions
}

/// Whether the settings are waiting for a key to bind: that key does
/// nothing else (it does not open or close anything).
pub fn choosing_key() -> bool {
    CHOOSING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Leaves any key choice (the settings were closed).
pub fn stop_choosing() {
    CHOOSING.store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = with_settings(settings::State::cancel);
}

static CHOOSING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn with_settings<R>(f: impl FnOnce(&mut settings::State) -> R) -> Option<R> {
    ui().as_mut().map(|u| f(&mut u.settings))
}

/// One frame of the interface: the size, the input, `build`, the cursor;
/// handed to be drawn.
/// `build` may run more than once in a frame (egui asks for another pass):
/// it starts from nothing each time.
/// With `screen` (a menu or the console, which has the keys) the size keys
/// work and egui's cursor is drawn; without, only the panels are.
fn frame(m: &Mod, screen: bool, mut build: impl FnMut(&mut egui::Ui, &mut Ui, &std::path::Path)) {
    let mut held = ui();
    let Some(u) = held.as_mut() else { return };
    let status = sixm_egui::status();
    let Some(size) = status.size else { return };
    // Ctrl and + or - (or 0 for the default) change the size while it is shown.
    if screen && either_down(m, CONTROL) {
        let now = u.browser.size();
        let wanted = if m.key_pressed(0xBB) || m.key_pressed(0x6B) {
            store::step_size(now, true)
        } else if m.key_pressed(0xBD) || m.key_pressed(0x6D) {
            store::step_size(now, false)
        } else if m.key_pressed(b'0' as u32) || m.key_pressed(0x60) {
            100
        } else {
            now
        };
        if wanted != now {
            u.browser.set_size(&m.data_dir(), wanted);
        }
    }
    let points = points_per_pixel(size, u.browser.size());
    mouse::start(status.window);
    let raw = input(m, u, size, status.window, points);
    let context = u.context.clone();
    context.set_pixels_per_point(points);
    let dir = m.data_dir();
    let output = context.run_ui(raw, |ui| {
        for (i, surface) in [larp_mod_api::Surface::Menu, larp_mod_api::Surface::Hud]
            .into_iter()
            .enumerate()
        {
            if let Some(panel) = &u.panels[i] {
                panels::paint(ui, surface, panel);
            }
        }
        if let Some((key, until)) = &u.notice {
            let left = until.saturating_duration_since(std::time::Instant::now());
            panels::notice(ui, key, (left.as_secs_f32() / 1.5).min(1.0));
        }
        build(ui, u, &dir);
        panels::toasts(ui, &u.toasts);
        if screen {
            browser::cursor(ui);
        }
    });
    u.drew = true;
    u.shown = true;
    let primitives = context.tessellate(output.shapes, output.pixels_per_point);
    sixm_egui::submit(sixm_egui::Frame {
        primitives,
        textures: output.textures_delta,
        pixels_per_point: output.pixels_per_point,
    });
}

/// The mouse and the clipboard, read from Windows.
#[cfg(windows)]
mod mouse {
    use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, OpenClipboard,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, MSG,
        SetWindowsHookExW, UnhookWindowsHookEx, WH_GETMESSAGE, WM_MOUSEWHEEL,
    };

    /// Wheel turns since last taken, in 120ths of a notch.
    static WHEEL: AtomicI32 = AtomicI32::new(0);
    /// The same, for the resources (a chat box scrolled): taken each tick.
    static TICK_WHEEL: AtomicI32 = AtomicI32::new(0);
    static HOOK: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn message(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // SAFETY: a WH_GETMESSAGE hook: `lparam` is the message read.
        unsafe {
            if code >= 0 && wparam == 1 {
                let msg = &*(lparam as *const MSG);
                if msg.message == WM_MOUSEWHEEL {
                    let turn = i32::from((msg.wParam >> 16) as i16);
                    WHEEL.fetch_add(turn, Ordering::Relaxed);
                    TICK_WHEEL.fetch_add(turn, Ordering::Relaxed);
                }
            }
            CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam)
        }
    }

    /// Listens for the wheel among the messages of the game window's
    /// thread, once. Where that fails the wheel is not heard, and the bars
    /// are dragged.
    pub fn start(window: usize) {
        if window == 0 || HOOK.load(Ordering::Acquire) != 0 {
            return;
        }
        // SAFETY: a hook on a thread of this process, taken off in `stop`.
        unsafe {
            let mut process = 0;
            let thread = GetWindowThreadProcessId(window as HWND, &mut process);
            if thread == 0 || process != GetCurrentProcessId() {
                return;
            }
            let hook =
                SetWindowsHookExW(WH_GETMESSAGE, Some(message), std::ptr::null_mut(), thread);
            // A hook not set is not asked for again.
            HOOK.store(
                if hook.is_null() { 1 } else { hook as usize },
                Ordering::Release,
            );
        }
    }

    pub fn stop() {
        let hook = HOOK.swap(0, Ordering::AcqRel);
        if hook > 1 {
            // SAFETY: the hook `start` set.
            unsafe { UnhookWindowsHookEx(hook as _) };
        }
    }

    /// Notches the wheel turned since last asked, up positive.
    pub fn take_wheel() -> f32 {
        WHEEL.swap(0, Ordering::Relaxed) as f32 / 120.0
    }

    /// Whole notches turned since the last tick, up positive (part of one
    /// is kept for the next).
    pub fn take_tick_wheel() -> i32 {
        let turned = TICK_WHEEL.load(Ordering::Relaxed);
        let notches = turned / 120;
        TICK_WHEEL.fetch_sub(notches * 120, Ordering::Relaxed);
        notches
    }

    /// Where the pointer is in the game's window, in pixels, while that
    /// window is in front.
    pub fn position(window: usize) -> Option<(i32, i32)> {
        let window = window as HWND;
        // SAFETY: plain queries on the game's window.
        unsafe {
            if window.is_null() || GetForegroundWindow() != window {
                return None;
            }
            let mut at = POINT { x: 0, y: 0 };
            (GetCursorPos(&mut at) != 0 && ScreenToClient(window, &mut at) != 0)
                .then_some((at.x, at.y))
        }
    }

    pub fn down(virtual_key: u32) -> bool {
        // SAFETY: a plain query.
        unsafe { GetAsyncKeyState(virtual_key as i32) < 0 }
    }

    /// The text on the clipboard, at most 512 characters of it.
    pub fn clipboard() -> Option<String> {
        const CF_UNICODETEXT: u32 = 13;
        // SAFETY: the clipboard opened, read and closed here; the text ends in a zero.
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let handle = GetClipboardData(CF_UNICODETEXT);
            let mut text = None;
            if !handle.is_null() {
                let at = GlobalLock(handle) as *const u16;
                if !at.is_null() {
                    let len = (0..512).take_while(|&i| *at.add(i) != 0).count();
                    text = Some(
                        String::from_utf16_lossy(std::slice::from_raw_parts(at, len))
                            .chars()
                            .filter(|c| !c.is_control())
                            .collect(),
                    );
                    GlobalUnlock(handle);
                }
            }
            CloseClipboard();
            text
        }
    }
}

#[cfg(not(windows))]
mod mouse {
    pub fn start(_: usize) {}
    pub fn stop() {}
    pub fn take_wheel() -> f32 {
        0.0
    }
    pub fn take_tick_wheel() -> i32 {
        0
    }
    pub fn position(_: usize) -> Option<(i32, i32)> {
        None
    }
    pub fn down(_: u32) -> bool {
        false
    }
    pub fn clipboard() -> Option<String> {
        None
    }
}
