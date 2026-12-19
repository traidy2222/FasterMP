//! Stage 2 (read-only) live copy-budget sampler, hysteresis evaluator, and
//! creation circuit breaker.
//!
//! Reads the 15 game memory pools that govern vehicle copies (13 enforced,
//! 2 log-only) plus the script-car counters (`pop_counts[7]`, `pop_counts[6]`,
//! `mgr+0x64`, and the 500-slot protected list `0xA4AC190`) passively via
//! `ReadProcessMemory` (`pool::copy`).
//!
//! Zero behaviour change in Stage 2: nothing in `direct_car.rs`, `puppets.rs`,
//! or `objects.rs` consults this module yet. The only runtime effects are the
//! `copybudget status` console command, the `ev=copy_budget` stats line emitted
//! every 15 s, and the bounded reads (49 `ReadProcessMemory` calls per 100 ms
//! sample = at most 490 calls/s steady-state).
//!
//! Build 1.0.2.1 (`TimeDateStamp = 0x6AF783D4`, `SizeOfImage = 0x0B06D000`):
//! every global address, element size, init store, `int3` trap, and gate
//! instruction below was verified directly against `game_scarlett_master.exe`
//! (`re-scripts/copy-budget-stage2/verify_pools.py` and `verify_special.py`).
//! Component/gate pool signatures intentionally omit the `mov r8d, hash` lookup
//! site so startup pool-raise patches remain compatible.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_mod_api::Mod;

use crate::pool;

// Exact build identity (matches paint_factory.rs / car_count.rs for 1.0.2.1).
const PE_TIMESTAMP: u32 = 0x6AF7_83D4;
const PE_SIZE_OF_IMAGE: u32 = 0x0B06_D000;

/// Standard `0x16CBE00` lock-free pool constants.
const STD_POOL_EMPTY: u32 = 0x1FFFE;
const STD_POOL_MASK: u32 = 0x1FFFF;
const STD_POOL_HEADER_LEN: usize = 52;
const VEHICLE_POOL_MAX_CAP: u32 = 4096;

/// Sampler and telemetry cadences.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
const STALE_MAX: Duration = Duration::from_millis(500);
const STATS_EVERY: Duration = Duration::from_secs(15);

/// Server-side `stats` resource drops lines of length >= 400.
const MAX_STATS_LEN: usize = 399;

/// Circuit-breaker backoff schedule (10 s doubling up to 60 s).
const BREAKER_INITIAL: Duration = Duration::from_secs(10);
const BREAKER_MAX: Duration = Duration::from_secs(60);

// Script-car counter and protected-list globals (verified build 1.0.2.1).
const POP_COUNT_6: usize = 0x0A4A_CA4C;
const POP_COUNT_7: usize = 0x0A4A_CA50;
const CREATION_MANAGER: usize = 0x0A92_2F10;
const PROTECTED_LIST: usize = 0x0A4A_C190;

const LIMIT_CHECK_SIG: Sig = Sig::new(
    0x0164_2A80,
    &[0x8B, 0x05, 0xCA, 0x9F, 0xE6, 0x08, 0x01, 0xC8, 0x83, 0xF8, 0x65, 0x0F, 0x92, 0xC0, 0xC3],
);
const LIMIT_CHECK_MGR_SIG: Sig = Sig::new(
    0x0164_2A70,
    &[0x48, 0x8B, 0x05, 0x99, 0x04, 0x2E, 0x09, 0x03, 0x48, 0x64],
);
const SET_POP_TYPE_LEA_SIG: Sig = Sig::new(
    0x00CB_6FA6,
    &[0x4C, 0x8D, 0x15, 0x23, 0x13, 0x7F, 0x09],
);
const PROT_LIST_INIT_SIG: Sig = Sig::new(
    0x05EC_C183,
    &[0x48, 0x89, 0x05, 0x06, 0x00, 0x5E, 0x04],
);
const PROT_LIST_LEA_SIG: Sig = Sig::new(
    0x00CB_7096,
    &[0x48, 0x8D, 0x0D, 0xF3, 0x50, 0x7F, 0x09],
);

#[derive(Clone, Copy)]
struct Sig {
    rva: usize,
    bytes: &'static [u8],
}

impl Sig {
    const fn new(rva: usize, bytes: &'static [u8]) -> Self {
        Self { rva, bytes }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderKind {
    /// Standard `0x16CBE00` header with `mask == 0x1FFFF` and `free_head` consistency.
    StrictStd,
    /// Vehicle pool header (matches `car_count.rs`: `mask != 0`, `capacity <= 4096`).
    VehiclePool,
}

pub(crate) struct BudgetPoolDef {
    pub(crate) name: &'static str,
    pub(crate) global_rva: usize,
    pub(crate) elem_size: u32,
    pub(crate) floor: u32,
    pub(crate) resume: u32,
    pub(crate) enforced: bool,
    max_cap: u32,
    header_kind: HeaderKind,
    signatures: &'static [Sig],
}

pub(crate) const POOL_COUNT: usize = 15;

// Verified against game_scarlett_master.exe (build 1.0.2.1, ImageBase 0x140000000).
pub(crate) const BUDGET_POOLS: [BudgetPoolDef; POOL_COUNT] = [
    // Three component pools (1:1 per mod-created car, all trap with int3 at 0 free).
    BudgetPoolDef {
        name: "aade0",
        global_rva: 0x099A_ADE0,
        elem_size: 0x0A00,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_81C4, &[0x41, 0xB8, 0x00, 0x0A, 0x00, 0x00]),
            Sig::new(0x05B0_81DC, &[0x48, 0x89, 0x3D, 0xFD, 0x2B, 0xEA, 0x03]),
            Sig::new(0x0142_1821, &[0xCC]),
            Sig::new(0x0184_A82B, &[0x48, 0x8B, 0x05, 0xAE, 0x05, 0x16, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "ab7a8",
        global_rva: 0x099A_B7A8,
        elem_size: 0x01E0,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B1_1584, &[0x41, 0xB8, 0xE0, 0x01, 0x00, 0x00]),
            Sig::new(0x05B1_159C, &[0x48, 0x89, 0x3D, 0x05, 0xA2, 0xE9, 0x03]),
            Sig::new(0x011C_3EC8, &[0xCC]),
            Sig::new(0x0184_A7ED, &[0x48, 0x8B, 0x05, 0xB4, 0x0F, 0x16, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "aada8",
        global_rva: 0x099A_ADA8,
        elem_size: 0x0560,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_8464, &[0x41, 0xB8, 0x60, 0x05, 0x00, 0x00]),
            Sig::new(0x05B0_847C, &[0x48, 0x89, 0x3D, 0x25, 0x29, 0xEA, 0x03]),
            Sig::new(0x0133_0144, &[0xCC]),
            Sig::new(0x0184_A71C, &[0x48, 0x8B, 0x05, 0x85, 0x06, 0x16, 0x08]),
        ],
    },
    // Core vehicle / record / drawable pools.
    BudgetPoolDef {
        name: "veh",
        global_rva: 0x0ABB_E8C8,
        elem_size: 0x0100,
        floor: 40,
        resume: 52,
        enforced: true,
        max_cap: VEHICLE_POOL_MAX_CAP,
        header_kind: HeaderKind::VehiclePool,
        signatures: &[
            Sig::new(0x024D_E31E, &[0x41, 0xB8, 0x00, 0x01, 0x00, 0x00]),
            Sig::new(0x024D_E331, &[0x48, 0x89, 0x3D, 0x90, 0x05, 0x6E, 0x08]),
            Sig::new(0x01D3_2DE9, &[0x48, 0x8B, 0x05, 0xD8, 0xBA, 0xE8, 0x08]),
            Sig::new(0x01D3_2DFC, &[0x48, 0x89, 0x05, 0xCD, 0xB9, 0xE8, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "rec",
        global_rva: 0x07BC_4FD8,
        elem_size: 0x0078,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B4_9FC4, &[0x41, 0xB8, 0x78, 0x00, 0x00, 0x00]),
            Sig::new(0x00CB_594D, &[0x48, 0x8B, 0x0D, 0x84, 0xF6, 0xF0, 0x06]),
            Sig::new(0x00CB_599A, &[0xF0, 0xFF, 0x41, 0x10]),
            Sig::new(0x00CB_5A5B, &[0xCC]),
        ],
    },
    BudgetPoolDef {
        name: "draw",
        global_rva: 0x08FE_0848,
        elem_size: 0x0700,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x0590_59A1, &[0x41, 0xB8, 0x00, 0x07, 0x00, 0x00]),
            Sig::new(0x0142_6FEC, &[0x48, 0x8B, 0x0D, 0x55, 0x98, 0xBB, 0x07]),
            Sig::new(0x0142_7030, &[0xF0, 0xFF, 0x41, 0x10]),
            Sig::new(0x0142_7069, &[0xCC]),
        ],
    },
    // Six enforced title+0x184A330 gate pools (floor 24, resume 32).
    BudgetPoolDef {
        name: "aad98",
        global_rva: 0x099A_AD98,
        elem_size: 0x05E0,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B1_A97C, &[0x41, 0xB8, 0xE0, 0x05, 0x00, 0x00]),
            Sig::new(0x05B1_A994, &[0x48, 0x89, 0x3D, 0xFD, 0x03, 0xE9, 0x03]),
            Sig::new(0x007C_BC43, &[0xCC]),
            Sig::new(0x0184_A6BB, &[0x48, 0x8B, 0x05, 0xD6, 0x06, 0x16, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "a21b6",
        global_rva: 0x0A21_B6A0,
        elem_size: 0x00A0,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_7F24, &[0x41, 0xB8, 0xA0, 0x00, 0x00, 0x00]),
            Sig::new(0x05B0_7F3C, &[0x48, 0x89, 0x3D, 0x5D, 0x37, 0x71, 0x04]),
            Sig::new(0x00C5_8624, &[0xCC]),
            Sig::new(0x0184_A6D2, &[0x48, 0x8B, 0x05, 0xC7, 0x0F, 0x9D, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "aadb8",
        global_rva: 0x099A_ADB8,
        elem_size: 0x0218,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_8704, &[0x41, 0xB8, 0x18, 0x02, 0x00, 0x00]),
            Sig::new(0x05B0_871C, &[0x48, 0x89, 0x3D, 0x95, 0x26, 0xEA, 0x03]),
            Sig::new(0x0076_5F54, &[0xCC]),
            Sig::new(0x0184_A754, &[0x48, 0x8B, 0x05, 0x5D, 0x06, 0x16, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "aadb0",
        global_rva: 0x099A_ADB0,
        elem_size: 0x0108,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_8544, &[0x41, 0xB8, 0x08, 0x01, 0x00, 0x00]),
            Sig::new(0x05B0_855C, &[0x48, 0x89, 0x3D, 0x4D, 0x28, 0xEA, 0x03]),
            Sig::new(0x00F6_1024, &[0xCC]),
            Sig::new(0x0184_A738, &[0x48, 0x8B, 0x05, 0x71, 0x06, 0x16, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "b9970",
        global_rva: 0x0A4B_9970,
        elem_size: 0x0058,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_89A4, &[0x41, 0xB8, 0x58, 0x00, 0x00, 0x00]),
            Sig::new(0x05B0_89BC, &[0x48, 0x89, 0x3D, 0xAD, 0x0F, 0x9B, 0x04]),
            Sig::new(0x0174_7714, &[0xCC]),
            Sig::new(0x0184_A770, &[0x48, 0x8B, 0x05, 0xF9, 0xF1, 0xC6, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "aad68",
        global_rva: 0x099A_AD68,
        elem_size: 0x0970,
        floor: 24,
        resume: 32,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_8D24, &[0x41, 0xB8, 0x70, 0x09, 0x00, 0x00]),
            Sig::new(0x05B0_8D3C, &[0x48, 0x89, 0x3D, 0x25, 0x20, 0xEA, 0x03]),
            Sig::new(0x0152_6DE4, &[0xCC]),
            Sig::new(0x0184_A5DC, &[0x48, 0x8B, 0x05, 0x85, 0x07, 0x16, 0x08]),
        ],
    },
    // Sub-object pool owned by 0x99AADE8: gate checks 22 free per car created.
    BudgetPoolDef {
        name: "aad78",
        global_rva: 0x099A_AD78,
        elem_size: 0x13E0,
        floor: 96,
        resume: 128,
        enforced: true,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05CA_E814, &[0x41, 0xB8, 0xE0, 0x13, 0x00, 0x00]),
            Sig::new(0x05CA_E82C, &[0x48, 0x89, 0x3D, 0x45, 0xC5, 0xCF, 0x03]),
            Sig::new(0x0533_0348, &[0xCC]),
            Sig::new(0x0184_A629, &[0x48, 0x8B, 0x05, 0x48, 0x07, 0x16, 0x08]),
        ],
    },
    // Log-only gate pools (no floor in Stage 2).
    BudgetPoolDef {
        name: "aad80",
        global_rva: 0x099A_AD80,
        elem_size: 0x02C0,
        floor: 0,
        resume: 0,
        enforced: false,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_3104, &[0x41, 0xB8, 0xC0, 0x02, 0x00, 0x00]),
            Sig::new(0x05B0_311C, &[0x48, 0x89, 0x3D, 0x5D, 0x7C, 0xEA, 0x03]),
            Sig::new(0x00DD_7AE5, &[0xCC]),
            Sig::new(0x0184_A669, &[0x48, 0x8B, 0x05, 0x10, 0x07, 0x16, 0x08]),
        ],
    },
    BudgetPoolDef {
        name: "aade8",
        global_rva: 0x099A_ADE8,
        elem_size: 0x0400,
        floor: 0,
        resume: 0,
        enforced: false,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_9DC4, &[0x41, 0xB8, 0x00, 0x04, 0x00, 0x00]),
            Sig::new(0x05B0_9DDC, &[0x48, 0x89, 0x3D, 0x05, 0x10, 0xEA, 0x03]),
            Sig::new(0x005E_C474, &[0xCC]),
            Sig::new(0x0184_A84B, &[0x48, 0x8B, 0x05, 0x96, 0x05, 0x16, 0x08]),
        ],
    },
];

// ---- Pure types & logic (unit-testable without game memory) ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PoolSlots {
    pub(crate) used: u32,
    pub(crate) capacity: u32,
}

impl PoolSlots {
    pub(crate) fn free(self) -> u32 {
        self.capacity.saturating_sub(self.used)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PoolState {
    Admitting,
    Held,
    LogOnly,
}

impl PoolState {
    fn as_str(self) -> &'static str {
        match self {
            PoolState::Admitting => "admitting",
            PoolState::Held => "held",
            PoolState::LogOnly => "log_only",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PoolReading {
    Fresh(PoolSlots),
    /// Kept from last good read (within `STALE_MAX`) after a torn/failed read.
    Stale(PoolSlots),
    Unreadable,
}

impl PoolReading {
    fn slots(self) -> Option<PoolSlots> {
        match self {
            PoolReading::Fresh(s) | PoolReading::Stale(s) => Some(s),
            PoolReading::Unreadable => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ScriptCarCounters {
    pub(crate) pop7: Option<u32>,
    pub(crate) mgr_pending: Option<u32>,
    pub(crate) pop6: Option<u32>,
    pub(crate) prot_used: Option<u32>,
    pub(crate) prot_cap: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PoolEval {
    pub(crate) reading: PoolReading,
    pub(crate) state: PoolState,
    pub(crate) headroom: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BudgetSnapshot {
    pub(crate) pools: [PoolEval; POOL_COUNT],
    pub(crate) budget_free: u32,
    pub(crate) tightest: Option<&'static str>,
    pub(crate) degraded: bool,
    pub(crate) in_flight: u32,
    pub(crate) counters: ScriptCarCounters,
}

/// Pure PE header check matching build 1.0.2.1.
fn pe_matches(mz: &[u8], pe_header: &[u8]) -> bool {
    mz.len() >= 2
        && mz[..2] == *b"MZ"
        && pe_header.len() >= 84
        && pe_header[..4] == *b"PE\0\0"
        && u32::from_le_bytes(pe_header[8..12].try_into().unwrap()) == PE_TIMESTAMP
        && u32::from_le_bytes(pe_header[80..84].try_into().unwrap()) == PE_SIZE_OF_IMAGE
}

/// Pure validation of a raw 52-byte pool header buffer.
fn parse_pool_header(def: &BudgetPoolDef, buf: &[u8; STD_POOL_HEADER_LEN]) -> Option<PoolSlots> {
    let word = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    let ptr_present = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap()) >= 0x10000;
    let size = word(8);
    let capacity = word(12);
    let used = word(16);
    let head = word(32);
    let mask = word(48);

    if !ptr_present(0)
        || !ptr_present(40)
        || size != def.elem_size
        || capacity == 0
        || capacity > def.max_cap
        || used > capacity
    {
        return None;
    }

    match def.header_kind {
        HeaderKind::StrictStd => {
            if mask != STD_POOL_MASK
                || (head != STD_POOL_EMPTY && head >= capacity)
                || (head == STD_POOL_EMPTY) != (used == capacity)
            {
                return None;
            }
        }
        HeaderKind::VehiclePool => {
            if mask == 0 {
                return None;
            }
        }
    }

    Some(PoolSlots { used, capacity })
}

/// Per-pool stale-value cache tolerating transient torn/failed reads up to `STALE_MAX`.
#[derive(Clone, Copy, Debug)]
struct SampleCache {
    last_good: Option<(PoolSlots, Instant)>,
}

impl SampleCache {
    const fn new() -> Self {
        Self { last_good: None }
    }

    fn update(&mut self, raw: Option<PoolSlots>, now: Instant) -> PoolReading {
        match raw {
            Some(slots) => {
                self.last_good = Some((slots, now));
                PoolReading::Fresh(slots)
            }
            None => match self.last_good {
                Some((slots, at)) if now.saturating_duration_since(at) <= STALE_MAX => {
                    PoolReading::Stale(slots)
                }
                _ => PoolReading::Unreadable,
            },
        }
    }
}

/// Pure per-pool hysteresis transition.
///
/// `effective_free = max(0, free - in_flight)`.
/// - `Admitting -> Held` when `effective_free <= floor`.
/// - `Held -> Admitting` when `effective_free >= resume`.
/// - Unreadable enforced pools are always `Held` (fail-closed).
/// - Log-only pools always stay `LogOnly`.
fn next_pool_state(
    def: &BudgetPoolDef,
    prev: PoolState,
    reading: PoolReading,
    in_flight: u32,
) -> PoolState {
    if !def.enforced {
        return PoolState::LogOnly;
    }
    let Some(slots) = reading.slots() else {
        return PoolState::Held;
    };
    let eff_free = slots.free().saturating_sub(in_flight);
    if eff_free <= def.floor {
        PoolState::Held
    } else if eff_free >= def.resume {
        PoolState::Admitting
    } else if prev == PoolState::Held {
        PoolState::Held
    } else {
        PoolState::Admitting
    }
}

/// Pure aggregate budget computation across all pools.
///
/// `budget_free = min over enforced pools of max(0, free - floor - in_flight)`.
/// Any unreadable enforced pool marks `degraded = true` and yields `budget_free = 0`
/// with `tightest = Some(unreadable_pool_name)`.
fn evaluate_budget(
    readings: &[PoolReading; POOL_COUNT],
    prev_states: &[PoolState; POOL_COUNT],
    in_flight: u32,
    counters: ScriptCarCounters,
) -> BudgetSnapshot {
    let mut pools = [PoolEval {
        reading: PoolReading::Unreadable,
        state: PoolState::Held,
        headroom: None,
    }; POOL_COUNT];

    let mut min_headroom: Option<(u32, &'static str)> = None;
    let mut first_unreadable: Option<&'static str> = None;

    for i in 0..POOL_COUNT {
        let def = &BUDGET_POOLS[i];
        let reading = readings[i];
        let state = next_pool_state(def, prev_states[i], reading, in_flight);
        let headroom = if def.enforced {
            match reading.slots() {
                Some(s) => {
                    let h = s.free().saturating_sub(def.floor).saturating_sub(in_flight);
                    if min_headroom.is_none_or(|(cur, _)| h < cur) {
                        min_headroom = Some((h, def.name));
                    }
                    Some(h)
                }
                None => {
                    if first_unreadable.is_none() {
                        first_unreadable = Some(def.name);
                    }
                    None
                }
            }
        } else {
            None
        };
        pools[i] = PoolEval {
            reading,
            state,
            headroom,
        };
    }

    let (budget_free, tightest, degraded) = if let Some(name) = first_unreadable {
        (0, Some(name), true)
    } else if let Some((h, name)) = min_headroom {
        (h, Some(name), false)
    } else {
        (0, None, true)
    };

    BudgetSnapshot {
        pools,
        budget_free,
        tightest,
        degraded,
        in_flight,
        counters,
    }
}

/// Pure circuit breaker state machine for creation timeouts and refusals.
///
/// Backoff schedule: 10 s on first failure, doubling on consecutive repeats,
/// capped at 60 s. Not wired to gate anything in Stage 2.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CircuitBreaker {
    consecutive: u32,
    paused_until: Option<Instant>,
}

impl CircuitBreaker {
    pub(crate) const fn new() -> Self {
        Self {
            consecutive: 0,
            paused_until: None,
        }
    }

    pub(crate) fn record_failure(&mut self, now: Instant) -> Duration {
        self.consecutive = self.consecutive.saturating_add(1);
        let shift = self.consecutive.saturating_sub(1).min(3);
        let pause = BREAKER_INITIAL
            .saturating_mul(1u32 << shift)
            .min(BREAKER_MAX);
        self.paused_until = Some(now + pause);
        pause
    }

    /// Resets the backoff counter once a creation succeeds after any pause has elapsed.
    /// A late success arriving while still paused does not clear the active pause.
    pub(crate) fn record_success(&mut self, now: Instant) {
        if !self.is_paused(now) {
            self.consecutive = 0;
            self.paused_until = None;
        }
    }

    pub(crate) fn is_paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    pub(crate) fn remaining(&self, now: Instant) -> Duration {
        self.paused_until
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    #[cfg(test)]
    pub(crate) fn consecutive(&self) -> u32 {
        self.consecutive
    }
}

// ---- Formatting (pure) ----

fn opt_u32(v: Option<u32>) -> String {
    v.map_or_else(|| "na".to_owned(), |n| n.to_string())
}

fn prot_text(c: ScriptCarCounters) -> String {
    match (c.prot_used, c.prot_cap) {
        (Some(u), Some(cap)) => format!("{u}/{cap}"),
        _ => "na".to_owned(),
    }
}

fn format_status(snap: &BudgetSnapshot, breaker_rem: Duration) -> String {
    let mut lines = Vec::with_capacity(POOL_COUNT + 1);
    let tight = snap.tightest.unwrap_or("none");
    let breaker = if breaker_rem.is_zero() {
        "open".to_owned()
    } else {
        format!("paused({:.1}s)", breaker_rem.as_secs_f32())
    };
    lines.push(format!(
        "copybudget: budget_free={} tightest={tight} degraded={} pop7={} pop6={} mgr_pending={} in_flight={} prot={} breaker={breaker}",
        snap.budget_free,
        u8::from(snap.degraded),
        opt_u32(snap.counters.pop7),
        opt_u32(snap.counters.pop6),
        opt_u32(snap.counters.mgr_pending),
        snap.in_flight,
        prot_text(snap.counters),
    ));
    for (def, ev) in BUDGET_POOLS.iter().zip(snap.pools.iter()) {
        let floor_text = if def.enforced {
            def.floor.to_string()
        } else {
            "-".to_owned()
        };
        let (cap, used, free, stale) = match ev.reading {
            PoolReading::Fresh(s) => (s.capacity.to_string(), s.used.to_string(), s.free().to_string(), ""),
            PoolReading::Stale(s) => (
                s.capacity.to_string(),
                s.used.to_string(),
                s.free().to_string(),
                " stale",
            ),
            PoolReading::Unreadable => ("na".to_owned(), "na".to_owned(), "na".to_owned(), ""),
        };
        lines.push(format!(
            "  {:<6} cap={cap} used={used} free={free} floor={floor_text} state={}{stale}",
            def.name,
            ev.state.as_str(),
        ));
    }
    lines.join("\n")
}

/// Formats `ev=copy_budget` stats line(s), guaranteed strictly shorter than 400 bytes.
/// Splits into two lines if all fields would not fit on one line.
fn format_stats_lines(snap: &BudgetSnapshot) -> Vec<String> {
    let header = format!(
        "ev=copy_budget budget_free={} tightest={} degraded={} pop7={} pop6={} in_flight={} prot={}",
        snap.budget_free,
        snap.tightest.unwrap_or("none"),
        u8::from(snap.degraded),
        opt_u32(snap.counters.pop7),
        opt_u32(snap.counters.pop6),
        snap.in_flight,
        prot_text(snap.counters),
    );
    let pool_parts: Vec<String> = BUDGET_POOLS
        .iter()
        .zip(snap.pools.iter())
        .map(|(def, ev)| match ev.reading.slots() {
            Some(s) => format!("{}={}", def.name, s.free()),
            None => format!("{}=na", def.name),
        })
        .collect();

    let single = format!("{header} {}", pool_parts.join(" "));
    if single.len() <= MAX_STATS_LEN {
        return vec![single];
    }

    // Split pool entries across two lines while keeping every line <= MAX_STATS_LEN.
    // Use a distinct event tag for part 2 so stats::event()'s 1/s per-kind limiter
    // does not drop the continuation line.
    let mut line1 = format!("{header} part=1/2");
    let mut line2 = "ev=copy_budget2 part=2/2".to_owned();
    let mut on_first = true;
    for part in pool_parts {
        if on_first && line1.len() + 1 + part.len() <= MAX_STATS_LEN {
            line1.push(' ');
            line1.push_str(&part);
        } else {
            on_first = false;
            if line2.len() + 1 + part.len() <= MAX_STATS_LEN {
                line2.push(' ');
                line2.push_str(&part);
            }
        }
    }
    vec![line1, line2]
}

fn parse_command<'a>(args: &[&'a str]) -> Result<&'a str, &'static str> {
    match args {
        ["status"] => Ok("status"),
        _ => Err("usage: copybudget status"),
    }
}

// ---- Live memory reads (guarded by build + signatures) ----

struct Verified {
    base: usize,
    pool_ok: [bool; POOL_COUNT],
    pop7_ok: bool,
    mgr_ok: bool,
    pop6_ok: bool,
    prot_ok: bool,
}

fn supported_build(base: usize) -> bool {
    let mut mz = [0u8; 2];
    let mut off_buf = [0u8; 4];
    if !pool::copy(base, &mut mz) || !pool::copy(base + 0x3C, &mut off_buf) {
        return false;
    }
    let pe_off = u32::from_le_bytes(off_buf);
    if pe_off > 0x300 {
        return false;
    }
    let Some(pe_at) = base.checked_add(pe_off as usize) else {
        return false;
    };
    let mut pe = [0u8; 84];
    pool::copy(pe_at, &mut pe) && pe_matches(&mz, &pe)
}

fn sig_ok(base: usize, sig: Sig) -> bool {
    let Some(at) = base.checked_add(sig.rva) else {
        return false;
    };
    let mut buf = [0u8; 16];
    let len = sig.bytes.len();
    len <= buf.len() && pool::copy(at, &mut buf[..len]) && &buf[..len] == sig.bytes
}

fn verified() -> Option<&'static Verified> {
    static VERIFIED: OnceLock<Option<Verified>> = OnceLock::new();
    // Do not cache None before the title image is mapped at startup.
    let base = pool::title_at_hand()?;
    VERIFIED
        .get_or_init(|| {
            if !supported_build(base) {
                return None;
            }
            let mut pool_ok = [false; POOL_COUNT];
            for (i, def) in BUDGET_POOLS.iter().enumerate() {
                pool_ok[i] = def.signatures.iter().all(|&s| sig_ok(base, s));
            }
            Some(Verified {
                base,
                pool_ok,
                pop7_ok: sig_ok(base, LIMIT_CHECK_SIG),
                mgr_ok: sig_ok(base, LIMIT_CHECK_MGR_SIG),
                pop6_ok: sig_ok(base, SET_POP_TYPE_LEA_SIG),
                prot_ok: sig_ok(base, PROT_LIST_INIT_SIG) && sig_ok(base, PROT_LIST_LEA_SIG),
            })
        })
        .as_ref()
}

fn read_u32(addr: usize) -> Option<u32> {
    let mut b = [0u8; 4];
    pool::copy(addr, &mut b).then(|| u32::from_le_bytes(b))
}

fn read_usize(addr: usize) -> Option<usize> {
    let mut b = [0u8; 8];
    pool::copy(addr, &mut b)
        .then(|| usize::from_le_bytes(b))
        .filter(|&p| p >= 0x10000)
}

fn read_pool_live(base: usize, def: &BudgetPoolDef) -> Option<PoolSlots> {
    let global = base.checked_add(def.global_rva)?;
    let p = read_usize(global)?;
    let mut buf = [0u8; STD_POOL_HEADER_LEN];
    if !pool::copy(p, &mut buf) || read_usize(global) != Some(p) {
        return None;
    }
    parse_pool_header(def, &buf)
}

fn read_counters_live(v: &Verified) -> ScriptCarCounters {
    let pop7 = v
        .pop7_ok
        .then(|| v.base.checked_add(POP_COUNT_7).and_then(read_u32))
        .flatten();
    let mgr_pending = v
        .mgr_ok
        .then(|| {
            let mgr = v.base.checked_add(CREATION_MANAGER).and_then(read_usize)?;
            mgr.checked_add(0x64).and_then(read_u32)
        })
        .flatten();
    let pop6 = v
        .pop6_ok
        .then(|| v.base.checked_add(POP_COUNT_6).and_then(read_u32))
        .flatten();
    let (prot_used, prot_cap) = if v.prot_ok {
        let mut prot_buf = [0u8; 8];
        let ok = v
            .base
            .checked_add(PROTECTED_LIST)
            .is_some_and(|at| pool::copy(at, &mut prot_buf));
        if ok {
            let cap = u32::from_le_bytes(prot_buf[0..4].try_into().unwrap());
            let used = u32::from_le_bytes(prot_buf[4..8].try_into().unwrap());
            if cap > 0 && used <= cap {
                (Some(used), Some(cap))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    ScriptCarCounters {
        pop7,
        mgr_pending,
        pop6,
        prot_used,
        prot_cap,
    }
}

struct RuntimeState {
    caches: [SampleCache; POOL_COUNT],
    states: [PoolState; POOL_COUNT],
    last_sample: Option<Instant>,
    last_stats: Option<Instant>,
    last_snapshot: Option<BudgetSnapshot>,
}

impl RuntimeState {
    const fn new() -> Self {
        let mut states = [PoolState::Admitting; POOL_COUNT];
        let mut i = 0;
        while i < POOL_COUNT {
            if !BUDGET_POOLS[i].enforced {
                states[i] = PoolState::LogOnly;
            }
            i += 1;
        }
        Self {
            caches: [SampleCache::new(); POOL_COUNT],
            states,
            last_sample: None,
            last_stats: None,
            last_snapshot: None,
        }
    }
}

static STATE: Mutex<RuntimeState> = Mutex::new(RuntimeState::new());
static BREAKER: Mutex<CircuitBreaker> = Mutex::new(CircuitBreaker::new());

/// Feeds a creation timeout or refusal into the circuit breaker.
/// Exposed for future stages; not wired to block anything in Stage 2.
#[allow(dead_code)]
pub(crate) fn note_creation_failure() -> Duration {
    let mut b = BREAKER.lock().unwrap_or_else(|e| e.into_inner());
    b.record_failure(Instant::now())
}

/// Feeds a successful creation into the circuit breaker.
/// Exposed for future stages; not wired to block anything in Stage 2.
#[allow(dead_code)]
pub(crate) fn note_creation_success() {
    let mut b = BREAKER.lock().unwrap_or_else(|e| e.into_inner());
    b.record_success(Instant::now());
}

/// Returns how long the circuit breaker remains paused (zero when open).
/// Exposed for future stages; not wired to block anything in Stage 2.
#[allow(dead_code)]
pub(crate) fn breaker_remaining() -> Duration {
    let b = BREAKER.lock().unwrap_or_else(|e| e.into_inner());
    b.remaining(Instant::now())
}

/// Samples all pools if at least `SAMPLE_INTERVAL` has elapsed and returns the
/// latest snapshot, or `None` on an unknown/unmapped game build.
///
/// `in_flight` is supplied by the caller so the pure evaluator never reaches
/// into `direct_car.rs`.
pub(crate) fn sample(in_flight: u32, force: bool) -> Option<BudgetSnapshot> {
    let v = verified()?;
    let now = Instant::now();
    {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !force
            && let Some(last) = st.last_sample
            && now.saturating_duration_since(last) < SAMPLE_INTERVAL
        {
            return st.last_snapshot.clone();
        }
    }

    // Perform all ReadProcessMemory calls outside the mutex.
    let mut raw = [None; POOL_COUNT];
    for (i, def) in BUDGET_POOLS.iter().enumerate() {
        if v.pool_ok[i] {
            raw[i] = read_pool_live(v.base, def);
        }
    }
    let counters = read_counters_live(v);

    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut readings = [PoolReading::Unreadable; POOL_COUNT];
    for (i, r) in raw.into_iter().enumerate() {
        readings[i] = st.caches[i].update(r, now);
    }
    let snap = evaluate_budget(&readings, &st.states, in_flight, counters);
    for (i, ev) in snap.pools.iter().enumerate() {
        st.states[i] = ev.state;
    }
    st.last_sample = Some(now);
    st.last_snapshot = Some(snap.clone());
    Some(snap)
}

/// Passive tick: samples at most every 100 ms and logs `ev=copy_budget` every 15 s.
pub(crate) fn tick(m: &Mod) {
    let Some(snap) = sample(0, false) else {
        return;
    };
    let now = Instant::now();
    let due = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let due = st
            .last_stats
            .is_none_or(|t| now.saturating_duration_since(t) >= STATS_EVERY);
        if due {
            st.last_stats = Some(now);
        }
        due
    };
    if due {
        for line in format_stats_lines(&snap) {
            m.log(&line);
            crate::stats::event(line);
        }
    }
}

/// Console command handler for `copybudget status`.
pub(crate) fn command(m: &Mod, args: &[&str]) -> Result<String, String> {
    let _sub = parse_command(args).map_err(str::to_owned)?;
    let Some(snap) = sample(0, true) else {
        return Ok("copybudget: unavailable (game build or title image not matched)".to_owned());
    };
    let rem = BREAKER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remaining(Instant::now());
    let text = format_status(&snap, rem);
    for line in text.lines() {
        m.log(line);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn make_std_header(elem_size: u32, cap: u32, used: u32, head: u32) -> [u8; STD_POOL_HEADER_LEN] {
        let mut b = [0u8; STD_POOL_HEADER_LEN];
        b[0..8].copy_from_slice(&0x2000_0000u64.to_le_bytes());
        b[8..12].copy_from_slice(&elem_size.to_le_bytes());
        b[12..16].copy_from_slice(&cap.to_le_bytes());
        b[16..20].copy_from_slice(&used.to_le_bytes());
        b[32..36].copy_from_slice(&head.to_le_bytes());
        b[40..48].copy_from_slice(&0x2000_1000u64.to_le_bytes());
        b[48..52].copy_from_slice(&STD_POOL_MASK.to_le_bytes());
        b
    }

    fn all_admitting_states() -> [PoolState; POOL_COUNT] {
        let mut s = [PoolState::Admitting; POOL_COUNT];
        for (i, def) in BUDGET_POOLS.iter().enumerate() {
            if !def.enforced {
                s[i] = PoolState::LogOnly;
            }
        }
        s
    }

    fn healthy_readings(free: u32) -> [PoolReading; POOL_COUNT] {
        let mut r = [PoolReading::Unreadable; POOL_COUNT];
        for (i, def) in BUDGET_POOLS.iter().enumerate() {
            let cap = free.saturating_add(200).min(def.max_cap);
            let used = cap.saturating_sub(free);
            r[i] = PoolReading::Fresh(PoolSlots { used, capacity: cap });
        }
        r
    }

    #[test]
    fn pool_table_invariants_hold() {
        let mut names = HashSet::new();
        let mut globals = HashSet::new();
        for def in &BUDGET_POOLS {
            assert!(names.insert(def.name), "duplicate name {}", def.name);
            assert!(globals.insert(def.global_rva), "duplicate global 0x{:x}", def.global_rva);
            assert!(def.elem_size > 0);
            assert!(!def.signatures.is_empty());
            assert!(def.signatures.iter().all(|s| !s.bytes.is_empty() && s.bytes.len() <= 16));
            if def.enforced {
                assert!(def.floor > 0, "{} enforced with zero floor", def.name);
                assert!(def.resume > def.floor, "{} resume <= floor", def.name);
            } else {
                assert_eq!(def.floor, 0);
                assert_eq!(def.resume, 0);
            }
        }
        let enforced = BUDGET_POOLS.iter().filter(|p| p.enforced).count();
        let log_only = BUDGET_POOLS.iter().filter(|p| !p.enforced).count();
        assert_eq!((enforced, log_only), (13, 2));
        // Spot-check maintainer floors/resumes.
        let by_name = |n| BUDGET_POOLS.iter().find(|p| p.name == n).unwrap();
        assert_eq!((by_name("veh").floor, by_name("veh").resume), (40, 52));
        assert_eq!((by_name("aad78").floor, by_name("aad78").resume), (96, 128));
        assert_eq!((by_name("aad98").floor, by_name("aad98").resume), (24, 32));
        assert!(!by_name("aad80").enforced && !by_name("aade8").enforced);
    }

    #[test]
    fn pe_header_guard_matches_build_1021_only() {
        let mut pe = [0u8; 84];
        pe[0..4].copy_from_slice(b"PE\0\0");
        pe[8..12].copy_from_slice(&PE_TIMESTAMP.to_le_bytes());
        pe[80..84].copy_from_slice(&PE_SIZE_OF_IMAGE.to_le_bytes());
        assert!(pe_matches(b"MZ", &pe));
        assert!(!pe_matches(b"XX", &pe));
        assert!(!pe_matches(b"MZ", &pe[..83]));
        let mut bad_ts = pe;
        bad_ts[8] ^= 1;
        assert!(!pe_matches(b"MZ", &bad_ts));
        let mut bad_soi = pe;
        bad_soi[80] ^= 1;
        assert!(!pe_matches(b"MZ", &bad_soi));
    }

    #[test]
    fn header_validation_accepts_valid_and_rejects_torn_or_wrong_size() {
        let aade0 = &BUDGET_POOLS[0];
        let valid = make_std_header(0x0A00, 150, 22, 10);
        assert_eq!(parse_pool_header(aade0, &valid), Some(PoolSlots { used: 22, capacity: 150 }));

        let full = make_std_header(0x0A00, 150, 150, STD_POOL_EMPTY);
        assert_eq!(parse_pool_header(aade0, &full), Some(PoolSlots { used: 150, capacity: 150 }));

        // Torn / invalid headers.
        assert_eq!(parse_pool_header(aade0, &make_std_header(0x0A04, 150, 22, 10)), None); // wrong elem_size
        assert_eq!(parse_pool_header(aade0, &make_std_header(0x0A00, 150, 151, 10)), None); // used > cap
        assert_eq!(parse_pool_header(aade0, &make_std_header(0x0A00, 0, 0, 0)), None); // zero cap
        assert_eq!(parse_pool_header(aade0, &make_std_header(0x0A00, 150, 22, STD_POOL_EMPTY)), None); // empty head while used < cap
        assert_eq!(parse_pool_header(aade0, &make_std_header(0x0A00, 150, 150, 3)), None); // non-empty head while full
        assert_eq!(parse_pool_header(aade0, &make_std_header(0x0A00, 150, 22, 150)), None); // head >= cap

        let mut null_items = valid;
        null_items[0..8].fill(0);
        assert_eq!(parse_pool_header(aade0, &null_items), None);

        let mut bad_mask = valid;
        bad_mask[48..52].copy_from_slice(&0xFFFFu32.to_le_bytes());
        assert_eq!(parse_pool_header(aade0, &bad_mask), None);

        // Vehicle pool allows relaxed mask != 0 and caps at 4096.
        let veh = BUDGET_POOLS.iter().find(|p| p.name == "veh").unwrap();
        let mut vh = make_std_header(0x0100, 700, 309, 5);
        assert_eq!(parse_pool_header(veh, &vh), Some(PoolSlots { used: 309, capacity: 700 }));
        vh[48..52].fill(0);
        assert_eq!(parse_pool_header(veh, &vh), None);
        assert_eq!(parse_pool_header(veh, &make_std_header(0x0100, 5000, 1, 0)), None);
    }

    #[test]
    fn sample_cache_holds_last_good_up_to_500ms_then_marks_unreadable() {
        let t0 = Instant::now();
        let mut c = SampleCache::new();
        assert_eq!(c.update(None, t0), PoolReading::Unreadable);

        let s1 = PoolSlots { used: 10, capacity: 150 };
        assert_eq!(c.update(Some(s1), t0), PoolReading::Fresh(s1));
        assert_eq!(c.update(None, t0 + Duration::from_millis(250)), PoolReading::Stale(s1));
        assert_eq!(c.update(None, t0 + STALE_MAX), PoolReading::Stale(s1));
        assert_eq!(c.update(None, t0 + STALE_MAX + Duration::from_millis(1)), PoolReading::Unreadable);

        let s2 = PoolSlots { used: 12, capacity: 150 };
        assert_eq!(c.update(Some(s2), t0 + Duration::from_secs(1)), PoolReading::Fresh(s2));
    }

    #[test]
    fn hysteresis_respects_floor_resume_in_flight_and_log_only() {
        let p = BUDGET_POOLS.iter().find(|p| p.name == "aad98").unwrap(); // 24 / 32
        let fresh = |free: u32| PoolReading::Fresh(PoolSlots { used: 200 - free, capacity: 200 });

        assert_eq!(next_pool_state(p, PoolState::Admitting, fresh(25), 0), PoolState::Admitting);
        assert_eq!(next_pool_state(p, PoolState::Admitting, fresh(24), 0), PoolState::Held);
        assert_eq!(next_pool_state(p, PoolState::Admitting, fresh(26), 2), PoolState::Held);
        assert_eq!(next_pool_state(p, PoolState::Held, fresh(31), 0), PoolState::Held);
        assert_eq!(next_pool_state(p, PoolState::Held, fresh(32), 0), PoolState::Admitting);
        assert_eq!(next_pool_state(p, PoolState::Held, fresh(33), 2), PoolState::Held);
        assert_eq!(next_pool_state(p, PoolState::Admitting, fresh(28), 0), PoolState::Admitting);
        assert_eq!(next_pool_state(p, PoolState::Admitting, PoolReading::Unreadable, 0), PoolState::Held);

        // Log-only pool never holds.
        let log_only = BUDGET_POOLS.iter().find(|p| p.name == "aad80").unwrap();
        assert_eq!(next_pool_state(log_only, PoolState::LogOnly, fresh(0), 10), PoolState::LogOnly);
        assert_eq!(next_pool_state(log_only, PoolState::LogOnly, PoolReading::Unreadable, 0), PoolState::LogOnly);
    }

    #[test]
    fn aggregate_budget_picks_tightest_enforced_pool_and_handles_degraded() {
        let mut readings = healthy_readings(200);
        // Set log-only aad80 to 0 free: must NOT affect budget_free or degraded.
        let i_aad80 = BUDGET_POOLS.iter().position(|p| p.name == "aad80").unwrap();
        readings[i_aad80] = PoolReading::Fresh(PoolSlots { used: 200, capacity: 200 });

        // Make aad78 (floor 96) have 150 free => headroom 54 - in_flight.
        let i_aad78 = BUDGET_POOLS.iter().position(|p| p.name == "aad78").unwrap();
        readings[i_aad78] = PoolReading::Fresh(PoolSlots { used: 1450, capacity: 1600 });

        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert_eq!(snap.tightest, Some("aad78"));
        assert_eq!(snap.budget_free, 52); // 150 - 96 - 2

        // Make aad98 (floor 24) tighter: 50 free => 50 - 24 - 2 = 24.
        let i_aad98 = BUDGET_POOLS.iter().position(|p| p.name == "aad98").unwrap();
        readings[i_aad98] = PoolReading::Fresh(PoolSlots { used: 150, capacity: 200 });
        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert_eq!(snap.tightest, Some("aad98"));
        assert_eq!(snap.budget_free, 24);

        // Unreadable log-only pool does NOT degrade.
        readings[i_aad80] = PoolReading::Unreadable;
        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert_eq!(snap.budget_free, 24);

        // Unreadable enforced pool marks degraded and zeroes budget_free.
        let i_aadb8 = BUDGET_POOLS.iter().position(|p| p.name == "aadb8").unwrap();
        readings[i_aadb8] = PoolReading::Unreadable;
        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(snap.degraded);
        assert_eq!(snap.budget_free, 0);
        assert_eq!(snap.tightest, Some("aadb8"));
        assert_eq!(snap.pools[i_aadb8].state, PoolState::Held);
    }

    #[test]
    fn circuit_breaker_doubles_from_10s_to_60s_and_ignores_early_success() {
        let t0 = Instant::now();
        let mut b = CircuitBreaker::new();
        assert!(!b.is_paused(t0));
        assert_eq!(b.remaining(t0), Duration::ZERO);

        assert_eq!(b.record_failure(t0), Duration::from_secs(10));
        assert_eq!(b.consecutive(), 1);
        assert!(b.is_paused(t0 + Duration::from_secs(9)));
        assert!(!b.is_paused(t0 + Duration::from_secs(10)));

        // Success while paused must NOT clear the active pause or counter.
        b.record_success(t0 + Duration::from_secs(1));
        assert!(b.is_paused(t0 + Duration::from_secs(5)));
        assert_eq!(b.consecutive(), 1);

        assert_eq!(b.record_failure(t0 + Duration::from_secs(10)), Duration::from_secs(20));
        assert_eq!(b.record_failure(t0 + Duration::from_secs(30)), Duration::from_secs(40));
        assert_eq!(b.record_failure(t0 + Duration::from_secs(70)), Duration::from_secs(60));
        assert_eq!(b.record_failure(t0 + Duration::from_secs(130)), Duration::from_secs(60));

        // After the 60 s pause expires, a success resets backoff to 10 s.
        let t_ok = t0 + Duration::from_secs(190);
        assert!(!b.is_paused(t_ok));
        b.record_success(t_ok);
        assert_eq!(b.consecutive(), 0);
        assert_eq!(b.record_failure(t_ok), Duration::from_secs(10));
    }

    #[test]
    fn stats_lines_stay_under_400_chars_with_worst_case_numbers() {
        let mut readings = [PoolReading::Unreadable; POOL_COUNT];
        for (i, def) in BUDGET_POOLS.iter().enumerate() {
            readings[i] = PoolReading::Fresh(PoolSlots { used: 0, capacity: def.max_cap });
        }
        let max_counters = ScriptCarCounters {
            pop7: Some(u32::MAX),
            mgr_pending: Some(u32::MAX),
            pop6: Some(u32::MAX),
            prot_used: Some(u32::MAX),
            prot_cap: Some(u32::MAX),
        };
        let snap = evaluate_budget(&readings, &all_admitting_states(), u32::MAX, max_counters);
        let lines = format_stats_lines(&snap);
        assert!(!lines.is_empty() && lines.len() <= 2);
        for line in &lines {
            assert!(line.len() < 400, "stats line too long ({}): {line}", line.len());
            assert!(
                line.starts_with("ev=copy_budget ") || line.starts_with("ev=copy_budget2 "),
                "unexpected prefix: {line}"
            );
        }
        assert!(lines[0].contains("budget_free="));
        assert!(lines[0].contains("tightest="));
        assert!(lines[0].contains("degraded="));
        assert!(lines[0].contains("pop7="));
        assert!(lines[0].contains("pop6="));

        // Extreme synthetic u32::MAX capacities still stay < 400 bytes per line.
        let extreme = [PoolReading::Fresh(PoolSlots { used: 0, capacity: u32::MAX }); POOL_COUNT];
        let snap_ext = evaluate_budget(&extreme, &all_admitting_states(), u32::MAX, max_counters);
        let lines_ext = format_stats_lines(&snap_ext);
        assert!(!lines_ext.is_empty() && lines_ext.len() <= 2);
        for line in &lines_ext {
            assert!(line.len() < 400, "extreme line too long ({}): {line}", line.len());
        }
    }

    #[test]
    fn status_format_lists_every_pool_and_summary() {
        let readings = healthy_readings(163);
        let counters = ScriptCarCounters {
            pop7: Some(2),
            mgr_pending: Some(0),
            pop6: Some(0),
            prot_used: Some(2),
            prot_cap: Some(500),
        };
        let snap = evaluate_budget(&readings, &all_admitting_states(), 0, counters);
        let out = format_status(&snap, Duration::from_secs(10));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), POOL_COUNT + 1);
        assert!(lines[0].contains("budget_free="));
        assert!(lines[0].contains("breaker=paused(10.0s)"));
        for def in &BUDGET_POOLS {
            assert!(out.contains(def.name), "missing pool {}", def.name);
        }
        assert_eq!(parse_command(&["status"]), Ok("status"));
        assert!(parse_command(&[]).is_err());
        assert!(parse_command(&["on"]).is_err());
    }
}
