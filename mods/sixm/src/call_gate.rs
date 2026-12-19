//! Calls into sixm from another module's table of functions, made safe to
//! unload from.
//!
//! A table entry pointing straight into sixm cannot be taken back safely:
//! a thread may already have read it, and be about to run sixm's code, when
//! sixm unloads. Counting calls inside sixm's functions does not close that
//! gap, as a call is not counted until it has arrived. So the entry points
//! into a gate instead: a few instructions in memory of its own, never
//! freed, which count the call *before* reading where to go. Closing the
//! gate sends every later call straight to the function it stood in for,
//! and once the count is down to nothing, no call is in sixm or can still
//! reach it. A thread that read the entry before then, and runs the gate
//! after, goes to that function too.
//!
//! The order is what makes it hold: a call counts itself, then reads sixm's
//! function; closing clears that function, then reads the count. Both are
//! locked (full-fence) operations, so either the call sees the gate closed or
//! the close sees the call counted.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Functions one gate can stand in for.
pub const WAYS: usize = 2;

const PAGE: usize = 4096;
/// Each way's code: 53 bytes, at this spacing.
const STRIDE: usize = 64;
/// Where the call path's unwind data, and the function table, lie.
const UNWIND: usize = 128;
const TABLE: usize = 144;

/// The data page, after the code page: the count, then each way's sixm
/// function (0: closed) and the function it stands in for.
const COUNT: usize = 0;
fn handler_at(way: usize) -> usize {
    8 + way * 16
}
fn real_at(way: usize) -> usize {
    16 + way * 16
}

/// One way's code at `at` (its offset in the code page), reading its data at
/// `data` (the data page's offset from the code page).
fn way_code(at: usize, way: usize, data: usize) -> [u8; 53] {
    // A rip-relative displacement: from the instruction's end (its offset
    // `end` in this way) to `target` in the data page.
    let disp = |end: usize, target: usize| ((data + target) as i64 - (at + end) as i64) as i32;
    let mut c = Vec::with_capacity(53);
    // lock inc qword [count]
    c.extend([0xF0, 0x48, 0xFF, 0x05]);
    c.extend(disp(8, COUNT).to_le_bytes());
    // mov rax, [handler]
    c.extend([0x48, 0x8B, 0x05]);
    c.extend(disp(15, handler_at(way)).to_le_bytes());
    // test rax, rax; jnz call
    c.extend([0x48, 0x85, 0xC0, 0x75, 0x0E]);
    // Closed: lock dec qword [count]; jmp [real]
    c.extend([0xF0, 0x48, 0xFF, 0x0D]);
    c.extend(disp(28, COUNT).to_le_bytes());
    c.extend([0xFF, 0x25]);
    c.extend(disp(34, real_at(way)).to_le_bytes());
    // call: sub rsp, 40; call rax; lock dec qword [count]; add rsp, 40; ret
    c.extend([0x48, 0x83, 0xEC, 0x28, 0xFF, 0xD0]);
    c.extend([0xF0, 0x48, 0xFF, 0x0D]);
    c.extend(disp(48, COUNT).to_le_bytes());
    c.extend([0x48, 0x83, 0xC4, 0x28, 0xC3]);
    c.try_into().expect("53 bytes")
}
/// Where in a way's code the call path begins (`sub rsp, 40`) and ends.
const CALL_FROM: usize = 34;
const CALL_TO: usize = 53;

pub struct Gate {
    code: usize,
}

// SAFETY: its memory is never freed, and its data is read and written only
// through atomics.
unsafe impl Send for Gate {}
unsafe impl Sync for Gate {}

impl Gate {
    /// A gate whose ways go to `reals`, closed. Its memory is never freed.
    pub fn new(reals: [usize; WAYS]) -> Option<Gate> {
        // SAFETY: memory of our own, written before it is made executable.
        unsafe {
            let base = VirtualAlloc(
                std::ptr::null(),
                2 * PAGE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            ) as *mut u8;
            if base.is_null() {
                return None;
            }
            for way in 0..WAYS {
                let at = way * STRIDE;
                let code = way_code(at, way, PAGE);
                std::ptr::copy_nonoverlapping(code.as_ptr(), base.add(at), code.len());
                base.add(PAGE + real_at(way))
                    .cast::<u64>()
                    .write(reals[way] as u64);
            }
            // The call path's unwind data, so a stack walk from sixm's
            // function passes through the gate: version 1; a 4-byte prolog
            // with one code, at its end: UWOP_ALLOC_SMALL of 40 bytes.
            let unwind = [0x01, 0x04, 0x01, 0x00, 0x04, 0x42, 0x00, 0x00];
            std::ptr::copy_nonoverlapping(unwind.as_ptr(), base.add(UNWIND), unwind.len());
            let table = base.add(TABLE).cast::<IMAGE_RUNTIME_FUNCTION_ENTRY>();
            for way in 0..WAYS {
                let mut entry: IMAGE_RUNTIME_FUNCTION_ENTRY = std::mem::zeroed();
                entry.BeginAddress = (way * STRIDE + CALL_FROM) as u32;
                entry.EndAddress = (way * STRIDE + CALL_TO) as u32;
                entry.Anonymous.UnwindData = UNWIND as u32;
                table.add(way).write_unaligned(entry);
            }
            let mut old = 0;
            if VirtualProtect(base.cast(), PAGE, PAGE_EXECUTE_READ, &mut old) == 0 {
                return None;
            }
            FlushInstructionCache(GetCurrentProcess(), base.cast(), PAGE);
            // Not fatal if refused: only stack walks through it lose their way.
            RtlAddFunctionTable(table, WAYS as u32, base as u64);
            Some(Gate {
                code: base as usize,
            })
        }
    }

    fn data(&self, at: usize) -> &AtomicU64 {
        // SAFETY: the data page, never freed; each slot 8-aligned.
        unsafe { &*((self.code + PAGE + at) as *const AtomicU64) }
    }

    /// Where a table entry is to point for `way`.
    pub fn entry(&self, way: usize) -> usize {
        self.code + way * STRIDE
    }

    /// Calls through `way` go to `handler` (with the arguments the gate was
    /// called with), until [`close`](Self::close).
    pub fn open(&self, way: usize, handler: *const c_void) {
        self.data(handler_at(way))
            .store(handler as u64, Ordering::SeqCst);
    }

    /// Every later call goes to the function each way stands in for. True
    /// once no call is in a handler, or can reach one; false if one was
    /// still in a handler after `wait`.
    pub fn close(&self, wait: Duration) -> bool {
        for way in 0..WAYS {
            self.data(handler_at(way)).swap(0, Ordering::SeqCst);
        }
        let until = Instant::now() + wait;
        while self.data(COUNT).load(Ordering::SeqCst) != 0 {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    type Read = unsafe extern "C" fn(*mut c_void, i32) -> i32;

    fn call(gate: &Gate, way: usize, a: i32) -> i32 {
        // SAFETY: the gate's code, standing in for functions of this type.
        unsafe { std::mem::transmute::<usize, Read>(gate.entry(way))(std::ptr::null_mut(), a) }
    }

    extern "C" fn real(_: *mut c_void, a: i32) -> i32 {
        a
    }
    extern "C" fn other_real(_: *mut c_void, a: i32) -> i32 {
        a + 1000
    }
    extern "C" fn ours(_: *mut c_void, a: i32) -> i32 {
        -a
    }

    fn gate() -> Gate {
        Gate::new([real as *const () as usize, other_real as *const () as usize]).unwrap()
    }

    #[test]
    fn calls_go_to_sixm_while_open_and_straight_on_once_closed() {
        let g = gate();
        assert_eq!(
            (call(&g, 0, 5), call(&g, 1, 5)),
            (5, 1005),
            "closed at first"
        );
        g.open(0, ours as *const c_void);
        assert_eq!((call(&g, 0, 5), call(&g, 1, 5)), (-5, 1005));
        assert!(g.close(Duration::from_millis(50)));
        assert_eq!(call(&g, 0, 5), 5);
        assert_eq!(g.data(COUNT).load(Ordering::SeqCst), 0, "every call let go");
    }

    #[test]
    fn a_call_already_dispatched_that_arrives_after_closing_goes_straight_on() {
        let g = gate();
        g.open(0, ours as *const c_void);
        // The runner has read the table entry (the gate) but not run it yet.
        // SAFETY: as in `call`.
        let dispatched = unsafe { std::mem::transmute::<usize, Read>(g.entry(0)) };
        assert!(g.close(Duration::from_millis(50)));
        // SAFETY: as above.
        assert_eq!(
            unsafe { dispatched(std::ptr::null_mut(), 7) },
            7,
            "not into sixm"
        );
    }

    static TRACE: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    extern "C" fn traced(_: *mut c_void, a: i32) -> i32 {
        *TRACE.lock().unwrap() = std::backtrace::Backtrace::force_capture().to_string();
        a
    }

    fn is_wine() -> bool {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        let name: Vec<u16> = "ntdll.dll\0".encode_utf16().collect();
        // SAFETY: ntdll is always loaded; checking for Wine's version export.
        unsafe {
            let ntdll = GetModuleHandleW(name.as_ptr());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    }

    /// The gate's unwind data: a stack walk from sixm's function finds the
    /// gate's caller (a crash report, say, gets the whole stack).
    #[test]
    fn a_stack_walk_from_sixm_passes_through_the_gate() {
        if is_wine() {
            eprintln!("call_gate: skipping stack walk test under Wine (Wine unwinder ignores gate unwind data)");
            return;
        }
        let g = gate();
        g.open(0, traced as *const c_void);
        assert_eq!(call(&g, 0, 4), 4);
        let trace = TRACE.lock().unwrap().clone();
        assert!(
            trace.contains("a_stack_walk_from_sixm_passes_through_the_gate"),
            "{trace}"
        );
    }

    static INSIDE: AtomicBool = AtomicBool::new(false);
    static LET_GO: AtomicBool = AtomicBool::new(false);
    extern "C" fn slow(_: *mut c_void, a: i32) -> i32 {
        INSIDE.store(true, Ordering::SeqCst);
        while !LET_GO.load(Ordering::SeqCst) {
            std::hint::spin_loop();
        }
        -a
    }

    #[test]
    fn closing_waits_for_a_call_inside_and_says_so_if_it_stays() {
        let g = gate();
        g.open(0, slow as *const c_void);
        std::thread::scope(|s| {
            let inside = s.spawn(|| call(&g, 0, 3));
            while !INSIDE.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            assert!(!g.close(Duration::from_millis(30)), "still inside");
            LET_GO.store(true, Ordering::SeqCst);
            assert!(g.close(Duration::from_secs(5)));
            assert_eq!(inside.join().unwrap(), -3);
        });
    }

    static UNLOADED: AtomicBool = AtomicBool::new(false);
    static LATE: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn watched(_: *mut c_void, a: i32) -> i32 {
        if UNLOADED.load(Ordering::SeqCst) {
            LATE.fetch_add(1, Ordering::SeqCst);
        }
        -a
    }

    /// Threads calling all the time while the gate closes: none reaches sixm
    /// once closing has said it is safe.
    #[test]
    fn no_call_reaches_sixm_after_a_close_says_it_is_safe() {
        for _ in 0..50 {
            let g = gate();
            UNLOADED.store(false, Ordering::SeqCst);
            g.open(0, watched as *const c_void);
            let stop = AtomicBool::new(false);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        while !stop.load(Ordering::Relaxed) {
                            call(&g, 0, 1);
                        }
                    });
                }
                std::thread::sleep(Duration::from_millis(2));
                assert!(g.close(Duration::from_secs(5)));
                UNLOADED.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(2));
                assert_eq!(call(&g, 0, 9), 9);
                stop.store(true, Ordering::Relaxed);
            });
        }
        assert_eq!(LATE.load(Ordering::SeqCst), 0);
    }
}
