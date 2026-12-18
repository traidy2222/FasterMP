//! Read-only diagnostic probe for candidate ambient vehicle and pedestrian
//! creation sites. Off by default; installs nothing until `spawnprobe on`.
//!
//! Each hooked entry jumps (`jmp rel32`) to a small wrapper in a never-freed
//! executable page near the title image. The wrapper:
//! - takes a fast pass-through directly to the displaced prologue when off or
//!   unloading;
//! - when active, increments a process-lifetime `in_flight` counter before
//!   reading the `on_enter` callback pointer (Dekker ordering with shutdown's
//!   zeroing of the callback pointers before waiting for `in_flight == 0`),
//!   captures arguments defensively into a record on its own stack frame,
//!   releases `in_flight`, calls the original function through the displaced
//!   prologue, then captures the return value (`EAX`/`AL`) in `on_exit` and
//!   pushes the completed record into a bounded lock-free MPSC ring.
//!
//! Because the original function runs with its return address in the
//! never-freed stub page (never inside `sixm.dll`) and `on_enter`/`on_exit`
//! never lock, allocate, or call game code, `spawnprobe off` and DLL unload
//! can drain `in_flight` to zero and restore the original entry bytes safely
//! even while worker threads are inside a hooked game function.

use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use larp_mod_api::{Mod, game};
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentThreadId};

/// Bounded MPSC ring capacity (power of two).
const RING_CAP: usize = 8192;
/// Size of one site's code slot inside the 4096-byte never-freed stub page.
const STUB_SLOT: usize = 512;
/// Maximum bytes written to a single probe log file.
const MOST_BYTES: u64 = 128 * 1024 * 1024;
/// Flush interval for the buffered log writer.
const FLUSH_EVERY: Duration = Duration::from_secs(1);
/// Interval for logging the local player's world position.
const PLAYER_POS_EVERY: Duration = Duration::from_secs(1);
/// Maximum retries when `code_patch::replace` encounters a peer RIP inside the
/// 5-6 byte patch window.
const PATCH_RETRIES: usize = 5;

/// Return addresses inside the trivial `0x792100` -> `0x7920B0` wrappers that
/// forward directly into `0x792150` (`sub rsp, 0x88; ...; call`).
const VEH_WRAP_100_RET: u64 = 0x79_2138;
const VEH_WRAP_0B0_RET: u64 = 0x79_20E8;
const VEH_WRAP_FRAME_STRIDE: usize = 0x90;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum Site {
    VehCreate = 0,
    CarGen = 1,
    PedCreate = 2,
    AmbientPed = 3,
    PedReqWrap = 4,
    PedDesc = 5,
    TrafficOcc = 6,
}

impl Site {
    pub(crate) const COUNT: usize = 7;

    pub(crate) const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::VehCreate),
            1 => Some(Self::CarGen),
            2 => Some(Self::PedCreate),
            3 => Some(Self::AmbientPed),
            4 => Some(Self::PedReqWrap),
            5 => Some(Self::PedDesc),
            6 => Some(Self::TrafficOcc),
            _ => None,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::VehCreate => "veh_create",
            Self::CarGen => "car_gen",
            Self::PedCreate => "ped_create",
            Self::AmbientPed => "ambient_ped",
            Self::PedReqWrap => "ped_req_wrap",
            Self::PedDesc => "ped_desc",
            Self::TrafficOcc => "traffic_occ",
        }
    }

    pub(crate) const fn rva(self) -> usize {
        SITES[self as usize].rva
    }
}

struct SiteSpec {
    site: Site,
    rva: usize,
    /// Full expected prologue bytes verified before any patch is written.
    expected: &'static [u8],
    /// Prefix of `expected` displaced by `jmp rel32` (whole instructions, 5..=6 bytes,
    /// position-independent pushes / `sub rsp, imm8` only).
    displaced: usize,
    /// True only when the target reads 5th and 6th Win64 stack arguments
    /// (`0xC4FF40` reads `[entry_rsp+0x28]` and `[entry_rsp+0x30]`).
    copy_stack_args: bool,
}

/// Verified against `.pdata` and disassembly of build `b99f876b74d4a77f`.
const SITES: [SiteSpec; Site::COUNT] = [
    SiteSpec {
        site: Site::VehCreate,
        rva: 0x0079_2150,
        // push r15..rbx; sub rsp, 0x828
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0x28, 0x08, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        copy_stack_args: false,
    },
    SiteSpec {
        site: Site::CarGen,
        rva: 0x030F_F2F0,
        // push rsi; sub rsp, 0x30; mov rsi, rcx; test dl, dl; je +0x21
        expected: &[0x56, 0x48, 0x83, 0xEC, 0x30, 0x48, 0x89, 0xCE, 0x84, 0xD2, 0x74, 0x21],
        displaced: 5, // push rsi; sub rsp, 0x30
        copy_stack_args: false,
    },
    SiteSpec {
        site: Site::PedCreate,
        rva: 0x00C4_FF40,
        // push r15..rbx; sub rsp, 0x278 (takes 6 args: 4 regs + 2 stack)
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0x78, 0x02, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        copy_stack_args: true,
    },
    SiteSpec {
        site: Site::AmbientPed,
        rva: 0x03B5_E050,
        // push r15..rbx; sub rsp, 0xC88
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0x88, 0x0C, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        copy_stack_args: false,
    },
    SiteSpec {
        site: Site::PedReqWrap,
        rva: 0x0075_E9B0,
        // push r15..rbx; sub rsp, 0x3F8
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0xF8, 0x03, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        copy_stack_args: false,
    },
    SiteSpec {
        site: Site::PedDesc,
        rva: 0x03B5_87B0,
        // push r15; push r14; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x2B8
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0xB8, 0x02, 0x00, 0x00,
        ],
        displaced: 5, // push r15; push r14; push rsi
        copy_stack_args: false,
    },
    SiteSpec {
        site: Site::TrafficOcc,
        rva: 0x0197_8B10,
        // push r15; push r14; push r12; push rsi; push rdi; push rbx; sub rsp, 0x248
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53,
            0x48, 0x81, 0xEC, 0x48, 0x02, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r12
        copy_stack_args: false,
    },
];

/// Control block living on a never-freed `PAGE_READWRITE` page so the
/// never-freed stub code can safely bypass or enter our callbacks across
/// `spawnprobe off` and DLL hot-reloads.
#[repr(C)]
struct StubControl {
    active: AtomicU64,    // +0x00
    in_flight: AtomicU64, // +0x08
    on_enter: AtomicUsize, // +0x10
    on_exit: AtomicUsize,  // +0x18
}

/// Registers and stack pointers saved by the stub for `on_enter`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CallCtx {
    pub rcx: u64,
    pub rdx: u64,
    pub r8: u64,
    pub r9: u64,
    pub ret_addr: u64,
    pub entry_rsp: u64,
}

const FLAG_HAS_MODEL: u8 = 1 << 0;
const FLAG_HAS_POP: u8 = 1 << 1;
const FLAG_HAS_SRC: u8 = 1 << 2;
const FLAG_HAS_TAG: u8 = 1 << 3;
const FLAG_HAS_POS: u8 = 1 << 4;
const FLAG_CALLER_IN_TITLE: u8 = 1 << 5;
const FLAG_REFUSED: u8 = 1 << 6;
const FLAG_HAS_VIA: u8 = 1 << 7;

/// Fixed-size hit record filled in `on_enter` on the stub's own stack frame,
/// finalized with the return value in `on_exit`, and copied into the ring.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct RawRecord {
    pub tick_ms: u64,
    pub caller_rva: u64,
    pub direct_rva: u64,
    pub tid: u32,
    pub model: u32,
    pub pop_type: u32,
    pub extra_tag: u32,
    pub ret_val: i32,
    pub pos: [f32; 3],
    pub site: u8,
    pub source_tag: u8,
    pub flags: u8,
    pub _pad: u8,
    pub _pad2: u32,
}

const _: () = assert!(size_of::<RawRecord>() <= 96);
const _: () = assert!(size_of::<CallCtx>() == 48);

// ---------------------------------------------------------------------------
// Bounded lock-free MPSC ring (Vyukov sequence-stamped slots)
// ---------------------------------------------------------------------------

struct Slot {
    seq: AtomicU64,
    data: UnsafeCell<RawRecord>,
}

// SAFETY: Slots are synchronized by the sequence protocol (`seq` Release/Acquire).
unsafe impl Sync for Slot {}

pub(crate) struct Ring<const N: usize> {
    slots: [Slot; N],
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    dropped: AtomicU64,
}

impl<const N: usize> Ring<N> {
    pub(crate) const fn new() -> Self {
        assert!(N.is_power_of_two() && N >= 2);
        let mut slots = [const {
            Slot {
                seq: AtomicU64::new(0),
                data: UnsafeCell::new(RawRecord {
                    tick_ms: 0,
                    caller_rva: 0,
                    direct_rva: 0,
                    tid: 0,
                    model: 0,
                    pop_type: 0,
                    extra_tag: 0,
                    ret_val: 0,
                    pos: [0.0; 3],
                    site: 0,
                    source_tag: 0,
                    flags: 0,
                    _pad: 0,
                    _pad2: 0,
                }),
            }
        }; N];
        let mut i = 0;
        while i < N {
            slots[i].seq = AtomicU64::new(i as u64);
            i += 1;
        }
        Self {
            slots,
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Lock-free, wait-free-on-full MPSC push. Never allocates or blocks.
    pub(crate) fn push(&self, record: RawRecord) -> bool {
        let mask = N - 1;
        loop {
            let pos = self.write_pos.load(Ordering::Relaxed);
            let slot = &self.slots[(pos as usize) & mask];
            let seq = slot.seq.load(Ordering::Acquire);
            let diff = (seq as i64).wrapping_sub(pos as i64);
            if diff == 0 {
                if self
                    .write_pos
                    .compare_exchange_weak(pos, pos.wrapping_add(1), Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
                {
                    // SAFETY: We exclusively claimed `pos`; no other producer or consumer accesses `slot.data`
                    // until we publish `pos + 1` with Release ordering.
                    unsafe {
                        slot.data.get().write(record);
                    }
                    slot.seq.store(pos.wrapping_add(1), Ordering::Release);
                    return true;
                }
            } else if diff < 0 {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
    }

    /// Single-consumer pop. Call only from the drain owner (serialized by `STATE` mutex).
    pub(crate) fn pop(&self) -> Option<RawRecord> {
        let mask = N - 1;
        let pos = self.read_pos.load(Ordering::Relaxed);
        let slot = &self.slots[(pos as usize) & mask];
        let seq = slot.seq.load(Ordering::Acquire);
        if seq != pos.wrapping_add(1) {
            return None;
        }
        // SAFETY: Producer finished writing and published `pos + 1` with Release; only one consumer runs.
        let record = unsafe { slot.data.get().read() };
        slot.seq.store(pos.wrapping_add(N as u64), Ordering::Release);
        self.read_pos.store(pos.wrapping_add(1), Ordering::Relaxed);
        Some(record)
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(crate) fn take_dropped(&self) -> u64 {
        self.dropped.swap(0, Ordering::Relaxed)
    }
}

static RING: Ring<RING_CAP> = Ring::new();
static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static TITLE_SIZE: AtomicUsize = AtomicUsize::new(0);
static START_TICK_MS: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);

// ---------------------------------------------------------------------------
// Defensive field readers (zero locks, zero allocations, never fault)
// ---------------------------------------------------------------------------

fn safe_read<const N: usize>(at: usize) -> Option<[u8; N]> {
    if at <= 0x1_0000 || at.checked_add(N).is_none_or(|end| end >= 0x7FFF_FFFF_0000) {
        return None;
    }
    let mut buf = [0u8; N];
    crate::pool::copy(at, &mut buf).then_some(buf)
}

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_f32(buf: &[u8], off: usize) -> f32 {
    f32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_pos3(buf: &[u8], off: usize) -> Option<[f32; 3]> {
    let p = [read_f32(buf, off), read_f32(buf, off + 4), read_f32(buf, off + 8)];
    p.iter().all(|v| v.is_finite()).then_some(p)
}

/// Decodes the 16-byte compressed entity position stored at `entity + 0x70`
/// (verified from `title+0x4DC3790`: `x = f0 + i16[6] * 32.0`,
/// `y = f1 + i16[7] * 32.0`, `z = f2`).
pub(crate) fn decode_entity_pos(bytes: &[u8; 16]) -> Option<[f32; 3]> {
    let f0 = read_f32(bytes, 0);
    let f1 = read_f32(bytes, 4);
    let f2 = read_f32(bytes, 8);
    let cell_x = i16::from_le_bytes([bytes[12], bytes[13]]);
    let cell_y = i16::from_le_bytes([bytes[14], bytes[15]]);
    let pos = [f0 + (cell_x as f32) * 32.0, f1 + (cell_y as f32) * 32.0, f2];
    pos.iter().all(|v| v.is_finite()).then_some(pos)
}

fn addr_to_rva(addr: u64, base: usize, size: usize) -> Option<u64> {
    let a = addr as usize;
    (base != 0 && a >= base && a < base.saturating_add(size)).then_some((a - base) as u64)
}

fn pe_image_size(base: usize) -> usize {
    const FALLBACK: usize = 0x1000_0000;
    let Some(lf) = safe_read::<4>(base + 0x3C) else {
        return FALLBACK;
    };
    let e_lfanew = u32::from_le_bytes(lf) as usize;
    if e_lfanew > 0x1000 {
        return FALLBACK;
    }
    let Some(sz) = safe_read::<4>(base + e_lfanew + 0x50) else {
        return FALLBACK;
    };
    let size = u32::from_le_bytes(sz) as usize;
    if (0x1000..=0x4000_0000).contains(&size) {
        size
    } else {
        FALLBACK
    }
}

/// Entry callback invoked by the never-freed stub. Runs on arbitrary game and
/// worker threads: NO allocations, NO locks, NO game calls.
unsafe extern "C" fn on_enter(site_idx: u32, ctx: *const CallCtx, out: *mut RawRecord) {
    // SAFETY: The stub allocates both `ctx` and `out` in its stack frame.
    let ctx = unsafe { &*ctx };
    let mut rec = RawRecord::default();
    rec.site = site_idx as u8;
    // SAFETY: `GetCurrentThreadId` and `GetTickCount64` are wait-free kernel32 reads.
    rec.tid = unsafe { GetCurrentThreadId() };
    let now_ms = unsafe { GetTickCount64() };
    rec.tick_ms = now_ms.saturating_sub(START_TICK_MS.load(Ordering::Relaxed));

    let base = TITLE_BASE.load(Ordering::Relaxed);
    let size = TITLE_SIZE.load(Ordering::Relaxed);
    if let Some(rva) = addr_to_rva(ctx.ret_addr, base, size) {
        rec.caller_rva = rva;
        rec.flags |= FLAG_CALLER_IN_TITLE;
        // `0x792150` is only called directly from `0x792100` (which is only called
        // from `0x7920B0`). Unwrap those two fixed `sub rsp, 0x88` frames so the
        // caller table identifies the real subsystem (traffic, car gen, parked, script).
        if site_idx == Site::VehCreate as u32 && rva == VEH_WRAP_100_RET {
            if let Some(mid_bytes) = safe_read::<8>((ctx.entry_rsp as usize).wrapping_add(VEH_WRAP_FRAME_STRIDE)) {
                let mid = u64::from_le_bytes(mid_bytes);
                if let Some(mid_rva) = addr_to_rva(mid, base, size) {
                    rec.direct_rva = rva;
                    rec.caller_rva = mid_rva;
                    rec.flags |= FLAG_HAS_VIA;
                    if mid_rva == VEH_WRAP_0B0_RET
                        && let Some(outer_bytes) =
                            safe_read::<8>((ctx.entry_rsp as usize).wrapping_add(VEH_WRAP_FRAME_STRIDE * 2))
                        && let Some(outer_rva) = addr_to_rva(u64::from_le_bytes(outer_bytes), base, size)
                    {
                        rec.caller_rva = outer_rva;
                    }
                }
            }
        }
    }

    match Site::from_u8(rec.site) {
        Some(Site::VehCreate) => {
            // R8 = vehicle creation request:
            //   +0x630 model (u32), +0x634 tag (u32), +0x638 pop_type (u32),
            //   +0x680 pos ([f32; 3]), +0x6E0 source_tag (u8).
            let req = ctx.r8 as usize;
            if let Some(buf) = safe_read::<0xB1>(req.wrapping_add(0x630)) {
                rec.model = read_u32(&buf, 0x00);
                rec.extra_tag = read_u32(&buf, 0x04);
                rec.pop_type = read_u32(&buf, 0x08);
                rec.source_tag = buf[0xB0];
                rec.flags |= FLAG_HAS_MODEL | FLAG_HAS_TAG | FLAG_HAS_POP | FLAG_HAS_SRC;
                if let Some(p) = read_pos3(&buf, 0x50) {
                    rec.pos = p;
                    rec.flags |= FLAG_HAS_POS;
                }
            } else {
                // Fallback to individual reads if the span crossed an unmapped page boundary.
                if let Some(b) = safe_read::<12>(req.wrapping_add(0x630)) {
                    rec.model = read_u32(&b, 0);
                    rec.extra_tag = read_u32(&b, 4);
                    rec.pop_type = read_u32(&b, 8);
                    rec.flags |= FLAG_HAS_MODEL | FLAG_HAS_TAG | FLAG_HAS_POP;
                }
                if let Some(b) = safe_read::<12>(req.wrapping_add(0x680))
                    && let Some(p) = read_pos3(&b, 0)
                {
                    rec.pos = p;
                    rec.flags |= FLAG_HAS_POS;
                }
                if let Some(b) = safe_read::<1>(req.wrapping_add(0x6E0)) {
                    rec.source_tag = b[0];
                    rec.flags |= FLAG_HAS_SRC;
                }
            }
        }
        Some(Site::CarGen) => {
            // RCX = car generator, DL = flag byte.
            //   +0x2B0 model (u32), +0x680 pos ([f32; 3]).
            let cargen = ctx.rcx as usize;
            rec.extra_tag = (ctx.rdx & 0xFF) as u32;
            rec.flags |= FLAG_HAS_TAG;
            if let Some(b) = safe_read::<4>(cargen.wrapping_add(0x2B0)) {
                rec.model = read_u32(&b, 0);
                rec.flags |= FLAG_HAS_MODEL;
            }
            if let Some(b) = safe_read::<12>(cargen.wrapping_add(0x680))
                && let Some(p) = read_pos3(&b, 0)
            {
                rec.pos = p;
                rec.flags |= FLAG_HAS_POS;
            }
        }
        Some(Site::PedCreate) | Some(Site::PedReqWrap) => {
            // PedCreate (0xC4FF40): R9 = ped request.
            // PedReqWrap (0x75E9B0): RCX = ped request (forwarded directly as R9 to 0xC4FF40).
            //   +0x04 pop_type (u32), +0x08 source_tag (u8), +0x0C model (u32), +0x40 pos ([f32; 3]).
            let req = if rec.site == Site::PedCreate as u8 {
                ctx.r9 as usize
            } else {
                ctx.rcx as usize
            };
            if let Some(buf) = safe_read::<0x48>(req.wrapping_add(0x04)) {
                rec.pop_type = read_u32(&buf, 0x00);
                rec.source_tag = buf[0x04];
                rec.model = read_u32(&buf, 0x08);
                rec.flags |= FLAG_HAS_POP | FLAG_HAS_SRC | FLAG_HAS_MODEL;
                if let Some(p) = read_pos3(&buf, 0x3C) {
                    rec.pos = p;
                    rec.flags |= FLAG_HAS_POS;
                }
            }
        }
        Some(Site::AmbientPed) => {
            // RCX = ambient ped descriptor:
            //   +0x08 model (u32), +0xA0 pos ([f32; 3]), +0xBC optional vehicle model (u32).
            let desc = ctx.rcx as usize;
            if let Some(b) = safe_read::<4>(desc.wrapping_add(0x08)) {
                rec.model = read_u32(&b, 0);
                rec.flags |= FLAG_HAS_MODEL;
            }
            if let Some(b) = safe_read::<0x20>(desc.wrapping_add(0xA0)) {
                if let Some(p) = read_pos3(&b, 0x00) {
                    rec.pos = p;
                    rec.flags |= FLAG_HAS_POS;
                }
                rec.extra_tag = read_u32(&b, 0x1C);
                rec.flags |= FLAG_HAS_TAG;
            }
        }
        Some(Site::PedDesc) => {
            // RCX = descriptor: +0x08 model (u32), +0x30 pos ([f32; 3]).
            let desc = ctx.rcx as usize;
            if let Some(b) = safe_read::<0x34>(desc.wrapping_add(0x08)) {
                rec.model = read_u32(&b, 0x00);
                rec.flags |= FLAG_HAS_MODEL;
                if let Some(p) = read_pos3(&b, 0x28) {
                    rec.pos = p;
                    rec.flags |= FLAG_HAS_POS;
                }
            }
        }
        Some(Site::TrafficOcc) => {
            // RCX = occupant descriptor:
            //   +0x00 vehicle entity ptr, +0x08 seat (u32), +0x10 requested ped model (u32).
            let desc = ctx.rcx as usize;
            if let Some(b) = safe_read::<0x14>(desc) {
                let veh = u64::from_le_bytes(b[0..8].try_into().unwrap()) as usize;
                rec.extra_tag = read_u32(&b, 0x08);
                rec.model = read_u32(&b, 0x10);
                rec.flags |= FLAG_HAS_TAG | FLAG_HAS_MODEL;
                // Read vehicle's compressed world position (+0x70) and raw origin class (+0xE8 bits 18..21).
                if let Some(vb) = safe_read::<0x7C>(veh.wrapping_add(0x70)) {
                    let pos_raw: [u8; 16] = vb[0..16].try_into().unwrap();
                    if let Some(p) = decode_entity_pos(&pos_raw) {
                        rec.pos = p;
                        rec.flags |= FLAG_HAS_POS;
                    }
                    let origin_word = read_u32(&vb, 0x78); // 0x70 + 0x78 = 0xE8
                    rec.pop_type = (origin_word >> 18) & 0xF;
                    rec.flags |= FLAG_HAS_POP;
                }
            }
        }
        None => {}
    }

    // SAFETY: `out` points to the stub's own stack buffer.
    unsafe {
        out.write(rec);
    }
}

/// Exit callback invoked by the never-freed stub after the original function
/// returns. Finalizes `ret_val` / `refused` and pushes to the lock-free ring.
unsafe extern "C" fn on_exit(rec_ptr: *mut RawRecord, raw_rax: u64) {
    // SAFETY: `rec_ptr` points to the stub's stack buffer populated by `on_enter`.
    let mut rec = unsafe { rec_ptr.read() };
    finalize_return(&mut rec, raw_rax);
    RING.push(rec);
}

pub(crate) fn finalize_return(rec: &mut RawRecord, raw_rax: u64) {
    if rec.site == Site::CarGen as u8 {
        let al = (raw_rax & 0xFF) as i32;
        rec.ret_val = al;
        if al == 0 {
            rec.flags |= FLAG_REFUSED;
        }
    } else {
        let eax = raw_rax as u32 as i32;
        rec.ret_val = eax;
        if eax == -1 {
            rec.flags |= FLAG_REFUSED;
        }
    }
}

// ---------------------------------------------------------------------------
// Hand-assembled x64 wrapper stub (lives in never-freed PAGE_EXECUTE_READ)
// ---------------------------------------------------------------------------

/// Builds the position-independent x64 wrapper stub for one site.
///
/// The stub uses a 0x108-byte 16-byte-aligned stack frame, saves `CallCtx` at
/// `[rsp+0x30]`, allocates `RawRecord` at `[rsp+0x60..0xC0]`, saves `rax` at
/// `[rsp+0xC0]` and `entered` flag at `[rsp+0xC8]`. When `control.active == 0`,
/// it jumps straight to `trampoline_tail` without touching any DLL memory.
pub(crate) fn build_site_stub(
    site_idx: u8,
    control_addr: usize,
    displaced: &[u8],
    resume_addr: usize,
    copy_stack_args: bool,
) -> Vec<u8> {
    let mut c = Vec::with_capacity(320);

    // mov r10, control_addr
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    // cmp qword ptr [r10], 0
    c.extend_from_slice(&[0x49, 0x83, 0x3A, 0x00]);
    // je trampoline_tail (rel32 patched below)
    c.extend_from_slice(&[0x0F, 0x84, 0, 0, 0, 0]);
    let je_bypass_disp = c.len() - 4;

    // sub rsp, 0x108
    c.extend_from_slice(&[0x48, 0x81, 0xEC, 0x08, 0x01, 0x00, 0x00]);

    // Save CallCtx at [rsp + 0x30..0x60]
    c.extend_from_slice(&[0x48, 0x89, 0x4C, 0x24, 0x30]); // mov [rsp+0x30], rcx
    c.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x38]); // mov [rsp+0x38], rdx
    c.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x40]); // mov [rsp+0x40], r8
    c.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x48]); // mov [rsp+0x48], r9
    c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24, 0x08, 0x01, 0x00, 0x00]); // mov rax, [rsp+0x108]
    c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x50]); // mov [rsp+0x50], rax
    c.extend_from_slice(&[0x48, 0x8D, 0x84, 0x24, 0x08, 0x01, 0x00, 0x00]); // lea rax, [rsp+0x108]
    c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x58]); // mov [rsp+0x58], rax

    // mov qword ptr [rsp + 0xC8], 0  (entered = 0)
    c.extend_from_slice(&[0x48, 0xC7, 0x84, 0x24, 0xC8, 0x00, 0x00, 0x00, 0, 0, 0, 0]);

    // Dekker enter gate: lock inc [r10+8]; mov rax, [r10+0x10]; test rax, rax; jz skip_enter
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x42, 0x08]);
    c.extend_from_slice(&[0x49, 0x8B, 0x42, 0x10]);
    c.extend_from_slice(&[0x48, 0x85, 0xC0]);
    c.extend_from_slice(&[0x74, 0x00]);
    let jz_skip_enter = c.len() - 1;

    // call on_enter(ecx = site_idx, rdx = &CallCtx, r8 = &RawRecord)
    c.push(0xB9);
    c.extend_from_slice(&(site_idx as u32).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8D, 0x54, 0x24, 0x30]); // lea rdx, [rsp+0x30]
    c.extend_from_slice(&[0x4C, 0x8D, 0x44, 0x24, 0x60]); // lea r8, [rsp+0x60]
    c.extend_from_slice(&[0xFF, 0xD0]); // call rax
    // mov qword ptr [rsp + 0xC8], 1  (entered = 1)
    c.extend_from_slice(&[0x48, 0xC7, 0x84, 0x24, 0xC8, 0x00, 0x00, 0x00, 1, 0, 0, 0]);

    let skip_enter = c.len();
    c[jz_skip_enter] = u8::try_from(skip_enter - (jz_skip_enter + 1)).expect("short jz skip_enter");

    // Reload control_addr and lock dec [r10+8]
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x4A, 0x08]);

    // Restore original register arguments
    c.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x30]); // mov rcx, [rsp+0x30]
    c.extend_from_slice(&[0x48, 0x8B, 0x54, 0x24, 0x38]); // mov rdx, [rsp+0x38]
    c.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x24, 0x40]); // mov r8,  [rsp+0x40]
    c.extend_from_slice(&[0x4C, 0x8B, 0x4C, 0x24, 0x48]); // mov r9,  [rsp+0x48]

    if copy_stack_args {
        // Forward arg5 ([entry_rsp+0x28] = [rsp+0x130]) and arg6 ([entry_rsp+0x30] = [rsp+0x138])
        // into [rsp+0x20] and [rsp+0x28] before `call trampoline_tail`.
        c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24, 0x30, 0x01, 0x00, 0x00]); // mov rax, [rsp+0x130]
        c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // mov [rsp+0x20], rax
        c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24, 0x38, 0x01, 0x00, 0x00]); // mov rax, [rsp+0x138]
        c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // mov [rsp+0x28], rax
    }

    // call trampoline_tail (rel32 patched below)
    c.extend_from_slice(&[0xE8, 0, 0, 0, 0]);
    let call_tramp_disp = c.len() - 4;

    // Save return value rax at [rsp + 0xC0]
    c.extend_from_slice(&[0x48, 0x89, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00]);

    // If entered == 0, skip on_exit
    c.extend_from_slice(&[0x48, 0x83, 0xBC, 0x24, 0xC8, 0x00, 0x00, 0x00, 0x00]); // cmp qword [rsp+0xC8], 0
    c.extend_from_slice(&[0x74, 0x00]);
    let jz_done = c.len() - 1;

    // Dekker exit gate: mov r10, control_addr; lock inc [r10+8]; mov rax, [r10+0x18]; test rax, rax; jz skip_exit
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x42, 0x08]);
    c.extend_from_slice(&[0x49, 0x8B, 0x42, 0x18]);
    c.extend_from_slice(&[0x48, 0x85, 0xC0]);
    c.extend_from_slice(&[0x74, 0x00]);
    let jz_skip_exit = c.len() - 1;

    // call on_exit(rcx = &RawRecord, rdx = saved_rax)
    c.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x60]); // lea rcx, [rsp+0x60]
    c.extend_from_slice(&[0x48, 0x8B, 0x94, 0x24, 0xC0, 0x00, 0x00, 0x00]); // mov rdx, [rsp+0xC0]
    c.extend_from_slice(&[0xFF, 0xD0]); // call rax

    let skip_exit = c.len();
    c[jz_skip_exit] = u8::try_from(skip_exit - (jz_skip_exit + 1)).expect("short jz skip_exit");

    // Reload control_addr and lock dec [r10+8]
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x4A, 0x08]);

    let done = c.len();
    c[jz_done] = u8::try_from(done - (jz_done + 1)).expect("short jz done");

    // Restore rax, unwind frame, ret
    c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00]); // mov rax, [rsp+0xC0]
    c.extend_from_slice(&[0x48, 0x81, 0xC4, 0x08, 0x01, 0x00, 0x00]); // add rsp, 0x108
    c.push(0xC3); // ret

    // trampoline_tail: displaced original bytes + far jump back to target + displaced.len()
    let tramp = c.len();
    let bypass_rel = i32::try_from(tramp as isize - (je_bypass_disp as isize + 4)).expect("rel32 bypass");
    c[je_bypass_disp..je_bypass_disp + 4].copy_from_slice(&bypass_rel.to_le_bytes());
    let call_rel = i32::try_from(tramp as isize - (call_tramp_disp as isize + 4)).expect("rel32 call");
    c[call_tramp_disp..call_tramp_disp + 4].copy_from_slice(&call_rel.to_le_bytes());

    c.extend_from_slice(displaced);
    c.extend_from_slice(&crate::entry_hook::far_jump(resume_addr));
    assert!(c.len() <= STUB_SLOT, "stub size {} exceeds slot {}", c.len(), STUB_SLOT);
    c
}

// ---------------------------------------------------------------------------
// Running totals, formatting, and log writer
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
    pub hits: u64,
    pub refused: u64,
}

impl Counts {
    fn add(&mut self, refused: bool) {
        self.hits += 1;
        if refused {
            self.refused += 1;
        }
    }
}

#[derive(Default)]
pub(crate) struct Summary {
    pub total_hits: u64,
    pub total_refused: u64,
    pub dropped: u64,
    pub main_tid: u32,
    pub by_site: BTreeMap<Site, Counts>,
    pub by_tid: BTreeMap<u32, (u64, u8)>, // (hits, bitmask of sites hit)
    pub by_pop_src: BTreeMap<(Site, Option<u32>, Option<u8>), Counts>,
    pub by_caller: BTreeMap<(Site, Option<u64>), Counts>,
}

impl Summary {
    pub(crate) fn ingest(&mut self, rec: &RawRecord) {
        let Some(site) = Site::from_u8(rec.site) else {
            return;
        };
        let refused = (rec.flags & FLAG_REFUSED) != 0;
        self.total_hits += 1;
        if refused {
            self.total_refused += 1;
        }
        self.by_site.entry(site).or_default().add(refused);
        let tid_entry = self.by_tid.entry(rec.tid).or_insert((0, 0));
        tid_entry.0 += 1;
        tid_entry.1 |= 1u8 << rec.site;

        let pop = (rec.flags & FLAG_HAS_POP != 0).then_some(rec.pop_type);
        let src = (rec.flags & FLAG_HAS_SRC != 0).then_some(rec.source_tag);
        self.by_pop_src.entry((site, pop, src)).or_default().add(refused);

        let caller = (rec.flags & FLAG_CALLER_IN_TITLE != 0).then_some(rec.caller_rva);
        self.by_caller.entry((site, caller)).or_default().add(refused);
    }

    pub(crate) fn format_report(&self, on: bool, hooked: &[Site], log_name: Option<&str>) -> String {
        let mut out = String::new();
        let state = if on { "on" } else { "off" };
        let file = log_name.unwrap_or("none");
        let _ = writeln!(
            out,
            "spawnprobe {state}: hooked={}/{} hits={} refused={} dropped={} file={file}",
            hooked.len(),
            Site::COUNT,
            self.total_hits,
            self.total_refused,
            self.dropped
        );
        if !self.by_site.is_empty() {
            out.push_str("  sites:");
            for (site, c) in &self.by_site {
                let _ = write!(out, " {}={}(ref={})", site.name(), c.hits, c.refused);
            }
            out.push('\n');
        }
        if !self.by_tid.is_empty() {
            out.push_str("  threads:");
            for (tid, (hits, mask)) in &self.by_tid {
                let main = if *tid == self.main_tid && self.main_tid != 0 { "*" } else { "" };
                let _ = write!(out, " {tid}{main}={hits}(m={mask:02x})");
            }
            out.push('\n');
        }
        if !self.by_pop_src.is_empty() {
            out.push_str("  pop/src:");
            for ((site, pop, src), c) in &self.by_pop_src {
                let p = pop.map_or_else(|| "-".into(), |v| v.to_string());
                let s = src.map_or_else(|| "-".into(), |v| format!("{v:#x}"));
                let _ = write!(out, " {}({p},{s})={}(ref={})", site.name(), c.hits, c.refused);
            }
            out.push('\n');
        }
        if !self.by_caller.is_empty() {
            let mut callers: Vec<_> = self.by_caller.iter().collect();
            callers.sort_by(|a, b| b.1.hits.cmp(&a.1.hits).then_with(|| a.0.cmp(b.0)));
            out.push_str("  callers:");
            for ((site, caller), c) in callers.into_iter().take(20) {
                let addr = caller.map_or_else(|| "ext".into(), |r| format!("{r:#x}"));
                let _ = write!(out, " {}@{addr}={}(ref={})", site.name(), c.hits, c.refused);
            }
            out.push('\n');
        }
        out.trim_end().to_owned()
    }
}

pub(crate) fn format_hit(rec: &RawRecord) -> String {
    let site = Site::from_u8(rec.site).map_or("unknown", Site::name);
    let mut line = String::with_capacity(160);
    let _ = write!(line, "{} hit site={site} tid={} ", rec.tick_ms, rec.tid);
    if rec.flags & FLAG_CALLER_IN_TITLE != 0 {
        let _ = write!(line, "caller={:#x}", rec.caller_rva);
    } else {
        line.push_str("caller=ext");
    }
    if rec.flags & FLAG_HAS_VIA != 0 {
        let _ = write!(line, " via={:#x}", rec.direct_rva);
    }
    let refused = u8::from((rec.flags & FLAG_REFUSED) != 0);
    let _ = write!(line, " ret={} refused={refused}", rec.ret_val);
    if rec.flags & FLAG_HAS_MODEL != 0 {
        let _ = write!(line, " model={:#x}", rec.model);
    } else {
        line.push_str(" model=-");
    }
    if rec.flags & FLAG_HAS_POP != 0 {
        let _ = write!(line, " pop={}", rec.pop_type);
    } else {
        line.push_str(" pop=-");
    }
    if rec.flags & FLAG_HAS_SRC != 0 {
        let _ = write!(line, " src={:#x}", rec.source_tag);
    } else {
        line.push_str(" src=-");
    }
    if rec.flags & FLAG_HAS_TAG != 0 {
        let _ = write!(line, " tag={:#x}", rec.extra_tag);
    } else {
        line.push_str(" tag=-");
    }
    if rec.flags & FLAG_HAS_POS != 0 {
        let _ = write!(line, " pos={:.2},{:.2},{:.2}", rec.pos[0], rec.pos[1], rec.pos[2]);
    } else {
        line.push_str(" pos=-");
    }
    line.push('\n');
    line
}

pub(crate) fn format_player(tick_ms: u64, pos: [f32; 3]) -> String {
    format!("{tick_ms} player pos={:.2},{:.2},{:.2}\n", pos[0], pos[1], pos[2])
}

// ---------------------------------------------------------------------------
// Runtime state, hook installation, draining, and safe teardown
// ---------------------------------------------------------------------------

struct InstalledHook {
    site: Site,
    at: usize,
    original: Vec<u8>,
    jump: Vec<u8>,
}

/// Never-freed code page and control block shared across on/off cycles.
struct StubPages {
    base: usize,
    control: *const StubControl,
    slots: [usize; Site::COUNT],
}

// SAFETY: `StubPages` is only accessed under the `STATE` mutex, and its
// allocations live for the lifetime of the process.
unsafe impl Send for StubPages {}

struct ProbeState {
    on: bool,
    pages: Option<StubPages>,
    installed: Vec<InstalledHook>,
    /// Hooks whose original entry bytes could not be restored during an earlier
    /// `off` (still safely parked on our never-freed bypass stub); re-adopted on
    /// a subsequent `on` and retried on the next `off`/unload.
    stuck_hooks: Vec<InstalledHook>,
    file: Option<BufWriter<File>>,
    file_name: Option<String>,
    bytes: u64,
    stopped_reason: Option<String>,
    last_flush: Option<Instant>,
    last_player: Option<Instant>,
    summary: Summary,
}

impl ProbeState {
    const fn new() -> Self {
        Self {
            on: false,
            pages: None,
            installed: Vec::new(),
            stuck_hooks: Vec::new(),
            file: None,
            file_name: None,
            bytes: 0,
            stopped_reason: None,
            last_flush: None,
            last_player: None,
            summary: Summary {
                total_hits: 0,
                total_refused: 0,
                dropped: 0,
                main_tid: 0,
                by_site: BTreeMap::new(),
                by_tid: BTreeMap::new(),
                by_pop_src: BTreeMap::new(),
                by_caller: BTreeMap::new(),
            },
        }
    }

    fn open_log(&mut self, folder: &Path, wall: Duration, main_tid: u32) -> io::Result<String> {
        std::fs::create_dir_all(folder)?;
        let stamp = wall.as_secs();
        let mut suffix = 0u32;
        let (name, file) = loop {
            let name = if suffix == 0 {
                format!("sixm-spawnprobe-{stamp}.txt")
            } else {
                format!("sixm-spawnprobe-{stamp}-{suffix}.txt")
            };
            match File::create_new(folder.join(&name)) {
                Ok(file) => break (name, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && suffix < 999 => suffix += 1,
                Err(e) => return Err(e),
            }
        };
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let head = format!(
            "0 start unix_s={} build={} main_tid={main_tid} v=1\n",
            stamp,
            crate::update::BUILD
        );
        writer.write_all(head.as_bytes())?;
        self.bytes = head.len() as u64;
        self.file = Some(writer);
        self.file_name = Some(name.clone());
        self.stopped_reason = None;
        self.last_flush = Some(Instant::now());
        Ok(name)
    }

    fn write_row(&mut self, row: &str) {
        if self.stopped_reason.is_some() {
            return;
        }
        let Some(writer) = self.file.as_mut() else {
            return;
        };
        let next = self.bytes.saturating_add(row.len() as u64);
        if next > MOST_BYTES {
            let _ = writer.flush();
            self.file = None;
            self.stopped_reason = Some("size limit reached".into());
            return;
        }
        if let Err(e) = writer.write_all(row.as_bytes()) {
            self.file = None;
            self.stopped_reason = Some(format!("write failed: {e}"));
            return;
        }
        self.bytes = next;
    }

    fn maybe_flush(&mut self) {
        if self.last_flush.is_none_or(|at| at.elapsed() >= FLUSH_EVERY)
            && let Some(writer) = self.file.as_mut()
        {
            if let Err(e) = writer.flush() {
                self.file = None;
                self.stopped_reason = Some(format!("flush failed: {e}"));
            } else {
                self.last_flush = Some(Instant::now());
            }
        }
    }

    fn close_log(&mut self) {
        if let Some(mut writer) = self.file.take() {
            let _ = writer.flush();
        }
    }
}

static STATE: Mutex<ProbeState> = Mutex::new(ProbeState::new());

fn state() -> MutexGuard<'static, ProbeState> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn logs_dir() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("larp").join("logs"))
}

fn allocate_pages(base: usize) -> Result<StubPages, String> {
    // Allocate the control block on its own never-freed RW page.
    // SAFETY: Private zero-initialized RW page kept for the lifetime of the process.
    let data = unsafe { VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) };
    if data.is_null() {
        return Err("could not allocate control page".into());
    }
    let control = data as *const StubControl;
    // Allocate the executable stub page within rel32 reach of all 7 sites
    // (they span 0x75E9B0..0x3B5E050; centering at +0x2000000 keeps all 7 well within 2 GiB).
    let code_page = crate::entry_hook::page_near(base + 0x0200_0000)
        .ok_or_else(|| "no executable page near the title".to_owned())?;
    let mut slots = [0usize; Site::COUNT];
    for (i, spec) in SITES.iter().enumerate() {
        let slot = code_page + i * STUB_SLOT;
        let stub = build_site_stub(
            spec.site as u8,
            control as usize,
            &spec.expected[..spec.displaced],
            base + spec.rva + spec.displaced,
            spec.copy_stack_args,
        );
        // SAFETY: `slot` is inside our freshly allocated RWX page; `stub.len() <= STUB_SLOT`.
        unsafe {
            std::ptr::copy_nonoverlapping(stub.as_ptr(), slot as *mut u8, stub.len());
        }
        slots[i] = slot;
    }
    let mut old = 0u32;
    // SAFETY: Make the stub code page execute-read (W^X) and flush the instruction cache.
    unsafe {
        if VirtualProtect(code_page as *const _, 4096, PAGE_EXECUTE_READ, &mut old) == 0 {
            return Err("could not protect stub code page".into());
        }
        FlushInstructionCache(GetCurrentProcess(), code_page as *const _, Site::COUNT * STUB_SLOT);
    }
    crate::crash_place::register_code("spawn_probe", code_page, Site::COUNT * STUB_SLOT);
    Ok(StubPages {
        base,
        control,
        slots,
    })
}

fn replace_with_retries(at: usize, expected: &[u8], new: &[u8]) -> Result<(), crate::code_patch::Fault> {
    let mut last = None;
    for attempt in 0..PATCH_RETRIES {
        // SAFETY: `at` is verified title code with matching bytes; `code_patch::replace`
        // suspends peer threads and checks every peer RIP before writing.
        match unsafe { crate::code_patch::replace(at as *mut u8, expected, new) } {
            Ok(()) => return Ok(()),
            Err(f) if !f.written && attempt + 1 < PATCH_RETRIES => {
                last = Some(f);
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(f) => return Err(f),
        }
    }
    Err(last.unwrap())
}

fn drain_locked(s: &mut ProbeState) {
    let new_drops = RING.take_dropped();
    if new_drops > 0 {
        s.summary.dropped = s.summary.dropped.saturating_add(new_drops);
    }
    while let Some(rec) = RING.pop() {
        s.summary.ingest(&rec);
        let row = format_hit(&rec);
        s.write_row(&row);
    }
    s.maybe_flush();
}

/// Starts the probe: checks every target site against expected build bytes,
/// installs detours only where bytes match, and opens the log file.
fn enable(m: &Mod) -> Result<String, String> {
    if cfg!(test) {
        return Err("spawnprobe disabled in tests".into());
    }
    let mut s = state();
    if s.on {
        let hooked: Vec<Site> = s.installed.iter().map(|h| h.site).collect();
        return Ok(format!(
            "spawnprobe already on ({}/{} sites, file={})",
            hooked.len(),
            Site::COUNT,
            s.file_name.as_deref().unwrap_or("none")
        ));
    }
    let Some(base) = crate::pool::title_if_there() else {
        m.log("spawnprobe: title image not found or another build; nothing hooked");
        return Err("title image not found or unsupported build".into());
    };
    let image_size = pe_image_size(base);
    TITLE_BASE.store(base, Ordering::Release);
    TITLE_SIZE.store(image_size, Ordering::Release);

    if s.pages.as_ref().is_none_or(|p| p.base != base) {
        s.pages = Some(allocate_pages(base)?);
    }
    let pages = s.pages.as_ref().unwrap();
    let control = pages.control;
    let slots = pages.slots;

    // Drain any stale records from a previous session and reset running totals.
    while RING.pop().is_some() {}
    let _ = RING.take_dropped();
    s.summary = Summary::default();
    // SAFETY: `GetCurrentThreadId` and `GetTickCount64` are wait-free kernel32 reads.
    let main_tid = unsafe { GetCurrentThreadId() };
    s.summary.main_tid = main_tid;
    START_TICK_MS.store(unsafe { GetTickCount64() }, Ordering::Release);
    s.last_player = None;

    let folder = logs_dir().ok_or_else(|| "LOCALAPPDATA not set".to_owned())?;
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let file_name = s
        .open_log(&folder, wall, main_tid)
        .map_err(|e| format!("could not open log: {e}"))?;

    // Publish callbacks BEFORE patching any title entry points.
    // SAFETY: `control` points to our never-freed RW page.
    unsafe {
        (*control).on_enter.store(on_enter as *const () as usize, Ordering::SeqCst);
        (*control).on_exit.store(on_exit as *const () as usize, Ordering::SeqCst);
        (*control).active.store(1, Ordering::SeqCst);
    }

    let mut installed = Vec::new();
    let mut skipped = Vec::new();
    let prev_stuck = std::mem::take(&mut s.stuck_hooks);
    for (i, spec) in SITES.iter().enumerate() {
        let at = base + spec.rva;
        if let Some(prev) = prev_stuck.iter().find(|h| h.site == spec.site && h.at == at) {
            let mut now = vec![0u8; prev.jump.len()];
            if crate::pool::copy(at, &mut now) && now == prev.jump {
                s.write_row(&format!("0 hook site={} rva={:#x} status=ok note=reused\n", spec.site.name(), spec.rva));
                installed.push(InstalledHook {
                    site: prev.site,
                    at: prev.at,
                    original: prev.original.clone(),
                    jump: prev.jump.clone(),
                });
                continue;
            }
        }
        let mut got = vec![0u8; spec.expected.len()];
        if !crate::pool::copy(at, &mut got) {
            let msg = format!("spawnprobe: skipped {} at title+{:#x}: unreadable", spec.site.name(), spec.rva);
            m.log(&msg);
            s.write_row(&format!("0 hook site={} rva={:#x} status=skipped reason=unreadable\n", spec.site.name(), spec.rva));
            skipped.push(spec.site.name());
            continue;
        }
        if got != spec.expected {
            let msg = format!(
                "spawnprobe: skipped {} at title+{:#x}: bytes differ",
                spec.site.name(),
                spec.rva
            );
            m.log(&msg);
            s.write_row(&format!("0 hook site={} rva={:#x} status=skipped reason=mismatch\n", spec.site.name(), spec.rva));
            skipped.push(spec.site.name());
            continue;
        }
        let Some(jump) = crate::entry_hook::near_jump(at, slots[i], spec.displaced) else {
            let msg = format!("spawnprobe: skipped {} at title+{:#x}: stub out of rel32 reach", spec.site.name(), spec.rva);
            m.log(&msg);
            s.write_row(&format!("0 hook site={} rva={:#x} status=skipped reason=reach\n", spec.site.name(), spec.rva));
            skipped.push(spec.site.name());
            continue;
        };
        let original = spec.expected[..spec.displaced].to_vec();
        match replace_with_retries(at, &original, &jump) {
            Ok(()) => {
                s.write_row(&format!("0 hook site={} rva={:#x} status=ok\n", spec.site.name(), spec.rva));
                installed.push(InstalledHook {
                    site: spec.site,
                    at,
                    original,
                    jump,
                });
            }
            Err(fault) => {
                let msg = format!(
                    "spawnprobe: skipped {} at title+{:#x}: {} (written={})",
                    spec.site.name(),
                    spec.rva,
                    fault.reason,
                    fault.written
                );
                m.log(&msg);
                s.write_row(&format!("0 hook site={} rva={:#x} status=skipped reason=patch_failed\n", spec.site.name(), spec.rva));
                if fault.written {
                    // Track it so `off` / unload will restore the original bytes.
                    installed.push(InstalledHook {
                        site: spec.site,
                        at,
                        original,
                        jump,
                    });
                } else {
                    skipped.push(spec.site.name());
                }
            }
        }
    }

    if installed.is_empty() {
        // SAFETY: `control` points to our never-freed RW page.
        unsafe {
            (*control).active.store(0, Ordering::SeqCst);
            (*control).on_enter.store(0, Ordering::SeqCst);
            (*control).on_exit.store(0, Ordering::SeqCst);
        }
        s.close_log();
        return Err("no spawn probe sites could be hooked".into());
    }

    s.installed = installed;
    s.on = true;
    ACTIVE.store(true, Ordering::Release);
    s.maybe_flush();

    let summary = if skipped.is_empty() {
        format!(
            "spawnprobe on: hooked {}/{} sites, logging to {file_name}",
            s.installed.len(),
            Site::COUNT
        )
    } else {
        format!(
            "spawnprobe on: hooked {}/{} sites (skipped: {}), logging to {file_name}",
            s.installed.len(),
            Site::COUNT,
            skipped.join(", ")
        )
    };
    m.log(&summary);
    Ok(summary)
}

/// Disables callbacks, waits for `in_flight == 0`, restores all patched title
/// entry bytes, drains the ring, and flushes/closes the log file.
fn disable(m: Option<&Mod>) -> String {
    let mut s = state();
    ACTIVE.store(false, Ordering::Release);
    if !s.on && s.installed.is_empty() {
        return "spawnprobe already off".into();
    }

    // 1. Dekker shutdown: zero active and callback pointers with SeqCst before
    //    observing `in_flight`. Any thread that incremented `in_flight` before
    //    we cleared the pointers will be waited for; any thread arriving after
    //    will observe 0 and never enter `sixm.dll`.
    if let Some(pages) = s.pages.as_ref() {
        let control = pages.control;
        // SAFETY: `control` lives on a never-freed RW page.
        unsafe {
            (*control).active.store(0, Ordering::SeqCst);
            (*control).on_enter.swap(0, Ordering::SeqCst);
            (*control).on_exit.swap(0, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_millis(500);
            while (*control).in_flight.load(Ordering::SeqCst) != 0 && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let remaining = (*control).in_flight.load(Ordering::SeqCst);
            if remaining != 0
                && let Some(m) = m
            {
                m.log(&format!("spawnprobe: warning: {remaining} callback(s) still in flight after wait"));
            }
        }
    }

    // 2. Restore original entry bytes on every hooked site. Even if a site
    //    cannot be restored because a peer RIP is transiently inside its 5-6
    //    bytes, its jump still points into the never-freed stub page whose
    //    `active == 0` fast-path bypasses straight to the displaced prologue.
    let mut installed = std::mem::take(&mut s.installed);
    installed.extend(std::mem::take(&mut s.stuck_hooks));
    let mut restored = 0usize;
    let mut left_bypassed = 0usize;
    for h in installed {
        match replace_with_retries(h.at, &h.jump, &h.original) {
            Ok(()) => restored += 1,
            Err(fault) => {
                left_bypassed += 1;
                if let Some(m) = m {
                    m.log(&format!(
                        "spawnprobe: could not restore {} ({}); left on never-freed bypass stub",
                        h.site.name(),
                        fault.reason
                    ));
                }
                s.stuck_hooks.push(h);
            }
        }
    }

    // 3. Drain remaining records and close the log file.
    drain_locked(&mut s);
    // SAFETY: `GetTickCount64` is a wait-free kernel32 read.
    let now_ms = unsafe { GetTickCount64() }.saturating_sub(START_TICK_MS.load(Ordering::Relaxed));
    let stop_line = format!(
        "{now_ms} stop total={} refused={} dropped={}\n",
        s.summary.total_hits, s.summary.total_refused, s.summary.dropped
    );
    s.write_row(&stop_line);
    s.close_log();
    s.on = false;

    let msg = format!(
        "spawnprobe off: restored {restored} site(s){} hits={} refused={} dropped={}",
        if left_bypassed > 0 {
            format!(" ({left_bypassed} bypassed in never-freed stub)")
        } else {
            String::new()
        },
        s.summary.total_hits,
        s.summary.total_refused,
        s.summary.dropped
    );
    if let Some(m) = m {
        m.log(&msg);
    }
    msg
}

/// Game tick: drains the lock-free ring into the log file and logs the player's
/// position once a second. Cheap single atomic load when off.
pub fn tick(m: &Mod) {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let need_player = {
        let mut s = state();
        if !s.on {
            return;
        }
        drain_locked(&mut s);
        s.last_player.is_none_or(|at| at.elapsed() >= PLAYER_POS_EVERY)
    };
    if need_player {
        let pos = game::player_ped(m)
            .and_then(|p| game::coords(m, p))
            .map(|c| [c.x, c.y, c.z]);
        let mut s = state();
        if s.on {
            s.last_player = Some(Instant::now());
            if let Some(pos) = pos
                && pos.iter().all(|v| v.is_finite())
            {
                // SAFETY: `GetTickCount64` is a wait-free kernel32 read.
                let tick_ms = unsafe { GetTickCount64() }.saturating_sub(START_TICK_MS.load(Ordering::Relaxed));
                let row = format_player(tick_ms, pos);
                s.write_row(&row);
                s.maybe_flush();
            }
        }
    }
}

/// Called from `m.on_unload`: removes every detour cleanly and flushes the log.
pub fn stop(m: &Mod) {
    if ACTIVE.load(Ordering::Acquire) {
        let _ = disable(Some(m));
    } else {
        // Ensure any partially-installed hooks or open writers are still closed.
        let s = state();
        if !s.installed.is_empty() || s.file.is_some() {
            drop(s);
            let _ = disable(Some(m));
        }
    }
}

/// Console command handler: `spawnprobe on|off|report`.
pub fn command(m: &Mod, args: &[&str]) -> Result<String, String> {
    match args {
        ["on"] => enable(m),
        ["off"] => Ok(disable(Some(m))),
        ["report"] | [] => {
            let mut s = state();
            if s.on {
                drain_locked(&mut s);
            }
            let hooked: Vec<Site> = s.installed.iter().map(|h| h.site).collect();
            let text = s.summary.format_report(s.on, &hooked, s.file_name.as_deref());
            drop(s);
            for line in text.lines() {
                m.log(line);
            }
            Ok(text)
        }
        _ => Err("spawnprobe on|off|report".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, PAGE_EXECUTE_READWRITE, VirtualFree};

    #[test]
    fn site_specs_have_valid_position_independent_displaced_prefixes() {
        assert_eq!(SITES.len(), Site::COUNT);
        for (i, spec) in SITES.iter().enumerate() {
            assert_eq!(spec.site as usize, i);
            assert_eq!(spec.site.rva(), spec.rva);
            assert!(spec.displaced >= 5 && spec.displaced <= spec.expected.len());
            // Verify displaced prefix consists solely of pushes and/or `sub rsp, imm8`.
            let m = &spec.expected[..spec.displaced];
            let mut off = 0;
            while off < m.len() {
                match m[off] {
                    0x50..=0x57 => off += 1,
                    0x41 if m.get(off + 1).is_some_and(|b| (0x50..=0x57).contains(b)) => off += 2,
                    0x48 if m.get(off + 1..off + 3) == Some(&[0x83, 0xEC]) && off + 4 <= m.len() => off += 4,
                    other => panic!("unexpected displaced opcode {other:#x} at {off} in {}", spec.site.name()),
                }
            }
            assert_eq!(off, spec.displaced, "cut mid-instruction in {}", spec.site.name());
        }
        // Only PedCreate (0xC4FF40) takes 5th/6th stack arguments.
        assert!(SITES[Site::PedCreate as usize].copy_stack_args);
        for spec in &SITES {
            if spec.site != Site::PedCreate {
                assert!(!spec.copy_stack_args);
            }
        }
    }

    #[test]
    fn decode_entity_pos_matches_4dc3790_formula() {
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&1.5f32.to_le_bytes());
        raw[4..8].copy_from_slice(&(-2.25f32).to_le_bytes());
        raw[8..12].copy_from_slice(&42.0f32.to_le_bytes());
        raw[12..14].copy_from_slice(&10i16.to_le_bytes());
        raw[14..16].copy_from_slice(&(-3i16).to_le_bytes());
        let pos = decode_entity_pos(&raw).unwrap();
        assert_eq!(pos, [321.5, -98.25, 42.0]);

        // Non-finite component is rejected.
        raw[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(decode_entity_pos(&raw), None);
    }

    #[test]
    fn finalize_return_and_record_formatting_cover_all_fields() {
        let mut veh = RawRecord {
            tick_ms: 1234,
            caller_rva: 0x310_BB08,
            direct_rva: VEH_WRAP_100_RET,
            tid: 4444,
            model: 0x123,
            pop_type: 5,
            extra_tag: 0x0A,
            ret_val: 0,
            pos: [10.5, -20.25, 3.0],
            site: Site::VehCreate as u8,
            source_tag: 9,
            flags: FLAG_HAS_MODEL
                | FLAG_HAS_POP
                | FLAG_HAS_SRC
                | FLAG_HAS_TAG
                | FLAG_HAS_POS
                | FLAG_CALLER_IN_TITLE
                | FLAG_HAS_VIA,
            _pad: 0,
            _pad2: 0,
        };
        finalize_return(&mut veh, 0xFFFF_FFFF);
        assert_ne!(veh.flags & FLAG_REFUSED, 0);
        assert_eq!(veh.ret_val, -1);
        assert_eq!(
            format_hit(&veh),
            "1234 hit site=veh_create tid=4444 caller=0x310bb08 via=0x792138 ret=-1 refused=1 model=0x123 pop=5 src=0x9 tag=0xa pos=10.50,-20.25,3.00\n"
        );

        let mut cg = RawRecord {
            tick_ms: 2000,
            caller_rva: 0,
            direct_rva: 0,
            tid: 100,
            model: 0x42,
            pop_type: 0,
            extra_tag: 1,
            ret_val: 0,
            pos: [0.0; 3],
            site: Site::CarGen as u8,
            source_tag: 0,
            flags: FLAG_HAS_MODEL | FLAG_HAS_TAG,
            _pad: 0,
            _pad2: 0,
        };
        // High garbage bits in RAX must not fool AL==0 refusal check for CarGen.
        finalize_return(&mut cg, 0x1234_5600);
        assert_eq!(cg.ret_val, 0);
        assert_ne!(cg.flags & FLAG_REFUSED, 0);
        assert_eq!(
            format_hit(&cg),
            "2000 hit site=car_gen tid=100 caller=ext ret=0 refused=1 model=0x42 pop=- src=- tag=0x1 pos=-\n"
        );

        let mut cg_ok = cg;
        cg_ok.flags &= !FLAG_REFUSED;
        finalize_return(&mut cg_ok, 0xFFFF_FF01);
        assert_eq!(cg_ok.ret_val, 1);
        assert_eq!(cg_ok.flags & FLAG_REFUSED, 0);

        assert_eq!(format_player(5000, [1.25, -2.5, 30.0]), "5000 player pos=1.25,-2.50,30.00\n");
    }

    #[test]
    fn summary_aggregates_sites_threads_pop_src_and_callers() {
        let mut s = Summary::default();
        s.main_tid = 10;
        let mut r1 = RawRecord {
            tid: 10,
            caller_rva: 0x310_BB08,
            pop_type: 5,
            source_tag: 9,
            site: Site::VehCreate as u8,
            flags: FLAG_HAS_POP | FLAG_HAS_SRC | FLAG_CALLER_IN_TITLE,
            ..Default::default()
        };
        finalize_return(&mut r1, 7);
        s.ingest(&r1);

        let mut r2 = r1;
        r2.tid = 20;
        finalize_return(&mut r2, u64::MAX);
        s.ingest(&r2);

        let mut r3 = RawRecord {
            tid: 10,
            caller_rva: 0x3B5_E54C,
            pop_type: 5,
            source_tag: 7,
            site: Site::PedCreate as u8,
            flags: FLAG_HAS_POP | FLAG_HAS_SRC | FLAG_CALLER_IN_TITLE,
            ..Default::default()
        };
        finalize_return(&mut r3, 42);
        s.ingest(&r3);

        assert_eq!(s.total_hits, 3);
        assert_eq!(s.total_refused, 1);
        assert_eq!(s.by_site[&Site::VehCreate], Counts { hits: 2, refused: 1 });
        assert_eq!(s.by_site[&Site::PedCreate], Counts { hits: 1, refused: 0 });
        assert_eq!(s.by_tid[&10], (2, (1 << Site::VehCreate as u8) | (1 << Site::PedCreate as u8)));
        assert_eq!(s.by_tid[&20], (1, 1 << Site::VehCreate as u8));
        assert_eq!(s.by_pop_src[&(Site::VehCreate, Some(5), Some(9))], Counts { hits: 2, refused: 1 });
        assert_eq!(s.by_caller[&(Site::VehCreate, Some(0x310_BB08))], Counts { hits: 2, refused: 1 });

        let report = s.format_report(true, &[Site::VehCreate, Site::PedCreate], Some("sixm-spawnprobe-1.txt"));
        assert!(report.contains("spawnprobe on: hooked=2/7 hits=3 refused=1 dropped=0 file=sixm-spawnprobe-1.txt"));
        assert!(report.contains("10*=2(m=05)"));
        assert!(report.contains("veh_create(5,0x9)=2(ref=1)"));
        assert!(report.contains("veh_create@0x310bb08=2(ref=1)"));
    }

    #[test]
    fn lock_free_ring_preserves_order_drops_when_full_and_handles_concurrent_producers() {
        let ring = Ring::<8>::new();
        for i in 0..8u32 {
            let mut r = RawRecord::default();
            r.model = i;
            assert!(ring.push(r));
        }
        // 9th push drops without blocking.
        let mut extra = RawRecord::default();
        extra.model = 99;
        assert!(!ring.push(extra));
        assert_eq!(ring.dropped(), 1);

        // Drain 4, push 4 more (wraparound), drain all 8.
        for i in 0..4u32 {
            assert_eq!(ring.pop().unwrap().model, i);
        }
        for i in 10..14u32 {
            let mut r = RawRecord::default();
            r.model = i;
            assert!(ring.push(r));
        }
        let got: Vec<u32> = std::iter::from_fn(|| ring.pop().map(|r| r.model)).collect();
        assert_eq!(got, vec![4, 5, 6, 7, 10, 11, 12, 13]);
        assert_eq!(ring.take_dropped(), 1);
        assert_eq!(ring.dropped(), 0);

        // Multi-threaded MPSC stress test: 4 producers * 500 records into a 64-slot ring.
        let shared = Arc::new(Ring::<64>::new());
        let done = Arc::new(AtomicBool::new(false));
        let mut handles = Vec::new();
        for t in 0..4u32 {
            let r = Arc::clone(&shared);
            handles.push(std::thread::spawn(move || {
                let mut pushed = 0u64;
                for seq in 0..500u32 {
                    let mut rec = RawRecord::default();
                    rec.tid = t;
                    rec.model = seq;
                    if r.push(rec) {
                        pushed += 1;
                    }
                    if seq % 16 == 0 {
                        std::thread::yield_now();
                    }
                }
                pushed
            }));
        }
        let consumer_ring = Arc::clone(&shared);
        let consumer_done = Arc::clone(&done);
        let consumer = std::thread::spawn(move || {
            let mut seen = 0u64;
            let mut last = [None::<u32>; 4];
            loop {
                if let Some(rec) = consumer_ring.pop() {
                    let t = rec.tid as usize;
                    assert!(t < 4);
                    if let Some(prev) = last[t] {
                        assert!(rec.model > prev, "out of order on thread {t}: {} <= {prev}", rec.model);
                    }
                    last[t] = Some(rec.model);
                    seen += 1;
                } else if consumer_done.load(Ordering::Acquire) {
                    while let Some(rec) = consumer_ring.pop() {
                        let t = rec.tid as usize;
                        if let Some(prev) = last[t] {
                            assert!(rec.model > prev);
                        }
                        last[t] = Some(rec.model);
                        seen += 1;
                    }
                    break;
                } else {
                    std::thread::yield_now();
                }
            }
            seen
        });
        let total_pushed: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        done.store(true, Ordering::Release);
        let total_popped = consumer.join().unwrap();
        assert_eq!(total_popped, total_pushed);
        assert_eq!(total_pushed + shared.dropped(), 4 * 500);
    }

    #[test]
    fn generated_x64_stub_preserves_6_args_captures_return_and_bypasses_when_off() {
        static EVENTS: Mutex<Vec<(u32, CallCtx, i64)>> = Mutex::new(Vec::new());

        unsafe extern "C" fn test_enter(site_idx: u32, ctx: *const CallCtx, out: *mut RawRecord) {
            let ctx = unsafe { *ctx };
            let mut rec = RawRecord::default();
            rec.site = site_idx as u8;
            rec.caller_rva = ctx.rcx;
            rec.direct_rva = ctx.rdx;
            rec.model = ctx.r8 as u32;
            rec.pop_type = ctx.r9 as u32;
            rec.tick_ms = ctx.ret_addr;
            unsafe { out.write(rec) };
        }

        unsafe extern "C" fn test_exit(rec_ptr: *mut RawRecord, raw_rax: u64) {
            let rec = unsafe { rec_ptr.read() };
            let ctx = CallCtx {
                rcx: rec.caller_rva,
                rdx: rec.direct_rva,
                r8: rec.model as u64,
                r9: rec.pop_type as u64,
                ret_addr: rec.tick_ms,
                entry_rsp: 0,
            };
            EVENTS.lock().unwrap().push((rec.site as u32, ctx, raw_rax as i64));
        }

        // Build a synthetic 6-argument Win64 function in RWX memory whose prologue matches
        // PedCreate (`push r15; push r14; push r13; sub rsp, 0x20`):
        // returns rcx + rdx*10 + r8*100 + r9*1000 + arg5*10000 + arg6*100000.
        // At entry: [rsp+0x28]=arg5, [rsp+0x30]=arg6.
        // After 3 pushes (0x18) + sub rsp, 0x20 (0x20) = 0x38:
        //   arg5 = [rsp + 0x60], arg6 = [rsp + 0x68].
        let displaced = [0x41u8, 0x57, 0x41, 0x56, 0x41, 0x55]; // push r15; push r14; push r13
        let mut func_code = displaced.to_vec();
        func_code.extend_from_slice(&[
            0x48, 0x83, 0xEC, 0x20, // sub rsp, 0x20
            0x48, 0x89, 0xC8, // mov rax, rcx
            0x48, 0x6B, 0xD2, 10, // imul rdx, rdx, 10
            0x48, 0x01, 0xD0, // add rax, rdx
            0x4D, 0x6B, 0xC0, 100, // imul r8, r8, 100
            0x4C, 0x01, 0xC0, // add rax, r8
            0x4D, 0x69, 0xC9, 0xE8, 0x03, 0x00, 0x00, // imul r9, r9, 1000
            0x4C, 0x01, 0xC8, // add rax, r9
            0x4C, 0x8B, 0x54, 0x24, 0x60, // mov r10, [rsp+0x60] (arg5)
            0x4D, 0x69, 0xD2, 0x10, 0x27, 0x00, 0x00, // imul r10, r10, 10000
            0x4C, 0x01, 0xD0, // add rax, r10
            0x4C, 0x8B, 0x5C, 0x24, 0x68, // mov r11, [rsp+0x68] (arg6)
            0x4D, 0x69, 0xDB, 0xA0, 0x86, 0x01, 0x00, // imul r11, r11, 100000
            0x4C, 0x01, 0xD8, // add rax, r11
            0x48, 0x83, 0xC4, 0x20, // add rsp, 0x20
            0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, // pop r13; pop r14; pop r15
            0xC3, // ret
        ]);

        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert!(mem != 0);
            let func_addr = mem;
            let stub_addr = mem + 0x200;
            let ctrl_ptr = (mem + 0x1000) as *const StubControl;

            std::ptr::copy_nonoverlapping(func_code.as_ptr(), func_addr as *mut u8, func_code.len());
            let stub = build_site_stub(
                Site::PedCreate as u8,
                ctrl_ptr as usize,
                &displaced,
                func_addr + displaced.len(),
                true,
            );
            std::ptr::copy_nonoverlapping(stub.as_ptr(), stub_addr as *mut u8, stub.len());

            // Patch func entry with jmp rel32 to stub.
            let jmp = crate::entry_hook::near_jump(func_addr, stub_addr, displaced.len()).unwrap();
            std::ptr::copy_nonoverlapping(jmp.as_ptr(), func_addr as *mut u8, jmp.len());
            FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

            let f: extern "system" fn(u64, u64, u64, u64, u64, u64) -> i64 = std::mem::transmute(func_addr);

            // 1. Active = 0 -> fast bypass, no callback, exact result.
            EVENTS.lock().unwrap().clear();
            assert_eq!(f(1, 2, 3, 4, 5, 6), 654321);
            assert!(EVENTS.lock().unwrap().is_empty());
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);

            // 2. Active = 1 -> captures args, return addr, and return value; preserves all 6 args.
            (*ctrl_ptr).on_enter.store(test_enter as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).on_exit.store(test_exit as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).active.store(1, Ordering::SeqCst);

            assert_eq!(f(2, 3, 4, 5, 6, 7), 765432);
            assert_eq!(f(0, 0, 0, 0, 0, 0), 0);
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);

            let ev = EVENTS.lock().unwrap().clone();
            assert_eq!(ev.len(), 2);
            assert_eq!(ev[0].0, Site::PedCreate as u32);
            assert_eq!((ev[0].1.rcx, ev[0].1.rdx, ev[0].1.r8, ev[0].1.r9), (2, 3, 4, 5));
            assert_ne!(ev[0].1.ret_addr, 0);
            assert_eq!(ev[0].2, 765432);
            assert_eq!(ev[1].2, 0);

            // 3. Callbacks cleared while active=1 -> still safe, skips DLL callbacks, in_flight returns to 0.
            (*ctrl_ptr).on_enter.store(0, Ordering::SeqCst);
            (*ctrl_ptr).on_exit.store(0, Ordering::SeqCst);
            assert_eq!(f(9, 8, 7, 6, 5, 4), 456789);
            assert_eq!(EVENTS.lock().unwrap().len(), 2);
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);

            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn on_enter_reads_all_seven_sites_defensively_and_unwraps_veh_wrappers() {
        // Use a synthetic title base/size range so `addr_to_rva` resolves cleanly.
        let fake_base: usize = 0x1_4000_0000;
        let fake_size: usize = 0x0B00_0000;
        let prev_base = TITLE_BASE.swap(fake_base, Ordering::SeqCst);
        let prev_size = TITLE_SIZE.swap(fake_size, Ordering::SeqCst);

        // 1. Bad pointers (null, low, unmapped) never fault and leave flags unset.
        for site_idx in 0..Site::COUNT as u32 {
            for bad in [0u64, 0x100, 0x7FFF_FFFF_FFFF] {
                let ctx = CallCtx {
                    rcx: bad,
                    rdx: 1,
                    r8: bad,
                    r9: bad,
                    ret_addr: (fake_base + 0x1234) as u64,
                    entry_rsp: bad,
                };
                let mut rec = RawRecord::default();
                unsafe { on_enter(site_idx, &ctx, &mut rec) };
                assert_eq!(rec.site, site_idx as u8);
                assert_eq!(rec.flags & FLAG_HAS_POS, 0);
                assert_ne!(rec.flags & FLAG_CALLER_IN_TITLE, 0);
            }
        }

        // 2. VehCreate: verify u8 source_tag (+0x6E0) ignores garbage in +0x6E1..+0x6E3
        //    and unwraps 0x792100 (0x792138) -> 0x7920B0 (0x7920E8) -> outer caller.
        let mut veh_req = vec![0u8; 0x700];
        veh_req[0x630..0x634].copy_from_slice(&0x1234u32.to_le_bytes());
        veh_req[0x634..0x638].copy_from_slice(&0x0Au32.to_le_bytes());
        veh_req[0x638..0x63C].copy_from_slice(&5u32.to_le_bytes());
        veh_req[0x680..0x684].copy_from_slice(&10.0f32.to_le_bytes());
        veh_req[0x684..0x688].copy_from_slice(&20.0f32.to_le_bytes());
        veh_req[0x688..0x68C].copy_from_slice(&30.0f32.to_le_bytes());
        veh_req[0x6E0] = 9;
        veh_req[0x6E1] = 0xDE;
        veh_req[0x6E2] = 0xAD;
        veh_req[0x6E3] = 0xBE;
        let mut fake_stack = [0u64; 0x40];
        fake_stack[0] = fake_base as u64 + VEH_WRAP_100_RET;
        fake_stack[VEH_WRAP_FRAME_STRIDE / 8] = fake_base as u64 + VEH_WRAP_0B0_RET;
        fake_stack[(VEH_WRAP_FRAME_STRIDE * 2) / 8] = fake_base as u64 + 0x310_BB08;
        let ctx = CallCtx {
            r8: veh_req.as_ptr() as u64,
            ret_addr: fake_stack[0],
            entry_rsp: fake_stack.as_ptr() as u64,
            ..Default::default()
        };
        let mut rec = RawRecord::default();
        unsafe { on_enter(Site::VehCreate as u32, &ctx, &mut rec) };
        assert_eq!(rec.model, 0x1234);
        assert_eq!(rec.extra_tag, 0x0A);
        assert_eq!(rec.pop_type, 5);
        assert_eq!(rec.source_tag, 9);
        assert_eq!(rec.pos, [10.0, 20.0, 30.0]);
        assert_eq!(rec.caller_rva, 0x310_BB08);
        assert_eq!(rec.direct_rva, VEH_WRAP_100_RET);
        assert_ne!(rec.flags & FLAG_HAS_VIA, 0);

        // 3. PedCreate & PedReqWrap: verify u8 source_tag (+0x08) ignores upper bytes.
        let mut ped_req = vec![0u8; 0x60];
        ped_req[0x04..0x08].copy_from_slice(&5u32.to_le_bytes());
        ped_req[0x08] = 0x1A;
        ped_req[0x09] = 0xFF;
        ped_req[0x0A] = 0xEE;
        ped_req[0x0C..0x10].copy_from_slice(&0x555u32.to_le_bytes());
        ped_req[0x40..0x44].copy_from_slice(&(-5.0f32).to_le_bytes());
        ped_req[0x44..0x48].copy_from_slice(&15.0f32.to_le_bytes());
        ped_req[0x48..0x4C].copy_from_slice(&2.5f32.to_le_bytes());
        for (site, use_r9) in [(Site::PedCreate, true), (Site::PedReqWrap, false)] {
            let ctx = CallCtx {
                rcx: if use_r9 { 0 } else { ped_req.as_ptr() as u64 },
                r9: if use_r9 { ped_req.as_ptr() as u64 } else { 0 },
                ret_addr: fake_base as u64 + 0x3B5_E54C,
                ..Default::default()
            };
            let mut rec = RawRecord::default();
            unsafe { on_enter(site as u32, &ctx, &mut rec) };
            assert_eq!(rec.pop_type, 5);
            assert_eq!(rec.source_tag, 0x1A);
            assert_eq!(rec.model, 0x555);
            assert_eq!(rec.pos, [-5.0, 15.0, 2.5]);
        }

        // 4. TrafficOcc: dereferences [rcx] vehicle ptr, decodes +0x70 pos and +0xE8 origin bits.
        let mut veh_ent = vec![0u8; 0x100];
        veh_ent[0x70..0x74].copy_from_slice(&4.0f32.to_le_bytes());
        veh_ent[0x74..0x78].copy_from_slice(&6.0f32.to_le_bytes());
        veh_ent[0x78..0x7C].copy_from_slice(&8.0f32.to_le_bytes());
        veh_ent[0x7C..0x7E].copy_from_slice(&2i16.to_le_bytes());
        veh_ent[0x7E..0x80].copy_from_slice(&(-1i16).to_le_bytes());
        veh_ent[0xE8..0xEC].copy_from_slice(&(5u32 << 18).to_le_bytes());
        let mut occ = vec![0u8; 0x20];
        occ[0x00..0x08].copy_from_slice(&(veh_ent.as_ptr() as u64).to_le_bytes());
        occ[0x08..0x0C].copy_from_slice(&0u32.to_le_bytes()); // driver seat
        occ[0x10..0x14].copy_from_slice(&0x3F_FFFFu32.to_le_bytes());
        let ctx = CallCtx {
            rcx: occ.as_ptr() as u64,
            ret_addr: fake_base as u64 + 0xFA_26B6,
            ..Default::default()
        };
        let mut rec = RawRecord::default();
        unsafe { on_enter(Site::TrafficOcc as u32, &ctx, &mut rec) };
        assert_eq!(rec.extra_tag, 0);
        assert_eq!(rec.model, 0x3F_FFFF);
        assert_eq!(rec.pop_type, 5);
        assert_eq!(rec.pos, [68.0, -26.0, 8.0]);

        TITLE_BASE.store(prev_base, Ordering::SeqCst);
        TITLE_SIZE.store(prev_size, Ordering::SeqCst);
    }

    #[test]
    fn nested_hooked_stubs_keep_independent_frames_and_return_values() {
        static LOG: Mutex<Vec<(u32, i32)>> = Mutex::new(Vec::new());

        unsafe extern "C" fn nest_enter(site_idx: u32, _ctx: *const CallCtx, out: *mut RawRecord) {
            let mut rec = RawRecord::default();
            rec.site = site_idx as u8;
            unsafe { out.write(rec) };
        }

        unsafe extern "C" fn nest_exit(rec_ptr: *mut RawRecord, raw_rax: u64) {
            let rec = unsafe { rec_ptr.read() };
            LOG.lock().unwrap().push((rec.site as u32, raw_rax as i32));
        }

        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert!(mem != 0);
            let outer_addr = mem;
            let inner_addr = mem + 0x100;
            let outer_stub_addr = mem + 0x400;
            let inner_stub_addr = mem + 0x600;
            let ctrl_ptr = (mem + 0x1000) as *const StubControl;

            // Inner (5-byte displaced `push rsi; sub rsp, 0x20`): returns ecx + 10.
            let inner_disp = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
            let mut inner_code = inner_disp.to_vec();
            inner_code.extend_from_slice(&[
                0x8D, 0x41, 10, // lea eax, [rcx + 10]
                0x48, 0x83, 0xC4, 0x20, // add rsp, 0x20
                0x5E, // pop rsi
                0xC3, // ret
            ]);
            std::ptr::copy_nonoverlapping(inner_code.as_ptr(), inner_addr as *mut u8, inner_code.len());

            // Outer (5-byte displaced `push rsi; sub rsp, 0x20`): calls inner(ecx * 2), returns result + 1.
            let outer_disp = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
            let mut outer_code = outer_disp.to_vec();
            outer_code.extend_from_slice(&[0x01, 0xC9]); // add ecx, ecx
            let call_site = outer_addr + outer_code.len();
            let rel = i32::try_from(inner_addr as isize - (call_site as isize + 5)).unwrap();
            outer_code.push(0xE8);
            outer_code.extend_from_slice(&rel.to_le_bytes());
            outer_code.extend_from_slice(&[
                0xFF, 0xC0, // inc eax
                0x48, 0x83, 0xC4, 0x20, // add rsp, 0x20
                0x5E, // pop rsi
                0xC3, // ret
            ]);
            std::ptr::copy_nonoverlapping(outer_code.as_ptr(), outer_addr as *mut u8, outer_code.len());

            let outer_stub = build_site_stub(Site::AmbientPed as u8, ctrl_ptr as usize, &outer_disp, outer_addr + outer_disp.len(), false);
            let inner_stub = build_site_stub(Site::PedCreate as u8, ctrl_ptr as usize, &inner_disp, inner_addr + inner_disp.len(), false);
            std::ptr::copy_nonoverlapping(outer_stub.as_ptr(), outer_stub_addr as *mut u8, outer_stub.len());
            std::ptr::copy_nonoverlapping(inner_stub.as_ptr(), inner_stub_addr as *mut u8, inner_stub.len());

            let j_out = crate::entry_hook::near_jump(outer_addr, outer_stub_addr, outer_disp.len()).unwrap();
            let j_in = crate::entry_hook::near_jump(inner_addr, inner_stub_addr, inner_disp.len()).unwrap();
            std::ptr::copy_nonoverlapping(j_out.as_ptr(), outer_addr as *mut u8, j_out.len());
            std::ptr::copy_nonoverlapping(j_in.as_ptr(), inner_addr as *mut u8, j_in.len());
            FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

            (*ctrl_ptr).on_enter.store(nest_enter as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).on_exit.store(nest_exit as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).active.store(1, Ordering::SeqCst);

            LOG.lock().unwrap().clear();
            let outer_fn: extern "system" fn(u32) -> i32 = std::mem::transmute(outer_addr);
            // inner(7 * 2) = 24; outer returns 25.
            assert_eq!(outer_fn(7), 25);
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);
            assert_eq!(
                *LOG.lock().unwrap(),
                vec![(Site::PedCreate as u32, 24), (Site::AmbientPed as u32, 25)]
            );

            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
    }
}
