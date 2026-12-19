//! How a session ends, told to the server. Closing the game's window ends the
//! process without unloading its mods, so an ordinary quit, a crash and a lost
//! connection all looked the same there: "timed out", 15 s later (338 times in
//! 36 hours on the public server, 2026-12-12), with our character standing
//! frozen for everyone meanwhile.
//!
//! - Every way out that goes through `TerminateProcess` (the window closed, the
//!   game's own crash handler, the graphics card lost) says goodbye first, with
//!   the exit code.
//! - What could not be said then (a kill from outside, a crash Windows ended)
//!   is worked out at the next join from a small file next to our settings.
//!
//! Numbers only. A crash is not told with `mod sixm reports off`.
use std::fs::File;
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use larp_mod_api::Mod;
use larp_net::Farewell;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, GetProcessId};

/// The longest the game's exit waits for the server to hear us.
const SAY_WITHIN: Duration = Duration::from_millis(1000);
const FILE: &str = "session-end.txt";

/// Where a session stands, as the file's first letter. An unsaid ending has
/// its exit code after it.
const IN_GAME: u8 = b'I';
const LINK_LOST: u8 = b'L';
const OVER: u8 = b'N';
const UNSAID: u8 = b'E';
const BLANK: [u8; 9] = *b"I        ";

static NOW: Mutex<Option<Arc<Farewell>>> = Mutex::new(None);
/// Kept open, so writing at the very end needs no memory or locks.
static MARK: std::sync::OnceLock<File> = std::sync::OnceLock::new();
static REPORTS: AtomicBool = AtomicBool::new(true);
/// What the game before this one left: the line to send at the next join.
static BEFORE: Mutex<Option<String>> = Mutex::new(None);
static LOST: Mutex<Option<Instant>> = Mutex::new(None);

fn mark(state: u8, code: Option<u32>) {
    let mut line = BLANK;
    line[0] = state;
    if let Some(code) = code {
        for (i, c) in line[1..].iter_mut().enumerate() {
            *c = b"0123456789abcdef"[(code >> (28 - 4 * i)) as usize & 15];
        }
    }
    if let Some(f) = MARK.get() {
        let _ = f.seek_write(&line, 0);
    }
}

/// At load: what the last session's file says, and the exit watched.
pub fn start(m: &Mod) {
    REPORTS.store(crate::crash::enabled(), Ordering::Release);
    let _ = std::fs::create_dir_all(m.data_dir());
    open(&m.data_dir().join(FILE));
    match hook() {
        Ok(()) => m.log("ending: the server will hear why the game ends (TerminateProcess)"),
        Err(e) => m.log(&format!(
            "ending: kernel32 exit hook not installed ({e}); falling back to window-close farewell"
        )),
    }
}

fn open(path: &Path) {
    *BEFORE.lock().unwrap_or_else(PoisonError::into_inner) = before(path, crash_since);
    // Not truncated: the write below replaces all of it.
    if let Ok(f) = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(path) {
        let _ = MARK.set(f);
        mark(OVER, None);
    }
}

pub fn set_reports(on: bool) {
    REPORTS.store(on, Ordering::Release);
}

/// In a server now: the lines to send it about what came before.
pub fn joined(farewell: Arc<Farewell>) -> Vec<String> {
    WINDOW_CLOSED.store(false, Ordering::Release);
    *NOW.lock().unwrap_or_else(PoisonError::into_inner) = Some(farewell);
    mark(IN_GAME, None);
    let mut out = Vec::new();
    if let Some(at) = LOST.lock().unwrap_or_else(PoisonError::into_inner).take() {
        out.push(format!("ev=back how=link away_s={}", at.elapsed().as_secs()));
    }
    if REPORTS.load(Ordering::Acquire) {
        out.extend(BEFORE.lock().unwrap_or_else(PoisonError::into_inner).take());
    }
    out
}

/// The connection went without our leaving.
pub fn link_lost() {
    if NOW.lock().unwrap_or_else(PoisonError::into_inner).take().is_some() {
        LOST.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert_with(Instant::now);
        mark(LINK_LOST, None);
    }
}

/// We left the server ourselves (or sixm is reloading): nothing to explain.
pub fn left() {
    NOW.lock().unwrap_or_else(PoisonError::into_inner).take();
    LOST.lock().unwrap_or_else(PoisonError::into_inner).take();
    mark(OVER, None);
}

/// `ev=ended how=<closed|crash|killed|link> ...` from the last session's file.
fn before(path: &Path, crashed: impl Fn(SystemTime) -> bool) -> Option<String> {
    let text = std::fs::read(path).ok()?;
    let when = std::fs::metadata(path).ok()?.modified().ok()?;
    let ago = when.elapsed().unwrap_or_default().as_secs() / 60;
    let code = || std::str::from_utf8(text.get(1..9)?).ok().and_then(|t| u32::from_str_radix(t, 16).ok());
    let how = match *text.first()? {
        IN_GAME | LINK_LOST if crashed(when) => "crash".to_owned(),
        IN_GAME => "killed".to_owned(),
        LINK_LOST => "link".to_owned(),
        UNSAID => match code()? {
            0 => "closed".to_owned(),
            code => format!("crash code={code:08x}"),
        },
        _ => return None,
    };
    Some(format!("ev=ended how={how} joined_min_ago={ago}"))
}

/// Whether any crash was written down after `since`: the files' times only.
fn crash_since(since: SystemTime) -> bool {
    let Some(logs) = crate::crash::logs() else { return false };
    let title = std::env::var_os("LARP_DATA_DIR")
        .filter(|p| !p.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| logs.parent().unwrap_or(&logs).join("data"))
        .join("7952987A");
    let after = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).is_ok_and(|t| t > since);
    let any = |dir: &Path, start: &str, end: &str| {
        std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            e.file_name().to_str().is_some_and(|n| n.starts_with(start) && n.ends_with(end)) && after(&e.path())
        })
    };
    after(&title.join("crashes.log")) || any(&logs, "crash-", ".txt") || any(&title.join("temp"), "", ".crash.log")
}

type Terminate = unsafe extern "system" fn(HANDLE, u32) -> i32;
/// `kernel32!TerminateProcess` is one jump through a pointer: where that
/// pointer is, and what it held.
static SLOT: AtomicUsize = AtomicUsize::new(0);
static WAS: AtomicUsize = AtomicUsize::new(0);
static WINDOW_CLOSED: AtomicBool = AtomicBool::new(false);

/// Runs on whichever thread ends the game, which may have crashed holding any
/// lock: no memory taken, no lock waited for, and back within [`SAY_WITHIN`].
unsafe extern "system" fn ending(process: HANDLE, code: u32) -> i32 {
    static FIRST: AtomicBool = AtomicBool::new(true);
    static DONE: AtomicBool = AtomicBool::new(false);
    // SAFETY: plain queries; the pointer is the function this one stands in for.
    unsafe {
        if GetProcessId(process) == GetCurrentProcessId() {
            if FIRST.swap(false, Ordering::AcqRel) {
                say(code);
                DONE.store(true, Ordering::Release);
            } else {
                // A second thread ending the game too must not cut the first off.
                let until = Instant::now() + SAY_WITHIN;
                while !DONE.load(Ordering::Acquire) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        let was: Terminate = std::mem::transmute(WAS.load(Ordering::Acquire));
        was(process, code)
    }
}

fn say(code: u32) {
    let told = code == 0 || REPORTS.load(Ordering::Acquire);
    let Ok(now) = NOW.try_lock() else {
        return mark(UNSAID, Some(code));
    };
    let Some(farewell) = now.as_ref() else { return };
    // First: the wait below may never come back if the heap is broken.
    mark(UNSAID, Some(code));
    if farewell.say(told.then_some(code), SAY_WITHIN) {
        mark(OVER, None);
    }
}

fn hook() -> Result<(), &'static str> {
    // SAFETY: kernel32 is always there; its export's first seven bytes are read.
    unsafe {
        let name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let f = GetProcAddress(GetModuleHandleW(name.as_ptr()), c"TerminateProcess".as_ptr().cast()).ok_or("no TerminateProcess")? as *const u8;
        // jmp qword ptr [rip+x]
        if std::slice::from_raw_parts(f, 3) != [0x48, 0xFF, 0x25] {
            return Err("this Windows lays it out another way");
        }
        let slot = f.add(7).offset(f.add(3).cast::<i32>().read_unaligned() as isize) as *mut usize;
        WAS.store(slot.read(), Ordering::Release);
        point(slot, ending as *const () as usize)?;
        SLOT.store(slot as usize, Ordering::Release);
    }
    Ok(())
}

/// SAFETY: `slot` is kernel32's pointer, aligned and mapped.
unsafe fn point(slot: *mut usize, to: usize) -> Result<(), &'static str> {
    unsafe {
        let mut old = 0;
        if VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old) == 0 {
            return Err("its pointer is not writable");
        }
        (*slot.cast::<AtomicUsize>()).store(to, Ordering::Release);
        VirtualProtect(slot.cast(), 8, old, &mut old);
    }
    Ok(())
}

/// Fallback for environments where `kernel32!TerminateProcess` is not hooked
/// (such as Wine/Proton): called when the game window receives `WM_CLOSE` or
/// `SC_CLOSE`, sending a normal exit farewell once.
pub fn window_closing() {
    if SLOT.load(Ordering::Acquire) == 0 && !WINDOW_CLOSED.swap(true, Ordering::AcqRel) {
        say(0);
    }
}

/// Before the mod unloads: the exit goes straight through again.
pub fn unhook() {
    let slot = SLOT.swap(0, Ordering::AcqRel) as *mut usize;
    // SAFETY: the slot `hook` found; put back only while it is still ours.
    unsafe {
        if !slot.is_null() && slot.read() == ending as *const () as usize {
            let _ = point(slot, WAS.load(Ordering::Acquire));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_wine() -> bool {
        let name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        // SAFETY: ntdll is always loaded; checking for Wine's version export.
        unsafe {
            let ntdll = GetModuleHandleW(name.as_ptr());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    }

    #[test]
    fn the_last_sessions_file_says_how_it_ended() -> std::io::Result<()> {
        let p = std::env::temp_dir().join(format!("sixm-ending-{}", std::process::id()));
        let read = |text: &str, crashed: bool| {
            std::fs::write(&p, text).unwrap();
            before(&p, |_| crashed)
        };
        let is = |how: &str| Some(format!("ev=ended how={how} joined_min_ago=0"));
        assert_eq!(read("I        ", false), is("killed"));
        assert_eq!(read("I        ", true), is("crash"));
        assert_eq!(read("L        ", false), is("link"));
        assert_eq!(read("E00000000", false), is("closed"));
        assert_eq!(read("Ec0000005", false), is("crash code=c0000005"));
        assert_eq!(read("N        ", true), None);
        assert_eq!(read("", true), None);
        assert_eq!(read("Ewhatever", true), None);
        std::fs::remove_file(&p)?;
        assert_eq!(before(&p, |_| true), None);
        Ok(())
    }

    /// The real thing on this Windows: the pointer found, ours in its place,
    /// another process still ended through it, and put back.
    #[test]
    fn the_exit_is_watched_and_put_back() {
        if let Err(e) = hook() {
            assert!(is_wine(), "kernel32 as expected: {e}");
            // Under Wine/Proton kernel32!TerminateProcess does not use the
            // Windows jmp [rip+x] layout; fallback uses window_closing().
            assert_eq!(SLOT.load(Ordering::Acquire), 0);
            return;
        }
        let slot = SLOT.load(Ordering::Acquire) as *const usize;
        // SAFETY: the slot just found.
        assert_eq!(unsafe { slot.read() }, ending as *const () as usize);
        let mut child = std::process::Command::new("cmd").args(["/c", "pause"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        unhook();
        // SAFETY: as above.
        assert_eq!(unsafe { slot.read() }, WAS.load(Ordering::Acquire));
    }

    /// A game of its own for [`every_way_out_is_told_apart`]: joins, moves,
    /// then ends as asked. Does nothing in an ordinary test run.
    #[test]
    fn a_game_that_ends() {
        use windows_sys::Win32::System::{Memory::{GetProcessHeap, HeapLock}, Threading::{GetCurrentProcess, TerminateProcess}};
        let Ok(how) = std::env::var("SIXM_TEST_ENDING") else { return };
        let var = |k: &str| std::env::var(k).unwrap();
        open(Path::new(&var("SIXM_TEST_FILE")));
        if how == "window_close" {
            let c = larp_net::Client::connect(&var("SIXM_TEST_ADDR"), &how, larp_net::Identity::generate().unwrap()).unwrap();
            while !c.joined() {
                std::thread::sleep(Duration::from_millis(5));
            }
            let _ = joined(c.farewell());
            for seq in 1..10 {
                c.send_state(larp_net::PlayerState { seq, ..Default::default() });
                std::thread::sleep(Duration::from_millis(30));
            }
            println!("ready");
            window_closing();
            unsafe { TerminateProcess(GetCurrentProcess(), 0); }
        }
        if !is_wine() || how != "closed" {
            let _ = hook();
        }
        let c = larp_net::Client::connect(&var("SIXM_TEST_ADDR"), &how, larp_net::Identity::generate().unwrap()).unwrap();
        while !c.joined() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = joined(c.farewell());
        for seq in 1..20 {
            c.send_state(larp_net::PlayerState { seq, ..Default::default() });
            std::thread::sleep(Duration::from_millis(50));
        }
        println!("ready");
        // SAFETY: ends this process, as larp and the game's crash handler do.
        unsafe {
            match how.as_str() {
                "closed" => { TerminateProcess(GetCurrentProcess(), 0); }
                "crashed" => { TerminateProcess(GetCurrentProcess(), 0xC000_0005); }
                // A crash inside the allocator: nobody can take memory any more.
                "heap" => { HeapLock(GetProcessHeap()); TerminateProcess(GetCurrentProcess(), 0xC000_0374); }
                "left" => { left(); c.close(); TerminateProcess(GetCurrentProcess(), 0); }
                // A busy parent may read ready late. Keep this simulated game moving
                // until the external kill; only the hung case should stop its ticks.
                "killed" => {
                    let mut seq = 20u32;
                    loop {
                        c.send_state(larp_net::PlayerState { seq, ..Default::default() });
                        seq = seq.wrapping_add(1);
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                _ => std::thread::sleep(Duration::from_secs(60)),
            }
        }
    }

    /// Real processes against a real server, each ending its own way: what the
    /// server logs, and what the next start would report.
    #[test]
    fn every_way_out_is_told_apart() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let said = Arc::new(Mutex::new(Vec::<(Instant, String)>::new()));
        let log = said.clone();
        let options = larp_net::server::ServerOptions { bind: "127.0.0.1:0".parse().unwrap(), max_players: 8, ..Default::default() };
        let server = rt.block_on(larp_net::server::start(options, move |l| log.lock().unwrap().push((Instant::now(), l.to_owned())))).unwrap();
        let run = |how: &str, wait: u64, kill: bool| {
            let file = std::env::temp_dir().join(format!("sixm-way-out-{how}-{}", std::process::id()));
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "ending::tests::a_game_that_ends", "--nocapture"])
                .env("SIXM_TEST_ENDING", how).env("SIXM_TEST_ADDR", server.addr.to_string()).env("SIXM_TEST_FILE", &file)
                .stdout(std::process::Stdio::piped()).spawn().unwrap();
            use std::io::BufRead;
            let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
            while !lines.next().expect("it joined").unwrap().contains("ready") {}
            std::thread::sleep(Duration::from_secs(wait));
            let ended = Instant::now();
            if kill {
                child.kill().unwrap();
            }
            child.wait().unwrap();
            let took = ended.elapsed();
            let until = Instant::now() + Duration::from_secs(25);
            let why = loop {
                let found = said.lock().unwrap().iter().find_map(|(at, l)| Some((*at, l.split_once(&format!(" {how} out: "))?.1.to_owned())));
                if let Some((at, why)) = found { break (why, at.saturating_duration_since(ended)) }
                assert!(Instant::now() < until, "{how}: the server never said");
                std::thread::sleep(Duration::from_millis(20));
            };
            let next = before(&file, |_| false);
            let _ = std::fs::remove_file(&file);
            eprintln!("{how}: server says {:?} after {:.1} s; the exit took {:.1} s; next start says {next:?}", why.0, why.1.as_secs_f32(), took.as_secs_f32());
            (why.0, why.1, took, next)
        };
        let quick = Duration::from_secs(1);
        let (why, after, took, next) = run("window_close", 0, false);
        assert!(why == "closed the game" && after < quick && took < quick && next.is_none());
        if !is_wine() {
            let (why, after, took, next) = run("closed", 0, false);
            assert!(why == "closed the game" && after < quick && took < quick && next.is_none());
            let (why, after, took, next) = run("crashed", 0, false);
            assert!(why == "the game crashed (c0000005)" && after < quick && took < quick && next.is_none());
            let (why, _, _, next) = run("left", 0, false);
            assert!(why == "said bye" && next.is_none());
            // Nobody can take memory: it is usually left for the next start, but
            // now and then still said at once (or both, where the answer came too
            // late). It is never lost, and must not hold the crash up for long.
            let (why, _, took, next) = run("heap", 0, false);
            assert!(took < Duration::from_secs(2), "heap: the exit took {took:?}");
            let told = why == "the game crashed (c0000374)";
            let left = next.as_ref().is_some_and(|n| n.contains("how=crash code=c0000374"));
            assert!(told || left, "heap: server says {why:?}, next start says {next:?}");
        } else {
            let (why, _, _, next) = run("left", 0, false);
            assert!(why == "said bye" && next.is_none());
        }
        let (why, _, _, next) = run("killed", 0, true);
        assert_eq!(why, "timed out", "killed child: next={next:?}");
        assert!(next.as_ref().is_some_and(|n| n.contains("how=killed")), "killed child: next={next:?}");
        let (why, _, _, _) = run("hung", 6, true);
        assert!(why.starts_with("timed out, its game had hung "), "{why}");
    }
}
