//! Read-only diagnostic probe for candidate ambient vehicle and pedestrian
//! creation sites. Off by default; installs nothing until `spawnprobe on`.
//!
//! Each hooked entry jumps (`jmp rel32`) to a small wrapper in a never-freed
//! executable allocation near the title image, with Windows x64 unwind data
//! registered via `RtlAddFunctionTable`. Two stub forms are used:
//!
//! - **Call-wrapped** (leaf creators and refusal gates whose return value
//!   answers whether the game refused the spawn, and whose argument count and
//!   stack arguments are verified in disassembly): saves GPRs and `XMM0-XMM5`,
//!   increments a process-lifetime `in_flight` counter before reading the
//!   `on_enter` callback pointer (Dekker ordering with shutdown), captures
//!   fields defensively into a stack `RawRecord`, releases `in_flight`,
//!   restores GPRs/`XMM0-XMM5` (and forwards verified stack arguments where
//!   needed), calls the original through the displaced prologue, saves
//!   `RAX`/`XMM0`, calls `on_exit` under the same `in_flight` gate to record
//!   the return value and push into the lock-free ring, then restores
//!   `RAX`/`XMM0` and returns.
//! - **Tail-jump** (outer wrappers whose downstream leaf creator is already
//!   hooked, so the wrapper's return value is not needed): saves GPRs and
//!   `XMM0-XMM5`, runs `on_enter_tail` under the `in_flight` gate to push a
//!   `ret=?` record into the ring, restores GPRs/`XMM0-XMM5`, tears down its
//!   own stack frame completely, and jumps straight to the displaced prologue.
//!   No stub frame remains on the stack while the hooked game function runs.
//!
//! Because callbacks never lock, allocate, or call game code, and return
//! addresses stay inside the never-freed stub allocation rather than
//! `sixm.dll`, `spawnprobe off` and DLL unload can drain `in_flight` to zero
//! (pinning the DLL on unload if an upper bound were ever exceeded) and
//! restore the original entry bytes safely.

use std::cell::UnsafeCell;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::mem::offset_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use larp_mod_api::{Mod, game};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlAddFunctionTable,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThreadId, GetCurrentThreadStackLimits,
};

/// Bounded MPSC ring capacity (power of two), lazily allocated on first `on`.
const RING_CAP: usize = 8192;
/// Maximum ring records drained on a single game tick (drains fully on off/report).
const DRAIN_PER_TICK: usize = 512;
/// Size of one site's code slot inside the never-freed stub allocation.
const STUB_SLOT: usize = 512;
/// Total size of the never-freed executable stub allocation (2 pages: 10 * 512
/// bytes of stub slots = 5120 bytes, plus UNWIND_INFO and RUNTIME_FUNCTION table).
const STUB_ALLOC_BYTES: usize = 2 * 4096;
/// Maximum bytes written to a single probe log file.
const MOST_BYTES: u64 = 128 * 1024 * 1024;
/// Flush interval for the buffered log writer.
const FLUSH_EVERY: Duration = Duration::from_secs(1);
/// Interval for logging the local player's world position.
const PLAYER_POS_EVERY: Duration = Duration::from_secs(1);
/// Maximum retries when `code_patch::replace` encounters a peer RIP inside the
/// patch window.
const PATCH_RETRIES: usize = 5;
/// Wait bound for `in_flight == 0` during normal `spawnprobe off`.
const DISABLE_WAIT: Duration = Duration::from_secs(2);
/// Generous upper bound for `in_flight == 0` during DLL unload before pinning
/// the DLL so it is never freed under a running callback.
const UNLOAD_WAIT: Duration = Duration::from_secs(10);
/// Magic stamp in `StubControl` so a hot-reloaded `sixm.dll` can recognise
/// stubs left behind by a previous instance.
const STUB_CONTROL_MAGIC: u64 = 0x5350_574E_5052_4234; // "SPWNPRB4"
/// Semantic ABI version mixed into `ABI_LAYOUT_HASH` alongside struct sizes and
/// field offsets. Bump when changing the meaning of fields or flags even if
/// sizes and offsets stay the same.
const ABI_LAYOUT_VERSION: u64 = 2;

/// Return action codes from `on_enter` to a call-wrapped stub.
const ACTION_ALLOW_WITH_EXIT: u64 = 0;
const ACTION_ALLOW_NO_EXIT: u64 = 1;
const ACTION_REFUSE: u64 = 2;

/// Stub stack frame sizes (`frame % 16 == 8` so `RSP` is 16-byte aligned after
/// `sub rsp, frame`, given Win64 entry `RSP % 16 == 8`).
const CALL_FRAME_SIZE: u16 = 0x138;
const TAIL_FRAME_SIZE: u16 = 0xB8;
/// Length of `sub rsp, imm32` (`48 81 EC <u32>`).
const SUB_RSP_LEN: u8 = 7;

/// Wrapper functions forwarding into `VehCreate` (`title+0x792150`).
/// Disassembly of build `b99f876b74d4a77f` (`game_scarlett_master.exe` 1.0.2.1):
/// - `title+0x7920B0..0x7920F1` (.pdata: 0 pushes, `ALLOC_LARGE 0x88`):
///   `sub rsp, 0x88`, copies three 32-byte value args via `vmovups ymm0` to
///   `[rsp+0x60]`, `[rsp+0x40]`, `[rsp+0x20]`, `vzeroupper`, `call 0x792100`,
///   `nop` (at `+0x38` = `0x7920E8`), `add rsp, 0x88`, `ret`.
/// - `title+0x792100..0x792141` (.pdata: 0 pushes, `ALLOC_LARGE 0x88`):
///   byte-for-byte identical, calling `0x792150` with return address `0x792138`.
const VEH_WRAP_0B0_RVA: usize = 0x0079_20B0;
const VEH_WRAP_100_RVA: usize = 0x0079_2100;
const VEH_WRAP_100_RET: u64 = 0x79_2138;
const VEH_WRAP_0B0_RET: u64 = 0x79_20E8;
const VEH_WRAP_FRAME_STRIDE: usize = 0x90; // 0x88 local alloc + 8-byte return address
const VEH_WRAP_EXPECTED: [u8; 65] = [
    0x48, 0x81, 0xEC, 0x88, 0x00, 0x00, 0x00, // sub rsp, 0x88
    0xC4, 0xC1, 0x7C, 0x10, 0x01, // vmovups ymm0, [r9]
    0x4C, 0x8D, 0x4C, 0x24, 0x60, // lea r9, [rsp+0x60]
    0xC4, 0xC1, 0x7C, 0x11, 0x01, // vmovups [r9], ymm0
    0xC5, 0xFC, 0x10, 0x02, // vmovups ymm0, [rdx]
    0x48, 0x8D, 0x54, 0x24, 0x40, // lea rdx, [rsp+0x40]
    0xC5, 0xFC, 0x11, 0x02, // vmovups [rdx], ymm0
    0xC5, 0xFC, 0x10, 0x01, // vmovups ymm0, [rcx]
    0x48, 0x8D, 0x4C, 0x24, 0x20, // lea rcx, [rsp+0x20]
    0xC5, 0xFC, 0x11, 0x01, // vmovups [rcx], ymm0
    0xC5, 0xF8, 0x77, // vzeroupper
    0xE8, 0x18, 0x00, 0x00, 0x00, // call +0x18
    0x90, // nop (return address)
    0x48, 0x81, 0xC4, 0x88, 0x00, 0x00, 0x00, // add rsp, 0x88
    0xC3, // ret
];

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
    BatchVeh = 7,
    BatchPed = 8,
    TrafficPred = 9,
}

impl Site {
    pub(crate) const COUNT: usize = 10;

    pub(crate) const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::VehCreate),
            1 => Some(Self::CarGen),
            2 => Some(Self::PedCreate),
            3 => Some(Self::AmbientPed),
            4 => Some(Self::PedReqWrap),
            5 => Some(Self::PedDesc),
            6 => Some(Self::TrafficOcc),
            7 => Some(Self::BatchVeh),
            8 => Some(Self::BatchPed),
            9 => Some(Self::TrafficPred),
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
            Self::BatchVeh => "batch_veh",
            Self::BatchPed => "batch_ped",
            Self::TrafficPred => "traffic_pred",
        }
    }

    pub(crate) const fn rva(self) -> usize {
        SITES[self as usize].rva
    }

    pub(crate) const fn stub_kind(self) -> StubKind {
        SITES[self as usize].stub_kind
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReturnKind {
    /// 32-bit handle/index in `EAX`; `-1` (`0xFFFF_FFFF`) means refused.
    I32NegOneRefused,
    /// Boolean in `AL`; `0` means refused.
    BoolAlZeroRefused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StubKind {
    /// Calls the displaced original inside a framed stub to capture the return
    /// value, forwarding `stack_args` (0 or 2) Win64 stack arguments. When
    /// `can_refuse` is true, `on_enter` returning `ACTION_REFUSE` short-circuits
    /// the original and returns the site's native failure value (`-1` or `AL=0`).
    Call {
        stack_args: u8,
        ret: ReturnKind,
        can_refuse: bool,
    },
    /// Runs `on_enter_tail`, tears down its frame, and tail-jumps to the
    /// displaced original (`ret=?`). Needs no argument forwarding and keeps no
    /// stub frame during the original call.
    TailJump,
}

struct SiteSpec {
    site: Site,
    rva: usize,
    /// Full expected prologue bytes verified before any patch is written.
    expected: &'static [u8],
    /// Prefix of `expected` displaced by `jmp rel32` (whole instructions, 5..=7 bytes,
    /// position-independent pushes and optional trailing `sub rsp, imm8` only).
    displaced: usize,
    /// Stub form verified against `.pdata` and full function disassembly.
    stub_kind: StubKind,
}

/// Verified against `.pdata` and full disassembly of build `b99f876b74d4a77f`
/// (`game_scarlett_master.exe` 1.0.2.1).
const SITES: [SiteSpec; Site::COUNT] = [
    // VehCreate: title+0x792150..0x7922F2 (.pdata: 8 pushes + sub rsp, 0x828; frame=0x868).
    // Args: 4 GPRs (rcx, rdx, r8, r9 saved at +0x792163..+0x79216F); 0 stack args
    //   (wrappers 0x792100/0x7920B0 allocate 0x88 only to copy three 32-byte value
    //   structs onto [rsp+0x20/0x40/0x60]); 0 XMM args (first XMM is vxorps xmm0 at +0x7921CB).
    // Return: i32 in EAX (+0x7922D5 mov eax, edi; -1 at +0x7922EB on refusal).
    // Stub: Call (0 stack args) — leaf vehicle creator, return answers refusal.
    SiteSpec {
        site: Site::VehCreate,
        rva: 0x0079_2150,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0x28, 0x08, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        stub_kind: StubKind::Call {
            stack_args: 0,
            ret: ReturnKind::I32NegOneRefused,
            can_refuse: true,
        },
    },
    // CarGen: title+0x30FF2F0..0x30FF3B3 (.pdata: 1 push + sub rsp, 0x30; frame=0x38).
    // Args: 2 GPRs (rcx=generator at +0x30FF2F5, dl=flag at +0x30FF2F8); 0 stack args; 0 XMM args.
    // Return: bool in AL (+0x30FF387 mov al, 1 on spawn; +0x30FF3AB xor eax, eax on 8 refusal paths).
    // Stub: Call (0 stack args) — car-generator gate, return answers refusal.
    SiteSpec {
        site: Site::CarGen,
        rva: 0x030F_F2F0,
        expected: &[0x56, 0x48, 0x83, 0xEC, 0x30, 0x48, 0x89, 0xCE, 0x84, 0xD2, 0x74, 0x21],
        displaced: 5, // push rsi; sub rsp, 0x30
        stub_kind: StubKind::Call {
            stack_args: 0,
            ret: ReturnKind::BoolAlZeroRefused,
            can_refuse: false,
        },
    },
    // PedCreate: title+0xC4FF40..0xC50075 (.pdata: 8 pushes + sub rsp, 0x278; frame=0x2B8).
    // Args: 6 args = 4 GPRs (rcx, rdx, r8, r9 at +0xC4FF53..+0xC4FF60) + 2 stack args:
    //   +0xC4FF86 `movzx ebp, word ptr [rsp+0x2E0]` ([entry_rsp+0x28]) and
    //   +0xC4FF8E `mov r13, qword ptr [rsp+0x2E8]` ([entry_rsp+0x30]); 0 XMM args.
    // Return: i32 in EAX (+0xC5005F mov eax, ebp; -1 at +0xC4FF68 on refusal).
    // Stub: Call (2 stack args) — leaf ped creator, return answers refusal.
    SiteSpec {
        site: Site::PedCreate,
        rva: 0x00C4_FF40,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0x78, 0x02, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        stub_kind: StubKind::Call {
            stack_args: 2,
            ret: ReturnKind::I32NegOneRefused,
            can_refuse: true,
        },
    },
    // AmbientPed: title+0x3B5E050..0x3B5E954 (.pdata: 8 pushes + sub rsp, 0xC88; frame=0xCC8).
    // Args: 2 GPRs (rcx at +0x3B5E087, rdx at +0x3B5E092); 0 stack args; 0 XMM args
    //   (saves xmm6..xmm9; first xmm0..5 op is vxorps xmm0 at +0x3B5E155).
    // Return: i32 in EAX (+0x3B5E924 mov eax, r15d; delegates to PedCreate / BatchVeh+BatchPed).
    // Stub: TailJump — outer dispatcher above hooked leaf creators; avoids holding a stub frame.
    SiteSpec {
        site: Site::AmbientPed,
        rva: 0x03B5_E050,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0x88, 0x0C, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        stub_kind: StubKind::TailJump,
    },
    // PedReqWrap: title+0x75E9B0..0x75F0A1 (.pdata: 8 pushes + sub rsp, 0x3F8; frame=0x438).
    // Args: 4 GPRs (rcx, rdx, r8, r9 at +0x75E9C3..+0x75E9D2); 0 stack args; 0 XMM args.
    // Return: i32 in EAX (+0x75F08B mov eax, ebp; wraps PedCreate).
    // Stub: TailJump — outer wrapper around PedCreate; avoids holding a stub frame.
    SiteSpec {
        site: Site::PedReqWrap,
        rva: 0x0075_E9B0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0xF8, 0x03, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r13
        stub_kind: StubKind::TailJump,
    },
    // PedDesc: title+0x3B587B0..0x3B58CF4 (.pdata: 6 pushes + sub rsp, 0x2B8; frame=0x2E8).
    // Args: 1 GPR (rcx at +0x3B587EC); 0 stack args; 0 XMM args (xmm6 loaded from [rsi+0x40] at +0x3B5889F).
    // Return: i32 in EAX (+0x3B58C28 unconditionally calls PedCreate and returns its EAX via esi).
    // Stub: TailJump — return value is identical to PedCreate's; avoids holding a stub frame.
    SiteSpec {
        site: Site::PedDesc,
        rva: 0x03B5_87B0,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53,
            0x48, 0x81, 0xEC, 0xB8, 0x02, 0x00, 0x00,
        ],
        displaced: 5, // push r15; push r14; push rsi
        stub_kind: StubKind::TailJump,
    },
    // TrafficOcc: title+0x1978B10..0x1978CBC (.pdata: 6 pushes + sub rsp, 0x248; frame=0x278).
    // Args: 4 GPRs (rcx, rdx, r8, r9 at +0x1978B20..+0x1978B34); 0 stack args; 0 XMM args.
    // Return: i32 in EAX (-1 at +0x1978C96 if +0x1979370 refuses, else +0x1978CC0 return).
    // Stub: Call (0 stack args) — occupant gate + virtual dispatch, return answers refusal.
    SiteSpec {
        site: Site::TrafficOcc,
        rva: 0x0197_8B10,
        expected: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53,
            0x48, 0x81, 0xEC, 0x48, 0x02, 0x00, 0x00,
        ],
        displaced: 6, // push r15; push r14; push r12
        stub_kind: StubKind::Call {
            stack_args: 0,
            ret: ReturnKind::I32NegOneRefused,
            can_refuse: false,
        },
    },
    // BatchVeh: title+0x12B9DE0..0x12B9E1A (.pdata: 2 pushes + sub rsp, 0x28; frame=0x38),
    //   tail-jumps to title+0x12B9E20..0x12BA0C0 (6 pushes + sub rsp, 0x828; frame=0x858).
    // Args: 2 GPRs (rcx=batch handle, rdx=vehicle request struct copied via 0x12BA0D0,
    //   same layout as VehCreate's r8); 0 stack args and 0 XMM args in both 0x12B9DE0 and 0x12B9E20.
    // Return: i32 in EAX (-1 at +0x12B9E0E if 0x53DF180 refuses, or +0x12BA088 from inner 0x12BA300).
    // Stub: Call (0 stack args) — leaf batch vehicle creator (used by CarGen/AmbientPed), provably safe.
    SiteSpec {
        site: Site::BatchVeh,
        rva: 0x012B_9DE0,
        expected: &[
            0x56, 0x57, 0x48, 0x83, 0xEC, 0x28, 0x48, 0x89, 0xCF, 0x0F, 0xB7, 0x09,
            0x48, 0x89, 0xD6, 0x48, 0x8B, 0x57, 0x08,
        ],
        displaced: 6, // push rsi; push rdi; sub rsp, 0x28
        stub_kind: StubKind::Call {
            stack_args: 0,
            ret: ReturnKind::I32NegOneRefused,
            can_refuse: true,
        },
    },
    // BatchPed: title+0x9AB5E0..0x9AB623 (.pdata: 3 pushes + sub rsp, 0x20; frame=0x38),
    //   tail-jumps to title+0x9AB630..0x9AB889 (7 pushes + sub rsp, 0x270; frame=0x2A8).
    // Args: 3 GPRs (rcx=batch handle, rdx=expanded ped request whose base layout matches
    //   PedCreate's r9 per 0xC50580, r8d=u16 tag/flags forwarded to [rsp+0x20] at +0x9AB802);
    //   0 stack args and 0 XMM args in both 0x9AB5E0 and 0x9AB630.
    // Return: i32 in EAX (-1 at +0x9AB616 if 0x53DF180 refuses, or +0x9AB857 from inner 0x9AB8E0).
    // Stub: Call (0 stack args) — leaf batch ped creator (used by AmbientPed), provably safe.
    SiteSpec {
        site: Site::BatchPed,
        rva: 0x009A_B5E0,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0xCB, 0x0F, 0xB7,
            0x09, 0x48, 0x89, 0xD7, 0x44, 0x89, 0xC6,
        ],
        displaced: 7, // push rsi; push rdi; push rbx; sub rsp, 0x20
        stub_kind: StubKind::Call {
            stack_args: 0,
            ret: ReturnKind::I32NegOneRefused,
            can_refuse: false,
        },
    },
    // TrafficPred: title+0x54187A0..0x541883D (.pdata: 3 pushes + sub rsp, 0x40; frame=0x58).
    // Verified against game_scarlett_master.exe 1.0.2.1: 5 xrefs total, all ambient moving traffic
    //   (0x4A6DC2F & 0x4A6DFA4 in 0x4A6D7E0, 0x900F0E in 0x900DB0, 0x4A6BAB8 in 0x4A6BAA0, 0x4A6BAF1 in 0x4A6BAD0).
    // Args: 2 GPRs (rcx=virtual vehicle slot, rdx=float* out_dist_sq); 0 stack args; 0 XMM args.
    //   Reads pos ptr at [rcx+0xC28] (+0x54187A7 -> vmovaps [rax] at +0x54187C1) and unrealized flag
    //   dword [rcx+0xC98] (+0x54187FF: 0 = already realized, != 0 = unrealized).
    // Return: bool in AL (+0x5418832 seta al); none of the 5 callers read *out_dist_sq when AL == 0.
    // Stub: Call (0 stack args, can_refuse: true) — skips on_exit on allow (ACTION_ALLOW_NO_EXIT)
    //   and returns AL=0 (xor eax, eax) on refuse.
    SiteSpec {
        site: Site::TrafficPred,
        rva: 0x0541_87A0,
        expected: &[
            0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40,
            0x48, 0x8B, 0x81, 0x28, 0x0C, 0x00, 0x00,
            0x48, 0x8D, 0x5C, 0x24, 0x30,
        ],
        displaced: 7, // push rsi; push rdi; push rbx; sub rsp, 0x40
        stub_kind: StubKind::Call {
            stack_args: 0,
            ret: ReturnKind::BoolAlZeroRefused,
            can_refuse: true,
        },
    },
];

/// Control block living on a never-freed `PAGE_READWRITE` page so the
/// never-freed stub code can safely bypass or enter our callbacks across
/// `spawnprobe off` and DLL hot-reloads.
#[repr(C)]
struct StubControl {
    magic: u64,                 // +0x00
    active: AtomicU64,          // +0x08
    in_flight: AtomicU64,       // +0x10
    on_enter: AtomicUsize,      // +0x18 (Call stubs)
    on_exit: AtomicUsize,       // +0x20 (Call stubs)
    on_enter_tail: AtomicUsize, // +0x28 (TailJump stubs)
    layout_hash: u64,           // +0x30 (ABI fingerprint of StubControl/CallCtx/RawRecord)
}

const _: () = assert!(offset_of!(StubControl, magic) == 0x00);
const _: () = assert!(offset_of!(StubControl, active) == 0x08);
const _: () = assert!(offset_of!(StubControl, in_flight) == 0x10);
const _: () = assert!(offset_of!(StubControl, on_enter) == 0x18);
const _: () = assert!(offset_of!(StubControl, on_exit) == 0x20);
const _: () = assert!(offset_of!(StubControl, on_enter_tail) == 0x28);
const _: () = assert!(offset_of!(StubControl, layout_hash) == 0x30);
const _: () = assert!(size_of::<StubControl>() == 0x38);

/// Registers and stack pointers saved by the stub for `on_enter` / `on_enter_tail`.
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

const FLAG_HAS_MODEL: u16 = 1 << 0;
const FLAG_HAS_POP: u16 = 1 << 1;
const FLAG_HAS_SRC: u16 = 1 << 2;
const FLAG_HAS_TAG: u16 = 1 << 3;
const FLAG_HAS_POS: u16 = 1 << 4;
const FLAG_CALLER_IN_TITLE: u16 = 1 << 5;
const FLAG_REFUSED: u16 = 1 << 6;
const FLAG_HAS_VIA: u16 = 1 << 7;
const FLAG_HAS_RET: u16 = 1 << 8;
const FLAG_SYNTHETIC_REFUSE: u16 = 1 << 9;

/// Fixed-size hit record filled in `on_enter` on the stub's own stack frame
/// (or directly in `on_enter_tail`), finalized with the return value in
/// `on_exit` for call-wrapped sites, and copied into the ring.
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
    pub flags: u16,
    pub _pad2: u32,
}

const _: () = assert!(size_of::<RawRecord>() == 64);
const _: () = assert!(size_of::<RawRecord>() <= 96);
const _: () = assert!(offset_of!(RawRecord, tick_ms) == 0x00);
const _: () = assert!(offset_of!(RawRecord, caller_rva) == 0x08);
const _: () = assert!(offset_of!(RawRecord, direct_rva) == 0x10);
const _: () = assert!(offset_of!(RawRecord, tid) == 0x18);
const _: () = assert!(offset_of!(RawRecord, model) == 0x1C);
const _: () = assert!(offset_of!(RawRecord, pop_type) == 0x20);
const _: () = assert!(offset_of!(RawRecord, extra_tag) == 0x24);
const _: () = assert!(offset_of!(RawRecord, ret_val) == 0x28);
const _: () = assert!(offset_of!(RawRecord, pos) == 0x2C);
const _: () = assert!(offset_of!(RawRecord, site) == 0x38);
const _: () = assert!(offset_of!(RawRecord, source_tag) == 0x39);
const _: () = assert!(offset_of!(RawRecord, flags) == 0x3A);
const _: () = assert!(offset_of!(RawRecord, _pad2) == 0x3C);

const _: () = assert!(size_of::<CallCtx>() == 48);
const _: () = assert!(offset_of!(CallCtx, rcx) == 0x00);
const _: () = assert!(offset_of!(CallCtx, rdx) == 0x08);
const _: () = assert!(offset_of!(CallCtx, r8) == 0x10);
const _: () = assert!(offset_of!(CallCtx, r9) == 0x18);
const _: () = assert!(offset_of!(CallCtx, ret_addr) == 0x20);
const _: () = assert!(offset_of!(CallCtx, entry_rsp) == 0x28);

/// Compile-time FNV-1a fingerprint of the stub/callback ABI so a hot-reloaded
/// DLL whose `RawRecord`, `CallCtx`, or `StubControl` layout changed will not
/// adopt stubs from an incompatible build.
const fn abi_layout_hash() -> u64 {
    const ITEMS: &[usize] = &[
        ABI_LAYOUT_VERSION as usize,
        Site::COUNT,
        CALL_FRAME_SIZE as usize,
        TAIL_FRAME_SIZE as usize,
        size_of::<StubControl>(),
        offset_of!(StubControl, magic),
        offset_of!(StubControl, active),
        offset_of!(StubControl, in_flight),
        offset_of!(StubControl, on_enter),
        offset_of!(StubControl, on_exit),
        offset_of!(StubControl, on_enter_tail),
        offset_of!(StubControl, layout_hash),
        size_of::<CallCtx>(),
        offset_of!(CallCtx, rcx),
        offset_of!(CallCtx, rdx),
        offset_of!(CallCtx, r8),
        offset_of!(CallCtx, r9),
        offset_of!(CallCtx, ret_addr),
        offset_of!(CallCtx, entry_rsp),
        size_of::<RawRecord>(),
        offset_of!(RawRecord, tick_ms),
        offset_of!(RawRecord, caller_rva),
        offset_of!(RawRecord, direct_rva),
        offset_of!(RawRecord, tid),
        offset_of!(RawRecord, model),
        offset_of!(RawRecord, pop_type),
        offset_of!(RawRecord, extra_tag),
        offset_of!(RawRecord, ret_val),
        offset_of!(RawRecord, pos),
        offset_of!(RawRecord, site),
        offset_of!(RawRecord, source_tag),
        offset_of!(RawRecord, flags),
        offset_of!(RawRecord, _pad2),
    ];
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < ITEMS.len() {
        h ^= ITEMS[i] as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        i += 1;
    }
    h
}

const ABI_LAYOUT_HASH: u64 = abi_layout_hash();

// ---------------------------------------------------------------------------
// Bounded lock-free MPSC ring (Vyukov sequence-stamped slots), lazily heap-allocated
// ---------------------------------------------------------------------------

struct Slot {
    seq: AtomicU64,
    data: UnsafeCell<RawRecord>,
}

// SAFETY: Slots are synchronized by the sequence protocol (`seq` Release/Acquire).
unsafe impl Sync for Slot {}

pub(crate) struct Ring {
    slots: Box<[Slot]>,
    mask: usize,
    write_pos: AtomicU64,
    read_pos: AtomicU64,
    dropped: AtomicU64,
}

impl Ring {
    /// Allocates all `cap` slots directly on the heap (power of two >= 2).
    pub(crate) fn with_capacity(cap: usize) -> Self {
        assert!(cap.is_power_of_two() && cap >= 2);
        let mut slots = Vec::with_capacity(cap);
        for i in 0..cap {
            slots.push(Slot {
                seq: AtomicU64::new(i as u64),
                data: UnsafeCell::new(RawRecord::default()),
            });
        }
        Self {
            slots: slots.into_boxed_slice(),
            mask: cap - 1,
            write_pos: AtomicU64::new(0),
            read_pos: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Lock-free, wait-free-on-full MPSC push. Never allocates or blocks.
    pub(crate) fn push(&self, record: RawRecord) -> bool {
        let mask = self.mask;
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
        let mask = self.mask;
        let cap = self.slots.len() as u64;
        let pos = self.read_pos.load(Ordering::Relaxed);
        let slot = &self.slots[(pos as usize) & mask];
        let seq = slot.seq.load(Ordering::Acquire);
        if seq != pos.wrapping_add(1) {
            return None;
        }
        // SAFETY: Producer finished writing and published `pos + 1` with Release; only one consumer runs.
        let record = unsafe { slot.data.get().read() };
        slot.seq.store(pos.wrapping_add(cap), Ordering::Release);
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

/// Lazily initialized on first `spawnprobe on` so unused players carry zero
/// ring storage in the DLL image; callbacks read via lock-free `OnceLock::get()`.
static RING: OnceLock<Box<Ring>> = OnceLock::new();
static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static TITLE_SIZE: AtomicUsize = AtomicUsize::new(0);
static START_TICK_MS: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static VEH_WRAP_100_OK: AtomicBool = AtomicBool::new(false);
static VEH_WRAP_0B0_OK: AtomicBool = AtomicBool::new(false);
/// Lock-free per-site hit and synthetic-refusal counters updated on every hook
/// invocation (kept active during standalone `spawnrefuse` as well as `spawnprobe`).
static SITE_HITS: [AtomicU64; Site::COUNT] = [const { AtomicU64::new(0) }; Site::COUNT];
static SITE_SYNTH_REFUSED: [AtomicU64; Site::COUNT] = [const { AtomicU64::new(0) }; Site::COUNT];

fn reset_site_counters() {
    for c in &SITE_HITS {
        c.store(0, Ordering::Relaxed);
    }
    for c in &SITE_SYNTH_REFUSED {
        c.store(0, Ordering::Relaxed);
    }
}

fn snapshot_site_counters() -> ([u64; Site::COUNT], [u64; Site::COUNT]) {
    (
        std::array::from_fn(|i| SITE_HITS[i].load(Ordering::Relaxed)),
        std::array::from_fn(|i| SITE_SYNTH_REFUSED[i].load(Ordering::Relaxed)),
    )
}

fn ring_or_init() -> &'static Ring {
    RING.get_or_init(|| Box::new(Ring::with_capacity(RING_CAP)))
}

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

/// Reads an 8-byte slot from the current thread's already-committed stack
/// (`entry_rsp <= addr` and `addr + 8 <= stack_high`) using user-mode TEB stack
/// bounds (`GetCurrentThreadStackLimits`) rather than `ReadProcessMemory`.
fn read_stack_u64(addr: usize, entry_rsp: usize, low: usize, high: usize) -> Option<u64> {
    if entry_rsp < low || entry_rsp >= high || addr < entry_rsp || addr % 8 != 0 {
        return None;
    }
    let end = addr.checked_add(8)?;
    if end > high {
        return None;
    }
    // SAFETY: `addr..addr+8` lies between the live frame's `entry_rsp` and the
    // current thread's `StackBase` (`high`), which is already committed stack memory.
    Some(unsafe { (addr as *const u64).read() })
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

/// Maps the 4-bit entity origin field (`(u32 at entity+0xE8 >> 18) & 0xF`) to
/// the native population type enum, matching `title+0x3C2FD10` -> `title+0x3C2FD60`
/// and its 8-entry table at `title+0x6536C64` (`[1, 3, 4, 5, 6, 7, 8, 9]`, else `0`).
pub(crate) const fn map_entity_origin_to_pop_type(raw_origin: u32) -> u32 {
    const TABLE: [u32; 8] = [1, 3, 4, 5, 6, 7, 8, 9];
    match raw_origin.wrapping_sub(1) {
        idx @ 0..=7 => TABLE[idx as usize],
        _ => 0,
    }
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

fn read_veh_request(req: usize, rec: &mut RawRecord) {
    // Vehicle creation request (`VehCreate` R8 / `BatchVeh` RDX):
    //   +0x630 model (u32), +0x634 tag (u32), +0x638 pop_type (u32),
    //   +0x680 pos ([f32; 3]), +0x6E0 source_tag (u8).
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

fn read_ped_request(req: usize, rec: &mut RawRecord) {
    // Ped creation request (`PedCreate` R9 / `PedReqWrap` RCX / `BatchPed` RDX via 0xC50580):
    //   +0x04 pop_type (u32), +0x08 source_tag (u8), +0x0C model (u32), +0x40 pos ([f32; 3]).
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

fn populate_record(site_idx: u32, ctx: &CallCtx) -> RawRecord {
    let mut rec = RawRecord::default();
    rec.site = site_idx as u8;
    // SAFETY: `GetCurrentThreadId` and `GetTickCount64` are wait-free reads.
    rec.tid = unsafe { GetCurrentThreadId() };
    let now_ms = unsafe { GetTickCount64() };
    rec.tick_ms = now_ms.saturating_sub(START_TICK_MS.load(Ordering::Relaxed));

    let base = TITLE_BASE.load(Ordering::Relaxed);
    let size = TITLE_SIZE.load(Ordering::Relaxed);
    if let Some(rva) = addr_to_rva(ctx.ret_addr, base, size) {
        rec.caller_rva = rva;
        rec.flags |= FLAG_CALLER_IN_TITLE;
        // `0x792150` is reached through `0x792100` -> `0x7920B0` (both verified at
        // install time to be push-free `sub rsp, 0x88` frames). Unwrap them using
        // user-mode thread stack limits when verified; otherwise log direct caller only.
        if site_idx == Site::VehCreate as u32
            && rva == VEH_WRAP_100_RET
            && VEH_WRAP_100_OK.load(Ordering::Acquire)
        {
            let (mut low, mut high) = (0usize, 0usize);
            // SAFETY: user-mode TEB read of the current thread's stack bounds.
            unsafe { GetCurrentThreadStackLimits(&mut low, &mut high) };
            let entry_rsp = ctx.entry_rsp as usize;
            if let Some(mid) = read_stack_u64(
                entry_rsp.wrapping_add(VEH_WRAP_FRAME_STRIDE),
                entry_rsp,
                low,
                high,
            ) && let Some(mid_rva) = addr_to_rva(mid, base, size)
            {
                rec.direct_rva = rva;
                rec.caller_rva = mid_rva;
                rec.flags |= FLAG_HAS_VIA;
                if mid_rva == VEH_WRAP_0B0_RET
                    && VEH_WRAP_0B0_OK.load(Ordering::Acquire)
                    && let Some(outer) = read_stack_u64(
                        entry_rsp.wrapping_add(VEH_WRAP_FRAME_STRIDE * 2),
                        entry_rsp,
                        low,
                        high,
                    )
                    && let Some(outer_rva) = addr_to_rva(outer, base, size)
                {
                    rec.caller_rva = outer_rva;
                }
            }
        }
    }

    match Site::from_u8(rec.site) {
        Some(Site::VehCreate) => read_veh_request(ctx.r8 as usize, &mut rec),
        Some(Site::BatchVeh) => read_veh_request(ctx.rdx as usize, &mut rec),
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
        Some(Site::PedCreate) => read_ped_request(ctx.r9 as usize, &mut rec),
        Some(Site::PedReqWrap) => read_ped_request(ctx.rcx as usize, &mut rec),
        Some(Site::BatchPed) => {
            read_ped_request(ctx.rdx as usize, &mut rec);
            rec.extra_tag = (ctx.r8 & 0xFFFF) as u32;
            rec.flags |= FLAG_HAS_TAG;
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
                // Read vehicle's compressed world position (+0x70) and raw origin class
                // (+0xE8 bits 18..21), mapped to the native population type via 0x3C2FD60.
                if let Some(vb) = safe_read::<0x7C>(veh.wrapping_add(0x70)) {
                    let pos_raw: [u8; 16] = vb[0..16].try_into().unwrap();
                    if let Some(p) = decode_entity_pos(&pos_raw) {
                        rec.pos = p;
                        rec.flags |= FLAG_HAS_POS;
                    }
                    let origin_word = read_u32(&vb, 0x78); // 0x70 + 0x78 = 0xE8
                    rec.pop_type = map_entity_origin_to_pop_type((origin_word >> 18) & 0xF);
                    rec.flags |= FLAG_HAS_POP;
                }
            }
        }
        Some(Site::TrafficPred) => {
            // RCX = virtual vehicle slot (`title+0x54187A0`):
            //   +0xC98 unrealized flag (u32: 0 = already realized, != 0 = unrealized)
            //   +0xC28 pointer to world pos ([f32; 3]).
            let cand = read_traffic_pred_candidate(ctx.rcx as usize);
            if let Some(p) = cand.pos {
                rec.pos = p;
                rec.flags |= FLAG_HAS_POS;
            }
            if let Some(u) = cand.traffic_unrealized {
                rec.extra_tag = u32::from(u);
                rec.flags |= FLAG_HAS_TAG;
            }
        }
        None => {}
    }

    rec
}

/// Defensively extracts the refusal candidate from `TrafficPred` (`title+0x54187A0`).
/// Verified against `game_scarlett_master.exe` 1.0.2.1:
/// - `qword ptr [rcx + 0xC28]`: pointer to 16-byte-aligned world position `[f32; 3]`.
/// - `dword ptr [rcx + 0xC98]`: `0` = already realized (never refuse), `!= 0` = unrealized.
/// Reads `+0xC28..+0xC9C` in one `ReadProcessMemory` span to halve hot-path syscalls.
pub(crate) fn read_traffic_pred_candidate(vveh: usize) -> crate::spawn_refuse::SpawnCandidate {
    let span = safe_read::<0x74>(vveh.wrapping_add(0xC28));
    let unrealized = span.as_ref().map(|b| read_u32(b, 0x70) != 0);
    let pos = if unrealized == Some(true) {
        span.as_ref()
            .map(|b| u64::from_le_bytes(b[0..8].try_into().unwrap()) as usize)
            .filter(|&ptr| ptr != 0)
            .and_then(safe_read::<12>)
            .and_then(|b| read_pos3(&b, 0))
    } else {
        None
    };
    crate::spawn_refuse::SpawnCandidate {
        site: Site::TrafficPred,
        pop_type: Some(5),
        source_tag: Some(0x0E),
        pos,
        traffic_unrealized: unrealized,
    }
}

fn read_refuse_fields_only(site: Site, ctx: &CallCtx) -> RawRecord {
    let mut rec = RawRecord::default();
    rec.site = site as u8;
    match site {
        Site::VehCreate => read_veh_request(ctx.r8 as usize, &mut rec),
        Site::BatchVeh => read_veh_request(ctx.rdx as usize, &mut rec),
        Site::PedCreate => read_ped_request(ctx.r9 as usize, &mut rec),
        Site::BatchPed => read_ped_request(ctx.rdx as usize, &mut rec),
        _ => {}
    }
    rec
}

fn candidate_from_record(site: Site, rec: &RawRecord) -> crate::spawn_refuse::SpawnCandidate {
    crate::spawn_refuse::SpawnCandidate {
        site,
        pop_type: (rec.flags & FLAG_HAS_POP != 0).then_some(rec.pop_type),
        source_tag: (rec.flags & FLAG_HAS_SRC != 0).then_some(rec.source_tag),
        pos: (rec.flags & FLAG_HAS_POS != 0).then_some(rec.pos),
        traffic_unrealized: None,
    }
}

/// Entry callback invoked by a call-wrapped stub. Runs on arbitrary game and
/// worker threads: NO allocations, NO locks, NO game calls.
///
/// Returns `ACTION_ALLOW_WITH_EXIT` (0), `ACTION_ALLOW_NO_EXIT` (1), or
/// `ACTION_REFUSE` (2) for `can_refuse` sites when regional refusal vetoes.
unsafe extern "C" fn on_enter(site_idx: u32, ctx: *const CallCtx, out: *mut RawRecord) -> u64 {
    let Some(site) = Site::from_u8(site_idx as u8) else {
        return ACTION_ALLOW_NO_EXIT;
    };
    SITE_HITS[site as usize].fetch_add(1, Ordering::Relaxed);
    // SAFETY: The stub allocates `ctx` in its stack frame.
    let ctx_ref = unsafe { &*ctx };

    // Fast path for `TrafficPred` (`title+0x54187A0`): called hundreds of times
    // per frame by the traffic producer; never pushes into the spawnprobe ring.
    // Skip the candidate read entirely unless `traffic` is the active class.
    if site == Site::TrafficPred {
        let Some(guard) = crate::spawn_refuse::ENGINE
            .enter_if_class(crate::spawn_refuse::RefuseClass::Traffic)
        else {
            return ACTION_ALLOW_NO_EXIT;
        };
        // SAFETY: `GetTickCount64` is a wait-free read.
        let now_ms = unsafe { GetTickCount64() };
        let cand = read_traffic_pred_candidate(ctx_ref.rcx as usize);
        if guard.decide(&cand, now_ms) {
            SITE_SYNTH_REFUSED[site as usize].fetch_add(1, Ordering::Relaxed);
            return ACTION_REFUSE;
        }
        return ACTION_ALLOW_NO_EXIT;
    }

    let probe_on = ACTIVE.load(Ordering::Acquire);
    let refuse_on = crate::spawn_refuse::ENGINE.is_active();
    if !probe_on && !refuse_on {
        return ACTION_ALLOW_NO_EXIT;
    }

    let mut rec = if probe_on {
        populate_record(site_idx, ctx_ref)
    } else {
        read_refuse_fields_only(site, ctx_ref)
    };

    // Only the four leaf creators are evaluated against the refusal engine here
    // (outer gates `car_gen`/`traffic_occ` are non-refusable and would otherwise
    // double-count leaf spawns in `never_refuse_allowed`).
    if refuse_on
        && matches!(
            site,
            Site::VehCreate | Site::BatchVeh | Site::PedCreate | Site::BatchPed
        )
        && let Some(guard) = crate::spawn_refuse::ENGINE.enter_if_active()
    {
        // SAFETY: `GetTickCount64` is a wait-free read.
        let now_ms = unsafe { GetTickCount64() };
        let cand = candidate_from_record(site, &rec);
        let refused = guard.decide(&cand, now_ms);
        if refused {
            SITE_SYNTH_REFUSED[site as usize].fetch_add(1, Ordering::Relaxed);
        }
        drop(guard);
        if refused {
            if probe_on {
                let synth_rax = match site.stub_kind() {
                    StubKind::Call {
                        ret: ReturnKind::BoolAlZeroRefused,
                        ..
                    } => 0u64,
                    _ => 0xFFFF_FFFFu64,
                };
                finalize_return(&mut rec, synth_rax);
                rec.flags |= FLAG_SYNTHETIC_REFUSE;
                if let Some(ring) = RING.get() {
                    ring.push(rec);
                }
            }
            return ACTION_REFUSE;
        }
    }

    if probe_on {
        // SAFETY: The stub allocates `out` in its stack frame.
        unsafe {
            out.write(rec);
        }
        ACTION_ALLOW_WITH_EXIT
    } else {
        ACTION_ALLOW_NO_EXIT
    }
}

/// Exit callback invoked by a call-wrapped stub after the original returns.
/// Finalizes `ret_val` / `refused` and pushes to the lock-free ring.
unsafe extern "C" fn on_exit(rec_ptr: *mut RawRecord, raw_rax: u64) {
    // SAFETY: `rec_ptr` points to the stub's stack buffer populated by `on_enter`.
    let mut rec = unsafe { rec_ptr.read() };
    finalize_return(&mut rec, raw_rax);
    if let Some(ring) = RING.get() {
        ring.push(rec);
    }
}

/// Entry callback invoked by a tail-jump stub. Captures fields and pushes
/// directly to the ring (`ret=?`), leaving no frame during the original call.
unsafe extern "C" fn on_enter_tail(site_idx: u32, ctx: *const CallCtx) {
    if let Some(site) = Site::from_u8(site_idx as u8) {
        SITE_HITS[site as usize].fetch_add(1, Ordering::Relaxed);
    }
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: The stub allocates `ctx` in its stack frame.
    let rec = populate_record(site_idx, unsafe { &*ctx });
    if let Some(ring) = RING.get() {
        ring.push(rec);
    }
}

pub(crate) fn finalize_return(rec: &mut RawRecord, raw_rax: u64) {
    let Some(site) = Site::from_u8(rec.site) else {
        return;
    };
    let StubKind::Call { ret, .. } = site.stub_kind() else {
        return;
    };
    rec.flags |= FLAG_HAS_RET;
    match ret {
        ReturnKind::BoolAlZeroRefused => {
            let al = (raw_rax & 0xFF) as i32;
            rec.ret_val = al;
            if al == 0 {
                rec.flags |= FLAG_REFUSED;
            }
        }
        ReturnKind::I32NegOneRefused => {
            let eax = raw_rax as u32 as i32;
            rec.ret_val = eax;
            if eax == -1 {
                rec.flags |= FLAG_REFUSED;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Hand-assembled x64 wrapper stubs & Windows x64 unwind metadata
// ---------------------------------------------------------------------------

/// Assembled stub bytes together with the framed `[frame_begin .. frame_end)`
/// and trampoline tail `[tramp_begin .. tramp_end)` ranges described to
/// `RtlAddFunctionTable`.
pub(crate) struct BuiltStub {
    pub code: Vec<u8>,
    pub frame_begin: usize,
    pub frame_end: usize,
    pub frame_size: u16,
    pub tramp_begin: usize,
    pub tramp_end: usize,
}

/// Builds an 8-byte Windows x64 `UNWIND_INFO` describing a `sub rsp, frame_size`
/// prologue (`7` bytes, `UWOP_ALLOC_LARGE` with 16-bit scaled count).
fn unwind_info_alloc_large(frame_size: u16) -> [u8; 8] {
    assert!(frame_size >= 136 && frame_size % 8 == 0);
    let scaled = (frame_size / 8).to_le_bytes();
    [
        0x01,        // Version 1, Flags 0
        SUB_RSP_LEN, // SizeOfProlog (7 bytes: `sub rsp, imm32`)
        0x02,        // CountOfCodes (2 slots for UWOP_ALLOC_LARGE info=0)
        0x00,        // FrameRegister=0, FrameOffset=0
        SUB_RSP_LEN, // CodeOffset = end of `sub rsp, imm32`
        0x01,        // UnwindOp=1 (UWOP_ALLOC_LARGE), OpInfo=0
        scaled[0],
        scaled[1],
    ]
}

/// Derives 4-byte-aligned Windows x64 `UNWIND_INFO` for a trampoline tail's
/// displaced prologue bytes. Supports non-volatile `push r64` (with or without
/// a REX prefix) and `sub rsp, imm8` (`48 83 EC <imm8>`, positive multiple of 8).
/// Returns `None` if `displaced` contains any instruction form this decoder
/// cannot describe accurately.
pub(crate) fn unwind_info_for_displaced(displaced: &[u8]) -> Option<Vec<u8>> {
    const UWOP_PUSH_NONVOL: u8 = 0;
    const UWOP_ALLOC_SMALL: u8 = 2;

    if displaced.is_empty() || displaced.len() > u8::MAX as usize {
        return None;
    }
    let mut codes: Vec<(u8, u8)> = Vec::new();
    let mut off = 0usize;
    while off < displaced.len() {
        let b = displaced[off];
        if b == 0x48 && displaced.get(off + 1..off + 3) == Some(&[0x83, 0xEC]) {
            let imm = *displaced.get(off + 3)? as i8;
            if imm <= 0 || imm % 8 != 0 {
                return None;
            }
            let op_info = ((imm as u8) / 8) - 1; // 0..=14 fits in 4-bit OpInfo
            off += 4;
            codes.push((off as u8, (op_info << 4) | UWOP_ALLOC_SMALL));
        } else if (0x50..=0x57).contains(&b) {
            let reg = b - 0x50;
            if !matches!(reg, 3 | 5 | 6 | 7) {
                return None;
            }
            off += 1;
            codes.push((off as u8, (reg << 4) | UWOP_PUSH_NONVOL));
        } else if matches!(b, 0x40 | 0x41 | 0x48 | 0x49) {
            let op = *displaced.get(off + 1)?;
            if !(0x50..=0x57).contains(&op) {
                return None;
            }
            let reg = ((b & 1) << 3) | (op - 0x50);
            if !matches!(reg, 3 | 5 | 6 | 7 | 12..=15) {
                return None;
            }
            off += 2;
            codes.push((off as u8, (reg << 4) | UWOP_PUSH_NONVOL));
        } else {
            return None;
        }
    }
    if codes.is_empty() || codes.len() > u8::MAX as usize {
        return None;
    }
    // Windows x64 requires UNWIND_CODE entries in descending order of CodeOffset,
    // padded to an even count of 16-bit slots so UNWIND_INFO is 4-byte aligned.
    codes.reverse();
    let padded_slots = codes.len() + (codes.len() & 1);
    let mut out = Vec::with_capacity(4 + padded_slots * 2);
    out.extend_from_slice(&[0x01, displaced.len() as u8, codes.len() as u8, 0x00]);
    for (code_off, op) in codes {
        out.push(code_off);
        out.push(op);
    }
    if out.len() % 4 != 0 {
        out.extend_from_slice(&[0x00, 0x00]);
    }
    Some(out)
}

fn emit_movups_store_xmm(c: &mut Vec<u8>, reg: u8, disp: i32) {
    assert!(reg <= 5 && disp % 16 == 0);
    c.extend_from_slice(&[0x0F, 0x11, 0x84 | (reg << 3), 0x24]);
    c.extend_from_slice(&disp.to_le_bytes());
}

fn emit_movups_load_xmm(c: &mut Vec<u8>, reg: u8, disp: i32) {
    assert!(reg <= 5 && disp % 16 == 0);
    c.extend_from_slice(&[0x0F, 0x10, 0x84 | (reg << 3), 0x24]);
    c.extend_from_slice(&disp.to_le_bytes());
}

/// Builds the position-independent x64 wrapper stub for one site.
///
/// Both stub forms start with `mov r10, control_addr` (bytes `0..10`) so a
/// hot-reloaded DLL can recognise an existing stub and recover its control page.
pub(crate) fn build_site_stub(
    site_idx: u8,
    control_addr: usize,
    displaced: &[u8],
    resume_addr: usize,
    stub_kind: StubKind,
) -> BuiltStub {
    match stub_kind {
        StubKind::Call {
            stack_args,
            ret,
            can_refuse,
        } => build_call_stub(
            site_idx,
            control_addr,
            displaced,
            resume_addr,
            stack_args,
            ret,
            can_refuse,
        ),
        StubKind::TailJump => build_tail_stub(site_idx, control_addr, displaced, resume_addr),
    }
}

/// Framed call-wrapped stub (`sub rsp, 0x138`):
/// - `[rsp+0x00..0x20]`: Win64 shadow space
/// - `[rsp+0x20..0x30]`: forwarded stack args 5 & 6 (when `stack_args == 2`)
/// - `[rsp+0x30..0x60]`: `CallCtx`
/// - `[rsp+0x60..0xC0]`: `RawRecord`
/// - `[rsp+0xC0..0xC8]`: saved return `rax` (or synthetic refusal return value)
/// - `[rsp+0xC8..0xD0]`: `action` returned by `on_enter` (`0` = allow + `on_exit`,
///   `1` = allow + skip `on_exit`, `2` = refuse without calling original)
/// - `[rsp+0xD0..0x130]`: saved `xmm0..xmm5` (16-byte aligned; `+0xD0` reused
///   to preserve float return `xmm0` across `on_exit`).
fn build_call_stub(
    site_idx: u8,
    control_addr: usize,
    displaced: &[u8],
    resume_addr: usize,
    stack_args: u8,
    ret: ReturnKind,
    can_refuse: bool,
) -> BuiltStub {
    assert!(stack_args == 0 || stack_args == 2);
    let mut c = Vec::with_capacity(440);

    // Fast bypass before touching RSP: mov r10, control_addr; cmp qword [r10+8], 0; je tramp
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0x49, 0x83, 0x7A, 0x08, 0x00]); // cmp qword ptr [r10+0x08], 0
    c.extend_from_slice(&[0x0F, 0x84, 0, 0, 0, 0]);
    let je_bypass_disp = c.len() - 4;

    // Framed section begins here (prolog: 7-byte `sub rsp, 0x138`).
    let frame_begin = c.len();
    c.extend_from_slice(&[0x48, 0x81, 0xEC]);
    c.extend_from_slice(&u32::from(CALL_FRAME_SIZE).to_le_bytes());

    // Save CallCtx at [rsp + 0x30..0x60]
    c.extend_from_slice(&[0x48, 0x89, 0x4C, 0x24, 0x30]); // mov [rsp+0x30], rcx
    c.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x38]); // mov [rsp+0x38], rdx
    c.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x40]); // mov [rsp+0x40], r8
    c.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x48]); // mov [rsp+0x48], r9
    c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24]); // mov rax, [rsp+0x138]
    c.extend_from_slice(&u32::from(CALL_FRAME_SIZE).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x50]); // mov [rsp+0x50], rax
    c.extend_from_slice(&[0x48, 0x8D, 0x84, 0x24]); // lea rax, [rsp+0x138]
    c.extend_from_slice(&u32::from(CALL_FRAME_SIZE).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x58]); // mov [rsp+0x58], rax

    // Save volatile XMM0-XMM5 across on_enter (unaligned moves tolerate misaligned entry RSP).
    for reg in 0..6u8 {
        emit_movups_store_xmm(&mut c, reg, 0xD0 + i32::from(reg) * 16);
    }

    // mov qword ptr [rsp + 0xC8], ACTION_ALLOW_NO_EXIT (1): default if on_enter is null
    c.extend_from_slice(&[0x48, 0xC7, 0x84, 0x24, 0xC8, 0x00, 0x00, 0x00, 1, 0, 0, 0]);

    // Dekker enter gate: lock inc [r10+0x10]; mov rax, [r10+0x18]; test rax, rax; jz skip_enter
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x42, 0x10]);
    c.extend_from_slice(&[0x49, 0x8B, 0x42, 0x18]);
    c.extend_from_slice(&[0x48, 0x85, 0xC0]);
    c.extend_from_slice(&[0x74, 0x00]);
    let jz_skip_enter = c.len() - 1;

    // call on_enter(ecx = site_idx, rdx = &CallCtx, r8 = &RawRecord) -> rax (action)
    c.push(0xB9);
    c.extend_from_slice(&u32::from(site_idx).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8D, 0x54, 0x24, 0x30]); // lea rdx, [rsp+0x30]
    c.extend_from_slice(&[0x4C, 0x8D, 0x44, 0x24, 0x60]); // lea r8, [rsp+0x60]
    c.extend_from_slice(&[0xFF, 0xD0]); // call rax
    // mov qword ptr [rsp + 0xC8], rax  (save action)
    c.extend_from_slice(&[0x48, 0x89, 0x84, 0x24, 0xC8, 0x00, 0x00, 0x00]);

    let skip_enter = c.len();
    c[jz_skip_enter] = u8::try_from(skip_enter - (jz_skip_enter + 1)).expect("short jz skip_enter");

    // Reload control_addr and lock dec [r10+0x10]
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x4A, 0x10]);

    // Optional short-circuit refusal path (only emitted for `can_refuse` sites).
    // Jumps to the single canonical epilogue `done:` so Windows x64 unwind stays exact.
    let mut jmp_refuse_done_disp = None;
    if can_refuse {
        // cmp qword ptr [rsp + 0xC8], ACTION_REFUSE (2); jne allow_path
        c.extend_from_slice(&[0x48, 0x83, 0xBC, 0x24, 0xC8, 0x00, 0x00, 0x00, 2]);
        c.extend_from_slice(&[0x75, 0x00]);
        let jne_allow = c.len() - 1;

        match ret {
            ReturnKind::I32NegOneRefused => {
                // mov eax, 0xFFFFFFFF (zero-extended 32-bit -1, matching native leaf early-return)
                c.extend_from_slice(&[0xB8, 0xFF, 0xFF, 0xFF, 0xFF]);
            }
            ReturnKind::BoolAlZeroRefused => {
                // xor eax, eax (AL = 0, full RAX = 0)
                c.extend_from_slice(&[0x31, 0xC0]);
            }
        }
        // mov qword ptr [rsp + 0xC0], rax
        c.extend_from_slice(&[0x48, 0x89, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00]);
        // jmp rel32 done
        c.extend_from_slice(&[0xE9, 0, 0, 0, 0]);
        jmp_refuse_done_disp = Some(c.len() - 4);

        let allow_path = c.len();
        c[jne_allow] = u8::try_from(allow_path - (jne_allow + 1)).expect("short jne allow_path");
    }

    // Restore XMM0-XMM5 and GPR arguments before calling the original function.
    for reg in 0..6u8 {
        emit_movups_load_xmm(&mut c, reg, 0xD0 + i32::from(reg) * 16);
    }
    c.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x30]); // mov rcx, [rsp+0x30]
    c.extend_from_slice(&[0x48, 0x8B, 0x54, 0x24, 0x38]); // mov rdx, [rsp+0x38]
    c.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x24, 0x40]); // mov r8,  [rsp+0x40]
    c.extend_from_slice(&[0x4C, 0x8B, 0x4C, 0x24, 0x48]); // mov r9,  [rsp+0x48]

    if stack_args == 2 {
        // Forward arg5 ([entry_rsp+0x28] = [rsp+0x160]) and arg6 ([entry_rsp+0x30] = [rsp+0x168])
        // into [rsp+0x20] and [rsp+0x28] before `call trampoline_tail`.
        let arg5 = u32::from(CALL_FRAME_SIZE) + 0x28;
        let arg6 = u32::from(CALL_FRAME_SIZE) + 0x30;
        c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24]);
        c.extend_from_slice(&arg5.to_le_bytes());
        c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x20]); // mov [rsp+0x20], rax
        c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24]);
        c.extend_from_slice(&arg6.to_le_bytes());
        c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x28]); // mov [rsp+0x28], rax
    }

    // call trampoline_tail (rel32 patched below)
    c.extend_from_slice(&[0xE8, 0, 0, 0, 0]);
    let call_tramp_disp = c.len() - 4;

    // Save return registers RAX ([rsp+0xC0]) and XMM0 ([rsp+0xD0]) across on_exit.
    c.extend_from_slice(&[0x48, 0x89, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00]);
    emit_movups_store_xmm(&mut c, 0, 0xD0);

    // Only call on_exit if action == ACTION_ALLOW_WITH_EXIT (0); otherwise skip to done.
    c.extend_from_slice(&[0x48, 0x83, 0xBC, 0x24, 0xC8, 0x00, 0x00, 0x00, 0x00]);
    c.extend_from_slice(&[0x75, 0x00]); // jne done
    let jne_done = c.len() - 1;

    // Dekker exit gate: mov r10, control_addr; lock inc [r10+0x10]; mov rax, [r10+0x20]; test rax, rax; jz skip_exit
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x42, 0x10]);
    c.extend_from_slice(&[0x49, 0x8B, 0x42, 0x20]);
    c.extend_from_slice(&[0x48, 0x85, 0xC0]);
    c.extend_from_slice(&[0x74, 0x00]);
    let jz_skip_exit = c.len() - 1;

    // call on_exit(rcx = &RawRecord, rdx = saved_rax)
    c.extend_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x60]); // lea rcx, [rsp+0x60]
    c.extend_from_slice(&[0x48, 0x8B, 0x94, 0x24, 0xC0, 0x00, 0x00, 0x00]); // mov rdx, [rsp+0xC0]
    c.extend_from_slice(&[0xFF, 0xD0]); // call rax

    let skip_exit = c.len();
    c[jz_skip_exit] = u8::try_from(skip_exit - (jz_skip_exit + 1)).expect("short jz skip_exit");

    // Reload control_addr and lock dec [r10+0x10]
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x4A, 0x10]);

    let done = c.len();
    c[jne_done] = u8::try_from(done - (jne_done + 1)).expect("short jne done");
    if let Some(disp) = jmp_refuse_done_disp {
        let rel = i32::try_from(done as isize - (disp as isize + 4)).expect("rel32 refuse done");
        c[disp..disp + 4].copy_from_slice(&rel.to_le_bytes());
    }

    // Restore XMM0 and RAX, unwind frame, ret
    emit_movups_load_xmm(&mut c, 0, 0xD0);
    c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00]); // mov rax, [rsp+0xC0]
    c.extend_from_slice(&[0x48, 0x81, 0xC4]); // add rsp, 0x138
    c.extend_from_slice(&u32::from(CALL_FRAME_SIZE).to_le_bytes());
    c.push(0xC3); // ret
    let frame_end = c.len();

    // trampoline_tail: displaced original bytes + far jump back to target + displaced.len()
    let tramp = c.len();
    let bypass_rel = i32::try_from(tramp as isize - (je_bypass_disp as isize + 4)).expect("rel32 bypass");
    c[je_bypass_disp..je_bypass_disp + 4].copy_from_slice(&bypass_rel.to_le_bytes());
    let call_rel = i32::try_from(tramp as isize - (call_tramp_disp as isize + 4)).expect("rel32 call");
    c[call_tramp_disp..call_tramp_disp + 4].copy_from_slice(&call_rel.to_le_bytes());

    c.extend_from_slice(displaced);
    c.extend_from_slice(&crate::entry_hook::far_jump(resume_addr));
    let tramp_end = c.len();
    assert!(tramp_end <= STUB_SLOT, "call stub size {tramp_end} exceeds slot {STUB_SLOT}");
    BuiltStub {
        code: c,
        frame_begin,
        frame_end,
        frame_size: CALL_FRAME_SIZE,
        tramp_begin: tramp,
        tramp_end,
    }
}

/// Tail-jump stub (`sub rsp, 0xB8` only around `on_enter_tail`, then `add rsp, 0xB8`
/// and fall directly into `trampoline_tail` with original RSP, GPRs, XMM0-XMM5,
/// and all stack arguments intact):
/// - `[rsp+0x00..0x20]`: Win64 shadow space
/// - `[rsp+0x20..0x50]`: `CallCtx`
/// - `[rsp+0x50..0xB0]`: saved `xmm0..xmm5` (16-byte aligned)
fn build_tail_stub(
    site_idx: u8,
    control_addr: usize,
    displaced: &[u8],
    resume_addr: usize,
) -> BuiltStub {
    let mut c = Vec::with_capacity(280);

    // Fast bypass: mov r10, control_addr; cmp qword [r10+8], 0; je trampoline_tail
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0x49, 0x83, 0x7A, 0x08, 0x00]); // cmp qword ptr [r10+0x08], 0
    c.extend_from_slice(&[0x0F, 0x84, 0, 0, 0, 0]);
    let je_bypass_disp = c.len() - 4;

    // Framed section begins here (prolog: 7-byte `sub rsp, 0xB8`).
    let frame_begin = c.len();
    c.extend_from_slice(&[0x48, 0x81, 0xEC]);
    c.extend_from_slice(&u32::from(TAIL_FRAME_SIZE).to_le_bytes());

    // Save CallCtx at [rsp + 0x20..0x50]
    c.extend_from_slice(&[0x48, 0x89, 0x4C, 0x24, 0x20]); // mov [rsp+0x20], rcx
    c.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x28]); // mov [rsp+0x28], rdx
    c.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x30]); // mov [rsp+0x30], r8
    c.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x38]); // mov [rsp+0x38], r9
    c.extend_from_slice(&[0x48, 0x8B, 0x84, 0x24]); // mov rax, [rsp+0xB8]
    c.extend_from_slice(&u32::from(TAIL_FRAME_SIZE).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x40]); // mov [rsp+0x40], rax
    c.extend_from_slice(&[0x48, 0x8D, 0x84, 0x24]); // lea rax, [rsp+0xB8]
    c.extend_from_slice(&u32::from(TAIL_FRAME_SIZE).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x89, 0x44, 0x24, 0x48]); // mov [rsp+0x48], rax

    // Save volatile XMM0-XMM5 across on_enter_tail (unaligned moves tolerate misaligned entry RSP).
    for reg in 0..6u8 {
        emit_movups_store_xmm(&mut c, reg, 0x50 + i32::from(reg) * 16);
    }

    // Dekker enter gate: lock inc [r10+0x10]; mov rax, [r10+0x28]; test rax, rax; jz skip
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x42, 0x10]);
    c.extend_from_slice(&[0x49, 0x8B, 0x42, 0x28]);
    c.extend_from_slice(&[0x48, 0x85, 0xC0]);
    c.extend_from_slice(&[0x74, 0x00]);
    let jz_skip = c.len() - 1;

    // call on_enter_tail(ecx = site_idx, rdx = &CallCtx)
    c.push(0xB9);
    c.extend_from_slice(&u32::from(site_idx).to_le_bytes());
    c.extend_from_slice(&[0x48, 0x8D, 0x54, 0x24, 0x20]); // lea rdx, [rsp+0x20]
    c.extend_from_slice(&[0xFF, 0xD0]); // call rax

    let skip = c.len();
    c[jz_skip] = u8::try_from(skip - (jz_skip + 1)).expect("short jz skip");

    // Reload control_addr and lock dec [r10+0x10]
    c.extend_from_slice(&[0x49, 0xBA]);
    c.extend_from_slice(&(control_addr as u64).to_le_bytes());
    c.extend_from_slice(&[0xF0, 0x49, 0xFF, 0x4A, 0x10]);

    // Restore XMM0-XMM5, GPRs, and unwind frame before falling into trampoline_tail.
    for reg in 0..6u8 {
        emit_movups_load_xmm(&mut c, reg, 0x50 + i32::from(reg) * 16);
    }
    c.extend_from_slice(&[0x48, 0x8B, 0x4C, 0x24, 0x20]); // mov rcx, [rsp+0x20]
    c.extend_from_slice(&[0x48, 0x8B, 0x54, 0x24, 0x28]); // mov rdx, [rsp+0x28]
    c.extend_from_slice(&[0x4C, 0x8B, 0x44, 0x24, 0x30]); // mov r8,  [rsp+0x30]
    c.extend_from_slice(&[0x4C, 0x8B, 0x4C, 0x24, 0x38]); // mov r9,  [rsp+0x38]
    c.extend_from_slice(&[0x48, 0x81, 0xC4]); // add rsp, 0xB8
    c.extend_from_slice(&u32::from(TAIL_FRAME_SIZE).to_le_bytes());
    let frame_end = c.len();

    // trampoline_tail: displaced original bytes + far jump back to target + displaced.len()
    let tramp = c.len();
    let bypass_rel = i32::try_from(tramp as isize - (je_bypass_disp as isize + 4)).expect("rel32 bypass");
    c[je_bypass_disp..je_bypass_disp + 4].copy_from_slice(&bypass_rel.to_le_bytes());

    c.extend_from_slice(displaced);
    c.extend_from_slice(&crate::entry_hook::far_jump(resume_addr));
    let tramp_end = c.len();
    assert!(tramp_end <= STUB_SLOT, "tail stub size {tramp_end} exceeds slot {STUB_SLOT}");
    BuiltStub {
        code: c,
        frame_begin,
        frame_end,
        frame_size: TAIL_FRAME_SIZE,
        tramp_begin: tramp,
        tramp_end,
    }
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
    /// Thread that ran the mod's tick when logging started (not a permanent main thread:
    /// the game runs ticks and spawn sites across an 8-thread worker pool).
    pub start_tick_tid: u32,
    pub by_site: BTreeMap<Site, Counts>,
    pub by_tid: BTreeMap<u32, (u64, u16)>, // (hits, bitmask of sites hit)
    pub by_pop_src: BTreeMap<(Site, Option<u32>, Option<u8>), Counts>,
    pub by_caller: BTreeMap<(Site, Option<u64>), Counts>,
}

impl Summary {
    pub(crate) fn ingest(&mut self, rec: &RawRecord) {
        let Some(site) = Site::from_u8(rec.site) else {
            return;
        };
        let refused = (rec.flags & FLAG_HAS_RET) != 0 && (rec.flags & FLAG_REFUSED) != 0;
        self.total_hits += 1;
        if refused {
            self.total_refused += 1;
        }
        self.by_site.entry(site).or_default().add(refused);
        let tid_entry = self.by_tid.entry(rec.tid).or_insert((0, 0));
        tid_entry.0 += 1;
        tid_entry.1 |= 1u16 << rec.site;

        let pop = (rec.flags & FLAG_HAS_POP != 0).then_some(rec.pop_type);
        let src = (rec.flags & FLAG_HAS_SRC != 0).then_some(rec.source_tag);
        self.by_pop_src.entry((site, pop, src)).or_default().add(refused);

        let caller = (rec.flags & FLAG_CALLER_IN_TITLE != 0).then_some(rec.caller_rva);
        self.by_caller.entry((site, caller)).or_default().add(refused);
    }

    pub(crate) fn format_report(
        &self,
        on: bool,
        hooked: &[Site],
        log_name: Option<&str>,
        stopped_reason: Option<&str>,
    ) -> String {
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
        if let Some(reason) = stopped_reason {
            let _ = writeln!(out, "  log_stopped: {reason}");
        }
        if !self.by_site.is_empty() {
            out.push_str("  sites:");
            for (site, c) in &self.by_site {
                let _ = write!(out, " {}={}(ref={})", site.name(), c.hits, c.refused);
            }
            out.push('\n');
        }
        if !self.by_tid.is_empty() {
            out.push_str("  threads (* = thread that ran the mod's tick when logging started):");
            for (tid, (hits, mask)) in &self.by_tid {
                let start = if *tid == self.start_tick_tid && self.start_tick_tid != 0 { "*" } else { "" };
                let _ = write!(out, " {tid}{start}={hits}(m={mask:02x})");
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
    if rec.flags & FLAG_HAS_RET != 0 {
        let refused = u8::from((rec.flags & FLAG_REFUSED) != 0);
        let _ = write!(line, " ret={} refused={refused}", rec.ret_val);
    } else {
        line.push_str(" ret=? refused=?");
    }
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
    if rec.flags & FLAG_SYNTHETIC_REFUSE != 0 {
        line.push_str(" synth=1");
    }
    line.push('\n');
    line
}

pub(crate) fn format_player(tick_ms: u64, pos: [f32; 3]) -> String {
    format!("{tick_ms} player pos={:.2},{:.2},{:.2}\n", pos[0], pos[1], pos[2])
}

// ---------------------------------------------------------------------------
// Runtime state, hook installation, hot-reload adoption, draining, teardown
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct InstalledHook {
    site: Site,
    at: usize,
    original: Vec<u8>,
    jump: Vec<u8>,
}

/// Never-freed code pages and control block(s) shared across on/off cycles.
struct StubPages {
    base: usize,
    control: *const StubControl,
    /// Any additional control pages adopted from earlier hot-reloaded instances
    /// if two sites happened to carry different control pointers.
    extra_controls: Vec<*const StubControl>,
    slots: [usize; Site::COUNT],
}

impl StubPages {
    fn all_controls(&self) -> Vec<*const StubControl> {
        let mut out = Vec::with_capacity(1 + self.extra_controls.len());
        out.push(self.control);
        for &c in &self.extra_controls {
            if !out.contains(&c) {
                out.push(c);
            }
        }
        out
    }

    fn note_control(&mut self, ctrl: *const StubControl) {
        if ctrl != self.control && !self.extra_controls.contains(&ctrl) {
            self.extra_controls.push(ctrl);
        }
    }

    fn total_in_flight(&self) -> u64 {
        let mut total = 0u64;
        for ctrl in self.all_controls() {
            // SAFETY: `ctrl` lives on a never-freed RW page.
            total = total.saturating_add(unsafe { (*ctrl).in_flight.load(Ordering::SeqCst) });
        }
        total
    }
}

// SAFETY: `StubPages` is only accessed under the `STATE` mutex, and its
// allocations live for the lifetime of the process.
unsafe impl Send for StubPages {}

struct RefuseSession {
    on: bool,
    config: Option<crate::spawn_refuse::ActiveConfig>,
    started_ms: u64,
    stopped_elapsed_ms: Option<u64>,
    off_reason: Option<String>,
    watchdog: Option<crate::spawn_refuse::Watchdog>,
    last_periodic_log: Option<Instant>,
}

impl RefuseSession {
    const fn new() -> Self {
        Self {
            on: false,
            config: None,
            started_ms: 0,
            stopped_elapsed_ms: None,
            off_reason: None,
            watchdog: None,
            last_periodic_log: None,
        }
    }

    fn elapsed_ms(&self, now_ms: u64) -> u64 {
        if self.on {
            now_ms.saturating_sub(self.started_ms)
        } else {
            self.stopped_elapsed_ms.unwrap_or(0)
        }
    }

    fn recent_rate(&self) -> f64 {
        self.watchdog
            .as_ref()
            .map_or(0.0, crate::spawn_refuse::Watchdog::last_rate_per_sec)
    }
}

struct ProbeState {
    on: bool,
    refuse: RefuseSession,
    pages: Option<StubPages>,
    installed: Vec<InstalledHook>,
    /// Hooks whose original entry bytes could not be restored during an earlier
    /// `off` (still safely parked on our never-freed bypass stub); re-adopted on
    /// a subsequent `on` and retried on every subsequent `off` / unload.
    stuck_hooks: Vec<InstalledHook>,
    file: Option<BufWriter<File>>,
    file_name: Option<String>,
    bytes: u64,
    byte_limit: u64,
    stopped_reason: Option<String>,
    stop_logged: bool,
    last_flush: Option<Instant>,
    last_player: Option<Instant>,
    summary: Summary,
}

impl ProbeState {
    const fn new() -> Self {
        Self {
            on: false,
            refuse: RefuseSession::new(),
            pages: None,
            installed: Vec::new(),
            stuck_hooks: Vec::new(),
            file: None,
            file_name: None,
            bytes: 0,
            byte_limit: MOST_BYTES,
            stopped_reason: None,
            stop_logged: false,
            last_flush: None,
            last_player: None,
            summary: Summary {
                total_hits: 0,
                total_refused: 0,
                dropped: 0,
                start_tick_tid: 0,
                by_site: BTreeMap::new(),
                by_tid: BTreeMap::new(),
                by_pop_src: BTreeMap::new(),
                by_caller: BTreeMap::new(),
            },
        }
    }

    fn open_log(&mut self, folder: &Path, wall: Duration, start_tick_tid: u32) -> io::Result<String> {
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
            "0 start unix_s={} build={} start_tid={start_tick_tid} v=2\n",
            stamp,
            crate::update::BUILD
        );
        writer.write_all(head.as_bytes())?;
        self.bytes = head.len() as u64;
        self.byte_limit = MOST_BYTES;
        self.file = Some(writer);
        self.file_name = Some(name.clone());
        self.stopped_reason = None;
        self.stop_logged = false;
        self.last_flush = Some(Instant::now());
        Ok(name)
    }

    fn note_log_stopped(&mut self, reason: String) -> Option<String> {
        self.stopped_reason = Some(reason.clone());
        if !self.stop_logged {
            self.stop_logged = true;
            Some(format!(
                "spawnprobe: file logging stopped ({reason}); running totals continue"
            ))
        } else {
            None
        }
    }

    /// Writes a row to the open log file. Returns a once-only warning message
    /// if the size cap or a write error stopped file logging.
    fn write_row(&mut self, row: &str) -> Option<String> {
        if self.stopped_reason.is_some() {
            return None;
        }
        let Some(writer) = self.file.as_mut() else {
            return None;
        };
        let next = self.bytes.saturating_add(row.len() as u64);
        if next > self.byte_limit {
            let _ = writer.flush();
            self.file = None;
            return self.note_log_stopped(format!("size limit reached ({} bytes)", self.byte_limit));
        }
        if let Err(e) = writer.write_all(row.as_bytes()) {
            self.file = None;
            return self.note_log_stopped(format!("write failed: {e}"));
        }
        self.bytes = next;
        None
    }

    fn maybe_flush(&mut self) -> Option<String> {
        if self.last_flush.is_none_or(|at| at.elapsed() >= FLUSH_EVERY)
            && let Some(writer) = self.file.as_mut()
        {
            if let Err(e) = writer.flush() {
                self.file = None;
                return self.note_log_stopped(format!("flush failed: {e}"));
            }
            self.last_flush = Some(Instant::now());
        }
        None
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

/// Allocates `size` bytes of RWX memory within `rel32` reach of `near`.
fn pages_near(near: usize, size: usize) -> Option<usize> {
    const STEP: usize = 0x1_0000;
    let start = near & !(STEP - 1);
    for i in 1..0x7000usize {
        for at in [start.checked_sub(i * STEP), start.checked_add(i * STEP)]
            .into_iter()
            .flatten()
        {
            // SAFETY: requests a private region at `at`; null if already taken.
            let p = unsafe {
                VirtualAlloc(at as *const _, size, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE)
            } as usize;
            if p != 0 {
                return Some(p);
            }
        }
    }
    None
}

/// Keeps this copy of `sixm.dll` mapped until process exit if an unload wait
/// ever timed out with a callback still in flight (same pattern as `own_models/hook.rs`).
fn pin_this_dll() -> bool {
    fn here() {}
    let mut module = std::ptr::null_mut();
    // SAFETY: queries and pins the module containing `here`.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            here as fn() as *const u16,
            &mut module,
        ) != 0
    }
}

/// Stops all callbacks on `controls` using Dekker SeqCst ordering and waits for
/// `in_flight == 0`. Returns the total remaining in-flight count (0 on success).
fn quiesce_controls(controls: &[*const StubControl], limit: Duration) -> u64 {
    for &ctrl in controls {
        // SAFETY: `ctrl` lives on a never-freed RW page.
        unsafe {
            (*ctrl).active.store(0, Ordering::SeqCst);
            (*ctrl).on_enter.swap(0, Ordering::SeqCst);
            (*ctrl).on_exit.swap(0, Ordering::SeqCst);
            (*ctrl).on_enter_tail.swap(0, Ordering::SeqCst);
        }
    }
    let deadline = Instant::now() + limit;
    loop {
        let mut remaining = 0u64;
        for &ctrl in controls {
            // SAFETY: `ctrl` lives on a never-freed RW page.
            remaining = remaining.saturating_add(unsafe { (*ctrl).in_flight.load(Ordering::SeqCst) });
        }
        if remaining == 0 || Instant::now() >= deadline {
            return remaining;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AdoptedStub {
    slot: usize,
    code_len: usize,
    control: usize,
    jump: Vec<u8>,
}

/// Recognises a `jmp rel32` at `at` that points to a stub built by this module
/// (including from a previous DLL instance before a hot reload). Verifies the
/// control block's magic, ABI layout fingerprint, displaced-prologue unwind
/// support, and every byte of the stub code.
fn recognize_existing_stub(
    at: usize,
    spec: &SiteSpec,
    resume_addr: usize,
) -> Option<AdoptedStub> {
    let displaced = &spec.expected[..spec.displaced];
    unwind_info_for_displaced(displaced)?;

    let mut jump = vec![0u8; spec.displaced];
    if !crate::pool::copy(at, &mut jump) {
        return None;
    }
    if jump[0] != 0xE9 || !jump[5..].iter().all(|&b| b == 0x90) {
        return None;
    }
    let rel = i32::from_le_bytes(jump[1..5].try_into().ok()?);
    let slot = (at.checked_add(5)?).checked_add_signed(rel as isize)?;
    // Every stub starts with `mov r10, imm64` (`49 BA <u64 control_addr>`).
    let mut head = [0u8; 10];
    if !crate::pool::copy(slot, &mut head) || head[..2] != [0x49, 0xBA] {
        return None;
    }
    let control_addr = u64::from_le_bytes(head[2..10].try_into().ok()?) as usize;
    if control_addr == 0 || !crate::pool::readable(control_addr, size_of::<StubControl>()) {
        return None;
    }
    let mut magic_bytes = [0u8; 8];
    if !crate::pool::copy(control_addr + offset_of!(StubControl, magic), &mut magic_bytes)
        || u64::from_le_bytes(magic_bytes) != STUB_CONTROL_MAGIC
    {
        return None;
    }
    let mut layout_bytes = [0u8; 8];
    if !crate::pool::copy(control_addr + offset_of!(StubControl, layout_hash), &mut layout_bytes)
        || u64::from_le_bytes(layout_bytes) != ABI_LAYOUT_HASH
    {
        return None;
    }
    let expected = build_site_stub(
        spec.site as u8,
        control_addr,
        displaced,
        resume_addr,
        spec.stub_kind,
    );
    let mut actual = vec![0u8; expected.code.len()];
    if !crate::pool::copy(slot, &mut actual) || actual != expected.code {
        return None;
    }
    Some(AdoptedStub {
        slot,
        code_len: expected.code.len(),
        control: control_addr,
        jump,
    })
}

/// Registers adopted stub code with `crash_place` so a crash inside a stub
/// left behind by a previous hot-reloaded DLL instance is labelled `spawn_probe`.
fn register_adopted_code(reloaded: &[Option<AdoptedStub>; Site::COUNT]) {
    if let Some(first) = reloaded[0].as_ref() {
        let base_page = first.slot;
        let all_on_one_page = reloaded
            .iter()
            .enumerate()
            .all(|(i, a)| a.as_ref().is_some_and(|s| s.slot == base_page + i * STUB_SLOT));
        if all_on_one_page {
            crate::crash_place::register_code("spawn_probe", base_page, Site::COUNT * STUB_SLOT);
            return;
        }
    }
    for adopted in reloaded.iter().flatten() {
        crate::crash_place::register_code("spawn_probe", adopted.slot, adopted.code_len);
    }
}

/// Resolves `StubPages` for `base`: when all sites were adopted from a prior
/// hot-reloaded instance, reuses those pages directly without allocating a
/// fresh page; otherwise allocates fresh pages for the remaining sites.
fn resolve_stub_pages(
    base: usize,
    reloaded: &[Option<AdoptedStub>; Site::COUNT],
    allocate_fn: impl FnOnce(usize, Option<usize>) -> Result<StubPages, String>,
) -> Result<StubPages, String> {
    if reloaded.iter().all(Option::is_some) {
        let first_ctrl = reloaded[0].as_ref().unwrap().control as *const StubControl;
        let mut pages = StubPages {
            base,
            control: first_ctrl,
            extra_controls: Vec::new(),
            slots: [0usize; Site::COUNT],
        };
        for (i, found) in reloaded.iter().enumerate() {
            let adopted = found.as_ref().unwrap();
            pages.slots[i] = adopted.slot;
            pages.note_control(adopted.control as *const StubControl);
        }
        register_adopted_code(reloaded);
        return Ok(pages);
    }

    let first_reloaded_ctrl = reloaded.iter().flatten().next().map(|a| a.control);
    let mut pages = allocate_fn(base, first_reloaded_ctrl)?;
    for found in reloaded.iter().flatten() {
        pages.note_control(found.control as *const StubControl);
    }
    register_adopted_code(reloaded);
    Ok(pages)
}

fn allocate_pages(base: usize, existing_control: Option<usize>) -> Result<StubPages, String> {
    let control = if let Some(addr) = existing_control {
        addr as *const StubControl
    } else {
        // Allocate the control block on its own never-freed RW page.
        // SAFETY: Private zero-initialized RW page kept for the lifetime of the process.
        let data = unsafe {
            VirtualAlloc(std::ptr::null(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE)
        };
        if data.is_null() {
            return Err("could not allocate control page".into());
        }
        // SAFETY: freshly allocated 4096-byte RW page.
        unsafe {
            (*(data as *mut StubControl)).magic = STUB_CONTROL_MAGIC;
            (*(data as *mut StubControl)).layout_hash = ABI_LAYOUT_HASH;
        }
        data as *const StubControl
    };

    // Allocate 2 pages (8192 bytes) within rel32 reach of all 10 sites
    // (spanning 0x75E9B0..0x54187A0; centering at +0x2C00000 keeps all 10 within ~40 MiB).
    let code_page = pages_near(base + 0x02C0_0000, STUB_ALLOC_BYTES)
        .ok_or_else(|| "no executable pages near the title".to_owned())?;

    let unwind_call_off = Site::COUNT * STUB_SLOT;
    let unwind_tail_off = unwind_call_off + 8;
    let mut cursor = unwind_tail_off + 8;

    let unwind_call = unwind_info_alloc_large(CALL_FRAME_SIZE);
    let unwind_tail = unwind_info_alloc_large(TAIL_FRAME_SIZE);
    let mut slots = [0usize; Site::COUNT];
    let mut entries: Vec<IMAGE_RUNTIME_FUNCTION_ENTRY> = Vec::with_capacity(Site::COUNT * 2);

    for (i, spec) in SITES.iter().enumerate() {
        let displaced = &spec.expected[..spec.displaced];
        let Some(tramp_unwind) = unwind_info_for_displaced(displaced) else {
            continue;
        };
        assert_eq!(cursor % 4, 0);
        assert_eq!(tramp_unwind.len() % 4, 0);
        let tramp_unwind_off = cursor;
        cursor += tramp_unwind.len();
        assert!(cursor <= STUB_ALLOC_BYTES, "stub unwind overflow");

        let slot_off = i * STUB_SLOT;
        let slot = code_page + slot_off;
        let built = build_site_stub(
            spec.site as u8,
            control as usize,
            displaced,
            base + spec.rva + spec.displaced,
            spec.stub_kind,
        );
        // SAFETY: `slot` and `code_page + tramp_unwind_off` lie inside our freshly allocated RWX region.
        unsafe {
            std::ptr::copy_nonoverlapping(built.code.as_ptr(), slot as *mut u8, built.code.len());
            std::ptr::copy_nonoverlapping(
                tramp_unwind.as_ptr(),
                (code_page + tramp_unwind_off) as *mut u8,
                tramp_unwind.len(),
            );
        }
        slots[i] = slot;

        let stub_unwind_off = match built.frame_size {
            CALL_FRAME_SIZE => unwind_call_off,
            TAIL_FRAME_SIZE => unwind_tail_off,
            other => unreachable!("unexpected stub frame size {other}"),
        };
        let mut stub_entry = IMAGE_RUNTIME_FUNCTION_ENTRY::default();
        stub_entry.BeginAddress = (slot_off + built.frame_begin) as u32;
        stub_entry.EndAddress = (slot_off + built.frame_end) as u32;
        stub_entry.Anonymous.UnwindData = stub_unwind_off as u32;
        entries.push(stub_entry);

        let mut tramp_entry = IMAGE_RUNTIME_FUNCTION_ENTRY::default();
        tramp_entry.BeginAddress = (slot_off + built.tramp_begin) as u32;
        tramp_entry.EndAddress = (slot_off + built.tramp_end) as u32;
        tramp_entry.Anonymous.UnwindData = tramp_unwind_off as u32;
        entries.push(tramp_entry);
    }

    let table_off = cursor;
    let table_end = table_off + entries.len() * size_of::<IMAGE_RUNTIME_FUNCTION_ENTRY>();
    assert!(table_end <= STUB_ALLOC_BYTES, "stub allocation overflow");

    let mut old = 0u32;
    // SAFETY: write unwind metadata and RUNTIME_FUNCTION table inside our own
    // never-freed allocation, switch to PAGE_EXECUTE_READ (W^X), flush icache,
    // and register unwind info with Windows.
    unsafe {
        std::ptr::copy_nonoverlapping(
            unwind_call.as_ptr(),
            (code_page + unwind_call_off) as *mut u8,
            unwind_call.len(),
        );
        std::ptr::copy_nonoverlapping(
            unwind_tail.as_ptr(),
            (code_page + unwind_tail_off) as *mut u8,
            unwind_tail.len(),
        );
        let table_ptr = (code_page + table_off) as *mut IMAGE_RUNTIME_FUNCTION_ENTRY;
        for (i, entry) in entries.iter().enumerate() {
            table_ptr.add(i).write_unaligned(*entry);
        }
        if VirtualProtect(code_page as *const _, STUB_ALLOC_BYTES, PAGE_EXECUTE_READ, &mut old) == 0
        {
            return Err("could not protect stub code pages".into());
        }
        FlushInstructionCache(GetCurrentProcess(), code_page as *const _, STUB_ALLOC_BYTES);
        if !entries.is_empty()
            && !RtlAddFunctionTable(table_ptr, entries.len() as u32, code_page as u64)
        {
            return Err("RtlAddFunctionTable refused stub unwind table".into());
        }
    }
    crate::crash_place::register_code("spawn_probe", code_page, Site::COUNT * STUB_SLOT);
    Ok(StubPages {
        base,
        control,
        extra_controls: Vec::new(),
        slots,
    })
}

fn replace_with_retries(
    at: usize,
    expected: &[u8],
    new: &[u8],
) -> Result<(), crate::code_patch::Fault> {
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

/// Restores `hooks` using `patch_fn(at, current_jump, original)`.
/// When `patch_fn` returns `Err(fault)` with `fault.written == true`, the
/// original bytes were already copied back (only protection/icache cleanup
/// failed), so the site counts as restored with a warning rather than stuck.
fn restore_hooks_with(
    hooks: Vec<InstalledHook>,
    mut patch_fn: impl FnMut(usize, &[u8], &[u8]) -> Result<(), crate::code_patch::Fault>,
) -> (usize, Vec<(Site, &'static str)>, Vec<(InstalledHook, &'static str)>) {
    let mut restored = 0usize;
    let mut warnings = Vec::new();
    let mut stuck = Vec::new();
    for h in hooks {
        match patch_fn(h.at, &h.jump, &h.original) {
            Ok(()) => restored += 1,
            Err(fault) if fault.written => {
                restored += 1;
                warnings.push((h.site, fault.reason));
            }
            Err(fault) => stuck.push((h, fault.reason)),
        }
    }
    (restored, warnings, stuck)
}

/// Drains up to `max_records` (or all records when `None`) from `ring` into `s`.
/// Returns any once-only log-stop warning to be logged after releasing `STATE`.
fn drain_from_ring(s: &mut ProbeState, ring: &Ring, max_records: Option<usize>) -> Option<String> {
    let new_drops = ring.take_dropped();
    if new_drops > 0 {
        s.summary.dropped = s.summary.dropped.saturating_add(new_drops);
    }
    let mut warning = None;
    let mut count = 0usize;
    while max_records.is_none_or(|limit| count < limit) {
        let Some(rec) = ring.pop() else {
            break;
        };
        s.summary.ingest(&rec);
        let row = format_hit(&rec);
        if let Some(w) = s.write_row(&row) {
            warning = Some(w);
        }
        count += 1;
    }
    if let Some(w) = s.maybe_flush() {
        warning = warning.or(Some(w));
    }
    warning
}

fn drain_locked(s: &mut ProbeState, max_records: Option<usize>) -> Option<String> {
    let Some(ring) = RING.get() else {
        return None;
    };
    drain_from_ring(s, ring, max_records)
}

fn verify_veh_wrappers(base: usize) -> Option<String> {
    let mut buf = [0u8; VEH_WRAP_EXPECTED.len()];
    let ok_100 = crate::pool::copy(base + VEH_WRAP_100_RVA, &mut buf) && buf == VEH_WRAP_EXPECTED;
    let ok_0b0 = crate::pool::copy(base + VEH_WRAP_0B0_RVA, &mut buf) && buf == VEH_WRAP_EXPECTED;
    VEH_WRAP_100_OK.store(ok_100, Ordering::Release);
    VEH_WRAP_0B0_OK.store(ok_0b0, Ordering::Release);
    if !ok_100 || !ok_0b0 {
        Some(format!(
            "spawnprobe: veh_create wrapper bytes did not match (0x792100={ok_100}, 0x7920b0={ok_0b0}); logging direct caller only"
        ))
    } else {
        None
    }
}

fn publish_callbacks(controls: &[*const StubControl]) {
    for &ctrl in controls {
        // SAFETY: `ctrl` points to our never-freed RW page.
        unsafe {
            (*ctrl)
                .on_enter
                .store(on_enter as *const () as usize, Ordering::SeqCst);
            (*ctrl)
                .on_exit
                .store(on_exit as *const () as usize, Ordering::SeqCst);
            (*ctrl)
                .on_enter_tail
                .store(on_enter_tail as *const () as usize, Ordering::SeqCst);
            (*ctrl).active.store(1, Ordering::SeqCst);
        }
    }
}

/// Ensures all probe sites are patched and returns `(controls, skipped_names)`.
/// If `s.installed` is already populated (for example when `spawnrefuse` armed
/// hooks before `spawnprobe on`, or vice versa), reuses those installed hooks.
fn ensure_hooks_installed_locked(
    s: &mut ProbeState,
    log_to_file: bool,
    log_lines: &mut Vec<String>,
) -> Result<(Vec<*const StubControl>, Vec<&'static str>), String> {
    if !s.installed.is_empty() {
        let controls = s
            .pages
            .as_ref()
            .map(StubPages::all_controls)
            .unwrap_or_default();
        if log_to_file {
            let hooked_sites: Vec<Site> = s.installed.iter().map(|h| h.site).collect();
            for site in hooked_sites {
                if let Some(w) = s.write_row(&format!(
                    "0 hook site={} rva={:#x} status=ok note=already_installed\n",
                    site.name(),
                    site.rva()
                )) {
                    log_lines.push(w);
                }
            }
        }
        crate::spawn_refuse::ENGINE.set_readiness(s.installed.len() == Site::COUNT, true);
        return Ok((controls, Vec::new()));
    }

    let Some(base) = crate::pool::title_if_there() else {
        crate::spawn_refuse::ENGINE.set_readiness(false, false);
        log_lines.push("spawnprobe: title image not found or another build; nothing hooked".into());
        return Err("title image not found or unsupported build".into());
    };
    let image_size = pe_image_size(base);
    TITLE_BASE.store(base, Ordering::Release);
    TITLE_SIZE.store(image_size, Ordering::Release);
    if let Some(warn) = verify_veh_wrappers(base) {
        log_lines.push(warn);
    }

    // Scan for any stubs left in place by a previous hot-reloaded instance so
    // we can reuse their control block and re-adopt those sites cleanly.
    let mut reloaded: [Option<AdoptedStub>; Site::COUNT] = std::array::from_fn(|_| None);
    for (i, spec) in SITES.iter().enumerate() {
        let at = base + spec.rva;
        let resume = at + spec.displaced;
        if let Some(found) = recognize_existing_stub(at, spec, resume) {
            reloaded[i] = Some(found);
        }
    }

    if s.pages.as_ref().is_none_or(|p| p.base != base) {
        s.pages = Some(resolve_stub_pages(base, &reloaded, allocate_pages)?);
    } else if let Some(pages) = s.pages.as_mut() {
        for found in reloaded.iter().flatten() {
            pages.note_control(found.control as *const StubControl);
        }
        register_adopted_code(&reloaded);
    }
    let (controls, slots) = {
        let pages = s.pages.as_ref().unwrap();
        (pages.all_controls(), pages.slots)
    };

    // Keep `active = 0` and callbacks zeroed while patching entries so no
    // thread can enter callbacks before every hook is installed.
    let _ = quiesce_controls(&controls, DISABLE_WAIT);

    let mut installed = Vec::new();
    let mut skipped = Vec::new();
    let prev_stuck = std::mem::take(&mut s.stuck_hooks);
    for (i, spec) in SITES.iter().enumerate() {
        let at = base + spec.rva;
        let original = spec.expected[..spec.displaced].to_vec();

        if unwind_info_for_displaced(&original).is_none() || slots[i] == 0 {
            log_lines.push(format!(
                "spawnprobe: skipped {} at title+{:#x}: unsupported displaced prologue for unwind",
                spec.site.name(),
                spec.rva
            ));
            if log_to_file
                && let Some(w) = s.write_row(&format!(
                    "0 hook site={} rva={:#x} status=skipped reason=unwind_unsupported\n",
                    spec.site.name(),
                    spec.rva
                ))
            {
                log_lines.push(w);
            }
            skipped.push(spec.site.name());
            continue;
        }

        if let Some(prev) = prev_stuck.iter().find(|h| h.site == spec.site && h.at == at) {
            let mut now = vec![0u8; prev.jump.len()];
            if crate::pool::copy(at, &mut now) && now == prev.jump {
                if log_to_file
                    && let Some(w) = s.write_row(&format!(
                        "0 hook site={} rva={:#x} status=ok note=reused\n",
                        spec.site.name(),
                        spec.rva
                    ))
                {
                    log_lines.push(w);
                }
                installed.push(prev.clone());
                continue;
            }
        }
        if let Some(adopted) = reloaded[i].take() {
            if log_to_file
                && let Some(w) = s.write_row(&format!(
                    "0 hook site={} rva={:#x} status=ok note=reused_after_reload\n",
                    spec.site.name(),
                    spec.rva
                ))
            {
                log_lines.push(w);
            }
            installed.push(InstalledHook {
                site: spec.site,
                at,
                original,
                jump: adopted.jump,
            });
            continue;
        }

        let mut got = vec![0u8; spec.expected.len()];
        if !crate::pool::copy(at, &mut got) {
            log_lines.push(format!(
                "spawnprobe: skipped {} at title+{:#x}: unreadable",
                spec.site.name(),
                spec.rva
            ));
            if log_to_file
                && let Some(w) = s.write_row(&format!(
                    "0 hook site={} rva={:#x} status=skipped reason=unreadable\n",
                    spec.site.name(),
                    spec.rva
                ))
            {
                log_lines.push(w);
            }
            skipped.push(spec.site.name());
            continue;
        }
        if got != spec.expected {
            log_lines.push(format!(
                "spawnprobe: skipped {} at title+{:#x}: bytes differ",
                spec.site.name(),
                spec.rva
            ));
            if log_to_file
                && let Some(w) = s.write_row(&format!(
                    "0 hook site={} rva={:#x} status=skipped reason=mismatch\n",
                    spec.site.name(),
                    spec.rva
                ))
            {
                log_lines.push(w);
            }
            skipped.push(spec.site.name());
            continue;
        }
        let Some(jump) = crate::entry_hook::near_jump(at, slots[i], spec.displaced) else {
            log_lines.push(format!(
                "spawnprobe: skipped {} at title+{:#x}: stub out of rel32 reach",
                spec.site.name(),
                spec.rva
            ));
            if log_to_file
                && let Some(w) = s.write_row(&format!(
                    "0 hook site={} rva={:#x} status=skipped reason=reach\n",
                    spec.site.name(),
                    spec.rva
                ))
            {
                log_lines.push(w);
            }
            skipped.push(spec.site.name());
            continue;
        };
        match replace_with_retries(at, &original, &jump) {
            Ok(()) => {
                if log_to_file
                    && let Some(w) = s.write_row(&format!(
                        "0 hook site={} rva={:#x} status=ok\n",
                        spec.site.name(),
                        spec.rva
                    ))
                {
                    log_lines.push(w);
                }
                installed.push(InstalledHook {
                    site: spec.site,
                    at,
                    original,
                    jump,
                });
            }
            Err(fault) if fault.written => {
                // Bytes were written; track so `off`/unload restores them and report status=ok.
                log_lines.push(format!(
                    "spawnprobe: hooked {} at title+{:#x} with warning: {}",
                    spec.site.name(),
                    spec.rva,
                    fault.reason
                ));
                if log_to_file
                    && let Some(w) = s.write_row(&format!(
                        "0 hook site={} rva={:#x} status=ok note=protect_or_cache_warn\n",
                        spec.site.name(),
                        spec.rva
                    ))
                {
                    log_lines.push(w);
                }
                installed.push(InstalledHook {
                    site: spec.site,
                    at,
                    original,
                    jump,
                });
            }
            Err(fault) => {
                log_lines.push(format!(
                    "spawnprobe: skipped {} at title+{:#x}: {}",
                    spec.site.name(),
                    spec.rva,
                    fault.reason
                ));
                if log_to_file
                    && let Some(w) = s.write_row(&format!(
                        "0 hook site={} rva={:#x} status=skipped reason=patch_failed\n",
                        spec.site.name(),
                        spec.rva
                    ))
                {
                    log_lines.push(w);
                }
                skipped.push(spec.site.name());
            }
        }
    }

    if installed.is_empty() {
        crate::spawn_refuse::ENGINE.set_readiness(false, false);
        return Err("no spawn probe sites could be hooked".into());
    }

    s.installed = installed;
    crate::spawn_refuse::ENGINE.set_readiness(s.installed.len() == Site::COUNT, true);
    Ok((controls, skipped))
}

/// Starts the probe: verifies build bytes (including `VehCreate` wrappers),
/// adopts any stubs left by a previous hot-reloaded instance, installs detours
/// only where bytes and unwind metadata match, opens the log file, and activates
/// callbacks ONLY after all hooks are in place.
fn enable(m: &Mod) -> Result<String, String> {
    if cfg!(test) {
        return Err("spawnprobe disabled in tests".into());
    }
    let mut log_lines: Vec<String> = Vec::new();
    let result = {
        let mut s = state();
        enable_locked(&mut s, &mut log_lines)
    };
    for line in &log_lines {
        m.log(line);
    }
    result
}

fn enable_locked(s: &mut ProbeState, log_lines: &mut Vec<String>) -> Result<String, String> {
    if s.on {
        let hooked: Vec<Site> = s.installed.iter().map(|h| h.site).collect();
        return Ok(format!(
            "spawnprobe already on ({}/{} sites, file={})",
            hooked.len(),
            Site::COUNT,
            s.file_name.as_deref().unwrap_or("none")
        ));
    }
    if s.installed.is_empty() && crate::pool::title_if_there().is_none() {
        crate::spawn_refuse::ENGINE.set_readiness(false, false);
        log_lines.push("spawnprobe: title image not found or another build; nothing hooked".into());
        return Err("title image not found or unsupported build".into());
    }

    // Lazily allocate the 8192-slot ring on the heap before any hook can fire.
    let ring = ring_or_init();
    while ring.pop().is_some() {}
    let _ = ring.take_dropped();
    s.summary = Summary::default();
    if !s.refuse.on {
        reset_site_counters();
    }
    // SAFETY: `GetCurrentThreadId` and `GetTickCount64` are wait-free reads.
    let start_tick_tid = unsafe { GetCurrentThreadId() };
    s.summary.start_tick_tid = start_tick_tid;
    START_TICK_MS.store(unsafe { GetTickCount64() }, Ordering::Release);
    s.last_player = None;

    let folder = logs_dir().ok_or_else(|| "LOCALAPPDATA not set".to_owned())?;
    let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let file_name = s
        .open_log(&folder, wall, start_tick_tid)
        .map_err(|e| format!("could not open log: {e}"))?;

    let (controls, skipped) = match ensure_hooks_installed_locked(s, true, log_lines) {
        Ok(res) => res,
        Err(e) => {
            s.close_log();
            return Err(e);
        }
    };

    // Publish callbacks and activate ONLY after all hooks are in place.
    publish_callbacks(&controls);

    s.on = true;
    ACTIVE.store(true, Ordering::Release);
    if let Some(w) = s.maybe_flush() {
        log_lines.push(w);
    }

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
    log_lines.push(summary.clone());
    Ok(summary)
}

/// Immediately disarms active refusal under `STATE` lock, drains in-flight
/// decisions (bounded), and emits the final `ev=spawn_refuse` log line.
/// Always clears `ENGINE` atomically first.
fn disarm_refuse_locked(
    s: &mut ProbeState,
    state_label: &str,
    reason_tag: &str,
    reason_human: &str,
    now_ms: u64,
    log_lines: &mut Vec<String>,
) -> Option<String> {
    let remaining = crate::spawn_refuse::ENGINE.disarm();
    if remaining != 0 {
        log_lines.push(format!(
            "spawnrefuse: warning: {remaining} decision(s) still in flight after {}ms on disarm",
            crate::spawn_refuse::DISARM_DRAIN_WAIT.as_millis()
        ));
    }
    if !s.refuse.on {
        return None;
    }
    let elapsed_ms = now_ms.saturating_sub(s.refuse.started_ms);
    s.refuse.on = false;
    s.refuse.stopped_elapsed_ms = Some(elapsed_ms);
    s.refuse.off_reason = Some(reason_human.to_owned());

    let cfg = s.refuse.config?;
    let snap = crate::spawn_refuse::ENGINE.snapshot();
    let (site_hits, _) = snapshot_site_counters();
    let rate = s.refuse.recent_rate();
    let ev = crate::spawn_refuse::format_event_line(
        state_label,
        Some(reason_tag),
        &cfg,
        elapsed_ms,
        rate,
        &snap,
        &site_hits,
    );
    log_lines.push(ev);
    let sel = snap.classes[cfg.class as usize];
    Some(format!(
        "spawnrefuse off ({reason_human}): class={} refused={} allow_in={} allow_out={} max_50ms={}",
        cfg.class.name(),
        sel.refused,
        sel.allowed_inside,
        sel.allowed_outside,
        sel.max_per_50ms,
    ))
}

fn disable_locked(
    s: &mut ProbeState,
    unloading: bool,
    patch_fn: impl FnMut(usize, &[u8], &[u8]) -> Result<(), crate::code_patch::Fault>,
) -> (String, Vec<String>) {
    let limit = if unloading { UNLOAD_WAIT } else { DISABLE_WAIT };
    disable_locked_with(s, unloading, limit, patch_fn, pin_this_dll)
}

fn disable_locked_with(
    s: &mut ProbeState,
    unloading: bool,
    wait_limit: Duration,
    patch_fn: impl FnMut(usize, &[u8], &[u8]) -> Result<(), crate::code_patch::Fault>,
    mut pin_fn: impl FnMut() -> bool,
) -> (String, Vec<String>) {
    let was_on = s.on;
    let was_refuse_on = s.refuse.on;
    let has_work = was_on
        || was_refuse_on
        || !s.installed.is_empty()
        || !s.stuck_hooks.is_empty()
        || s.file.is_some()
        || any_in_flight(s);

    // 0. Always turn refusal off FIRST before quiescing or unhooking (also
    //    guarantees `spawnprobe off` while refusal is active disarms refusal first).
    let mut log_lines: Vec<String> = Vec::new();
    crate::spawn_refuse::ENGINE.set_readiness(false, false);
    if was_refuse_on {
        // SAFETY: `GetTickCount64` is a wait-free read.
        let now_ms = unsafe { GetTickCount64() };
        let (tag, human) = if unloading {
            ("dll_unload", "dll unload")
        } else {
            ("spawnprobe_off", "turned off before spawnprobe off")
        };
        if let Some(summary) = disarm_refuse_locked(s, "off", tag, human, now_ms, &mut log_lines) {
            log_lines.push(summary);
        }
    } else {
        crate::spawn_refuse::ENGINE.disarm();
    }

    if !has_work && !(unloading && s.pages.is_some()) {
        return ("spawnprobe already off".into(), Vec::new());
    }

    // 1. Dekker shutdown: zero active and callback pointers with SeqCst before
    //    observing `in_flight`. Sleep 1 ms per iteration while waiting.
    //    On unload, always run the long wait and DLL pin fallback whenever stub
    //    pages exist (even if an earlier `spawnprobe off` already timed out and
    //    marked the probe off while a callback was still stalled).
    if let Some(pages) = s.pages.as_ref() {
        let controls = pages.all_controls();
        let remaining = quiesce_controls(&controls, wait_limit);
        if remaining != 0 {
            if unloading {
                if pin_fn() {
                    log_lines.push(format!(
                        "spawnprobe: warning: {remaining} callback(s) still in flight after {}s on unload; pinned DLL instead of freeing",
                        wait_limit.as_secs()
                    ));
                } else {
                    log_lines.push(format!(
                        "spawnprobe: warning: {remaining} callback(s) still in flight on unload and DLL pin failed; waiting until drained"
                    ));
                    // Never return to the unloader while a thread is still in our DLL.
                    while quiesce_controls(&controls, Duration::from_secs(1)) != 0 {}
                }
            } else {
                log_lines.push(format!(
                    "spawnprobe: warning: {remaining} callback(s) still in flight after {}s",
                    wait_limit.as_secs()
                ));
            }
        }
    }

    // 2. Restore original entry bytes on every hooked site and retry any stuck hooks.
    let mut to_restore = std::mem::take(&mut s.installed);
    to_restore.extend(std::mem::take(&mut s.stuck_hooks));
    let (restored, restore_warnings, still_stuck) = restore_hooks_with(to_restore, patch_fn);
    for (site, reason) in restore_warnings {
        log_lines.push(format!(
            "spawnprobe: restored {} with warning: {reason}",
            site.name()
        ));
    }
    let left_bypassed = still_stuck.len();
    for (h, reason) in still_stuck {
        log_lines.push(format!(
            "spawnprobe: could not restore {} ({reason}); left on never-freed bypass stub",
            h.site.name()
        ));
        s.stuck_hooks.push(h);
    }

    // 3. Drain remaining records fully and close the log file (if a session was open).
    if let Some(w) = drain_locked(s, None) {
        log_lines.push(w);
    }
    if was_on || s.file.is_some() {
        // SAFETY: `GetTickCount64` is a wait-free read.
        let now_ms =
            unsafe { GetTickCount64() }.saturating_sub(START_TICK_MS.load(Ordering::Relaxed));
        let stop_line = format!(
            "{now_ms} stop total={} refused={} dropped={}\n",
            s.summary.total_hits, s.summary.total_refused, s.summary.dropped
        );
        if let Some(w) = s.write_row(&stop_line) {
            log_lines.push(w);
        }
        s.close_log();
    }
    s.on = false;

    if !has_work && log_lines.is_empty() {
        return ("spawnprobe already off".into(), log_lines);
    }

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
    (msg, log_lines)
}

/// Disables callbacks, waits for `in_flight == 0` (pinning the DLL on unload if
/// the generous upper bound were ever exceeded), restores all patched title
/// entry bytes (including any previously stuck hooks), drains the ring fully,
/// and flushes/closes the log file.
fn disable(m: Option<&Mod>, unloading: bool) -> String {
    let mut s = state();
    ACTIVE.store(false, Ordering::Release);
    let (msg, log_lines) = disable_locked(&mut s, unloading, replace_with_retries);
    drop(s);
    if let Some(m) = m {
        for line in &log_lines {
            m.log(line);
        }
        if !(unloading && msg == "spawnprobe already off" && log_lines.is_empty()) {
            m.log(&msg);
        }
    }
    msg
}

/// Game tick: drains up to `DRAIN_PER_TICK` records from the lock-free ring
/// into the log file, logs player position once a second, and drives the
/// spawn-refusal watchdog + 5 s periodic `ev=spawn_refuse` log. Cheap two
/// atomic loads when both probe and refusal are off.
pub fn tick(m: &Mod) {
    let probe_active = ACTIVE.load(Ordering::Acquire);
    let refuse_active = crate::spawn_refuse::ENGINE.is_active();
    if !probe_active && !refuse_active {
        return;
    }

    if probe_active {
        let (need_player, warn) = {
            let mut s = state();
            if s.on {
                let warn = drain_locked(&mut s, Some(DRAIN_PER_TICK));
                let need = s.last_player.is_none_or(|at| at.elapsed() >= PLAYER_POS_EVERY);
                (need, warn)
            } else {
                (false, None)
            }
        };
        if let Some(w) = warn {
            m.log(&w);
        }
        if need_player {
            let pos = game::player_ped(m)
                .and_then(|p| game::coords(m, p))
                .map(|c| [c.x, c.y, c.z]);
            let warn = {
                let mut s = state();
                if s.on {
                    s.last_player = Some(Instant::now());
                    if let Some(pos) = pos
                        && pos.iter().all(|v| v.is_finite())
                    {
                        // SAFETY: `GetTickCount64` is a wait-free read.
                        let tick_ms = unsafe { GetTickCount64() }
                            .saturating_sub(START_TICK_MS.load(Ordering::Relaxed));
                        let row = format_player(tick_ms, pos);
                        let w1 = s.write_row(&row);
                        let w2 = s.maybe_flush();
                        w1.or(w2)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(w) = warn {
                m.log(&w);
            }
        }
    }

    if refuse_active {
        // SAFETY: `GetTickCount64` is a wait-free read.
        let now_ms = unsafe { GetTickCount64() };
        let mut log_lines: Vec<String> = Vec::new();
        {
            let mut s = state();
            if s.refuse.on
                && let Some(cfg) = s.refuse.config
            {
                let total_refused = crate::spawn_refuse::ENGINE.selected_refused(cfg.class);
                let tripped = s
                    .refuse
                    .watchdog
                    .as_mut()
                    .and_then(|wd| wd.sample(now_ms, total_refused));
                if let Some(trip) = tripped {
                    let human = format!(
                        "watchdog: sustained {:.1}/s > {:.0}/s for {}s",
                        trip.rate_per_sec, trip.limit_per_sec, trip.sustain_secs
                    );
                    if let Some(summary) = disarm_refuse_locked(
                        &mut s,
                        "watchdog_trip",
                        "watchdog",
                        &human,
                        now_ms,
                        &mut log_lines,
                    ) {
                        log_lines.push(summary);
                    }
                    if !s.on {
                        let (off_msg, off_logs) =
                            disable_locked(&mut s, false, replace_with_retries);
                        log_lines.extend(off_logs);
                        log_lines.push(off_msg);
                    }
                } else if s
                    .refuse
                    .last_periodic_log
                    .is_none_or(|at| at.elapsed() >= crate::spawn_refuse::PERIODIC_LOG_EVERY)
                {
                    s.refuse.last_periodic_log = Some(Instant::now());
                    let snap = crate::spawn_refuse::ENGINE.snapshot();
                    let (site_hits, _) = snapshot_site_counters();
                    let ev = crate::spawn_refuse::format_event_line(
                        "on",
                        None,
                        &cfg,
                        s.refuse.elapsed_ms(now_ms),
                        s.refuse.recent_rate(),
                        &snap,
                        &site_hits,
                    );
                    log_lines.push(ev);
                }
            }
        }
        for line in &log_lines {
            m.log(line);
        }
    }
}

fn any_in_flight(s: &ProbeState) -> bool {
    s.pages.as_ref().is_some_and(|p| p.total_in_flight() != 0)
}

fn stop_needed(s: &ProbeState) -> bool {
    s.on
        || s.refuse.on
        || !s.installed.is_empty()
        || !s.stuck_hooks.is_empty()
        || s.file.is_some()
        || s.pages.is_some()
        || any_in_flight(s)
}

/// Called from `m.on_unload`: disarms refusal immediately, disables callbacks,
/// waits for `in_flight == 0` (pinning the DLL if ever exceeded), retries all
/// installed AND stuck hooks, and flushes the log.
pub fn stop(m: &Mod) {
    crate::spawn_refuse::ENGINE.disarm();
    crate::spawn_refuse::ENGINE.set_readiness(false, false);
    let need = ACTIVE.load(Ordering::Acquire) || stop_needed(&state());
    if need {
        let _ = disable(Some(m), true);
    }
}

/// Console command handler: `spawnprobe on|off|report`.
pub fn command(m: &Mod, args: &[&str]) -> Result<String, String> {
    match args {
        ["on"] => enable(m),
        ["off"] => Ok(disable(Some(m), false)),
        ["report"] | [] => {
            let (text, warn) = {
                let mut s = state();
                let warn = if s.on { drain_locked(&mut s, None) } else { None };
                let hooked: Vec<Site> = s.installed.iter().map(|h| h.site).collect();
                let text = s.summary.format_report(
                    s.on,
                    &hooked,
                    s.file_name.as_deref(),
                    s.stopped_reason.as_deref(),
                );
                (text, warn)
            };
            if let Some(w) = warn {
                m.log(&w);
            }
            for line in text.lines() {
                m.log(line);
            }
            Ok(text)
        }
        _ => Err("spawnprobe on|off|report".into()),
    }
}

fn arm_refuse_locked(
    s: &mut ProbeState,
    cfg: crate::spawn_refuse::ActiveConfig,
    mut clock_ms: impl FnMut() -> u64,
    log_lines: &mut Vec<String>,
) -> String {
    if s.refuse.on {
        let disarm_ms = clock_ms();
        let _ = disarm_refuse_locked(
            s,
            "off",
            "switched",
            "switched class",
            disarm_ms,
            log_lines,
        );
    }
    // Always reset per-site hit and synthetic-refusal counters on arm so later
    // class reports never include counts from an earlier class (even when
    // `spawnprobe` stays on across class switches).
    reset_site_counters();
    // Sample start time right before arming (after any patching and disarm drain)
    // so slow patching cannot distort the first rate sample.
    let arm_ms = clock_ms();
    crate::spawn_refuse::ENGINE.arm(cfg, true, true);
    s.refuse.on = true;
    s.refuse.config = Some(cfg);
    s.refuse.started_ms = arm_ms;
    s.refuse.stopped_elapsed_ms = None;
    s.refuse.off_reason = None;
    s.refuse.watchdog = Some(crate::spawn_refuse::Watchdog::new(
        cfg.class.watchdog_limit_per_sec(),
        crate::spawn_refuse::WATCHDOG_SUSTAIN_SECS,
        arm_ms,
    ));
    s.refuse.last_periodic_log = Some(Instant::now());

    let snap = crate::spawn_refuse::ENGINE.snapshot();
    let (site_hits, _) = snapshot_site_counters();
    log_lines.push(crate::spawn_refuse::format_event_line(
        "on",
        None,
        &cfg,
        0,
        0.0,
        &snap,
        &site_hits,
    ));
    let bad_note = if cfg.class.is_known_bad() {
        " [KNOWN-BAD A/B: expects per-frame retry churn]"
    } else {
        ""
    };
    let msg = format!(
        "spawnrefuse on: class={}{bad_note} center=({:.1}, {:.1}, {:.1}) radius={:.1}m (2D) hooked={}/{} watchdog={:.0}/s ({}s)",
        cfg.class.name(),
        cfg.center[0],
        cfg.center[1],
        cfg.center[2],
        cfg.radius_m,
        s.installed.len(),
        Site::COUNT,
        cfg.class.watchdog_limit_per_sec(),
        crate::spawn_refuse::WATCHDOG_SUSTAIN_SECS,
    );
    log_lines.push(msg.clone());
    msg
}

fn refuse_disable_locked(
    s: &mut ProbeState,
    now_ms: u64,
    patch_fn: impl FnMut(usize, &[u8], &[u8]) -> Result<(), crate::code_patch::Fault>,
) -> (String, Vec<String>) {
    if !s.refuse.on {
        crate::spawn_refuse::ENGINE.disarm();
        if !s.on && (!s.installed.is_empty() || !s.stuck_hooks.is_empty()) {
            let (off_msg, mut off_logs) = disable_locked(s, false, patch_fn);
            off_logs.push(off_msg.clone());
            return (format!("spawnrefuse already off ({off_msg})"), off_logs);
        }
        return ("spawnrefuse already off".into(), Vec::new());
    }
    let mut log_lines: Vec<String> = Vec::new();
    let summary = disarm_refuse_locked(s, "off", "manual", "manual", now_ms, &mut log_lines)
        .unwrap_or_else(|| "spawnrefuse off".into());
    if !s.on {
        let (off_msg, off_logs) = disable_locked(s, false, patch_fn);
        log_lines.extend(off_logs);
        log_lines.push(off_msg.clone());
        let msg = format!("{summary} ({off_msg})");
        (msg, log_lines)
    } else {
        let msg = format!("{summary} (spawnprobe stays on)");
        log_lines.push(msg.clone());
        (msg, log_lines)
    }
}

/// Console command handler:
/// `spawnrefuse <cargen|streamed|pavement|traffic|traffic_leaf> <radius_m> [x y z]`
/// `spawnrefuse off` | `spawnrefuse report`.
pub fn refuse_command(m: &Mod, args: &[&str]) -> Result<String, String> {
    let parsed = crate::spawn_refuse::parse_command(args)?;
    match parsed {
        crate::spawn_refuse::ParsedCommand::Report => {
            // SAFETY: `GetTickCount64` is a wait-free read.
            let now_ms = unsafe { GetTickCount64() };
            let text = {
                let s = state();
                let snap = crate::spawn_refuse::ENGINE.snapshot();
                let (site_hits, site_synth) = snapshot_site_counters();
                crate::spawn_refuse::format_report(
                    s.refuse.on,
                    s.refuse.config.as_ref(),
                    s.refuse.off_reason.as_deref(),
                    s.installed.len(),
                    s.refuse.elapsed_ms(now_ms),
                    s.refuse.recent_rate(),
                    &snap,
                    &site_hits,
                    &site_synth,
                )
            };
            for line in text.lines() {
                m.log(line);
            }
            Ok(text)
        }
        crate::spawn_refuse::ParsedCommand::Off => {
            // SAFETY: `GetTickCount64` is a wait-free read.
            let now_ms = unsafe { GetTickCount64() };
            let (msg, log_lines) = {
                let mut s = state();
                refuse_disable_locked(&mut s, now_ms, replace_with_retries)
            };
            for line in &log_lines {
                m.log(line);
            }
            Ok(msg)
        }
        crate::spawn_refuse::ParsedCommand::Enable {
            class,
            radius_m,
            center,
        } => {
            if cfg!(test) {
                return Err("spawnrefuse disabled in tests".into());
            }
            let center = match center {
                Some(c) => c,
                None => {
                    let pos = game::player_ped(m)
                        .and_then(|p| game::coords(m, p))
                        .map(|c| [c.x, c.y, c.z]);
                    match pos {
                        Some(p) if p.iter().all(|v| v.is_finite()) => p,
                        _ => {
                            return Err(
                                "could not read local player position; pass x y z explicitly"
                                    .into(),
                            );
                        }
                    }
                }
            };
            let mut log_lines: Vec<String> = Vec::new();
            let result = {
                let mut s = state();
                let had_hooks = !s.installed.is_empty();
                match ensure_hooks_installed_locked(&mut s, false, &mut log_lines) {
                    Err(e) => Err(format!("spawnrefuse could not hook sites (fail-open): {e}")),
                    Ok((_controls, _)) if s.installed.len() != Site::COUNT => {
                        let hooked = s.installed.len();
                        crate::spawn_refuse::ENGINE.disarm();
                        crate::spawn_refuse::ENGINE.set_readiness(false, false);
                        if !had_hooks && !s.on {
                            let (_, off_logs) =
                                disable_locked(&mut s, false, replace_with_retries);
                            log_lines.extend(off_logs);
                        }
                        Err(format!(
                            "spawnrefuse refused to arm: only {hooked}/{} sites hooked (fail-open requires all sites)",
                            Site::COUNT
                        ))
                    }
                    Ok((controls, _)) => {
                        publish_callbacks(&controls);
                        let cfg = crate::spawn_refuse::ActiveConfig::new(class, center, radius_m);
                        // SAFETY: `GetTickCount64` is a wait-free read.
                        let msg = arm_refuse_locked(
                            &mut s,
                            cfg,
                            || unsafe { GetTickCount64() },
                            &mut log_lines,
                        );
                        Ok(msg)
                    }
                }
            };
            for line in &log_lines {
                m.log(line);
            }
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use windows_sys::Win32::Foundation::EXCEPTION_BREAKPOINT;
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, CONTEXT, EXCEPTION_POINTERS, RemoveVectoredExceptionHandler,
        RtlDeleteFunctionTable, RtlLookupFunctionEntry, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
    };
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};

    #[repr(C, align(16))]
    struct AlignedContext(CONTEXT);

    #[test]
    fn site_specs_have_valid_position_independent_displaced_prefixes() {
        assert_eq!(SITES.len(), Site::COUNT);
        let mut total_tramp_unwind = 0usize;
        for (i, spec) in SITES.iter().enumerate() {
            assert_eq!(spec.site as usize, i);
            assert_eq!(spec.site.rva(), spec.rva);
            assert!(spec.displaced >= 5 && spec.displaced <= spec.expected.len());
            let displaced = &spec.expected[..spec.displaced];
            let tramp_unwind = unwind_info_for_displaced(displaced)
                .unwrap_or_else(|| panic!("site {} displaced prologue not decodable", spec.site.name()));
            assert_eq!(tramp_unwind.len() % 4, 0);
            total_tramp_unwind += tramp_unwind.len();

            // Verify stub builds cleanly, fits inside STUB_SLOT, and uses movups (never movaps).
            let built = build_site_stub(
                spec.site as u8,
                0x1_0000_2000,
                displaced,
                0x1_4000_0000 + spec.rva + spec.displaced,
                spec.stub_kind,
            );
            assert!(built.code.len() <= STUB_SLOT);
            assert_eq!(&built.code[0..2], &[0x49, 0xBA]);
            assert_eq!(
                u64::from_le_bytes(built.code[2..10].try_into().unwrap()),
                0x1_0000_2000
            );
            assert!(built.frame_begin < built.frame_end);
            assert_eq!(built.frame_end, built.tramp_begin);
            assert_eq!(built.tramp_end, built.code.len());
            assert_eq!(built.tramp_end - built.tramp_begin, spec.displaced + 14);
            assert_eq!(built.frame_size % 16, 8);

            // Check movups opcodes (`0F 11` store / `0F 10` load) and no movaps (`0F 29` / `0F 28`).
            let frame_bytes = &built.code[built.frame_begin..built.frame_end];
            assert!(
                frame_bytes.windows(4).any(|w| w[0] == 0x0F && w[1] == 0x11 && w[3] == 0x24),
                "missing movups store in {}",
                spec.site.name()
            );
            assert!(
                frame_bytes.windows(4).any(|w| w[0] == 0x0F && w[1] == 0x10 && w[3] == 0x24),
                "missing movups load in {}",
                spec.site.name()
            );
            assert!(
                !frame_bytes
                    .windows(4)
                    .any(|w| w[0] == 0x0F && (w[1] == 0x28 || w[1] == 0x29) && w[3] == 0x24),
                "unexpected movaps in {}",
                spec.site.name()
            );
        }
        assert!(
            Site::COUNT * STUB_SLOT
                + 16
                + total_tramp_unwind
                + (2 * Site::COUNT) * size_of::<IMAGE_RUNTIME_FUNCTION_ENTRY>()
                <= STUB_ALLOC_BYTES
        );
        // Only PedCreate (0xC4FF40) forwards 2 stack arguments.
        assert_eq!(
            SITES[Site::PedCreate as usize].stub_kind,
            StubKind::Call {
                stack_args: 2,
                ret: ReturnKind::I32NegOneRefused,
                can_refuse: true,
            }
        );
        for spec in &SITES {
            if spec.site != Site::PedCreate {
                assert!(!matches!(spec.stub_kind, StubKind::Call { stack_args: n, .. } if n > 0));
            }
        }
    }

    #[test]
    fn unwind_info_for_displaced_matches_all_ten_sites_and_rejects_unsupported() {
        let expected: [(Site, &[u8]); Site::COUNT] = [
            // push r15; push r14; push r13
            (Site::VehCreate, &[0x01, 0x06, 0x03, 0x00, 0x06, 0xD0, 0x04, 0xE0, 0x02, 0xF0, 0x00, 0x00]),
            // push rsi; sub rsp, 0x30
            (Site::CarGen, &[0x01, 0x05, 0x02, 0x00, 0x05, 0x52, 0x01, 0x60]),
            // push r15; push r14; push r13
            (Site::PedCreate, &[0x01, 0x06, 0x03, 0x00, 0x06, 0xD0, 0x04, 0xE0, 0x02, 0xF0, 0x00, 0x00]),
            // push r15; push r14; push r13
            (Site::AmbientPed, &[0x01, 0x06, 0x03, 0x00, 0x06, 0xD0, 0x04, 0xE0, 0x02, 0xF0, 0x00, 0x00]),
            // push r15; push r14; push r13
            (Site::PedReqWrap, &[0x01, 0x06, 0x03, 0x00, 0x06, 0xD0, 0x04, 0xE0, 0x02, 0xF0, 0x00, 0x00]),
            // push r15; push r14; push rsi
            (Site::PedDesc, &[0x01, 0x05, 0x03, 0x00, 0x05, 0x60, 0x04, 0xE0, 0x02, 0xF0, 0x00, 0x00]),
            // push r15; push r14; push r12
            (Site::TrafficOcc, &[0x01, 0x06, 0x03, 0x00, 0x06, 0xC0, 0x04, 0xE0, 0x02, 0xF0, 0x00, 0x00]),
            // push rsi; push rdi; sub rsp, 0x28
            (Site::BatchVeh, &[0x01, 0x06, 0x03, 0x00, 0x06, 0x42, 0x02, 0x70, 0x01, 0x60, 0x00, 0x00]),
            // push rsi; push rdi; push rbx; sub rsp, 0x20
            (Site::BatchPed, &[0x01, 0x07, 0x04, 0x00, 0x07, 0x32, 0x03, 0x30, 0x02, 0x70, 0x01, 0x60]),
            // push rsi; push rdi; push rbx; sub rsp, 0x40 (matches .pdata UNWIND_INFO @0x67a1224 byte-for-byte)
            (Site::TrafficPred, &[0x01, 0x07, 0x04, 0x00, 0x07, 0x72, 0x03, 0x30, 0x02, 0x70, 0x01, 0x60]),
        ];
        for (site, want) in expected {
            let spec = &SITES[site as usize];
            let got = unwind_info_for_displaced(&spec.expected[..spec.displaced]).unwrap();
            assert_eq!(got.as_slice(), want, "site={}", site.name());
        }

        // Unsupported / invalid displaced instruction sequences must be rejected.
        for bad in [
            &[][..],                                     // empty
            &[0x50],                                     // push rax (volatile)
            &[0x54],                                     // push rsp
            &[0x41, 0x50],                               // push r8 (volatile)
            &[0x41],                                     // truncated REX
            &[0x48, 0x83, 0xEC],                         // truncated sub rsp, imm8
            &[0x48, 0x83, 0xEC, 0x00],                   // sub rsp, 0
            &[0x48, 0x83, 0xEC, 0x04],                   // sub rsp, 4 (unaligned)
            &[0x48, 0x83, 0xEC, 0xF8],                   // sub rsp, -8 (signed negative)
            &[0x48, 0x81, 0xEC, 0x80, 0x00, 0x00, 0x00], // sub rsp, imm32
            &[0x90],                                     // nop
            &[0x48, 0x89, 0xC8],                         // mov rax, rcx
        ] {
            assert_eq!(unwind_info_for_displaced(bad), None, "should reject {bad:02x?}");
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

        raw[0..4].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(decode_entity_pos(&raw), None);
    }

    #[test]
    fn origin_mapping_matches_3c2fd60_table() {
        let expected = [0, 1, 3, 4, 5, 6, 7, 8, 9, 0, 0, 0, 0, 0, 0, 0];
        for (raw, &want) in expected.iter().enumerate() {
            assert_eq!(map_entity_origin_to_pop_type(raw as u32), want, "raw={raw}");
        }
    }

    #[test]
    fn finalize_return_and_record_formatting_cover_call_and_tail_records() {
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
            _pad2: 0,
        };
        finalize_return(&mut veh, 0xFFFF_FFFF);
        assert_ne!(veh.flags & FLAG_HAS_RET, 0);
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
            _pad2: 0,
        };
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

        // Tail-jump record leaves FLAG_HAS_RET unset and logs ret=? refused=?.
        let tail = RawRecord {
            tick_ms: 2500,
            caller_rva: 0x3B5_86E4,
            tid: 100,
            model: 0x77,
            pos: [1.0, 2.0, 3.0],
            site: Site::PedDesc as u8,
            flags: FLAG_CALLER_IN_TITLE | FLAG_HAS_MODEL | FLAG_HAS_POS,
            ..Default::default()
        };
        assert_eq!(
            format_hit(&tail),
            "2500 hit site=ped_desc tid=100 caller=0x3b586e4 ret=? refused=? model=0x77 pop=- src=- tag=- pos=1.00,2.00,3.00\n"
        );

        assert_eq!(format_player(5000, [1.25, -2.5, 30.0]), "5000 player pos=1.25,-2.50,30.00\n");
    }

    #[test]
    fn summary_aggregates_all_9_sites_and_shows_log_stop_reason() {
        let mut s = Summary::default();
        s.start_tick_tid = 10;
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

        // Site index 8 (BatchPed) verifies the u16 site bitmask doesn't overflow u8.
        let mut r3 = RawRecord {
            tid: 10,
            caller_rva: 0x3B5_E6C7,
            pop_type: 5,
            source_tag: 7,
            site: Site::BatchPed as u8,
            flags: FLAG_HAS_POP | FLAG_HAS_SRC | FLAG_CALLER_IN_TITLE,
            ..Default::default()
        };
        finalize_return(&mut r3, 42);
        s.ingest(&r3);

        assert_eq!(s.total_hits, 3);
        assert_eq!(s.total_refused, 1);
        assert_eq!(s.by_tid[&10], (2, (1u16 << Site::VehCreate as u8) | (1u16 << Site::BatchPed as u8)));

        let report = s.format_report(
            true,
            &[Site::VehCreate, Site::BatchPed],
            Some("sixm-spawnprobe-1.txt"),
            Some("size limit reached (1024 bytes)"),
        );
        assert!(report.contains("spawnprobe on: hooked=2/10 hits=3 refused=1 dropped=0 file=sixm-spawnprobe-1.txt"));
        assert!(report.contains("log_stopped: size limit reached (1024 bytes)"));
        assert!(report.contains("thread that ran the mod's tick when logging started"));
        assert!(report.contains("10*=2(m=101)"));
    }

    #[test]
    fn lock_free_ring_preserves_order_drops_when_full_and_handles_concurrent_producers() {
        let ring = Ring::with_capacity(8);
        for i in 0..8u32 {
            let mut r = RawRecord::default();
            r.model = i;
            assert!(ring.push(r));
        }
        let mut extra = RawRecord::default();
        extra.model = 99;
        assert!(!ring.push(extra));
        assert_eq!(ring.dropped(), 1);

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

        let shared = Arc::new(Ring::with_capacity(64));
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
                    if let Some(prev) = last[t] {
                        assert!(rec.model > prev);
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

        unsafe extern "C" fn test_enter(site_idx: u32, ctx: *const CallCtx, out: *mut RawRecord) -> u64 {
            let ctx = unsafe { *ctx };
            let mut rec = RawRecord::default();
            rec.site = site_idx as u8;
            rec.caller_rva = ctx.rcx;
            rec.direct_rva = ctx.rdx;
            rec.model = ctx.r8 as u32;
            rec.pop_type = ctx.r9 as u32;
            rec.tick_ms = ctx.ret_addr;
            unsafe { out.write(rec) };
            ACTION_ALLOW_WITH_EXIT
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

        let displaced = [0x41u8, 0x57, 0x41, 0x56, 0x41, 0x55];
        let mut func_code = displaced.to_vec();
        func_code.extend_from_slice(&[
            0x48, 0x83, 0xEC, 0x20,
            0x48, 0x89, 0xC8,
            0x48, 0x6B, 0xD2, 10,
            0x48, 0x01, 0xD0,
            0x4D, 0x6B, 0xC0, 100,
            0x4C, 0x01, 0xC0,
            0x4D, 0x69, 0xC9, 0xE8, 0x03, 0x00, 0x00,
            0x4C, 0x01, 0xC8,
            0x4C, 0x8B, 0x54, 0x24, 0x60,
            0x4D, 0x69, 0xD2, 0x10, 0x27, 0x00, 0x00,
            0x4C, 0x01, 0xD0,
            0x4C, 0x8B, 0x5C, 0x24, 0x68,
            0x4D, 0x69, 0xDB, 0xA0, 0x86, 0x01, 0x00,
            0x4C, 0x01, 0xD8,
            0x48, 0x83, 0xC4, 0x20,
            0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F,
            0xC3,
        ]);

        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert!(mem != 0);
            let func_addr = mem;
            let stub_addr = mem + 0x200;
            let ctrl_ptr = (mem + 0x1000) as *mut StubControl;
            (*ctrl_ptr).magic = STUB_CONTROL_MAGIC;

            std::ptr::copy_nonoverlapping(func_code.as_ptr(), func_addr as *mut u8, func_code.len());
            let built = build_site_stub(
                Site::PedCreate as u8,
                ctrl_ptr as usize,
                &displaced,
                func_addr + displaced.len(),
                SITES[Site::PedCreate as usize].stub_kind,
            );
            std::ptr::copy_nonoverlapping(built.code.as_ptr(), stub_addr as *mut u8, built.code.len());

            let jmp = crate::entry_hook::near_jump(func_addr, stub_addr, displaced.len()).unwrap();
            std::ptr::copy_nonoverlapping(jmp.as_ptr(), func_addr as *mut u8, jmp.len());
            FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

            let f: extern "system" fn(u64, u64, u64, u64, u64, u64) -> i64 = std::mem::transmute(func_addr);

            EVENTS.lock().unwrap().clear();
            assert_eq!(f(1, 2, 3, 4, 5, 6), 654321);
            assert!(EVENTS.lock().unwrap().is_empty());
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);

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

            (*ctrl_ptr).on_enter.store(0, Ordering::SeqCst);
            (*ctrl_ptr).on_exit.store(0, Ordering::SeqCst);
            assert_eq!(f(9, 8, 7, 6, 5, 4), 456789);
            assert_eq!(EVENTS.lock().unwrap().len(), 2);
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);

            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn stubs_preserve_xmm0_to_xmm3_float_args_and_float_return() {
        // Clobbers XMM0..XMM5 aggressively inside callbacks to prove both Call
        // and TailJump stubs preserve all float arguments and float return values.
        #[inline(never)]
        fn clobber_xmms() {
            let mut acc = 0.0f64;
            for i in 1..=8 {
                let a = std::hint::black_box(i as f64 * 1.125);
                let b = std::hint::black_box(i as f64 * 2.25);
                let c = std::hint::black_box(i as f64 * 3.5);
                let d = std::hint::black_box(i as f64 * 4.75);
                acc += (a * b + c * d).sqrt();
            }
            std::hint::black_box(acc);
        }

        unsafe extern "C" fn clobber_enter(_: u32, _: *const CallCtx, out: *mut RawRecord) -> u64 {
            clobber_xmms();
            unsafe { out.write(RawRecord::default()) };
            ACTION_ALLOW_WITH_EXIT
        }
        unsafe extern "C" fn clobber_exit(_: *mut RawRecord, _: u64) {
            clobber_xmms();
        }
        unsafe extern "C" fn clobber_tail(_: u32, _: *const CallCtx) {
            clobber_xmms();
        }

        // Synthetic function: `push rsi; sub rsp, 0x20` (5 bytes displaced), computes
        // xmm0 = xmm0 + 2*xmm1 + 4*xmm2 + 8*xmm3 (all f64 scalars), then returns.
        let displaced = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
        let mut func_code = displaced.to_vec();
        func_code.extend_from_slice(&[
            0xF2, 0x0F, 0x58, 0xC9, // addsd xmm1, xmm1      (2 * b)
            0xF2, 0x0F, 0x58, 0xC1, // addsd xmm0, xmm1      (a + 2b)
            0xF2, 0x0F, 0x58, 0xD2, // addsd xmm2, xmm2      (2 * c)
            0xF2, 0x0F, 0x58, 0xD2, // addsd xmm2, xmm2      (4 * c)
            0xF2, 0x0F, 0x58, 0xC2, // addsd xmm0, xmm2      (a + 2b + 4c)
            0xF2, 0x0F, 0x58, 0xDB, // addsd xmm3, xmm3      (2 * d)
            0xF2, 0x0F, 0x58, 0xDB, // addsd xmm3, xmm3      (4 * d)
            0xF2, 0x0F, 0x58, 0xDB, // addsd xmm3, xmm3      (8 * d)
            0xF2, 0x0F, 0x58, 0xC3, // addsd xmm0, xmm3      (a + 2b + 4c + 8d)
            0x48, 0x83, 0xC4, 0x20, // add rsp, 0x20
            0x5E, // pop rsi
            0xC3, // ret
        ]);

        for kind in [
            StubKind::Call {
                stack_args: 0,
                ret: ReturnKind::I32NegOneRefused,
                can_refuse: true,
            },
            StubKind::TailJump,
        ] {
            unsafe {
                let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert!(mem != 0);
                let func_addr = mem;
                let stub_addr = mem + 0x200;
                let ctrl = (mem + 0x1000) as *mut StubControl;
                (*ctrl).magic = STUB_CONTROL_MAGIC;
                (*ctrl).on_enter.store(clobber_enter as *const () as usize, Ordering::SeqCst);
                (*ctrl).on_exit.store(clobber_exit as *const () as usize, Ordering::SeqCst);
                (*ctrl).on_enter_tail.store(clobber_tail as *const () as usize, Ordering::SeqCst);
                (*ctrl).active.store(1, Ordering::SeqCst);

                std::ptr::copy_nonoverlapping(func_code.as_ptr(), func_addr as *mut u8, func_code.len());
                let built = build_site_stub(0, ctrl as usize, &displaced, func_addr + displaced.len(), kind);
                std::ptr::copy_nonoverlapping(built.code.as_ptr(), stub_addr as *mut u8, built.code.len());
                let jmp = crate::entry_hook::near_jump(func_addr, stub_addr, displaced.len()).unwrap();
                std::ptr::copy_nonoverlapping(jmp.as_ptr(), func_addr as *mut u8, jmp.len());
                FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

                let f: extern "system" fn(f64, f64, f64, f64) -> f64 = std::mem::transmute(func_addr);
                let got = f(1.25, 2.5, 3.75, 5.0);
                let want = 1.25 + 2.0 * 2.5 + 4.0 * 3.75 + 8.0 * 5.0;
                assert!((got - want).abs() < 1e-12, "kind={kind:?} got={got} want={want}");
                assert_eq!((*ctrl).in_flight.load(Ordering::SeqCst), 0);

                VirtualFree(mem as *mut _, 0, MEM_RELEASE);
            }
        }
    }

    #[test]
    fn stack_walk_passes_through_call_and_tail_stubs_from_callbacks_and_hooked_target() {
        static TRACES: Mutex<Vec<(&'static str, String)>> = Mutex::new(Vec::new());

        unsafe extern "C" fn trace_enter(_: u32, _: *const CallCtx, out: *mut RawRecord) -> u64 {
            TRACES.lock().unwrap().push((
                "on_enter",
                std::backtrace::Backtrace::force_capture().to_string(),
            ));
            unsafe { out.write(RawRecord::default()) };
            ACTION_ALLOW_WITH_EXIT
        }
        unsafe extern "C" fn trace_exit(_: *mut RawRecord, _: u64) {
            TRACES.lock().unwrap().push((
                "on_exit",
                std::backtrace::Backtrace::force_capture().to_string(),
            ));
        }
        unsafe extern "C" fn trace_tail(_: u32, _: *const CallCtx) {
            TRACES.lock().unwrap().push((
                "on_enter_tail",
                std::backtrace::Backtrace::force_capture().to_string(),
            ));
        }
        extern "C" fn trace_target(x: u32) -> u32 {
            TRACES.lock().unwrap().push((
                "target",
                std::backtrace::Backtrace::force_capture().to_string(),
            ));
            x + 1
        }

        // Synthetic hooked function (`push rsi; sub rsp, 0x20`, 5 bytes displaced)
        // that calls `trace_target(rcx)` so we walk out of the hooked function
        // itself as well as out of `on_enter` / `on_exit` / `on_enter_tail`.
        let displaced = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
        let mut func_code = displaced.to_vec();
        func_code.extend_from_slice(&[0x48, 0xB8]); // mov rax, trace_target
        func_code.extend_from_slice(&(trace_target as *const () as u64).to_le_bytes());
        func_code.extend_from_slice(&[0xFF, 0xD0]); // call rax
        func_code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x20, 0x5E, 0xC3]); // add rsp, 0x20; pop rsi; ret

        for (label, kind, expected_stages) in [
            (
                "call",
                StubKind::Call {
                    stack_args: 0,
                    ret: ReturnKind::I32NegOneRefused,
                    can_refuse: true,
                },
                &["on_enter", "target", "on_exit"][..],
            ),
            ("tail", StubKind::TailJump, &["on_enter_tail", "target"][..]),
        ] {
            TRACES.lock().unwrap().clear();
            unsafe {
                let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert!(mem != 0);
                let func_off = 0x000usize;
                let stub_off = 0x200usize;
                let unw_func_off = 0x600usize;
                let unw_stub_off = 0x610usize;
                let tbl_off = 0x620usize;
                let ctrl = (mem + 0x1000) as *mut StubControl;
                (*ctrl).magic = STUB_CONTROL_MAGIC;
                (*ctrl).on_enter.store(trace_enter as *const () as usize, Ordering::SeqCst);
                (*ctrl).on_exit.store(trace_exit as *const () as usize, Ordering::SeqCst);
                (*ctrl).on_enter_tail.store(trace_tail as *const () as usize, Ordering::SeqCst);
                (*ctrl).active.store(1, Ordering::SeqCst);

                std::ptr::copy_nonoverlapping(func_code.as_ptr(), (mem + func_off) as *mut u8, func_code.len());
                let built = build_site_stub(0, ctrl as usize, &displaced, mem + func_off + displaced.len(), kind);
                std::ptr::copy_nonoverlapping(built.code.as_ptr(), (mem + stub_off) as *mut u8, built.code.len());
                let jmp = crate::entry_hook::near_jump(mem + func_off, mem + stub_off, displaced.len()).unwrap();
                std::ptr::copy_nonoverlapping(jmp.as_ptr(), (mem + func_off) as *mut u8, jmp.len());

                // Unwind info for the synthetic target (`push rsi; sub rsp, 0x20`, prolog=5)
                // and for the stub (`sub rsp, frame_size`, prolog=7).
                let unw_func: [u8; 8] = [0x01, 0x05, 0x02, 0x00, 0x05, 0x32, 0x01, 0x60]; // ALLOC_SMALL 0x20 + PUSH rsi
                let unw_stub = unwind_info_alloc_large(built.frame_size);
                std::ptr::copy_nonoverlapping(unw_func.as_ptr(), (mem + unw_func_off) as *mut u8, unw_func.len());
                std::ptr::copy_nonoverlapping(unw_stub.as_ptr(), (mem + unw_stub_off) as *mut u8, unw_stub.len());

                let table = (mem + tbl_off) as *mut IMAGE_RUNTIME_FUNCTION_ENTRY;
                let mut e0 = IMAGE_RUNTIME_FUNCTION_ENTRY::default();
                e0.BeginAddress = func_off as u32;
                e0.EndAddress = (func_off + func_code.len()) as u32;
                e0.Anonymous.UnwindData = unw_func_off as u32;
                let mut e1 = IMAGE_RUNTIME_FUNCTION_ENTRY::default();
                e1.BeginAddress = (stub_off + built.frame_begin) as u32;
                e1.EndAddress = (stub_off + built.frame_end) as u32;
                e1.Anonymous.UnwindData = unw_stub_off as u32;
                table.add(0).write_unaligned(e0);
                table.add(1).write_unaligned(e1);

                FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);
                assert!(RtlAddFunctionTable(table, 2, mem as u64));

                let f: extern "system" fn(u32) -> u32 = std::mem::transmute(mem + func_off);
                assert_eq!(f(41), 42);

                RtlDeleteFunctionTable(table);
                VirtualFree(mem as *mut _, 0, MEM_RELEASE);
            }

            let traces = TRACES.lock().unwrap().clone();
            let stages: Vec<&str> = traces.iter().map(|(s, _)| *s).collect();
            assert_eq!(stages, expected_stages, "label={label}");
            for (stage, bt) in &traces {
                assert!(
                    bt.contains("stack_walk_passes_through_call_and_tail_stubs"),
                    "label={label} stage={stage} lost caller in backtrace:\n{bt}"
                );
            }
        }
    }

    #[test]
    fn concurrent_shutdown_stress_prevents_callbacks_after_quiesce() {
        static UNLOADED: AtomicBool = AtomicBool::new(false);
        static LATE: AtomicUsize = AtomicUsize::new(0);
        static INSIDE: AtomicBool = AtomicBool::new(false);
        static LET_GO: AtomicBool = AtomicBool::new(false);

        unsafe extern "C" fn slow_enter(_: u32, _: *const CallCtx, out: *mut RawRecord) -> u64 {
            INSIDE.store(true, Ordering::SeqCst);
            while !LET_GO.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            unsafe { out.write(RawRecord::default()) };
            ACTION_ALLOW_WITH_EXIT
        }
        unsafe extern "C" fn watched_enter(_: u32, _: *const CallCtx, out: *mut RawRecord) -> u64 {
            if UNLOADED.load(Ordering::SeqCst) {
                LATE.fetch_add(1, Ordering::SeqCst);
            }
            unsafe { out.write(RawRecord::default()) };
            ACTION_ALLOW_WITH_EXIT
        }
        unsafe extern "C" fn watched_exit(_: *mut RawRecord, _: u64) {
            if UNLOADED.load(Ordering::SeqCst) {
                LATE.fetch_add(1, Ordering::SeqCst);
            }
        }
        unsafe extern "C" fn watched_tail(_: u32, _: *const CallCtx) {
            if UNLOADED.load(Ordering::SeqCst) {
                LATE.fetch_add(1, Ordering::SeqCst);
            }
        }

        let displaced = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
        let mut func_code = displaced.to_vec();
        func_code.extend_from_slice(&[0x89, 0xC8, 0x48, 0x83, 0xC4, 0x20, 0x5E, 0xC3]); // mov eax, ecx; add rsp, 0x20; pop rsi; ret

        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert!(mem != 0);
            let call_fn_addr = mem;
            let tail_fn_addr = mem + 0x100;
            let call_stub_addr = mem + 0x400;
            let tail_stub_addr = mem + 0x700;
            let ctrl = (mem + 0x1000) as *mut StubControl;
            (*ctrl).magic = STUB_CONTROL_MAGIC;

            std::ptr::copy_nonoverlapping(func_code.as_ptr(), call_fn_addr as *mut u8, func_code.len());
            std::ptr::copy_nonoverlapping(func_code.as_ptr(), tail_fn_addr as *mut u8, func_code.len());

            let b_call = build_site_stub(
                0,
                ctrl as usize,
                &displaced,
                call_fn_addr + displaced.len(),
                StubKind::Call {
                    stack_args: 0,
                    ret: ReturnKind::I32NegOneRefused,
                    can_refuse: true,
                },
            );
            let b_tail = build_site_stub(
                3,
                ctrl as usize,
                &displaced,
                tail_fn_addr + displaced.len(),
                StubKind::TailJump,
            );
            std::ptr::copy_nonoverlapping(b_call.code.as_ptr(), call_stub_addr as *mut u8, b_call.code.len());
            std::ptr::copy_nonoverlapping(b_tail.code.as_ptr(), tail_stub_addr as *mut u8, b_tail.code.len());

            let j_call = crate::entry_hook::near_jump(call_fn_addr, call_stub_addr, displaced.len()).unwrap();
            let j_tail = crate::entry_hook::near_jump(tail_fn_addr, tail_stub_addr, displaced.len()).unwrap();
            std::ptr::copy_nonoverlapping(j_call.as_ptr(), call_fn_addr as *mut u8, j_call.len());
            std::ptr::copy_nonoverlapping(j_tail.as_ptr(), tail_fn_addr as *mut u8, j_tail.len());
            FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

            let call_f: extern "system" fn(u32) -> u32 = std::mem::transmute(call_fn_addr);
            let tail_f: extern "system" fn(u32) -> u32 = std::mem::transmute(tail_fn_addr);

            // Part A: slow callback holds in_flight == 1; quiesce reports remaining > 0 on short wait,
            // then returns 0 once released.
            INSIDE.store(false, Ordering::SeqCst);
            LET_GO.store(false, Ordering::SeqCst);
            (*ctrl).on_enter.store(slow_enter as *const () as usize, Ordering::SeqCst);
            (*ctrl).on_exit.store(0, Ordering::SeqCst);
            (*ctrl).active.store(1, Ordering::SeqCst);
            let ctrl_slice = [ctrl as *const StubControl];
            std::thread::scope(|s| {
                let h = s.spawn(|| call_f(7));
                while !INSIDE.load(Ordering::SeqCst) {
                    std::hint::spin_loop();
                }
                assert_eq!(quiesce_controls(&ctrl_slice, Duration::from_millis(20)), 1);
                LET_GO.store(true, Ordering::SeqCst);
                assert_eq!(quiesce_controls(&ctrl_slice, Duration::from_secs(5)), 0);
                assert_eq!(h.join().unwrap(), 7);
            });

            // Part B: 4 threads hammering both Call and TailJump stubs across 30 shutdown cycles.
            LATE.store(0, Ordering::SeqCst);
            for _ in 0..30 {
                UNLOADED.store(false, Ordering::SeqCst);
                (*ctrl).on_enter.store(watched_enter as *const () as usize, Ordering::SeqCst);
                (*ctrl).on_exit.store(watched_exit as *const () as usize, Ordering::SeqCst);
                (*ctrl).on_enter_tail.store(watched_tail as *const () as usize, Ordering::SeqCst);
                (*ctrl).active.store(1, Ordering::SeqCst);
                let stop = &AtomicBool::new(false);
                std::thread::scope(|s| {
                    for t in 0..4 {
                        s.spawn(move || {
                            while !stop.load(Ordering::Relaxed) {
                                if t % 2 == 0 {
                                    assert_eq!(call_f(11), 11);
                                } else {
                                    assert_eq!(tail_f(13), 13);
                                }
                            }
                        });
                    }
                    std::thread::sleep(Duration::from_millis(2));
                    assert_eq!(quiesce_controls(&ctrl_slice, Duration::from_secs(5)), 0);
                    UNLOADED.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(2));
                    stop.store(true, Ordering::Relaxed);
                });
            }
            assert_eq!(LATE.load(Ordering::SeqCst), 0);
            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn on_enter_reads_all_nine_sites_defensively_and_checks_veh_wrapper_flags() {
        let fake_base: usize = 0x1_4000_0000;
        let fake_size: usize = 0x0B00_0000;
        let prev_base = TITLE_BASE.swap(fake_base, Ordering::SeqCst);
        let prev_size = TITLE_SIZE.swap(fake_size, Ordering::SeqCst);
        let prev_w1 = VEH_WRAP_100_OK.swap(true, Ordering::SeqCst);
        let prev_w0 = VEH_WRAP_0B0_OK.swap(true, Ordering::SeqCst);

        // 1. Bad pointers (null, low, unmapped) never fault and leave flags unset.
        for site_idx in 0..Site::COUNT as u32 {
            for bad in [0u64, 0x100, 0x7FFF_FFFF_FFFF] {
                let ctx = CallCtx {
                    rcx: bad,
                    rdx: bad,
                    r8: bad,
                    r9: bad,
                    ret_addr: (fake_base + 0x1234) as u64,
                    entry_rsp: bad,
                };
                let rec = populate_record(site_idx, &ctx);
                assert_eq!(rec.site, site_idx as u8);
                assert_eq!(rec.flags & FLAG_HAS_POS, 0);
                assert_ne!(rec.flags & FLAG_CALLER_IN_TITLE, 0);
            }
        }

        // 2. VehCreate & BatchVeh: valid vehicle creation request + wrapper unwrapping on/off.
        let mut veh_req = vec![0u8; 0x700];
        veh_req[0x630..0x634].copy_from_slice(&0x1234u32.to_le_bytes());
        veh_req[0x634..0x638].copy_from_slice(&0x0Au32.to_le_bytes());
        veh_req[0x638..0x63C].copy_from_slice(&5u32.to_le_bytes());
        veh_req[0x680..0x684].copy_from_slice(&10.0f32.to_le_bytes());
        veh_req[0x684..0x688].copy_from_slice(&20.0f32.to_le_bytes());
        veh_req[0x688..0x68C].copy_from_slice(&30.0f32.to_le_bytes());
        veh_req[0x6E0] = 9;
        veh_req[0x6E1] = 0xDE;
        // Stack-allocated fake frames so `GetCurrentThreadStackLimits` accepts them.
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
        let rec = populate_record(Site::VehCreate as u32, &ctx);
        assert_eq!(rec.model, 0x1234);
        assert_eq!(rec.extra_tag, 0x0A);
        assert_eq!(rec.pop_type, 5);
        assert_eq!(rec.source_tag, 9);
        assert_eq!(rec.pos, [10.0, 20.0, 30.0]);
        assert_eq!(rec.caller_rva, 0x310_BB08);
        assert_eq!(rec.direct_rva, VEH_WRAP_100_RET);
        assert_ne!(rec.flags & FLAG_HAS_VIA, 0);

        // When wrapper 0x7920B0 fails verification, stop at 0x7920E8.
        VEH_WRAP_0B0_OK.store(false, Ordering::SeqCst);
        let rec_half = populate_record(Site::VehCreate as u32, &ctx);
        assert_eq!(rec_half.caller_rva, VEH_WRAP_0B0_RET);
        assert_eq!(rec_half.direct_rva, VEH_WRAP_100_RET);

        // When wrapper 0x792100 fails verification, log direct caller only.
        VEH_WRAP_100_OK.store(false, Ordering::SeqCst);
        let rec_direct = populate_record(Site::VehCreate as u32, &ctx);
        assert_eq!(rec_direct.caller_rva, VEH_WRAP_100_RET);
        assert_eq!(rec_direct.flags & FLAG_HAS_VIA, 0);

        // BatchVeh reads the same vehicle request from RDX.
        let bv_ctx = CallCtx {
            rdx: veh_req.as_ptr() as u64,
            ret_addr: fake_base as u64 + 0x3B5_E684,
            ..Default::default()
        };
        let bv = populate_record(Site::BatchVeh as u32, &bv_ctx);
        assert_eq!(bv.model, 0x1234);
        assert_eq!(bv.pop_type, 5);
        assert_eq!(bv.source_tag, 9);
        assert_eq!(bv.pos, [10.0, 20.0, 30.0]);

        // 3. CarGen: valid generator buffer (+0x2B0 model, +0x680 pos) + DL tag.
        let mut cg_buf = vec![0u8; 0x700];
        cg_buf[0x2B0..0x2B4].copy_from_slice(&0xABCDu32.to_le_bytes());
        cg_buf[0x680..0x684].copy_from_slice(&100.5f32.to_le_bytes());
        cg_buf[0x684..0x688].copy_from_slice(&(-200.25f32).to_le_bytes());
        cg_buf[0x688..0x68C].copy_from_slice(&12.0f32.to_le_bytes());
        let cg = populate_record(
            Site::CarGen as u32,
            &CallCtx {
                rcx: cg_buf.as_ptr() as u64,
                rdx: 0x1234_0001,
                ret_addr: fake_base as u64 + 0xC1_6991,
                ..Default::default()
            },
        );
        assert_eq!(cg.model, 0xABCD);
        assert_eq!(cg.extra_tag, 1);
        assert_eq!(cg.pos, [100.5, -200.25, 12.0]);
        assert_ne!(cg.flags & (FLAG_HAS_MODEL | FLAG_HAS_TAG | FLAG_HAS_POS), 0);

        // 4. PedCreate, PedReqWrap, BatchPed.
        let mut ped_req = vec![0u8; 0x60];
        ped_req[0x04..0x08].copy_from_slice(&5u32.to_le_bytes());
        ped_req[0x08] = 0x1A;
        ped_req[0x09] = 0xFF;
        ped_req[0x0C..0x10].copy_from_slice(&0x555u32.to_le_bytes());
        ped_req[0x40..0x44].copy_from_slice(&(-5.0f32).to_le_bytes());
        ped_req[0x44..0x48].copy_from_slice(&15.0f32.to_le_bytes());
        ped_req[0x48..0x4C].copy_from_slice(&2.5f32.to_le_bytes());
        for (site, ctx) in [
            (
                Site::PedCreate,
                CallCtx {
                    r9: ped_req.as_ptr() as u64,
                    ret_addr: fake_base as u64 + 0x3B5_E54C,
                    ..Default::default()
                },
            ),
            (
                Site::PedReqWrap,
                CallCtx {
                    rcx: ped_req.as_ptr() as u64,
                    ret_addr: fake_base as u64 + 0x3B5_E54C,
                    ..Default::default()
                },
            ),
            (
                Site::BatchPed,
                CallCtx {
                    rdx: ped_req.as_ptr() as u64,
                    r8: 0xDEAD_0003,
                    ret_addr: fake_base as u64 + 0x3B5_E6C7,
                    ..Default::default()
                },
            ),
        ] {
            let rec = populate_record(site as u32, &ctx);
            assert_eq!(rec.pop_type, 5);
            assert_eq!(rec.source_tag, 0x1A);
            assert_eq!(rec.model, 0x555);
            assert_eq!(rec.pos, [-5.0, 15.0, 2.5]);
            if site == Site::BatchPed {
                assert_eq!(rec.extra_tag, 3);
                assert_ne!(rec.flags & FLAG_HAS_TAG, 0);
            }
        }

        // 5. AmbientPed: valid descriptor (+0x08 model, +0xA0 pos, +0xBC optional veh model).
        let mut amb_buf = vec![0u8; 0xD0];
        amb_buf[0x08..0x0C].copy_from_slice(&0x777u32.to_le_bytes());
        amb_buf[0xA0..0xA4].copy_from_slice(&11.0f32.to_le_bytes());
        amb_buf[0xA4..0xA8].copy_from_slice(&22.0f32.to_le_bytes());
        amb_buf[0xA8..0xAC].copy_from_slice(&33.0f32.to_le_bytes());
        amb_buf[0xBC..0xC0].copy_from_slice(&0x888u32.to_le_bytes());
        let amb = populate_record(
            Site::AmbientPed as u32,
            &CallCtx {
                rcx: amb_buf.as_ptr() as u64,
                ret_addr: fake_base as u64 + 0x3B5_D000,
                ..Default::default()
            },
        );
        assert_eq!(amb.model, 0x777);
        assert_eq!(amb.pos, [11.0, 22.0, 33.0]);
        assert_eq!(amb.extra_tag, 0x888);
        assert_ne!(amb.flags & (FLAG_HAS_MODEL | FLAG_HAS_POS | FLAG_HAS_TAG), 0);

        // 6. PedDesc: valid descriptor (+0x08 model, +0x30 pos).
        let mut pd_buf = vec![0u8; 0x50];
        pd_buf[0x08..0x0C].copy_from_slice(&0x999u32.to_le_bytes());
        pd_buf[0x30..0x34].copy_from_slice(&(-1.5f32).to_le_bytes());
        pd_buf[0x34..0x38].copy_from_slice(&2.5f32.to_le_bytes());
        pd_buf[0x38..0x3C].copy_from_slice(&3.5f32.to_le_bytes());
        let pd = populate_record(
            Site::PedDesc as u32,
            &CallCtx {
                rcx: pd_buf.as_ptr() as u64,
                ret_addr: fake_base as u64 + 0x3B5_86E4,
                ..Default::default()
            },
        );
        assert_eq!(pd.model, 0x999);
        assert_eq!(pd.pos, [-1.5, 2.5, 3.5]);
        assert_ne!(pd.flags & (FLAG_HAS_MODEL | FLAG_HAS_POS), 0);

        // 7. TrafficOcc: raw origin 5 in bits 18..21 maps to native pop_type 6 via 0x3C2FD60.
        let mut veh_ent = vec![0u8; 0x100];
        veh_ent[0x70..0x74].copy_from_slice(&4.0f32.to_le_bytes());
        veh_ent[0x74..0x78].copy_from_slice(&6.0f32.to_le_bytes());
        veh_ent[0x78..0x7C].copy_from_slice(&8.0f32.to_le_bytes());
        veh_ent[0x7C..0x7E].copy_from_slice(&2i16.to_le_bytes());
        veh_ent[0x7E..0x80].copy_from_slice(&(-1i16).to_le_bytes());
        veh_ent[0xE8..0xEC].copy_from_slice(&(5u32 << 18).to_le_bytes());
        let mut occ = vec![0u8; 0x20];
        occ[0x00..0x08].copy_from_slice(&(veh_ent.as_ptr() as u64).to_le_bytes());
        occ[0x08..0x0C].copy_from_slice(&0u32.to_le_bytes());
        occ[0x10..0x14].copy_from_slice(&0x3F_FFFFu32.to_le_bytes());
        let occ_rec = populate_record(
            Site::TrafficOcc as u32,
            &CallCtx {
                rcx: occ.as_ptr() as u64,
                ret_addr: fake_base as u64 + 0xFA_26B6,
                ..Default::default()
            },
        );
        assert_eq!(occ_rec.extra_tag, 0);
        assert_eq!(occ_rec.model, 0x3F_FFFF);
        assert_eq!(occ_rec.pop_type, 6); // raw 5 -> native 6
        assert_eq!(occ_rec.pos, [68.0, -26.0, 8.0]);

        TITLE_BASE.store(prev_base, Ordering::SeqCst);
        TITLE_SIZE.store(prev_size, Ordering::SeqCst);
        VEH_WRAP_100_OK.store(prev_w1, Ordering::SeqCst);
        VEH_WRAP_0B0_OK.store(prev_w0, Ordering::SeqCst);
    }

    #[test]
    fn nested_tail_and_call_stubs_keep_independent_frames_and_return_values() {
        static LOG: Mutex<Vec<(u32, Option<i32>)>> = Mutex::new(Vec::new());

        unsafe extern "C" fn nest_enter(site_idx: u32, _ctx: *const CallCtx, out: *mut RawRecord) -> u64 {
            let mut rec = RawRecord::default();
            rec.site = site_idx as u8;
            unsafe { out.write(rec) };
            ACTION_ALLOW_WITH_EXIT
        }
        unsafe extern "C" fn nest_exit(rec_ptr: *mut RawRecord, raw_rax: u64) {
            let rec = unsafe { rec_ptr.read() };
            LOG.lock().unwrap().push((rec.site as u32, Some(raw_rax as i32)));
        }
        unsafe extern "C" fn nest_tail(site_idx: u32, _ctx: *const CallCtx) {
            LOG.lock().unwrap().push((site_idx, None));
        }

        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert!(mem != 0);
            let outer_addr = mem;
            let inner_addr = mem + 0x100;
            let outer_stub_addr = mem + 0x400;
            let inner_stub_addr = mem + 0x600;
            let ctrl_ptr = (mem + 0x1000) as *mut StubControl;
            (*ctrl_ptr).magic = STUB_CONTROL_MAGIC;

            let inner_disp = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
            let mut inner_code = inner_disp.to_vec();
            inner_code.extend_from_slice(&[0x8D, 0x41, 10, 0x48, 0x83, 0xC4, 0x20, 0x5E, 0xC3]);
            std::ptr::copy_nonoverlapping(inner_code.as_ptr(), inner_addr as *mut u8, inner_code.len());

            let outer_disp = [0x56u8, 0x48, 0x83, 0xEC, 0x20];
            let mut outer_code = outer_disp.to_vec();
            outer_code.extend_from_slice(&[0x01, 0xC9]);
            let call_site = outer_addr + outer_code.len();
            let rel = i32::try_from(inner_addr as isize - (call_site as isize + 5)).unwrap();
            outer_code.push(0xE8);
            outer_code.extend_from_slice(&rel.to_le_bytes());
            outer_code.extend_from_slice(&[0xFF, 0xC0, 0x48, 0x83, 0xC4, 0x20, 0x5E, 0xC3]);
            std::ptr::copy_nonoverlapping(outer_code.as_ptr(), outer_addr as *mut u8, outer_code.len());

            // Outer is TailJump (AmbientPed), inner is Call (PedCreate).
            let outer_stub = build_site_stub(
                Site::AmbientPed as u8,
                ctrl_ptr as usize,
                &outer_disp,
                outer_addr + outer_disp.len(),
                StubKind::TailJump,
            );
            let inner_stub = build_site_stub(
                Site::PedCreate as u8,
                ctrl_ptr as usize,
                &inner_disp,
                inner_addr + inner_disp.len(),
                StubKind::Call {
                    stack_args: 0,
                    ret: ReturnKind::I32NegOneRefused,
                    can_refuse: true,
                },
            );
            std::ptr::copy_nonoverlapping(outer_stub.code.as_ptr(), outer_stub_addr as *mut u8, outer_stub.code.len());
            std::ptr::copy_nonoverlapping(inner_stub.code.as_ptr(), inner_stub_addr as *mut u8, inner_stub.code.len());

            let j_out = crate::entry_hook::near_jump(outer_addr, outer_stub_addr, outer_disp.len()).unwrap();
            let j_in = crate::entry_hook::near_jump(inner_addr, inner_stub_addr, inner_disp.len()).unwrap();
            std::ptr::copy_nonoverlapping(j_out.as_ptr(), outer_addr as *mut u8, j_out.len());
            std::ptr::copy_nonoverlapping(j_in.as_ptr(), inner_addr as *mut u8, j_in.len());
            FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

            (*ctrl_ptr).on_enter.store(nest_enter as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).on_exit.store(nest_exit as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).on_enter_tail.store(nest_tail as *const () as usize, Ordering::SeqCst);
            (*ctrl_ptr).active.store(1, Ordering::SeqCst);

            LOG.lock().unwrap().clear();
            let outer_fn: extern "system" fn(u32) -> i32 = std::mem::transmute(outer_addr);
            assert_eq!(outer_fn(7), 25);
            assert_eq!((*ctrl_ptr).in_flight.load(Ordering::SeqCst), 0);
            assert_eq!(
                *LOG.lock().unwrap(),
                vec![(Site::AmbientPed as u32, None), (Site::PedCreate as u32, Some(24))]
            );

            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn recognize_existing_stub_finds_reloaded_stub_and_rejects_foreign_jumps() {
        let spec = &SITES[Site::BatchVeh as usize];
        unsafe {
            let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
            assert!(mem != 0);
            let target = mem;
            let stub_addr = mem + 0x200;
            let ctrl = (mem + 0x1000) as *mut StubControl;
            (*ctrl).magic = STUB_CONTROL_MAGIC;
            (*ctrl).layout_hash = ABI_LAYOUT_HASH;

            let resume = target + spec.displaced;
            let built = build_site_stub(
                spec.site as u8,
                ctrl as usize,
                &spec.expected[..spec.displaced],
                resume,
                spec.stub_kind,
            );
            std::ptr::copy_nonoverlapping(built.code.as_ptr(), stub_addr as *mut u8, built.code.len());
            let jmp = crate::entry_hook::near_jump(target, stub_addr, spec.displaced).unwrap();
            std::ptr::copy_nonoverlapping(jmp.as_ptr(), target as *mut u8, jmp.len());

            let found = recognize_existing_stub(target, spec, resume);
            assert_eq!(
                found,
                Some(AdoptedStub {
                    slot: stub_addr,
                    code_len: built.code.len(),
                    control: ctrl as usize,
                    jump: jmp,
                })
            );

            // Tampering a byte in the stub rejects recognition.
            *((stub_addr + 20) as *mut u8) ^= 0xFF;
            assert_eq!(recognize_existing_stub(target, spec, resume), None);
            *((stub_addr + 20) as *mut u8) ^= 0xFF;

            // Mismatched layout hash (e.g. a build that changed RawRecord/CallCtx) rejects adoption.
            (*ctrl).layout_hash ^= 1;
            assert_eq!(recognize_existing_stub(target, spec, resume), None);
            (*ctrl).layout_hash = ABI_LAYOUT_HASH;

            // Clearing magic rejects recognition.
            (*ctrl).magic = 0;
            assert_eq!(recognize_existing_stub(target, spec, resume), None);

            VirtualFree(mem as *mut _, 0, MEM_RELEASE);
        }
    }

    #[test]
    fn resolve_stub_pages_skips_alloc_when_all_adopted_and_registers_crash_place() {
        let fake_page = 0x5678_0000usize;
        let fake_ctrl = 0x5679_0000usize;
        let all_adopted: [Option<AdoptedStub>; Site::COUNT] = std::array::from_fn(|i| {
            Some(AdoptedStub {
                slot: fake_page + i * STUB_SLOT,
                code_len: 300,
                control: fake_ctrl,
                jump: vec![0xE9, 0, 0, 0, 0],
            })
        });

        let pages = resolve_stub_pages(0x1_4000_0000, &all_adopted, |_, _| {
            panic!("must not allocate a fresh page when all 9 sites were adopted");
        })
        .unwrap();
        assert_eq!(pages.control as usize, fake_ctrl);
        for i in 0..Site::COUNT {
            assert_eq!(pages.slots[i], fake_page + i * STUB_SLOT);
        }
        assert_eq!(
            crate::crash_place::place_for_test((fake_page + 2 * STUB_SLOT + 0x18) as u64),
            ("spawn_probe", (2 * STUB_SLOT + 0x18) as u64)
        );

        // Partial adoption allocates fresh pages for the rest and still registers adopted slots.
        let mut partial: [Option<AdoptedStub>; Site::COUNT] = std::array::from_fn(|_| None);
        let partial_slot = 0x5680_0200usize;
        partial[0] = Some(AdoptedStub {
            slot: partial_slot,
            code_len: 280,
            control: fake_ctrl,
            jump: vec![0xE9, 0, 0, 0, 0],
        });
        let mut allocated = false;
        let pages2 = resolve_stub_pages(0x1_4000_0000, &partial, |base, existing_ctrl| {
            allocated = true;
            assert_eq!(existing_ctrl, Some(fake_ctrl));
            Ok(StubPages {
                base,
                control: fake_ctrl as *const StubControl,
                extra_controls: Vec::new(),
                slots: [0x5681_0000; Site::COUNT],
            })
        })
        .unwrap();
        assert!(allocated);
        assert_eq!(pages2.slots[0], 0x5681_0000);
        assert_eq!(
            crate::crash_place::place_for_test((partial_slot + 0x20) as u64),
            ("spawn_probe", 0x20)
        );
    }

    #[test]
    fn stack_walk_from_breakpoint_inside_trampoline_tail_unwinds_cleanly() {
        #[derive(Clone, Debug)]
        struct WalkSnapshot {
            entry_range: Option<(u32, u32)>,
            step1_rip: u64,
            step1_rsp: u64,
            walked_rips: Vec<u64>,
        }

        struct BpState {
            tid: u32,
            bp_addr: usize,
            orig_byte: u8,
            snapshot: Option<WalkSnapshot>,
        }

        static BP: Mutex<BpState> = Mutex::new(BpState {
            tid: 0,
            bp_addr: 0,
            orig_byte: 0,
            snapshot: None,
        });

        unsafe extern "system" fn veh(info: *mut EXCEPTION_POINTERS) -> i32 {
            // SAFETY: Windows passes valid exception and context pointers for this thread.
            unsafe {
                let rec = &*(*info).ExceptionRecord;
                if rec.ExceptionCode != EXCEPTION_BREAKPOINT {
                    return 0; // EXCEPTION_CONTINUE_SEARCH
                }
                let mut guard = BP.lock().unwrap_or_else(PoisonError::into_inner);
                if guard.bp_addr == 0
                    || guard.tid != GetCurrentThreadId()
                    || rec.ExceptionAddress as usize != guard.bp_addr
                {
                    return 0;
                }
                let mut c = AlignedContext(*(*info).ContextRecord);
                let mut image = 0u64;
                let entry = RtlLookupFunctionEntry(c.0.Rip, &mut image, std::ptr::null_mut());
                let entry_range = if entry.is_null() {
                    None
                } else {
                    let range = ((*entry).BeginAddress, (*entry).EndAddress);
                    let (mut data, mut frame) = (std::ptr::null_mut(), 0u64);
                    RtlVirtualUnwind(
                        UNW_FLAG_NHANDLER,
                        image,
                        c.0.Rip,
                        entry,
                        &mut c.0,
                        &mut data,
                        &mut frame,
                        std::ptr::null_mut(),
                    );
                    Some(range)
                };
                let step1_rip = c.0.Rip;
                let step1_rsp = c.0.Rsp;
                let mut walked_rips = vec![step1_rip];

                if entry_range.is_some() {
                    let (mut low, mut high) = (0usize, 0usize);
                    GetCurrentThreadStackLimits(&mut low, &mut high);
                    for _ in 0..8 {
                        let rsp = c.0.Rsp as usize;
                        if c.0.Rip == 0 || rsp < low || rsp + 8 > high || rsp % 8 != 0 {
                            break;
                        }
                        let mut img = 0u64;
                        let e = RtlLookupFunctionEntry(c.0.Rip, &mut img, std::ptr::null_mut());
                        if e.is_null() {
                            c.0.Rip = (rsp as *const u64).read();
                            c.0.Rsp += 8;
                        } else {
                            let (mut d, mut f) = (std::ptr::null_mut(), 0u64);
                            RtlVirtualUnwind(
                                UNW_FLAG_NHANDLER,
                                img,
                                c.0.Rip,
                                e,
                                &mut c.0,
                                &mut d,
                                &mut f,
                                std::ptr::null_mut(),
                            );
                        }
                        if c.0.Rip != 0 {
                            walked_rips.push(c.0.Rip);
                        }
                    }
                }

                // Restore the original instruction byte so execution continues cleanly.
                let bp_ptr = guard.bp_addr as *mut u8;
                bp_ptr.write(guard.orig_byte);
                FlushInstructionCache(GetCurrentProcess(), bp_ptr.cast(), 1);
                guard.bp_addr = 0;
                guard.snapshot = Some(WalkSnapshot {
                    entry_range,
                    step1_rip,
                    step1_rsp,
                    walked_rips,
                });
                -1 // EXCEPTION_CONTINUE_EXECUTION
            }
        }

        #[inline(never)]
        fn call_hooked(f: extern "system" fn(u32) -> u32, x: u32) -> u32 {
            std::hint::black_box(f)(std::hint::black_box(x))
        }

        // Test Call stubs (3 REX pushes and TrafficPred's 3 pushes + sub rsp, 0x40) and
        // TailJump stub (3 pushes + sub rsp, 0x20) at every instruction boundary inside
        // the trampoline tail, including at the far jump.
        let cases: [(&str, &[u8], &[u8], &[usize], StubKind); 3] = [
            (
                "call_3pushes",
                &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55], // push r15; push r14; push r13
                &[0x8D, 0x41, 0x05, 0x41, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3], // lea eax, [rcx+5]; pop r13; pop r14; pop r15; ret
                &[0, 2, 4, 6],
                StubKind::Call {
                    stack_args: 0,
                    ret: ReturnKind::I32NegOneRefused,
                    can_refuse: true,
                },
            ),
            (
                "traffic_pred_3pushes_sub40",
                &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40], // push rsi; push rdi; push rbx; sub rsp, 0x40
                &[0x8D, 0x41, 0x05, 0x48, 0x83, 0xC4, 0x40, 0x5B, 0x5F, 0x5E, 0xC3], // lea eax, [rcx+5]; add rsp, 0x40; pop rbx; pop rdi; pop rsi; ret
                &[0, 1, 2, 3, 7],
                StubKind::Call {
                    stack_args: 0,
                    ret: ReturnKind::BoolAlZeroRefused,
                    can_refuse: true,
                },
            ),
            (
                "tail_3pushes_sub",
                &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20], // push rsi; push rdi; push rbx; sub rsp, 0x20
                &[0x8D, 0x41, 0x05, 0x48, 0x83, 0xC4, 0x20, 0x5B, 0x5F, 0x5E, 0xC3], // lea eax, [rcx+5]; add rsp, 0x20; pop rbx; pop rdi; pop rsi; ret
                &[0, 1, 2, 3, 7],
                StubKind::TailJump,
            ),
        ];

        unsafe {
            let veh_handle = AddVectoredExceptionHandler(1, Some(veh));
            assert!(!veh_handle.is_null());

            for (label, displaced, tail_body, boundaries, kind) in cases {
                let mem = VirtualAlloc(std::ptr::null(), 0x2000, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) as usize;
                assert!(mem != 0);
                let func_off = 0x000usize;
                let stub_off = 0x200usize;
                let unw_stub_off = 0x600usize;
                let unw_tramp_off = 0x610usize;
                let tbl_off = 0x640usize;
                let ctrl = (mem + 0x1000) as *mut StubControl;
                (*ctrl).magic = STUB_CONTROL_MAGIC;
                (*ctrl).layout_hash = ABI_LAYOUT_HASH;

                let mut func_code = displaced.to_vec();
                func_code.extend_from_slice(tail_body);
                std::ptr::copy_nonoverlapping(func_code.as_ptr(), (mem + func_off) as *mut u8, func_code.len());

                let built = build_site_stub(0, ctrl as usize, displaced, mem + func_off + displaced.len(), kind);
                std::ptr::copy_nonoverlapping(built.code.as_ptr(), (mem + stub_off) as *mut u8, built.code.len());
                let jmp = crate::entry_hook::near_jump(mem + func_off, mem + stub_off, displaced.len()).unwrap();
                std::ptr::copy_nonoverlapping(jmp.as_ptr(), (mem + func_off) as *mut u8, jmp.len());

                let unw_stub = unwind_info_alloc_large(built.frame_size);
                let unw_tramp = unwind_info_for_displaced(displaced).unwrap();
                std::ptr::copy_nonoverlapping(unw_stub.as_ptr(), (mem + unw_stub_off) as *mut u8, unw_stub.len());
                std::ptr::copy_nonoverlapping(unw_tramp.as_ptr(), (mem + unw_tramp_off) as *mut u8, unw_tramp.len());

                let table = (mem + tbl_off) as *mut IMAGE_RUNTIME_FUNCTION_ENTRY;
                let mut e_stub = IMAGE_RUNTIME_FUNCTION_ENTRY::default();
                e_stub.BeginAddress = (stub_off + built.frame_begin) as u32;
                e_stub.EndAddress = (stub_off + built.frame_end) as u32;
                e_stub.Anonymous.UnwindData = unw_stub_off as u32;
                let mut e_tramp = IMAGE_RUNTIME_FUNCTION_ENTRY::default();
                e_tramp.BeginAddress = (stub_off + built.tramp_begin) as u32;
                e_tramp.EndAddress = (stub_off + built.tramp_end) as u32;
                e_tramp.Anonymous.UnwindData = unw_tramp_off as u32;
                table.add(0).write_unaligned(e_stub);
                table.add(1).write_unaligned(e_tramp);

                FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);
                assert!(RtlAddFunctionTable(table, 2, mem as u64));

                // For Call stubs, activate (with null callbacks so Dekker gate passes cleanly)
                // so execution enters the framed stub and calls trampoline_tail; for TailJump,
                // bypass falls straight into trampoline_tail with caller's return address on stack.
                if matches!(kind, StubKind::Call { .. }) {
                    (*ctrl).active.store(1, Ordering::SeqCst);
                }

                let f: extern "system" fn(u32) -> u32 = std::mem::transmute(mem + func_off);
                let tramp_addr = mem + stub_off + built.tramp_begin;
                let mut baseline: Option<WalkSnapshot> = None;

                for &off in boundaries {
                    let bp_addr = tramp_addr + off;
                    let orig_byte = *(bp_addr as *const u8);
                    {
                        let mut g = BP.lock().unwrap();
                        g.tid = GetCurrentThreadId();
                        g.bp_addr = bp_addr;
                        g.orig_byte = orig_byte;
                        g.snapshot = None;
                    }
                    *(bp_addr as *mut u8) = 0xCC; // int3
                    FlushInstructionCache(GetCurrentProcess(), bp_addr as *const _, 1);

                    assert_eq!(call_hooked(f, 37), 42, "{label} off={off}");

                    let snap = BP
                        .lock()
                        .unwrap()
                        .snapshot
                        .take()
                        .unwrap_or_else(|| panic!("{label} off={off}: breakpoint did not fire"));
                    assert_eq!(
                        snap.entry_range,
                        Some(((stub_off + built.tramp_begin) as u32, (stub_off + built.tramp_end) as u32)),
                        "{label} off={off}"
                    );

                    if matches!(kind, StubKind::Call { .. }) {
                        // Step 1 must land inside the Call stub's framed section, and step 2
                        // must unwind out of the Call stub into `call_hooked`.
                        assert!(
                            snap.step1_rip >= (mem + stub_off + built.frame_begin) as u64
                                && snap.step1_rip < (mem + stub_off + built.frame_end) as u64,
                            "{label} off={off}: step1_rip={:#x} not in stub frame",
                            snap.step1_rip
                        );
                        assert!(snap.walked_rips.len() >= 2, "{label} off={off}");
                    }

                    if let Some(base) = &baseline {
                        assert_eq!(snap.step1_rip, base.step1_rip, "{label} off={off} unwound wrong RIP");
                        assert_eq!(snap.step1_rsp, base.step1_rsp, "{label} off={off} unwound wrong RSP");
                        assert_eq!(
                            snap.walked_rips.get(1),
                            base.walked_rips.get(1),
                            "{label} off={off} diverged on caller frame"
                        );
                    } else {
                        baseline = Some(snap);
                    }
                }

                RtlDeleteFunctionTable(table);
                VirtualFree(mem as *mut _, 0, MEM_RELEASE);
            }

            RemoveVectoredExceptionHandler(veh_handle);
        }
    }

    #[test]
    fn stuck_hook_is_retried_on_subsequent_disable_or_stop() {
        let h1 = InstalledHook {
            site: Site::VehCreate,
            at: 0x1000,
            original: vec![0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            jump: vec![0xE9, 1, 2, 3, 4, 0x90],
        };
        let h2 = InstalledHook {
            site: Site::CarGen,
            at: 0x2000,
            original: vec![0x56, 0x48, 0x83, 0xEC, 0x30],
            jump: vec![0xE9, 5, 6, 7, 8],
        };

        // First disable: VehCreate fails transiently (lands in stuck_hooks), CarGen restores.
        let mut s = ProbeState::new();
        s.on = true;
        s.installed = vec![h1.clone(), h2.clone()];

        let (msg1, logs1) = disable_locked(&mut s, false, |at, _, _| {
            if at == 0x1000 {
                Err(crate::code_patch::Fault {
                    reason: "peer is inside the patch site",
                    written: false,
                })
            } else {
                Ok(())
            }
        });
        assert!(msg1.contains("restored 1 site(s) (1 bypassed in never-freed stub)"), "{msg1}");
        assert!(logs1.iter().any(|l| l.contains("could not restore veh_create")));
        assert!(!s.on);
        assert!(s.installed.is_empty());
        assert_eq!(s.stuck_hooks, vec![h1]);
        assert!(stop_needed(&s), "stop() must still run when stuck_hooks is non-empty");

        // Second disable (e.g. unload / stop) retries stuck_hooks even though s.on == false
        // and s.installed is empty.
        let (msg2, logs2) = disable_locked(&mut s, true, |_, _, _| Ok(()));
        assert!(msg2.contains("restored 1 site(s)"), "{msg2}");
        assert!(logs2.is_empty());
        assert!(s.stuck_hooks.is_empty());
        assert!(!stop_needed(&s));

        // Third disable now reports already off.
        let (msg3, _) = disable_locked(&mut s, false, |_, _, _| panic!("should not patch"));
        assert_eq!(msg3, "spawnprobe already off");
    }

    #[test]
    fn restore_with_written_fault_counts_as_restored_with_warning() {
        let h1 = InstalledHook {
            site: Site::VehCreate,
            at: 0x1000,
            original: vec![0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            jump: vec![0xE9, 1, 2, 3, 4, 0x90],
        };
        let h2 = InstalledHook {
            site: Site::CarGen,
            at: 0x2000,
            original: vec![0x56, 0x48, 0x83, 0xEC, 0x30],
            jump: vec![0xE9, 5, 6, 7, 8],
        };

        let mut s = ProbeState::new();
        s.on = true;
        s.installed = vec![h1, h2.clone()];

        let (msg, logs) = disable_locked(&mut s, false, |at, _, _| {
            if at == 0x1000 {
                Err(crate::code_patch::Fault {
                    reason: "guard installed but code protection/cache restoration failed",
                    written: true,
                })
            } else {
                Err(crate::code_patch::Fault {
                    reason: "peer is inside the patch site",
                    written: false,
                })
            }
        });
        assert!(msg.contains("restored 1 site(s) (1 bypassed in never-freed stub)"), "{msg}");
        assert!(
            logs.iter().any(|l| l.contains("restored veh_create with warning:")),
            "expected restore warning in {logs:?}"
        );
        assert!(
            logs.iter().any(|l| l.contains("could not restore car_gen")),
            "expected stuck warning for car_gen in {logs:?}"
        );
        // Only the unwritten site stays in stuck_hooks; veh_create was restored.
        assert_eq!(s.stuck_hooks, vec![h2]);
    }

    #[test]
    fn unload_after_timed_out_off_still_waits_and_pins_dll() {
        let ctrl = Box::new(StubControl {
            magic: STUB_CONTROL_MAGIC,
            active: AtomicU64::new(1),
            in_flight: AtomicU64::new(1),
            on_enter: AtomicUsize::new(0x1234),
            on_exit: AtomicUsize::new(0x5678),
            on_enter_tail: AtomicUsize::new(0x9ABC),
            layout_hash: ABI_LAYOUT_HASH,
        });
        let ctrl_ptr: *const StubControl = &*ctrl;

        let h1 = InstalledHook {
            site: Site::VehCreate,
            at: 0x1000,
            original: vec![0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            jump: vec![0xE9, 1, 2, 3, 4, 0x90],
        };

        let mut s = ProbeState::new();
        s.on = true;
        s.installed = vec![h1];
        s.pages = Some(StubPages {
            base: 0x1_4000_0000,
            control: ctrl_ptr,
            extra_controls: Vec::new(),
            slots: [0x1_4100_0000; Site::COUNT],
        });

        // 1. `spawnprobe off` times out while callback is stalled (in_flight == 1),
        //    restores the hook, and marks the probe off.
        let (msg1, logs1) = disable_locked_with(
            &mut s,
            false,
            Duration::from_millis(15),
            |_, _, _| Ok(()),
            || panic!("must not pin DLL on normal spawnprobe off"),
        );
        assert!(msg1.contains("restored 1 site(s)"), "{msg1}");
        assert!(logs1.iter().any(|l| l.contains("1 callback(s) still in flight")), "{logs1:?}");
        assert!(!s.on);
        assert!(s.installed.is_empty());
        assert!(s.stuck_hooks.is_empty());
        assert!(s.file.is_none());

        // 2. Even though probe is now marked off with no hooks or file, `stop_needed`
        //    MUST remain true because stub/control pages exist and in_flight > 0.
        assert!(stop_needed(&s));

        // 3. Unload while callback is STILL stalled runs the wait and invokes the DLL pin fallback.
        let mut pin_calls = 0usize;
        let (_msg2, logs2) = disable_locked_with(
            &mut s,
            true,
            Duration::from_millis(20),
            |_, _, _| panic!("no hooks left to restore"),
            || {
                pin_calls += 1;
                true
            },
        );
        assert_eq!(pin_calls, 1, "unload must pin DLL when callback stays in flight");
        assert!(
            logs2.iter().any(|l| l.contains("pinned DLL instead of freeing")),
            "{logs2:?}"
        );

        // 4. Unload when the stalled callback finishes during the wait drains cleanly without pinning.
        let ctrl_addr = ctrl_ptr as usize;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(15));
                // SAFETY: `ctrl` outlives this scope.
                unsafe { (*(ctrl_addr as *const StubControl)).in_flight.store(0, Ordering::SeqCst) };
            });
            let (msg3, logs3) = disable_locked_with(
                &mut s,
                true,
                Duration::from_secs(2),
                |_, _, _| panic!("no hooks left to restore"),
                || {
                    pin_calls += 1;
                    true
                },
            );
            assert_eq!(pin_calls, 1, "must not pin when callback drains before unload timeout");
            assert!(logs3.is_empty(), "{logs3:?}");
            assert!(msg3.contains("restored 0 site(s)"), "{msg3}");
        });

        // 5. Even after in_flight == 0, `stop_needed` stays true whenever stub pages exist,
        //    and a subsequent clean unload runs quiesce_controls and returns quietly.
        assert!(stop_needed(&s));
        let (msg4, logs4) = disable_locked_with(
            &mut s,
            true,
            Duration::from_millis(20),
            |_, _, _| panic!("no hooks left to restore"),
            || panic!("must not pin when drained"),
        );
        assert_eq!(msg4, "spawnprobe already off");
        assert!(logs4.is_empty());
    }

    #[test]
    fn bounded_drain_and_log_cap_warn_once_and_report_stop_reason() {
        let dir = std::env::temp_dir().join(format!(
            "sixm-spawnprobe-test-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let mut s = ProbeState::new();
        let name = s.open_log(&dir, Duration::from_secs(123), 77).unwrap();
        // Set a tiny cap so the first few hit lines trip it.
        s.byte_limit = s.bytes + 220;

        let ring = Ring::with_capacity(32);
        for i in 0..10u32 {
            let mut rec = RawRecord::default();
            rec.site = Site::VehCreate as u8;
            rec.tid = 77;
            rec.model = i;
            rec.flags = FLAG_HAS_MODEL | FLAG_HAS_RET;
            assert!(ring.push(rec));
        }

        // Capped tick drain pulls only 4 records.
        let warn1 = drain_from_ring(&mut s, &ring, Some(4));
        assert_eq!(s.summary.total_hits, 4);
        assert!(warn1.is_some(), "cap hit should emit a once-only warning");
        assert!(s.stopped_reason.is_some());
        assert!(s.file.is_none());

        // Remaining 6 records still count in summary, and no second warning is emitted.
        let warn2 = drain_from_ring(&mut s, &ring, None);
        assert_eq!(warn2, None, "warning must fire only once");
        assert_eq!(s.summary.total_hits, 10);

        let report = s.summary.format_report(
            true,
            &[Site::VehCreate],
            Some(&name),
            s.stopped_reason.as_deref(),
        );
        assert!(report.contains("hits=10"));
        assert!(report.contains("log_stopped: size limit reached"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stub_refuse_path_bytes_and_live_execution_for_all_refusable_sites() {
        // 1. Byte-level check across all 10 sites: only `can_refuse` sites emit
        //    `cmp qword ptr [rsp+0xC8], 2` (`48 83 BC 24 C8 00 00 00 02`) and the
        //    matching failure return (`B8 FF FF FF FF` for leaf i32 -1, `31 C0` for AL=0).
        let cmp_refuse = [0x48u8, 0x83, 0xBC, 0x24, 0xC8, 0x00, 0x00, 0x00, 0x02];
        let mov_neg_one = [0xB8u8, 0xFF, 0xFF, 0xFF, 0xFF];
        let xor_eax_eax = [0x31u8, 0xC0];
        let store_rax_c0 = [0x48u8, 0x89, 0x84, 0x24, 0xC0, 0x00, 0x00, 0x00];

        for spec in &SITES {
            let built = build_site_stub(
                spec.site as u8,
                0x1_0000_2000,
                &spec.expected[..spec.displaced],
                0x1_4000_0000 + spec.rva + spec.displaced,
                spec.stub_kind,
            );
            let frame = &built.code[built.frame_begin..built.frame_end];
            let has_cmp = frame.windows(cmp_refuse.len()).any(|w| w == cmp_refuse);
            match spec.stub_kind {
                StubKind::Call {
                    can_refuse: true,
                    ret,
                    ..
                } => {
                    assert!(has_cmp, "missing refuse cmp in {}", spec.site.name());
                    let mut pat = Vec::new();
                    match ret {
                        ReturnKind::I32NegOneRefused => pat.extend_from_slice(&mov_neg_one),
                        ReturnKind::BoolAlZeroRefused => pat.extend_from_slice(&xor_eax_eax),
                    }
                    pat.extend_from_slice(&store_rax_c0);
                    pat.push(0xE9); // jmp rel32 done
                    assert!(
                        frame.windows(pat.len()).any(|w| w == pat.as_slice()),
                        "missing refuse return sequence in {}",
                        spec.site.name()
                    );
                }
                _ => {
                    assert!(!has_cmp, "unexpected refuse branch in {}", spec.site.name());
                }
            }
        }

        // 2. Live x64 execution of refuse and allow-no-exit paths across all 4
        //    refusable sites:
        //    - I32NegOneRefused (0 stack args: VehCreate, BatchVeh)
        //    - I32NegOneRefused (2 stack args: PedCreate)
        //    - BoolAlZeroRefused (0 stack args: TrafficPred)
        //    Verifies return value, callee-saved regs (rbx, rbp, rdi, rsi, r12..r15),
        //    RSP balance, and PedCreate's two stack slots survive the refuse path.
        #[repr(C)]
        struct AbiCheck {
            ret_val: u64,
            regs_ok: u64,
            arg5_after: u64,
            arg6_after: u64,
        }
        const CANARIES: [u64; 8] = [
            0x1111_2222_3333_4444, // rbx (bit 0)
            0x2222_3333_4444_5555, // rbp (bit 1)
            0x3333_4444_5555_6666, // rdi (bit 2)
            0x4444_5555_6666_7777, // rsi (bit 3)
            0x5555_6666_7777_8888, // r12 (bit 4)
            0x6666_7777_8888_9999, // r13 (bit 5)
            0x7777_8888_9999_AAAA, // r14 (bit 6)
            0x8888_9999_AAAA_BBBB, // r15 (bit 7)
        ];
        let mut abi_wrap = Vec::<u8>::with_capacity(256);
        // push rbx; rbp; rdi; rsi; r12; r13; r14; r15; sub rsp, 0x58
        abi_wrap.extend_from_slice(&[
            0x53, 0x55, 0x57, 0x56, 0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57,
            0x48, 0x83, 0xEC, 0x58,
        ]);
        // Save out (rdx), arg5 (r8), arg6 (r9), expected rsp; populate stack args.
        abi_wrap.extend_from_slice(&[0x48, 0x89, 0x54, 0x24, 0x30]); // [rsp+0x30] = rdx (out)
        abi_wrap.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x38]); // [rsp+0x38] = r8 (arg5)
        abi_wrap.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x40]); // [rsp+0x40] = r9 (arg6)
        abi_wrap.extend_from_slice(&[0x4C, 0x89, 0x44, 0x24, 0x20]); // [rsp+0x20] = r8 (arg5)
        abi_wrap.extend_from_slice(&[0x4C, 0x89, 0x4C, 0x24, 0x28]); // [rsp+0x28] = r9 (arg6)
        abi_wrap.extend_from_slice(&[0x48, 0x89, 0x64, 0x24, 0x48]); // [rsp+0x48] = rsp
        abi_wrap.extend_from_slice(&[0x48, 0x89, 0xC8]); // mov rax, rcx (target)
        // Load distinct canaries into rbx, rbp, rdi, rsi, r12, r13, r14, r15.
        for (op, val) in [
            ([0x48u8, 0xBB], CANARIES[0]),
            ([0x48, 0xBD], CANARIES[1]),
            ([0x48, 0xBF], CANARIES[2]),
            ([0x48, 0xBE], CANARIES[3]),
            ([0x49, 0xBC], CANARIES[4]),
            ([0x49, 0xBD], CANARIES[5]),
            ([0x49, 0xBE], CANARIES[6]),
            ([0x49, 0xBF], CANARIES[7]),
        ] {
            abi_wrap.extend_from_slice(&op);
            abi_wrap.extend_from_slice(&val.to_le_bytes());
        }
        abi_wrap.extend_from_slice(&[0xB9, 7, 0, 0, 0]); // ecx = 7
        abi_wrap.extend_from_slice(&[0xBA, 2, 0, 0, 0]); // edx = 2
        abi_wrap.extend_from_slice(&[0x41, 0xB8, 3, 0, 0, 0]); // r8d = 3
        abi_wrap.extend_from_slice(&[0x41, 0xB9, 4, 0, 0, 0]); // r9d = 4
        abi_wrap.extend_from_slice(&[0xFF, 0xD0]); // call rax
        abi_wrap.extend_from_slice(&[0x49, 0x89, 0xC2]); // mov r10, rax
        abi_wrap.extend_from_slice(&[0x4C, 0x8B, 0x5C, 0x24, 0x30]); // mov r11, [rsp+0x30]
        abi_wrap.extend_from_slice(&[0x4D, 0x89, 0x13]); // mov [r11+0x00], r10
        abi_wrap.extend_from_slice(&[0x31, 0xC9]); // xor ecx, ecx
        for (bit, (cmp_op, val)) in [
            ([0x48u8, 0x39, 0xC3], CANARIES[0]),
            ([0x48, 0x39, 0xC5], CANARIES[1]),
            ([0x48, 0x39, 0xC7], CANARIES[2]),
            ([0x48, 0x39, 0xC6], CANARIES[3]),
            ([0x49, 0x39, 0xC4], CANARIES[4]),
            ([0x49, 0x39, 0xC5], CANARIES[5]),
            ([0x49, 0x39, 0xC6], CANARIES[6]),
            ([0x49, 0x39, 0xC7], CANARIES[7]),
        ]
        .into_iter()
        .enumerate()
        {
            abi_wrap.extend_from_slice(&[0x48, 0xB8]);
            abi_wrap.extend_from_slice(&val.to_le_bytes());
            abi_wrap.extend_from_slice(&cmp_op);
            abi_wrap.extend_from_slice(&[0x75, 0x06]); // jne +6
            abi_wrap.extend_from_slice(&[0x81, 0xC9]);
            abi_wrap.extend_from_slice(&(1u32 << bit).to_le_bytes());
        }
        // Check RSP survived (bit 8).
        abi_wrap.extend_from_slice(&[0x48, 0x3B, 0x64, 0x24, 0x48]); // cmp rsp, [rsp+0x48]
        abi_wrap.extend_from_slice(&[0x75, 0x06]);
        abi_wrap.extend_from_slice(&[0x81, 0xC9]);
        abi_wrap.extend_from_slice(&(1u32 << 8).to_le_bytes());
        abi_wrap.extend_from_slice(&[0x49, 0x89, 0x4B, 0x08]); // mov [r11+0x08], rcx
        abi_wrap.extend_from_slice(&[0x48, 0x8B, 0x44, 0x24, 0x20]); // mov rax, [rsp+0x20]
        abi_wrap.extend_from_slice(&[0x49, 0x89, 0x43, 0x10]); // mov [r11+0x10], rax
        abi_wrap.extend_from_slice(&[0x48, 0x8B, 0x44, 0x24, 0x28]); // mov rax, [rsp+0x28]
        abi_wrap.extend_from_slice(&[0x49, 0x89, 0x43, 0x18]); // mov [r11+0x18], rax
        abi_wrap.extend_from_slice(&[
            0x48, 0x83, 0xC4, 0x58, 0x41, 0x5F, 0x41, 0x5E, 0x41, 0x5D, 0x41, 0x5C,
            0x5E, 0x5F, 0x5D, 0x5B, 0xC3,
        ]);

        static ACTION: AtomicU64 = AtomicU64::new(ACTION_REFUSE);
        static ORIG_CALLED: AtomicU64 = AtomicU64::new(0);
        static EXIT_CALLED: AtomicU64 = AtomicU64::new(0);

        unsafe extern "C" fn ctl_enter(_: u32, _: *const CallCtx, out: *mut RawRecord) -> u64 {
            unsafe { out.write(RawRecord::default()) };
            ACTION.load(Ordering::SeqCst)
        }
        unsafe extern "C" fn ctl_exit(_: *mut RawRecord, _: u64) {
            EXIT_CALLED.fetch_add(1, Ordering::SeqCst);
        }
        extern "C" fn mark_orig(x: u64) -> u64 {
            ORIG_CALLED.fetch_add(1, Ordering::SeqCst);
            x + 100
        }

        for (label, site, displaced, pop_epilogue) in [
            (
                "veh_create",
                Site::VehCreate,
                &[0x41u8, 0x57, 0x41, 0x56, 0x41, 0x55][..],
                &[0x41u8, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3][..],
            ),
            (
                "batch_veh",
                Site::BatchVeh,
                &[0x56u8, 0x57, 0x48, 0x83, 0xEC, 0x28][..],
                &[0x48u8, 0x83, 0xC4, 0x28, 0x5F, 0x5E, 0xC3][..],
            ),
            (
                "ped_create_2stack",
                Site::PedCreate,
                &[0x41u8, 0x57, 0x41, 0x56, 0x41, 0x55][..],
                &[0x41u8, 0x5D, 0x41, 0x5E, 0x41, 0x5F, 0xC3][..],
            ),
            (
                "traffic_pred",
                Site::TrafficPred,
                &[0x56u8, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x40][..],
                &[0x48u8, 0x83, 0xC4, 0x40, 0x5B, 0x5F, 0x5E, 0xC3][..],
            ),
        ] {
            let mut func_code = displaced.to_vec();
            // Keep RSP 16-byte aligned before `call mark_orig` for 3-push prologues.
            let needs_sub = displaced == [0x41u8, 0x57, 0x41, 0x56, 0x41, 0x55];
            if needs_sub {
                func_code.extend_from_slice(&[0x48, 0x83, 0xEC, 0x20]);
            }
            func_code.extend_from_slice(&[0x48, 0xB8]); // mov rax, mark_orig
            func_code.extend_from_slice(&(mark_orig as *const () as u64).to_le_bytes());
            func_code.extend_from_slice(&[0xFF, 0xD0]); // call rax
            if needs_sub {
                func_code.extend_from_slice(&[0x48, 0x83, 0xC4, 0x20]);
            }
            func_code.extend_from_slice(pop_epilogue);

            unsafe {
                let mem = VirtualAlloc(
                    std::ptr::null(),
                    0x2000,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                ) as usize;
                assert!(mem != 0);
                let func_addr = mem;
                let stub_addr = mem + 0x200;
                let wrap_addr = mem + 0x800;
                let ctrl = (mem + 0x1000) as *mut StubControl;
                (*ctrl).magic = STUB_CONTROL_MAGIC;
                (*ctrl).layout_hash = ABI_LAYOUT_HASH;
                (*ctrl)
                    .on_enter
                    .store(ctl_enter as *const () as usize, Ordering::SeqCst);
                (*ctrl)
                    .on_exit
                    .store(ctl_exit as *const () as usize, Ordering::SeqCst);
                (*ctrl).active.store(1, Ordering::SeqCst);

                std::ptr::copy_nonoverlapping(func_code.as_ptr(), func_addr as *mut u8, func_code.len());
                std::ptr::copy_nonoverlapping(abi_wrap.as_ptr(), wrap_addr as *mut u8, abi_wrap.len());
                let built = build_site_stub(
                    site as u8,
                    ctrl as usize,
                    displaced,
                    func_addr + displaced.len(),
                    site.stub_kind(),
                );
                std::ptr::copy_nonoverlapping(built.code.as_ptr(), stub_addr as *mut u8, built.code.len());
                let jmp = crate::entry_hook::near_jump(func_addr, stub_addr, displaced.len()).unwrap();
                std::ptr::copy_nonoverlapping(jmp.as_ptr(), func_addr as *mut u8, jmp.len());
                FlushInstructionCache(GetCurrentProcess(), mem as *const _, 0x1000);

                let run_checked: extern "system" fn(usize, *mut AbiCheck, u64, u64) =
                    std::mem::transmute(wrap_addr);
                let arg5_sentinel = 0xDEAD_BEEF_0005_CAFEu64;
                let arg6_sentinel = 0xFEED_FACE_0006_BABEu64;
                let mut check = AbiCheck {
                    ret_val: 0,
                    regs_ok: 0,
                    arg5_after: 0,
                    arg6_after: 0,
                };

                // A. ACTION_REFUSE skips original and on_exit, returning exact failure value,
                //    preserving all 8 callee-saved regs + RSP + caller stack arg slots.
                ORIG_CALLED.store(0, Ordering::SeqCst);
                EXIT_CALLED.store(0, Ordering::SeqCst);
                ACTION.store(ACTION_REFUSE, Ordering::SeqCst);
                run_checked(func_addr, &mut check, arg5_sentinel, arg6_sentinel);
                let want_ref = match site.stub_kind() {
                    StubKind::Call {
                        ret: ReturnKind::BoolAlZeroRefused,
                        ..
                    } => 0u64,
                    _ => 0x0000_0000_FFFF_FFFFu64,
                };
                assert_eq!(check.ret_val, want_ref, "{label}: wrong refuse return");
                assert_eq!(check.regs_ok, 0x1FF, "{label}: callee-saved reg/RSP clobbered on refuse ({:#x})", check.regs_ok);
                assert_eq!(check.arg5_after, arg5_sentinel, "{label}: arg5 stack slot clobbered on refuse");
                assert_eq!(check.arg6_after, arg6_sentinel, "{label}: arg6 stack slot clobbered on refuse");
                assert_eq!(ORIG_CALLED.load(Ordering::SeqCst), 0, "{label}: original ran on refuse");
                assert_eq!(EXIT_CALLED.load(Ordering::SeqCst), 0, "{label}: on_exit ran on refuse");
                assert_eq!((*ctrl).in_flight.load(Ordering::SeqCst), 0, "{label}: in_flight leaked");

                // B. ACTION_ALLOW_NO_EXIT runs original and skips on_exit.
                ACTION.store(ACTION_ALLOW_NO_EXIT, Ordering::SeqCst);
                run_checked(func_addr, &mut check, arg5_sentinel, arg6_sentinel);
                assert_eq!(check.ret_val, 107, "{label}: allow_no_exit return");
                assert_eq!(check.regs_ok, 0x1FF, "{label}: reg/RSP clobbered on allow_no_exit");
                assert_eq!(ORIG_CALLED.load(Ordering::SeqCst), 1, "{label}: original must run");
                assert_eq!(EXIT_CALLED.load(Ordering::SeqCst), 0, "{label}: on_exit must be skipped");
                assert_eq!((*ctrl).in_flight.load(Ordering::SeqCst), 0);

                // C. ACTION_ALLOW_WITH_EXIT runs original AND on_exit.
                ACTION.store(ACTION_ALLOW_WITH_EXIT, Ordering::SeqCst);
                run_checked(func_addr, &mut check, arg5_sentinel, arg6_sentinel);
                assert_eq!(check.ret_val, 107, "{label}: allow_with_exit return");
                assert_eq!(check.regs_ok, 0x1FF, "{label}: reg/RSP clobbered on allow_with_exit");
                assert_eq!(ORIG_CALLED.load(Ordering::SeqCst), 2);
                assert_eq!(EXIT_CALLED.load(Ordering::SeqCst), 1);
                assert_eq!((*ctrl).in_flight.load(Ordering::SeqCst), 0);

                VirtualFree(mem as *mut _, 0, MEM_RELEASE);
            }
        }
    }

    #[test]
    fn traffic_pred_candidate_reader_handles_realized_unrealized_and_bad_ptrs() {
        // Bad/null pointer -> fails open (None).
        let bad = read_traffic_pred_candidate(0);
        assert_eq!(bad.traffic_unrealized, None);
        assert_eq!(bad.pos, None);

        // Unrealized virtual vehicle (`[rcx+0xC98] = 1`, `*(qword*)(rcx+0xC28) -> pos`).
        let pos_buf: [f32; 4] = [123.5, -456.25, 18.0, 0.0];
        let mut vveh = vec![0u8; 0xCC0];
        vveh[0xC28..0xC30].copy_from_slice(&(pos_buf.as_ptr() as u64).to_le_bytes());
        vveh[0xC98..0xC9C].copy_from_slice(&1u32.to_le_bytes());
        let unreal = read_traffic_pred_candidate(vveh.as_ptr() as usize);
        assert_eq!(unreal.site, Site::TrafficPred);
        assert_eq!(unreal.traffic_unrealized, Some(true));
        assert_eq!(unreal.pos, Some([123.5, -456.25, 18.0]));

        // Already realized (`[rcx+0xC98] = 0`) -> marked realized without needing pos.
        vveh[0xC98..0xC9C].copy_from_slice(&0u32.to_le_bytes());
        let real = read_traffic_pred_candidate(vveh.as_ptr() as usize);
        assert_eq!(real.traffic_unrealized, Some(false));

        // Null pos pointer on unrealized -> fails open (`pos = None`).
        vveh[0xC98..0xC9C].copy_from_slice(&1u32.to_le_bytes());
        vveh[0xC28..0xC30].copy_from_slice(&0u64.to_le_bytes());
        let null_pos = read_traffic_pred_candidate(vveh.as_ptr() as usize);
        assert_eq!(null_pos.traffic_unrealized, Some(true));
        assert_eq!(null_pos.pos, None);
    }

    #[test]
    fn spawnprobe_off_disarms_active_refusal_first_and_refuse_off_restores_standalone_hooks() {
        let _g = REFUSE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let h1 = InstalledHook {
            site: Site::VehCreate,
            at: 0x1000,
            original: vec![0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            jump: vec![0xE9, 1, 2, 3, 4, 0x90],
        };
        let cfg = crate::spawn_refuse::ActiveConfig::new(
            crate::spawn_refuse::RefuseClass::CarGen,
            [10.0, 20.0, 5.0],
            350.0,
        );

        // Case A: `spawnprobe off` while refusal is active disarms refusal FIRST, then restores hooks.
        let mut s = ProbeState::new();
        s.on = true;
        s.installed = vec![h1.clone()];
        s.refuse.on = true;
        s.refuse.config = Some(cfg);
        s.refuse.started_ms = 1000;
        crate::spawn_refuse::ENGINE.arm(cfg, true, true);
        assert!(crate::spawn_refuse::ENGINE.is_active());

        let mut patch_saw_engine_inactive = false;
        let (msg, logs) = disable_locked(&mut s, false, |_, _, _| {
            patch_saw_engine_inactive = !crate::spawn_refuse::ENGINE.is_active();
            Ok(())
        });
        assert!(patch_saw_engine_inactive, "refusal must be disarmed BEFORE restoring hooks");
        assert!(!s.refuse.on);
        assert!(!s.on);
        assert!(s.installed.is_empty());
        assert!(msg.contains("restored 1 site(s)"), "{msg}");
        assert!(
            logs.iter()
                .any(|l| l.contains("ev=spawn_refuse state=off") && l.contains("reason=spawnprobe_off")),
            "expected spawnrefuse off event line in {logs:?}"
        );

        // Case B: standalone `spawnrefuse off` (when `spawnprobe` is NOT on) restores hooks cleanly.
        let mut s2 = ProbeState::new();
        s2.on = false;
        s2.installed = vec![h1.clone()];
        s2.refuse.on = true;
        s2.refuse.config = Some(cfg);
        s2.refuse.started_ms = 2000;
        crate::spawn_refuse::ENGINE.arm(cfg, true, true);
        let (msg2, logs2) = refuse_disable_locked(&mut s2, 5000, |_, _, _| Ok(()));
        assert!(!crate::spawn_refuse::ENGINE.is_active());
        assert!(!s2.refuse.on);
        assert!(s2.installed.is_empty(), "standalone spawnrefuse off must restore hooks");
        assert!(msg2.contains("restored 1 site(s)"), "{msg2}");
        assert!(logs2.iter().any(|l| l.contains("ev=spawn_refuse state=off")));

        // Case C: `spawnrefuse off` while `spawnprobe` IS on disarms refusal but keeps probe hooks.
        let mut s3 = ProbeState::new();
        s3.on = true;
        s3.installed = vec![h1];
        s3.refuse.on = true;
        s3.refuse.config = Some(cfg);
        s3.refuse.started_ms = 3000;
        crate::spawn_refuse::ENGINE.arm(cfg, true, true);
        let (msg3, _) = refuse_disable_locked(&mut s3, 6000, |_, _, _| {
            panic!("must not unhook while spawnprobe is still on");
        });
        assert!(!crate::spawn_refuse::ENGINE.is_active());
        assert!(!s3.refuse.on);
        assert!(s3.on);
        assert_eq!(s3.installed.len(), 1);
        assert!(msg3.contains("spawnprobe stays on"), "{msg3}");

        // Synthetic refusal flag renders `synth=1` without breaking base hit format.
        let rec = RawRecord {
            tick_ms: 500,
            caller_rva: 0x30F_F909,
            tid: 12,
            model: 0x99,
            pop_type: 5,
            ret_val: -1,
            pos: [1.0, 2.0, 3.0],
            site: Site::VehCreate as u8,
            source_tag: 0x0A,
            flags: FLAG_CALLER_IN_TITLE
                | FLAG_HAS_RET
                | FLAG_REFUSED
                | FLAG_SYNTHETIC_REFUSE
                | FLAG_HAS_MODEL
                | FLAG_HAS_POP
                | FLAG_HAS_SRC
                | FLAG_HAS_POS,
            ..Default::default()
        };
        let line = format_hit(&rec);
        assert!(line.ends_with(" synth=1\n"), "{line}");
        assert!(line.contains("ret=-1 refused=1"), "{line}");
    }

    static REFUSE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn arm_resets_site_counters_while_probe_on_and_samples_clock_after_disarm() {
        let _g = REFUSE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = ProbeState::new();
        s.on = true;
        s.installed = vec![InstalledHook {
            site: Site::VehCreate,
            at: 0x1000,
            original: vec![0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            jump: vec![0xE9, 1, 2, 3, 4, 0x90],
        }];

        // Seed counters as if an earlier class ran while `spawnprobe on`.
        SITE_HITS[Site::VehCreate as usize].store(42, Ordering::Relaxed);
        SITE_SYNTH_REFUSED[Site::VehCreate as usize].store(7, Ordering::Relaxed);

        let cfg1 = crate::spawn_refuse::ActiveConfig::new(
            crate::spawn_refuse::RefuseClass::CarGen,
            [1.0, 2.0, 3.0],
            50.0,
        );
        let mut logs = Vec::new();
        let mut t = 1000u64;
        let _ = arm_refuse_locked(&mut s, cfg1, || { t += 200; t }, &mut logs);
        assert_eq!(snapshot_site_counters().0[Site::VehCreate as usize], 0);
        assert_eq!(snapshot_site_counters().1[Site::VehCreate as usize], 0);
        assert_eq!(s.refuse.started_ms, 1200);

        // Simulate hits/refusals during class 1, then switch to class 2 while `s.on == true`.
        SITE_HITS[Site::VehCreate as usize].store(99, Ordering::Relaxed);
        SITE_SYNTH_REFUSED[Site::VehCreate as usize].store(12, Ordering::Relaxed);
        let cfg2 = crate::spawn_refuse::ActiveConfig::new(
            crate::spawn_refuse::RefuseClass::Streamed,
            [1.0, 2.0, 3.0],
            50.0,
        );
        let _ = arm_refuse_locked(&mut s, cfg2, || { t += 200; t }, &mut logs);
        // First clock tick (1400) closed cfg1; second clock tick (1600) armed cfg2 & watchdog.
        assert_eq!(s.refuse.started_ms, 1600);
        assert_eq!(snapshot_site_counters().0[Site::VehCreate as usize], 0, "SITE_HITS must reset even when s.on");
        assert_eq!(snapshot_site_counters().1[Site::VehCreate as usize], 0, "SITE_SYNTH_REFUSED must reset even when s.on");
        assert!(logs.iter().any(|l| l.contains("ev=spawn_refuse state=off") && l.contains("reason=switched") && l.contains("elapsed=0.2s")));
        // Watchdog must not treat [1200..1600] patching/disarm time as part of its first sample.
        assert!(s.refuse.watchdog.as_mut().unwrap().sample(2599, 500).is_none());
        assert!(s.refuse.watchdog.as_mut().unwrap().sample(2600, 250).is_none());
        crate::spawn_refuse::ENGINE.disarm();
    }

    #[test]
    fn repeated_refuse_off_retries_stuck_hooks_when_probe_off() {
        let _g = REFUSE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let h1 = InstalledHook {
            site: Site::VehCreate,
            at: 0x1000,
            original: vec![0x41, 0x57, 0x41, 0x56, 0x41, 0x55],
            jump: vec![0xE9, 1, 2, 3, 4, 0x90],
        };
        let cfg = crate::spawn_refuse::ActiveConfig::new(
            crate::spawn_refuse::RefuseClass::CarGen,
            [10.0, 20.0, 5.0],
            50.0,
        );

        let mut s = ProbeState::new();
        s.on = false;
        s.installed = vec![h1.clone()];
        s.refuse.on = true;
        s.refuse.config = Some(cfg);
        s.refuse.started_ms = 1000;
        crate::spawn_refuse::ENGINE.arm(cfg, true, true);

        // First `spawnrefuse off`: patch restore fails transiently -> hook lands in stuck_hooks.
        let (msg1, _) = refuse_disable_locked(&mut s, 2000, |_, _, _| {
            Err(crate::code_patch::Fault {
                reason: "peer is inside the patch site",
                written: false,
            })
        });
        assert!(!s.refuse.on);
        assert!(msg1.contains("1 bypassed in never-freed stub"), "{msg1}");
        assert_eq!(s.stuck_hooks, vec![h1]);

        // Repeated `spawnrefuse off`: must retry stuck_hooks and restore it!
        let mut patch_calls = 0usize;
        let (msg2, _) = refuse_disable_locked(&mut s, 3000, |_, _, _| {
            patch_calls += 1;
            Ok(())
        });
        assert_eq!(patch_calls, 1, "repeated spawnrefuse off must retry stuck hook");
        assert!(msg2.contains("spawnrefuse already off"), "{msg2}");
        assert!(msg2.contains("restored 1 site(s)"), "{msg2}");
        assert!(s.stuck_hooks.is_empty());

        // Third `spawnrefuse off`: nothing left to retry.
        let (msg3, _) = refuse_disable_locked(&mut s, 4000, |_, _, _| {
            panic!("must not patch when no hooks remain")
        });
        assert_eq!(msg3, "spawnrefuse already off");
    }

    #[test]
    fn traffic_pred_skips_candidate_read_when_other_class_active() {
        let _g = REFUSE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let cfg = crate::spawn_refuse::ActiveConfig::new(
            crate::spawn_refuse::RefuseClass::CarGen,
            [0.0, 0.0, 0.0],
            500.0,
        );
        crate::spawn_refuse::ENGINE.arm(cfg, true, true);
        let before = crate::spawn_refuse::ENGINE.snapshot();

        // Pass an unreadable/null RCX pointer: if on_enter called
        // `read_traffic_pred_candidate`, `fail_open_allowed` would bump.
        let ctx = CallCtx {
            rcx: 0,
            rdx: 0,
            r8: 0,
            r9: 0,
            ret_addr: 0,
            entry_rsp: 0,
        };
        let mut rec = RawRecord::default();
        let action = unsafe { on_enter(Site::TrafficPred as u32, &ctx, &mut rec) };
        let after = crate::spawn_refuse::ENGINE.snapshot();
        crate::spawn_refuse::ENGINE.disarm();

        assert_eq!(action, ACTION_ALLOW_NO_EXIT);
        assert_eq!(after.fail_open_allowed, before.fail_open_allowed);
        assert_eq!(after.realized_traffic_allowed, before.realized_traffic_allowed);
    }
}
