//! The swap chain's presents, hooked after the fact.
//!
//! A swap chain of our own (on a hidden window) shares its vtable with the
//! game's, so patching ours patches the game's.
//!
//! A frame may only be drawn into from the queue its swap chain was made
//! with. Guessing it (the first direct queue seen executing) is right only
//! until frame generation, whose own swap chain and queue present for the
//! game: build 183 drew from the game's queue there, and D3D12 removed the
//! device for it (0x887A002B, "writing to a shared resource with read-only
//! access"; VODKA with DLSS frame generation, 2026-12-13). So the queue is
//! read from the swap chain: where a swap chain of ours, made with a queue
//! we know, keeps it. Only where that is not found is the one queue seen
//! taken, and only while it is the only one; else nothing is drawn.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows_core::{HRESULT, IUnknown, Interface};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW, GetModuleHandleExW,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_GUARD,
    PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY, VirtualProtect, VirtualQuery,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};

use crate::paint;

type Present = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
type Present1 = unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void) -> HRESULT;
type Execute = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);

const SLOT_PRESENT: usize = 8;
const SLOT_PRESENT1: usize = 22;
const SLOT_EXECUTE: usize = 10;

static PRESENT: AtomicUsize = AtomicUsize::new(0);
static PRESENT1: AtomicUsize = AtomicUsize::new(0);
static EXECUTE: AtomicUsize = AtomicUsize::new(0);
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// The hooks pass straight through: set while they are being taken out.
static OFF: AtomicBool = AtomicBool::new(false);
/// Hooked calls in flight.
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
/// A direct queue seen executing lists, held with a reference.
static SEEN_QUEUE: AtomicUsize = AtomicUsize::new(0);
/// Another direct queue executed lists too: which presents is not known.
static SEEN_MORE: AtomicBool = AtomicBool::new(false);
/// How far into a swap chain its queue is kept (0: not found), and the
/// vtables of the swap chains and queues that is true of.
static QUEUE_AT: AtomicUsize = AtomicUsize::new(0);
static CHAIN_KIND: AtomicUsize = AtomicUsize::new(0);
static QUEUE_KIND: AtomicUsize = AtomicUsize::new(0);
/// Where each hook was put: the slot, our function and what was there.
static PATCHES: Mutex<Vec<(usize, usize, usize)>> = Mutex::new(Vec::new());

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

pub fn installed() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// The presents as the system's library has them, under every hook, and
/// where in the vtable they are kept.
static PRESENT_REAL: AtomicUsize = AtomicUsize::new(0);
static PRESENT1_REAL: AtomicUsize = AtomicUsize::new(0);
static EXECUTE_REAL: AtomicUsize = AtomicUsize::new(0);
static EXECUTE_SLOT: AtomicUsize = AtomicUsize::new(0);
static PRESENT_SLOT: AtomicUsize = AtomicUsize::new(0);
static PRESENT1_SLOT: AtomicUsize = AtomicUsize::new(0);

fn u16_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?) as usize)
}

fn u32_at(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Where in a 64-bit library's file the `len` bytes at `rva` are kept, with
/// the address the file was linked for and the size it takes loaded.
fn locate(file: &[u8], rva: usize, len: usize) -> Option<(usize, u64, u64)> {
    let pe = u32_at(file, 0x3C)?;
    if file.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = u16_at(file, pe + 6)?;
    let optional = pe + 24;
    if u16_at(file, optional)? != 0x20B {
        return None;
    }
    let base = u64_at(file, optional + 24)?;
    let size = u32_at(file, optional + 56)? as u64;
    let table = optional + u16_at(file, pe + 20)?;
    for i in 0..sections {
        let at = table + i * 40;
        let (start, raw_size, raw) = (
            u32_at(file, at + 12)?,
            u32_at(file, at + 16)?,
            u32_at(file, at + 20)?,
        );
        if rva >= start && rva + len <= start + raw_size {
            let offset = raw + (rva - start);
            return (offset + len <= file.len()).then_some((offset, base, size));
        }
    }
    None
}

/// The pointer a 64-bit library's file holds at `rva`, as an offset from
/// where the library is loaded: what a vtable slot held before any hook.
fn in_file(file: &[u8], rva: usize) -> Option<usize> {
    let (at, base, size) = locate(file, rva, 8)?;
    let offset = u64_at(file, at)?.checked_sub(base)?;
    (offset < size).then_some(offset as usize)
}

/// The library `address` is in (where it is loaded) and its file.
unsafe fn library_file(address: usize) -> Option<(usize, Vec<u8>)> {
    // SAFETY: plain queries about the module the address is in.
    unsafe {
        let mut module = std::ptr::null_mut();
        let flags =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        if GetModuleHandleExW(flags, address as *const u16, &mut module) == 0 || module.is_null() {
            return None;
        }
        let mut path = [0u16; 1024];
        let len = GetModuleFileNameW(module, path.as_mut_ptr(), path.len() as u32) as usize;
        if len == 0 || len >= path.len() {
            return None;
        }
        let file = std::fs::read(String::from_utf16(&path[..len]).ok()?).ok()?;
        Some((module as usize, file))
    }
}

/// The method the library that owns the vtable slot `slot` put there,
/// whatever hooks have been written over it since. Hooks that save "what
/// was there" can come to call each other in a ring (ours over the host's,
/// then the host's again over ours for the next swap chain); this is the
/// way out of the ring.
unsafe fn pristine(slot: *const usize) -> Option<usize> {
    // SAFETY: the module the slot is in.
    let (module, file) = unsafe { library_file(slot as usize)? };
    let offset = in_file(&file, (slot as usize).checked_sub(module)?)?;
    Some(module + offset)
}

/// How far into a method its first instructions are looked at for code
/// written over them.
const LOOK: usize = 24;

/// The first instructions of a method as its library's file has them
/// (`code`, at `ip` when loaded), enough of them to cover every byte the
/// live code (`live`) has otherwise: their bytes, and for each one read
/// relative to where it runs, where its displacement is, what it reads and
/// where that instruction ends. `None` where nothing was written over them.
/// The rest of `code` must be as `live` has it: where the loaded method is
/// not the file's (the file replaced while the game runs), the stone would
/// run one version's instructions and jump into the middle of the other's.
#[allow(clippy::type_complexity)]
fn stolen(code: &[u8], live: &[u8], ip: u64) -> Result<Option<(Vec<u8>, Vec<(usize, u64, usize)>)>, String> {
    use iced_x86::{Decoder, DecoderOptions, FlowControl};
    let look = LOOK.min(code.len()).min(live.len());
    let Some(last) = (0..look).rev().find(|&i| live[i] != code[i]) else {
        return Ok(None);
    };
    let mut decoder = Decoder::with_ip(64, code, ip, DecoderOptions::NONE);
    let (mut bytes, mut fixes) = (Vec::new(), Vec::new());
    while bytes.len() <= last {
        if !decoder.can_decode() {
            return Err("its first instructions run past what was read".into());
        }
        let ins = decoder.decode();
        if ins.is_invalid() {
            return Err("its first instructions do not decode".into());
        }
        if ins.flow_control() != FlowControl::Next {
            return Err(format!("a jump or call among its first instructions ({:?})", ins.mnemonic()));
        }
        let offsets = decoder.get_constant_offsets(&ins);
        if ins.is_ip_rel_memory_operand() {
            if offsets.displacement_size() != 4 {
                return Err("an unusual read among its first instructions".into());
            }
            fixes.push((
                bytes.len() + offsets.displacement_offset(),
                ins.ip_rel_memory_address(),
                bytes.len() + ins.len(),
            ));
        } else if offsets.immediate_size() == 8 || offsets.displacement_size() == 8 {
            return Err("an address among its first instructions".into());
        }
        let from = (ins.ip() - ip) as usize;
        bytes.extend_from_slice(&code[from..from + ins.len()]);
    }
    let (taken, end) = (bytes.len(), code.len().min(live.len()));
    if taken > end || live[taken..end] != code[taken..end] {
        return Err("its code past the hook is not its library file's".into());
    }
    Ok(Some((bytes, fixes)))
}

/// `len` bytes of fresh memory within reach of a 32-bit displacement from `near`.
unsafe fn alloc_near(near: usize, len: usize) -> Option<usize> {
    use windows_sys::Win32::System::Memory::{MEM_FREE, MEM_RESERVE, VirtualAlloc};
    const GRAIN: usize = 0x1_0000;
    const REACH: usize = 0x7000_0000;
    // SAFETY: queries, and memory asked for only where it is free.
    unsafe {
        let query = |at: usize| {
            let mut region: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            (VirtualQuery(at as *const c_void, &mut region, size_of_val(&region)) != 0).then_some(region)
        };
        let take = |at: usize| {
            let p = VirtualAlloc(at as *const c_void, len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            (!p.is_null()).then_some(p as usize)
        };
        let lowest = near.saturating_sub(REACH).max(GRAIN);
        let mut at = (near & !(GRAIN - 1)).saturating_sub(GRAIN);
        while at >= lowest {
            let region = query(at)?;
            if region.State == MEM_FREE {
                if let Some(p) = take(at) {
                    return Some(p);
                }
                at -= GRAIN;
            } else {
                at = (region.AllocationBase as usize & !(GRAIN - 1)).checked_sub(GRAIN)?;
            }
        }
        let highest = near.saturating_add(REACH);
        let mut at = (near & !(GRAIN - 1)) + GRAIN;
        while at < highest {
            let region = query(at)?;
            let end = (region.BaseAddress as usize + region.RegionSize + GRAIN - 1) & !(GRAIN - 1);
            if region.State == MEM_FREE
                && let Some(p) = take(at)
            {
                return Some(p);
            }
            at = end.max(at + GRAIN);
        }
        None
    }
}

/// A way into the method at `real` past code written over its first
/// instructions: those instructions as its library's file has them, then a
/// jump to the rest. `None` where nothing was written over them.
///
/// A hook written into the method's code (the Steam overlay's is) is not
/// seen in any vtable: when it calls ours and ours calls the method, the
/// method's code sends the present round again, until the stack runs out
/// (thread 0xc00000fd on DLSS frame generation's present thread, Steam
/// overlay and sixm calling each other; VODKA, 2026-12-14).
unsafe fn stepping_stone(real: usize) -> Result<Option<usize>, String> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: the method's library stays loaded; its code is read only
    // where it can be; the stone is memory of our own.
    unsafe {
        let (module, file) = library_file(real).ok_or("its library's file was not read")?;
        let (at, _, _) =
            locate(&file, real - module, 64).ok_or("its code is not in its library's file")?;
        if readable(real, 64) < 64 {
            return Err("its code cannot be read".into());
        }
        let live = std::slice::from_raw_parts(real as *const u8, 64);
        let Some((mut bytes, fixes)) = stolen(&file[at..at + 64], live, real as u64)? else {
            return Ok(None);
        };
        let resume = real + bytes.len();
        let stone = alloc_near(real, bytes.len() + 14).ok_or("no memory near it")?;
        for (at, reads, end) in fixes {
            let displacement = i32::try_from(reads as i64 - (stone + end) as i64)
                .map_err(|_| "what it reads is out of reach")?;
            bytes[at..at + 4].copy_from_slice(&displacement.to_le_bytes());
        }
        // jmp [rip+0]; the address.
        bytes.extend_from_slice(&[0xFF, 0x25, 0, 0, 0, 0]);
        bytes.extend_from_slice(&resume.to_le_bytes());
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), stone as *mut u8, bytes.len());
        let mut old = 0;
        VirtualProtect(stone as *const c_void, bytes.len(), PAGE_EXECUTE_READ, &mut old);
        FlushInstructionCache(GetCurrentProcess(), stone as *const c_void, bytes.len());
        Ok(Some(stone))
    }
}

/// Stepping stones made: the method, its first bytes as they were then,
/// and the way in (the method itself where nothing was written over it).
static STONES: Mutex<Vec<(usize, [u8; LOOK], usize)>> = Mutex::new(Vec::new());

/// The way into `real` past code written over it: the method itself where
/// there is none or no way past it was found.
fn unhooked(real: usize) -> usize {
    if real == 0 || readable(real, LOOK) < LOOK {
        return real;
    }
    // SAFETY: readable, just checked.
    let seen = unsafe { (real as *const [u8; LOOK]).read_unaligned() };
    let mut stones = STONES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, _, to)) = stones.iter().find(|s| s.0 == real && s.1 == seen) {
        return to;
    }
    // SAFETY: a method of a loaded library.
    let to = match unsafe { stepping_stone(real) } {
        Ok(Some(stone)) => stone,
        Ok(None) => real,
        Err(e) => {
            crate::fail(format!("egui: no way past a hook in a present's code: {e}"));
            real
        }
    };
    // An older stone may still be running: it is kept, only forgotten.
    stones.retain(|s| s.0 != real);
    stones.push((real, seen, to));
    to
}

/// What a present of ours calls next. `original` is what the slot held
/// when we were put in. The real method is called instead when we are
/// being taken out, when this present is already inside another of ours,
/// and when the slot now holds `original` itself: that hook was laid over
/// us after we were laid over it, so it calls us and we must not call it.
/// Inside another of ours, and once taken out, the real method is entered
/// past any code written over it: a hook there that calls ours would make a
/// ring of its own.
fn next(
    original: &AtomicUsize,
    real: &AtomicUsize,
    slot: &AtomicUsize,
    hook: usize,
    outermost: bool,
) -> usize {
    let original = original.load(Ordering::Acquire);
    let real = real.load(Ordering::Acquire);
    let slot = slot.load(Ordering::Acquire);
    if real == 0 || slot == 0 {
        return original;
    }
    // SAFETY: a slot of a vtable in a library that stays loaded.
    let now = unsafe { (slot as *const usize).read_volatile() };
    if !outermost || OFF.load(Ordering::Acquire) {
        unhooked(real)
    } else if now != hook && now == original {
        real
    } else {
        original
    }
}

/// Puts `hook` in `object`'s vtable at `index`, keeping what was there.
unsafe fn patch(object: *mut c_void, index: usize, hook: usize, original: &AtomicUsize) -> bool {
    // SAFETY: a COM object: its first word is its vtable, which has this slot.
    unsafe {
        let slot = (*(object as *const *mut usize)).add(index);
        let was = slot.read();
        if was == hook {
            return true;
        }
        let mut old = 0;
        if VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old) == 0 {
            return false;
        }
        original.store(was, Ordering::Release);
        slot.write(hook);
        VirtualProtect(slot.cast(), 8, old, &mut old);
        PATCHES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((slot as usize, hook, was));
        true
    }
}

pub fn install() -> Result<(), String> {
    if INSTALLED.load(Ordering::Acquire) {
        return Ok(());
    }
    OFF.store(false, Ordering::Release);
    // SAFETY: objects of our own, used and dropped here; only their classes' vtables are kept.
    unsafe {
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        let window = CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            8,
            8,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        );
        if window.is_null() {
            return Err("egui: no window for a swap chain of our own".into());
        }
        let result = (|| -> Result<(), String> {
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device)
                .map_err(|e| format!("egui: no D3D12 device: {e}"))?;
            let device = device.ok_or("egui: no D3D12 device")?;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .map_err(|e| format!("egui: no queue: {e}"))?;
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))
                .map_err(|e| format!("egui: no DXGI factory: {e}"))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 8,
                Height: 8,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let chain = factory
                .CreateSwapChainForHwnd(&queue, HWND(window), &desc, None, None)
                .map_err(|e| format!("egui: no swap chain of our own: {e}"))?;
            learn_queue_place(&chain, &queue);
            let vtable = *(chain.as_raw() as *const *const usize);
            for (index, real, slot) in [
                (SLOT_PRESENT, &PRESENT_REAL, &PRESENT_SLOT),
                (SLOT_PRESENT1, &PRESENT1_REAL, &PRESENT1_SLOT),
            ] {
                let at = vtable.add(index);
                let Some(method) = pristine(at) else {
                    return Err(
                        "egui: the presents under the hooks already there were not found".into(),
                    );
                };
                real.store(method, Ordering::Release);
                slot.store(at as usize, Ordering::Release);
            }
            // The same way out of a ring for the queue's method. Where it is
            // not found only that is missing.
            let at = (*(queue.as_raw() as *const *const usize)).add(SLOT_EXECUTE);
            if let Some(method) = pristine(at) {
                EXECUTE_REAL.store(method, Ordering::Release);
                EXECUTE_SLOT.store(at as usize, Ordering::Release);
            }
            // Queues are watched only where the swap chains do not say theirs.
            let ok = (QUEUE_AT.load(Ordering::Acquire) != 0
                || patch(
                    queue.as_raw(),
                    SLOT_EXECUTE,
                    execute as *const () as usize,
                    &EXECUTE,
                ))
                && patch(
                chain.as_raw(),
                SLOT_PRESENT,
                present as *const () as usize,
                &PRESENT,
            ) && patch(
                chain.as_raw(),
                SLOT_PRESENT1,
                present1 as *const () as usize,
                &PRESENT1,
            );
            if ok {
                Ok(())
            } else {
                Err("egui: a vtable could not be written".into())
            }
        })();
        DestroyWindow(window);
        if result.is_err() {
            restore();
        } else {
            INSTALLED.store(true, Ordering::Release);
        }
        result
    }
}

/// Puts back every slot that still holds our hook. `false` if another hook
/// was put over one of ours, which must then stay.
fn restore() -> bool {
    let mut clean = true;
    let mut patches = PATCHES.lock().unwrap_or_else(|e| e.into_inner());
    for &(slot, hook, was) in patches.iter().rev() {
        let slot = slot as *mut usize;
        // SAFETY: a vtable slot written before, in a module held for the process.
        unsafe {
            if slot.read() != hook {
                clean = false;
                continue;
            }
            let mut old = 0;
            if VirtualProtect(slot.cast(), 8, PAGE_READWRITE, &mut old) == 0 {
                clean = false;
                continue;
            }
            slot.write(was);
            VirtualProtect(slot.cast(), 8, old, &mut old);
        }
    }
    patches.clear();
    clean
}

pub fn uninstall() {
    if !INSTALLED.swap(false, Ordering::AcqRel) {
        return;
    }
    OFF.store(true, Ordering::Release);
    // The slots are left as they are, holding our functions, which now only
    // pass calls through, and this module stays in the process for them.
    // Writing the slots again is what the Steam overlay watches for: it then
    // writes its hook into whatever the slot holds. Put back, the slot held
    // the system's present, whose code had Steam's hook already, and Steam
    // laid its hook over its own and called itself until the stack ran out
    // (a hot reload under the overlay; VODKA, 2026-12-14). The next build's
    // hooks go over ours, a function Steam has not seen, as at the start.
    // (A stub of our own in each slot, kept across builds, made the game
    // hang at its start under the overlay instead.)
    PATCHES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    {
        let mut module = std::ptr::null_mut();
        // SAFETY: an address inside this module.
        unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                uninstall as *const () as *const u16,
                &mut module,
            )
        };
    }
    let until = Instant::now() + Duration::from_secs(1);
    while ACTIVE.load(Ordering::Acquire) != 0 && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(1));
    }
    paint::release();
    SEEN_MORE.store(false, Ordering::Release);
    let queue = SEEN_QUEUE.swap(0, Ordering::AcqRel) as *mut c_void;
    if !queue.is_null() {
        // SAFETY: the reference taken in `execute`.
        drop(unsafe { ID3D12CommandQueue::from_raw(queue) });
    }
}

/// How many bytes from `at` on can be read, at most `most`.
fn readable(at: usize, most: usize) -> usize {
    let mut to = at;
    while to < at + most {
        // SAFETY: a plain query about an address.
        let region = unsafe {
            let mut region: MEMORY_BASIC_INFORMATION = std::mem::zeroed();
            if VirtualQuery(to as *const c_void, &mut region, size_of_val(&region)) == 0 {
                break;
            }
            region
        };
        const READ: u32 = PAGE_READONLY | PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
        if region.State != MEM_COMMIT || region.Protect & READ == 0 || region.Protect & PAGE_GUARD != 0 {
            break;
        }
        to = region.BaseAddress as usize + region.RegionSize;
    }
    to.saturating_sub(at).min(most)
}

/// Finds where `chain`, made with `queue`, keeps it.
unsafe fn learn_queue_place(chain: &IDXGISwapChain1, queue: &ID3D12CommandQueue) {
    QUEUE_AT.store(0, Ordering::Release);
    let Ok(chain) = chain.cast::<IDXGISwapChain3>() else {
        return;
    };
    // SAFETY: live objects; only bytes that can be read are.
    unsafe {
        let (at, wanted) = (chain.as_raw() as usize, queue.as_raw() as usize);
        let words = readable(at, 0x1000) / 8;
        // Not the first word: the vtable.
        if let Some(i) = (1..words).find(|i| ((at + i * 8) as *const usize).read_volatile() == wanted) {
            CHAIN_KIND.store((at as *const usize).read(), Ordering::Release);
            QUEUE_KIND.store((wanted as *const usize).read(), Ordering::Release);
            QUEUE_AT.store(i * 8, Ordering::Release);
        }
    }
}

/// The queue `chain` keeps, if it is a swap chain and a queue of the kinds
/// [`learn_queue_place`] saw.
unsafe fn kept_queue(chain: &IDXGISwapChain3) -> Option<ID3D12CommandQueue> {
    let place = QUEUE_AT.load(Ordering::Acquire);
    let at = chain.as_raw() as usize;
    // SAFETY: the chain presenting now; what it points to is read only
    // where it can be, and used only as the kind of object it is.
    unsafe {
        if place == 0 || (at as *const usize).read() != CHAIN_KIND.load(Ordering::Acquire) {
            return None;
        }
        let queue = ((at + place) as *const usize).read_volatile();
        if queue == 0
            || queue % 8 != 0
            || readable(queue, 8) < 8
            || (queue as *const usize).read() != QUEUE_KIND.load(Ordering::Acquire)
        {
            return None;
        }
        ID3D12CommandQueue::from_raw_borrowed(&(queue as *mut c_void)).cloned()
    }
}

/// No queue was seen yet where the swap chains do not say theirs: the next
/// frame may know.
pub fn none_seen_yet() -> bool {
    QUEUE_AT.load(Ordering::Acquire) == 0 && SEEN_QUEUE.load(Ordering::Acquire) == 0
}

/// The queue `chain` presents with; none where that is not certain.
pub unsafe fn queue_of(chain: &IDXGISwapChain3) -> Option<ID3D12CommandQueue> {
    // SAFETY: the chain presenting now; the seen queue is held with a reference.
    unsafe {
        if let Some(queue) = kept_queue(chain) {
            return Some(queue);
        }
        if QUEUE_AT.load(Ordering::Acquire) != 0 || SEEN_MORE.load(Ordering::Acquire) {
            return None;
        }
        let seen = SEEN_QUEUE.load(Ordering::Acquire) as *mut c_void;
        let queue = ID3D12CommandQueue::from_raw_borrowed(&seen)?.clone();
        let device: ID3D12Device = chain.GetDevice().ok()?;
        let mut of_queue: Option<ID3D12Device> = None;
        queue.GetDevice(&mut of_queue).ok()?;
        (of_queue?.as_raw() == device.as_raw()).then_some(queue)
    }
}

unsafe extern "system" fn execute(queue: *mut c_void, count: u32, lists: *const *mut c_void) {
    let _call = Call::enter();
    let (_depth, outermost) = Depth::enter(&EXECUTING);
    // SAFETY: the queue executing now, then the method as it was.
    unsafe {
        // Only where the swap chains do not say their queue.
        let seen = SEEN_QUEUE.load(Ordering::Acquire);
        if seen != queue as usize
            && QUEUE_AT.load(Ordering::Acquire) == 0
            && !SEEN_MORE.load(Ordering::Acquire)
            && !OFF.load(Ordering::Acquire)
            && let Some(unknown) = IUnknown::from_raw_borrowed(&queue)
            && let Ok(found) = unknown.cast::<ID3D12CommandQueue>()
            && found.GetDesc().Type == D3D12_COMMAND_LIST_TYPE_DIRECT
        {
            let raw = found.into_raw();
            if SEEN_QUEUE
                .compare_exchange(0, raw as usize, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                SEEN_MORE.store(SEEN_QUEUE.load(Ordering::Acquire) != raw as usize, Ordering::Release);
                drop(ID3D12CommandQueue::from_raw(raw));
            }
        }
        let original: Execute = std::mem::transmute(next(
            &EXECUTE,
            &EXECUTE_REAL,
            &EXECUTE_SLOT,
            execute as *const () as usize,
            outermost,
        ));
        original(queue, count, lists);
    }
}

thread_local! {
    /// Presents of ours under way on this thread.
    static PRESENTING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// And lists executed.
    static EXECUTING: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

type Counter = std::thread::LocalKey<std::cell::Cell<u32>>;

/// One call of ours on this thread, counted while it runs: a present
/// that reaches us again from inside another (one method calling the other,
/// or a hook laid over ours calling back) draws nothing more.
struct Depth(&'static Counter);

impl Depth {
    /// Whether this is the outermost call.
    fn enter(counter: &'static Counter) -> (Self, bool) {
        let depth = counter.with(|d| {
            d.set(d.get() + 1);
            d.get()
        });
        (Self(counter), depth == 1)
    }
}

impl Drop for Depth {
    fn drop(&mut self) {
        self.0.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

unsafe fn draw(chain: *mut c_void, flags: u32, outermost: bool) {
    // A test present shows nothing.
    if !outermost || OFF.load(Ordering::Acquire) || flags & DXGI_PRESENT_TEST.0 != 0 {
        return;
    }
    // SAFETY: the chain presenting now.
    if let Err(e) = unsafe { paint::frame(chain) } {
        crate::fail(format!("egui: not drawn: {e}"));
    }
}

unsafe extern "system" fn present(chain: *mut c_void, interval: u32, flags: u32) -> HRESULT {
    let _call = Call::enter();
    let (_present, outermost) = Depth::enter(&PRESENTING);
    // SAFETY: draws on the chain presenting, then the method as it was.
    unsafe {
        draw(chain, flags, outermost);
        let original: Present = std::mem::transmute(next(
            &PRESENT,
            &PRESENT_REAL,
            &PRESENT_SLOT,
            present as *const () as usize,
            outermost,
        ));
        original(chain, interval, flags)
    }
}

unsafe extern "system" fn present1(
    chain: *mut c_void,
    interval: u32,
    flags: u32,
    parameters: *const c_void,
) -> HRESULT {
    let _call = Call::enter();
    let (_present, outermost) = Depth::enter(&PRESENTING);
    // SAFETY: as `present`.
    unsafe {
        draw(chain, flags, outermost);
        let original: Present1 = std::mem::transmute(next(
            &PRESENT1,
            &PRESENT1_REAL,
            &PRESENT1_SLOT,
            present1 as *const () as usize,
            outermost,
        ));
        original(chain, interval, flags, parameters)
    }
}

#[cfg(test)]
mod stone_tests {
    use super::stolen;

    /// mov [rsp+8],rbx; mov [rsp+10h],rsi; push rdi; sub rsp,40h;
    /// mov rax,[rip+1000h]; then padding.
    fn prologue() -> Vec<u8> {
        let mut code = vec![
            0x48, 0x89, 0x5C, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x57, 0x48, 0x83, 0xEC, 0x40,
            0x48, 0x8B, 0x05, 0x00, 0x10, 0x00, 0x00,
        ];
        code.resize(64, 0xCC);
        code
    }

    #[test]
    fn untouched_code_needs_no_stone() {
        assert_eq!(stolen(&prologue(), &prologue(), 0x1000), Ok(None));
    }

    #[test]
    fn a_five_byte_jump_takes_the_first_instruction() {
        let mut live = prologue();
        live[..5].copy_from_slice(&[0xE9, 0x11, 0x22, 0x33, 0x44]);
        let (bytes, fixes) = stolen(&prologue(), &live, 0x1000).unwrap().unwrap();
        assert_eq!(bytes, prologue()[..5]);
        assert!(fixes.is_empty());
    }

    #[test]
    fn a_fourteen_byte_jump_takes_whole_instructions() {
        let mut live = prologue();
        live[..14].copy_from_slice(&[0xFF, 0x25, 0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]);
        let (bytes, fixes) = stolen(&prologue(), &live, 0x1000).unwrap().unwrap();
        assert_eq!(bytes, prologue()[..15]);
        assert!(fixes.is_empty());
    }

    #[test]
    fn a_read_relative_to_where_it_runs_is_moved_with_it() {
        let mut live = prologue();
        live[16] = 0x90;
        let (bytes, fixes) = stolen(&prologue(), &live, 0x1000).unwrap().unwrap();
        assert_eq!(bytes, prologue()[..22]);
        // Its displacement at 18; it reads 0x1000 + 22 + 0x1000; it ends at 22.
        assert_eq!(fixes, vec![(18, 0x2016, 22)]);
    }

    /// As the Steam overlay does: a jump written over the system's present.
    /// The stone presents without going through it.
    #[test]
    fn the_stone_presents_past_a_hook_in_the_code() {
        use super::*;
        use std::sync::atomic::AtomicBool;
        static TRIPPED: AtomicBool = AtomicBool::new(false);
        unsafe extern "system" fn tripwire(_: *mut c_void, _: u32, _: u32) -> HRESULT {
            TRIPPED.store(true, Ordering::Release);
            HRESULT(-1)
        }
        // SAFETY: objects of the test's own; the code written over is put back.
        unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let window = CreateWindowExW(0, class.as_ptr(), class.as_ptr(), WS_POPUP, 0, 0, 8, 8, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                return; // No graphics card here.
            }
            let device = device.unwrap();
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let desc = DXGI_SWAP_CHAIN_DESC1 { Width: 8, Height: 8, Format: DXGI_FORMAT_R8G8B8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, ..Default::default() };
            let chain = factory.CreateSwapChainForHwnd(&queue, HWND(window), &desc, None, None).unwrap();
            let real = pristine((*(chain.as_raw() as *const *const usize)).add(SLOT_PRESENT)).unwrap();
            assert_eq!(stepping_stone(real), Ok(None));

            let mut patch = vec![0xFF, 0x25, 0, 0, 0, 0];
            patch.extend_from_slice(&(tripwire as *const () as usize).to_le_bytes());
            let was = std::slice::from_raw_parts(real as *const u8, patch.len()).to_vec();
            let write = |bytes: &[u8]| {
                let mut old = 0;
                assert_ne!(VirtualProtect(real as *const c_void, bytes.len(), PAGE_EXECUTE_READWRITE, &mut old), 0);
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), real as *mut u8, bytes.len());
                VirtualProtect(real as *const c_void, bytes.len(), old, &mut old);
            };
            write(&patch);
            let stone = stepping_stone(real);
            let through: Option<HRESULT> = stone.clone().ok().flatten().map(|stone| {
                let present: Present = std::mem::transmute(stone);
                present(chain.as_raw(), 0, 0)
            });
            write(&was);
            DestroyWindow(window);
            let stone = stone.expect("a stone");
            assert!(stone.is_some(), "the jump was seen");
            assert!(!TRIPPED.load(Ordering::Acquire), "the stone went through the hook");
            assert_eq!(through.unwrap(), HRESULT(0));
            assert_eq!(unhooked(real), real, "the code is as it was again");
        }
    }

    /// The loaded method and its library's file are not the same version:
    /// past the hook their code differs too.
    #[test]
    fn code_unlike_the_file_past_the_hook_is_not_moved() {
        let mut live = prologue();
        live[..5].copy_from_slice(&[0xE9, 0x11, 0x22, 0x33, 0x44]);
        live[30] = 0x90;
        assert!(stolen(&prologue(), &live, 0x1000).is_err());
        // Read only as far as the hook goes, nothing past it to compare.
        assert!(stolen(&prologue(), &live[..5], 0x1000).is_ok());
    }

    #[test]
    fn a_jump_among_the_first_instructions_is_not_moved() {
        let mut code = prologue();
        code[..2].copy_from_slice(&[0xEB, 0x10]);
        let mut live = code.clone();
        live[0] = 0xCC;
        assert!(stolen(&code, &live, 0x1000).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::in_file;

    /// A library file with one section at `rva` 0x1000, kept at 0x400 in the file.
    fn library(base: u64, pointer: u64) -> Vec<u8> {
        let mut file = vec![0u8; 0x600];
        file[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        file[0x80..0x84].copy_from_slice(b"PE\0\0");
        file[0x86..0x88].copy_from_slice(&1u16.to_le_bytes());
        file[0x94..0x96].copy_from_slice(&240u16.to_le_bytes());
        let optional = 0x98;
        file[optional..optional + 2].copy_from_slice(&0x20Bu16.to_le_bytes());
        file[optional + 24..optional + 32].copy_from_slice(&base.to_le_bytes());
        file[optional + 56..optional + 60].copy_from_slice(&0x3000u32.to_le_bytes());
        let section = optional + 240;
        file[section + 12..section + 16].copy_from_slice(&0x1000u32.to_le_bytes());
        file[section + 16..section + 20].copy_from_slice(&0x200u32.to_le_bytes());
        file[section + 20..section + 24].copy_from_slice(&0x400u32.to_le_bytes());
        file[0x410..0x418].copy_from_slice(&pointer.to_le_bytes());
        file
    }

    #[test]
    fn a_slot_is_read_from_the_library_file_as_it_was_before_any_hook() {
        let base = 0x1_8000_0000;
        let file = library(base, base + 0x2040);
        assert_eq!(in_file(&file, 0x1010), Some(0x2040));
        // Outside every section, across a section's end, and a pointer that
        // is not into the library.
        assert_eq!(in_file(&file, 0x2000), None);
        assert_eq!(in_file(&file, 0x11FC), None);
        assert_eq!(in_file(&library(base, base + 0x9000), 0x1010), None);
        assert_eq!(in_file(&library(base, 0x10), 0x1010), None);
        assert_eq!(in_file(b"MZ", 0x1010), None);
    }

    /// As with frame generation: the game's queue executes first, and the
    /// swap chain on screen was made with another.
    #[test]
    fn the_queue_is_the_one_the_swap_chain_was_made_with() {
        use super::*;
        // SAFETY: objects of the test's own.
        unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let window = || CreateWindowExW(0, class.as_ptr(), class.as_ptr(), WS_POPUP, 0, 0, 8, 8, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                return; // No graphics card here.
            }
            let device = device.unwrap();
            let queue = || device.CreateCommandQueue::<ID3D12CommandQueue>(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).unwrap();
            let chain = |queue: &ID3D12CommandQueue| -> IDXGISwapChain3 {
                let desc = DXGI_SWAP_CHAIN_DESC1 { Width: 8, Height: 8, Format: DXGI_FORMAT_R8G8B8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT, BufferCount: 2, SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD, ..Default::default() };
                factory.CreateSwapChainForHwnd(queue, HWND(window()), &desc, None, None).unwrap().cast().unwrap()
            };
            let ours = queue();
            learn_queue_place(&chain(&ours).cast().unwrap(), &ours);
            let (game, shown) = (queue(), queue());
            let on_screen = chain(&shown);
            game.ExecuteCommandLists(&[]);
            println!("XX kept at {:#x}; asked of the chain: {:?}", QUEUE_AT.load(Ordering::Acquire), on_screen.GetDevice::<ID3D12CommandQueue>().map(|q| q.as_raw() == shown.as_raw()).map_err(|e| e.code()));
            assert_eq!(kept_queue(&on_screen).expect("its queue").as_raw(), shown.as_raw());
            assert_eq!(queue_of(&on_screen).expect("its queue").as_raw(), shown.as_raw());
            assert_eq!(kept_queue(&chain(&game)).expect("its queue").as_raw(), game.as_raw());
        }
    }
}
