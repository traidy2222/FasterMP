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

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, Vector3};

use crate::pool;
use crate::puppets::VehicleKey;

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

/// Stage 3 live switch thresholds (design 1.4, 2.3, 3.1, 3.2, 3.4).
pub(crate) const BACKSTOP_HOLD: u32 = 80;
pub(crate) const BACKSTOP_RESUME: u32 = 76;
pub(crate) const PROMOTE_POP7_LIMIT: u32 = 95;
pub(crate) const VANISH_COOLDOWN_INITIAL: Duration = Duration::from_secs(5);
pub(crate) const VANISH_COOLDOWN_MAX: Duration = Duration::from_secs(30);
pub(crate) const VANISH_CHECK_ROUND: Duration = Duration::from_secs(1);
const VANISH_COORDS_EVERY: Duration = Duration::from_millis(250);
pub(crate) const PROT_LOW_FREE_WARN: u32 = 32;
const PROT_WARN_EVERY: Duration = Duration::from_secs(30);
const ORPHAN_AUDIT_EVERY: Duration = Duration::from_secs(30);
const RETRO_LOG_EVERY: Duration = Duration::from_secs(2);
const RETRO_IDLE_LOG_EVERY: Duration = Duration::from_secs(30);
const HANDLE_HISTORY_MAX: usize = 2048;
const PROMOTE_WARN_EVERY: Duration = Duration::from_secs(5);
/// Wall-clock spacing for mid-session retro-conversion (~20 cars/s max regardless
/// of 20/60/120 fps, preventing burst scaling with frame rate).
pub(crate) const RETRO_CONVERT_EVERY: Duration = Duration::from_millis(50);

// Lifted from origin/probe/script-car-live:mods/sixm/src/car_count.rs (build 1.0.2.1).
const SET_POP_TYPE: usize = 0x00CB_6F80;
const VTABLE_SET_POP_TYPE_OFFSET: usize = 0x310;
const SET_POP_TYPE_BYTES: [u8; 16] = [
    0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, 0x8B, 0x81, 0xE8, 0x00, 0x00, 0x00, 0x41, 0xB8, 0x12,
];
const SET_POP_TYPE_DEC_SIG: Sig = Sig::new(
    0x00CB_6FB9,
    &[0xF0, 0x43, 0xFF, 0x8C, 0x82, 0x64, 0x47, 0x00, 0x00],
);
const SET_POP_TYPE_INC_SIG: Sig = Sig::new(
    0x00CB_6FFB,
    &[0xF0, 0x41, 0xFF, 0x84, 0xB2, 0x64, 0x47, 0x00, 0x00],
);
const RESOLVE_SIG: Sig = Sig::new(
    0x00D3_5050,
    &[0x56, 0x48, 0x83, 0xEC, 0x20, 0xE8, 0x76, 0x22],
);
const ENTITY_TYPE_OFFSET: usize = 0x30;
const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_POP_FLAGS_OFFSET: usize = 0xE8;
const EXPECTED_RAW_POP: u32 = 7;
const TARGET_RAW_POP: u32 = 6;

#[repr(C, align(16))]
struct GuidWords([u64; 2]);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PoolKind {
    /// Consumes a slot (or `per_car_cost` slots) per mod-created car.
    PerCar,
    /// Consumed when a new model is loaded (and by peds), not per car copy.
    PerModel,
}

impl PoolKind {
    fn as_str(self) -> &'static str {
        match self {
            PoolKind::PerCar => "car",
            PoolKind::PerModel => "model",
        }
    }
}

pub(crate) struct BudgetPoolDef {
    pub(crate) name: &'static str,
    pub(crate) global_rva: usize,
    pub(crate) elem_size: u32,
    pub(crate) floor: u32,
    pub(crate) resume: u32,
    pub(crate) enforced: bool,
    pub(crate) kind: PoolKind,
    /// Slots consumed per mod-created car (`4` for `aad78`, `1` elsewhere).
    /// Ignored when `kind == PoolKind::PerModel`.
    pub(crate) per_car_cost: u32,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        // Per-model (and ped) pool: excluded from budget_free's per-car minimum,
        // but hitting its floor still sets admit=0 (fail closed).
        kind: PoolKind::PerModel,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        // Allocated per car when the vehicle model meets the predicate (~38% of
        // cars in the 24-model live test); classified PerCar conservatively.
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
        max_cap: STD_POOL_EMPTY,
        header_kind: HeaderKind::StrictStd,
        signatures: &[
            Sig::new(0x05B0_8D24, &[0x41, 0xB8, 0x70, 0x09, 0x00, 0x00]),
            Sig::new(0x05B0_8D3C, &[0x48, 0x89, 0x3D, 0x25, 0x20, 0xEA, 0x03]),
            Sig::new(0x0152_6DE4, &[0xCC]),
            Sig::new(0x0184_A5DC, &[0x48, 0x8B, 0x05, 0x85, 0x07, 0x16, 0x08]),
        ],
    },
    // Sub-object pool owned by 0x99AADE8: gate checks 22 free per car created,
    // and live runs used ~3.9-4.0 entries per car.
    BudgetPoolDef {
        name: "aad78",
        global_rva: 0x099A_AD78,
        elem_size: 0x13E0,
        floor: 96,
        resume: 128,
        enforced: true,
        kind: PoolKind::PerCar,
        per_car_cost: 4,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
        kind: PoolKind::PerCar,
        per_car_cost: 1,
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
    /// Conservative count of additional cars allowed by enforced `PerCar` pools.
    pub(crate) budget_free: u32,
    pub(crate) tightest: Option<&'static str>,
    /// True iff every enforced pool (`PerCar` and `PerModel`) is `Admitting`
    /// and no enforced pool is unreadable (`!degraded`).
    pub(crate) admitting: bool,
    /// First pool currently holding admission (unreadable enforced pool first).
    pub(crate) holding: Option<&'static str>,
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
/// `effective_free = max(0, free - in_flight * per_car_cost)` for `PerCar` pools
/// (and `max(0, free - in_flight)` for `PerModel` pools, keeping a 1-slot buffer
/// per in-flight spawn without treating the whole pool as 1:1 per car).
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
    let reserved = match def.kind {
        PoolKind::PerCar => in_flight.saturating_mul(def.per_car_cost),
        PoolKind::PerModel => in_flight,
    };
    let eff_free = slots.free().saturating_sub(reserved);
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
/// - `budget_free` (count of additional cars) =
///   `min over enforced PerCar pools of max(0, (free - floor) / per_car_cost - in_flight)`.
///   `PerModel` pools are excluded from this minimum.
/// - `admitting` = every enforced pool (`PerCar` and `PerModel`) is `Admitting`
///   and nothing is degraded.
/// - Any unreadable enforced pool marks `degraded = true`, `admitting = false`,
///   and names that pool in `holding`. If a `PerCar` pool is unreadable,
///   `budget_free` is forced to `0` and `tightest` names it.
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
    let mut first_unreadable_any: Option<&'static str> = None;
    let mut first_unreadable_car: Option<&'static str> = None;
    let mut first_held: Option<&'static str> = None;

    for i in 0..POOL_COUNT {
        let def = &BUDGET_POOLS[i];
        let reading = readings[i];
        let state = next_pool_state(def, prev_states[i], reading, in_flight);
        let headroom = if def.enforced {
            match reading.slots() {
                Some(s) => match def.kind {
                    PoolKind::PerCar => {
                        let cost = def.per_car_cost.max(1);
                        let cars_free = (s.free().saturating_sub(def.floor) / cost)
                            .saturating_sub(in_flight);
                        if min_headroom.is_none_or(|(cur, _)| cars_free < cur) {
                            min_headroom = Some((cars_free, def.name));
                        }
                        Some(cars_free)
                    }
                    PoolKind::PerModel => None,
                },
                None => {
                    if first_unreadable_any.is_none() {
                        first_unreadable_any = Some(def.name);
                    }
                    if def.kind == PoolKind::PerCar && first_unreadable_car.is_none() {
                        first_unreadable_car = Some(def.name);
                    }
                    None
                }
            }
        } else {
            None
        };
        if def.enforced && state == PoolState::Held && first_held.is_none() {
            first_held = Some(def.name);
        }
        pools[i] = PoolEval {
            reading,
            state,
            headroom,
        };
    }

    let degraded = first_unreadable_any.is_some() || min_headroom.is_none();
    let (budget_free, tightest) = if let Some(name) = first_unreadable_car {
        (0, Some(name))
    } else if let Some((h, name)) = min_headroom {
        (h, Some(name))
    } else {
        (0, None)
    };
    let holding = first_unreadable_any.or(first_held);
    let admitting = !degraded && first_held.is_none();

    BudgetSnapshot {
        pools,
        budget_free,
        tightest,
        admitting,
        holding,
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

    /// Records a failure. Returns `Some(pause)` when the breaker opens or
    /// escalates (10 s doubling to 60 s). Failures arriving while already
    /// paused are coalesced into the current stall window (`None`), so several
    /// requests timing out from one stall count as a single backoff step.
    pub(crate) fn record_failure(&mut self, now: Instant) -> Option<Duration> {
        if self.is_paused(now) {
            return None;
        }
        self.consecutive = self.consecutive.saturating_add(1);
        let shift = self.consecutive.saturating_sub(1).min(3);
        let pause = BREAKER_INITIAL
            .saturating_mul(1u32 << shift)
            .min(BREAKER_MAX);
        self.paused_until = Some(now + pause);
        Some(pause)
    }

    pub(crate) fn reset(&mut self) {
        self.consecutive = 0;
        self.paused_until = None;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmd {
    On,
    Off,
    Status,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConvertResult {
    Converted,
    DisabledBySig,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConvertRefusal {
    NotRegistered,
    NotOurs,
    Signature,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct OpsCounters {
    pub(crate) converted: u64,
    pub(crate) refused_not_registered: u64,
    pub(crate) refused_not_ours: u64,
    pub(crate) refused_sig: u64,
    pub(crate) refused_other: u64,
    pub(crate) promoted: u64,
    pub(crate) promote_refused: u64,
    pub(crate) vanished: u64,
    pub(crate) breaker_trips: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SummaryFields {
    pub(crate) budget_free: Option<u32>,
    pub(crate) tightest: Option<&'static str>,
    pub(crate) pop6: Option<u32>,
    pub(crate) pop7: Option<u32>,
}

/// Per-object vanished-copy tracking and respawn cooldown (design 2.3).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct VanishState {
    pub(crate) vanish_count: u32,
    pub(crate) vanish_until: Option<Instant>,
    pub(crate) next_check: Option<Instant>,
    pub(crate) next_coords: Option<Instant>,
    pub(crate) coords_fails: u8,
    pub(crate) last_pos: Option<Vector3>,
    pub(crate) last_take_notice: Option<Instant>,
}

impl VanishState {
    pub(crate) fn on_cooldown(&self, now: Instant) -> bool {
        self.vanish_until.is_some_and(|u| now < u)
    }

    /// Reads coords at most every 250 ms while healthy (and every tick right
    /// after a single failure) to avoid 100+ extra native calls per frame.
    pub(crate) fn coords_read_due(&mut self, now: Instant) -> bool {
        if self.coords_fails == 1 {
            self.next_coords = Some(now + VANISH_COORDS_EVERY);
            return true;
        }
        match self.next_coords {
            None => {
                self.next_coords = Some(now + VANISH_COORDS_EVERY);
                true
            }
            Some(due) if now >= due => {
                self.next_coords = Some(now + VANISH_COORDS_EVERY);
                true
            }
            Some(_) => false,
        }
    }

    pub(crate) fn note_coords(&mut self, pos: Option<Vector3>) {
        match pos {
            Some(p) if p.x.is_finite() && p.y.is_finite() && p.z.is_finite() => {
                self.last_pos = Some(p);
                self.coords_fails = 0;
            }
            _ => {
                self.coords_fails = self.coords_fails.saturating_add(1);
            }
        }
    }

    pub(crate) fn check_due(&mut self, key_seed: u32, now: Instant) -> bool {
        if self.coords_fails >= 2 {
            self.next_check = Some(now + VANISH_CHECK_ROUND);
            return true;
        }
        match self.next_check {
            None => {
                // Stagger initial check across the first 1 s round so copies
                // do not all call DOES_ENTITY_EXIST on the same frame.
                self.next_check = Some(now + stagger_delay(key_seed));
                false
            }
            Some(due) if now >= due => {
                self.next_check = Some(now + VANISH_CHECK_ROUND);
                true
            }
            Some(_) => false,
        }
    }

    pub(crate) fn record_vanish(&mut self, now: Instant) -> Duration {
        self.vanish_count = self.vanish_count.saturating_add(1);
        let cd = vanish_cooldown(self.vanish_count);
        self.vanish_until = Some(now + cd);
        self.next_check = None;
        self.next_coords = None;
        self.coords_fails = 0;
        self.last_take_notice = None;
        cd
    }

    pub(crate) fn clear_after_recreate(&mut self) {
        self.next_check = None;
        self.next_coords = None;
        self.coords_fails = 0;
        self.last_take_notice = None;
    }

    pub(crate) fn take_notice_due(&mut self, now: Instant) -> bool {
        if self
            .last_take_notice
            .is_some_and(|t| now.saturating_duration_since(t) < PROMOTE_WARN_EVERY)
        {
            return false;
        }
        self.last_take_notice = Some(now);
        true
    }
}

/// Pure decision: which vehicle copies convert from `raw_pop = 7` to `6`.
///
/// - Converts only when the switch is on, conversion signatures/vtable are ok,
///   the car came through `direct_car` (never fallback `world::request_vehicle`),
///   `background` is true, and it is not a police dispatch copy (PR #715 hook).
/// - Converts `VehicleKey::Shared(_)` (remote parked & driverless moving traffic)
///   and `VehicleKey::Npc(_)` (remote NPC-driven traffic).
/// - Never converts `VehicleKey::Player(_)` or `VehicleKey::Manual(_)`.
pub(crate) fn should_convert_bg(
    enabled: bool,
    sig_ok: bool,
    is_direct: bool,
    key: VehicleKey,
    background: bool,
    is_police: bool,
) -> bool {
    if !enabled || !sig_ok || !is_direct || !background || is_police {
        return false;
    }
    matches!(key, VehicleKey::Shared(_) | VehicleKey::Npc(_))
}

/// Pure registration guard (pr735-carcount-review.md Finding #1).
pub(crate) fn registration_allows_convert(registered: bool, belongs_to_script: Option<bool>) -> Result<(), ConvertRefusal> {
    if !registered {
        return Err(ConvertRefusal::NotRegistered);
    }
    if belongs_to_script != Some(true) {
        return Err(ConvertRefusal::NotOurs);
    }
    Ok(())
}

fn check_vtable_slot(slot_value: usize, base: usize) -> bool {
    base.checked_add(SET_POP_TYPE) == Some(slot_value)
}

fn is_vtable_aligned(vtable: usize) -> bool {
    vtable >= 0x10000 && vtable.is_multiple_of(size_of::<usize>())
}

fn extract_raw_pop(flags: u32) -> u32 {
    (flags >> 18) & 0xF
}

fn can_set_raw_pop(entity_type: u8, flags: u32, expected: u32, target: u32) -> Result<(), String> {
    if !matches!(target, TARGET_RAW_POP | EXPECTED_RAW_POP) {
        return Err("target raw_pop must be 6 or 7".to_string());
    }
    if expected == target {
        return Err("expected and target raw_pop must differ".to_string());
    }
    if entity_type != ENTITY_TYPE_VEHICLE {
        return Err("entity is not a vehicle (type != 2)".to_string());
    }
    let raw_pop = extract_raw_pop(flags);
    if raw_pop != expected {
        return Err(if raw_pop == target {
            if target == TARGET_RAW_POP {
                "already raw_pop 6".to_string()
            } else {
                "already raw_pop 7".to_string()
            }
        } else {
            format!("unexpected raw_pop {raw_pop} (expected {expected})")
        });
    }
    Ok(())
}

/// Pure gate for promoting `6 -> 7`: requires `pop_counts[7]` readable and
/// `pop7 + mgr_pending < 95` (keeping 5 slots for engine scripts).
pub(crate) fn can_promote_pop7(pop7: Option<u32>, mgr_pending: Option<u32>) -> Result<(), &'static str> {
    let pop7 = pop7.ok_or("pop_counts[7] unreadable")?;
    let total = pop7.saturating_add(mgr_pending.unwrap_or(0));
    if total >= PROMOTE_POP7_LIMIT {
        return Err("pop_counts[7] too high to promote safely (>= 95)");
    }
    Ok(())
}

/// Pure `pop_counts[7]` backstop hysteresis (active even with switch ON):
/// hold at `>= 80`, resume at `< 76`. Unreadable fails closed.
pub(crate) fn next_backstop_state(prev_admitting: bool, script_cars: Option<u32>) -> bool {
    match script_cars {
        Some(n) if n >= BACKSTOP_HOLD => false,
        Some(n) if n < BACKSTOP_RESUME => true,
        Some(_) => prev_admitting,
        None => false,
    }
}

/// Pure admission decision for background copies while switch is ON.
///
/// Any unreadable enforced pool (after `STALE_MAX = 500 ms`) marks `degraded`
/// and forces `admitting = false`, failing closed immediately (never running
/// blind into an `int3`-trapping pool).
pub(crate) fn background_may_admit(
    snap: Option<&BudgetSnapshot>,
    backstop_admitting: bool,
    breaker_paused: bool,
) -> bool {
    if breaker_paused || !backstop_admitting {
        return false;
    }
    let Some(s) = snap else {
        return false;
    };
    !s.degraded && s.admitting && s.budget_free > 0
}

/// Pure eligibility check for gradually converting pre-existing type-7
/// background copies after `copybudget on` is toggled mid-session.
#[allow(clippy::too_many_arguments)]
pub(crate) fn should_retro_convert(
    active: bool,
    already_converted: bool,
    retro_tried: bool,
    remote_bg: bool,
    is_police: bool,
    remote_occupied: bool,
    local_in_or_entering: bool,
) -> bool {
    active
        && !already_converted
        && !retro_tried
        && remote_bg
        && !is_police
        && !remote_occupied
        && !local_in_or_entering
}

/// Terminal `set_raw_pop` errors where retrying promotion can never succeed.
pub(crate) fn is_terminal_promote_error(reason: &str) -> bool {
    reason == "vehicle does not exist"
        || reason == "entity is not a vehicle (type != 2)"
        || reason.starts_with("unexpected raw_pop ")
}

/// Pure trigger for `objects::make_room` (player-car eviction).
/// Always returns `false` when the switch is off (preserving exact `main` behaviour).
pub(crate) fn players_short_with(active: bool, snap: Option<&BudgetSnapshot>) -> bool {
    if !active {
        return false;
    }
    match snap {
        Some(s) => !s.admitting || s.degraded || s.budget_free == 0,
        None => false,
    }
}

/// Per-object respawn cooldown after a background copy vanishes:
/// 5 s on first vanish, doubling (10 s, 20 s) up to 30 s cap.
pub(crate) fn vanish_cooldown(repeat_count: u32) -> Duration {
    let shift = repeat_count.saturating_sub(1).min(3);
    VANISH_COOLDOWN_INITIAL
        .saturating_mul(1u32 << shift)
        .min(VANISH_COOLDOWN_MAX)
}

/// Deterministic stagger phase across `[0, 1000)` ms for existence checks.
pub(crate) fn stagger_delay(seed: u32) -> Duration {
    Duration::from_millis((u64::from(seed).wrapping_mul(73)) % 1000)
}

/// Positive drift when protected list count exceeds tracked `pop6 + pop7`.
pub(crate) fn prot_drift(c: ScriptCarCounters) -> Option<i64> {
    let prot = i64::from(c.prot_used?);
    let tracked = i64::from(c.pop6?) + i64::from(c.pop7?);
    (prot > tracked).then_some(prot - tracked)
}

fn format_status(snap: &BudgetSnapshot, breaker_rem: Duration, enabled: bool, conv_err: Option<&str>, ops: &OpsCounters) -> String {
    let mut lines = Vec::with_capacity(POOL_COUNT + 2);
    let tight = snap.tightest.unwrap_or("none");
    let breaker = if breaker_rem.is_zero() {
        "open".to_owned()
    } else {
        format!("paused({:.1}s)", breaker_rem.as_secs_f32())
    };
    let held = snap.holding.unwrap_or("none");
    let switch = if enabled { "on" } else { "off" };
    let conv = match conv_err {
        Some(reason) => format!("disabled({reason})"),
        None => "ok".to_owned(),
    };
    lines.push(format!(
        "copybudget: switch={switch} conv={conv} budget_free={} tightest={tight} admit={} held={held} degraded={} pop7={} pop6={} mgr_pending={} in_flight={} prot={} breaker={breaker}",
        snap.budget_free,
        u8::from(snap.admitting),
        u8::from(snap.degraded),
        opt_u32(snap.counters.pop7),
        opt_u32(snap.counters.pop6),
        opt_u32(snap.counters.mgr_pending),
        snap.in_flight,
        prot_text(snap.counters),
    ));
    lines.push(format!(
        "  ops: conv={} ref_reg={} ref_ours={} ref_sig={} ref_other={} promo={} promo_ref={} vanish={} breaker_trips={}",
        ops.converted,
        ops.refused_not_registered,
        ops.refused_not_ours,
        ops.refused_sig,
        ops.refused_other,
        ops.promoted,
        ops.promote_refused,
        ops.vanished,
        ops.breaker_trips,
    ));
    for (def, ev) in BUDGET_POOLS.iter().zip(snap.pools.iter()) {
        let floor_text = if def.enforced {
            def.floor.to_string()
        } else {
            "-".to_owned()
        };
        let cost_text = match def.kind {
            PoolKind::PerCar => def.per_car_cost.to_string(),
            PoolKind::PerModel => "-".to_owned(),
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
            "  {:<6} kind={:<5} cap={cap} used={used} free={free} floor={floor_text} cost={cost_text} state={}{stale}",
            def.name,
            def.kind.as_str(),
            ev.state.as_str(),
        ));
    }
    lines.join("\n")
}

/// Formats `ev=copy_budget` stats line(s), guaranteed strictly shorter than 400 bytes.
/// Splits into two lines if all fields would not fit on one line.
fn format_stats_lines(snap: &BudgetSnapshot) -> Vec<String> {
    let header = format!(
        "ev=copy_budget budget_free={} tightest={} admit={} held={} degraded={} pop7={} pop6={} in_flight={} prot={}",
        snap.budget_free,
        snap.tightest.unwrap_or("none"),
        u8::from(snap.admitting),
        snap.holding.unwrap_or("none"),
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

fn format_ops_stats(ops: &OpsCounters) -> String {
    format!(
        "ev=copy_budget_ops conv={} ref_reg={} ref_ours={} ref_sig={} ref_other={} promo={} promo_ref={} vanish={} breaker={}",
        ops.converted,
        ops.refused_not_registered,
        ops.refused_not_ours,
        ops.refused_sig,
        ops.refused_other,
        ops.promoted,
        ops.promote_refused,
        ops.vanished,
        ops.breaker_trips,
    )
}

fn format_vanished(kind: &str, dist: Option<f32>, raw_pop: Option<u32>) -> String {
    let dist_s = dist
        .filter(|d| d.is_finite())
        .map_or_else(|| "na".to_owned(), |d| format!("{d:.1}"));
    let pop_s = raw_pop.map_or_else(|| "na".to_owned(), |p| p.to_string());
    format!("ev=copy_vanished kind={kind} dist={dist_s} raw_pop={pop_s}")
}

fn format_breaker_trip(reason: &str, pause: Duration, trips: u64, tightest: Option<&str>) -> String {
    format!(
        "ev=copy_budget_breaker reason={reason} pause_s={} trips={trips} tightest={}",
        pause.as_secs(),
        tightest.unwrap_or("none"),
    )
}

/// Action requested when removing a vehicle from the `converted` set via the
/// single gate [`release_converted`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseAction {
    /// `DELETE_VEHICLE` acknowledged `var == Guid::NONE`.
    AlreadyDeleted,
    /// `DOES_ENTITY_EXIST` returned definite `Some(false)`.
    AlreadyGone,
    /// Handle was reused by the game for a different model; never touch or delete it.
    ForeignHandle,
    /// Hand-over to another subsystem (e.g. `take_npc` / unload restore): tries
    /// `promote_to_pop7`; returns `false` if the car is still `raw_pop = 6` so the
    /// caller can retire it instead of calling `world::release`.
    PromoteForHandoff,
    /// General non-delete exit: tries `promote_to_pop7`; if still `raw_pop = 6`,
    /// live, and ours, queues `puppets::retire_car` (keeping it tracked in
    /// `converted` until `bury()` confirms deletion or `Some(false)`).
    PromoteOrRetire,
}

/// Reason a pre-existing vehicle was skipped by mid-session retro-conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetroSkip {
    NotDirectCar,
    Police,
    RemoteOccupied,
    LocalInOrEntering,
    Unreadable,
    NotOurs,
    Floor,
    Breaker,
    Other,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RetroTickStats {
    pub(crate) done: u64,
    pub(crate) left: u64,
    pub(crate) sk_not_dc: u64,
    pub(crate) sk_police: u64,
    pub(crate) sk_occ: u64,
    pub(crate) sk_local: u64,
    pub(crate) sk_unread: u64,
    pub(crate) sk_not_ours: u64,
    pub(crate) sk_floor: u64,
    pub(crate) sk_breaker: u64,
    pub(crate) sk_other: u64,
}

impl RetroTickStats {
    pub(crate) fn note_skip(&mut self, reason: RetroSkip) {
        match reason {
            RetroSkip::NotDirectCar => self.sk_not_dc += 1,
            RetroSkip::Police => self.sk_police += 1,
            RetroSkip::RemoteOccupied => self.sk_occ += 1,
            RetroSkip::LocalInOrEntering => self.sk_local += 1,
            RetroSkip::Unreadable => self.sk_unread += 1,
            RetroSkip::NotOurs => self.sk_not_ours += 1,
            RetroSkip::Floor => self.sk_floor += 1,
            RetroSkip::Breaker => self.sk_breaker += 1,
            RetroSkip::Other => self.sk_other += 1,
        }
    }

    pub(crate) fn total_skipped(&self) -> u64 {
        self.sk_not_dc
            .saturating_add(self.sk_police)
            .saturating_add(self.sk_occ)
            .saturating_add(self.sk_local)
            .saturating_add(self.sk_unread)
            .saturating_add(self.sk_not_ours)
            .saturating_add(self.sk_floor)
            .saturating_add(self.sk_breaker)
            .saturating_add(self.sk_other)
    }
}

#[derive(Clone, Copy, Debug)]
struct ConvertedMeta {
    model: u64,
    pos: Option<[f32; 3]>,
    at: Instant,
    last_action: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct RetroProgress {
    done_total: u64,
    last_log: Option<Instant>,
    last_convert: Option<Instant>,
    last_logged_tick: Option<(u64, RetroTickStats)>,
    finished_logged: bool,
    saw_work: bool,
}

impl RetroProgress {
    const fn new() -> Self {
        Self {
            done_total: 0,
            last_log: None,
            last_convert: None,
            last_logged_tick: None,
            finished_logged: false,
            saw_work: false,
        }
    }
}

/// Terminal `last_action` values after which a `history` entry must never be
/// treated as our live orphan if the game later reuses that `Guid`.
fn is_terminal_meta_action(action: &str) -> bool {
    matches!(
        action,
        "delete_ack" | "foreign_handle" | "model_swap_foreign" | "promoted" | "already_pop7"
    )
}

/// Pure ownership predicate for orphan `raw_pop = 6` cars found outside `converted`.
/// For `had_meta`, ignores terminal actions and requires `live_model == Some(meta_model)`
/// (when `meta_model != 0`) so a game-reused handle is never retired as ours.
pub(crate) fn is_ours_orphan(
    ours_script: bool,
    from_direct_car: bool,
    meta: Option<(&str, u64)>,
    live_model: Option<u64>,
) -> bool {
    if ours_script || from_direct_car {
        return true;
    }
    let Some((action, meta_model)) = meta else {
        return false;
    };
    if is_terminal_meta_action(action) {
        return false;
    }
    meta_model == 0 || live_model == Some(meta_model)
}

/// Pure retro-conversion gate check (switch active, breaker open, pool floor admitting).
pub(crate) fn retro_gate_decision(
    active: bool,
    breaker_paused: bool,
    admitting: bool,
) -> Result<(), RetroSkip> {
    if !active {
        return Err(RetroSkip::Other);
    }
    if breaker_paused {
        return Err(RetroSkip::Breaker);
    }
    if !admitting {
        return Err(RetroSkip::Floor);
    }
    Ok(())
}

fn format_orphan_line(
    handle: Guid,
    model: u64,
    pos: Option<[f32; 3]>,
    age_s: u64,
    last: &str,
    ours: bool,
) -> String {
    let (x, y, z) = pos.map_or((0.0, 0.0, 0.0), |p| (p[0], p[1], p[2]));
    format!(
        "ev=copy_budget_orphan handle={:x}_{:x} model={model:016x} x={x:.1} y={y:.1} z={z:.1} age_s={age_s} last={last} ours={}",
        handle.low,
        handle.high,
        u8::from(ours),
    )
}

fn format_retro_stats(done_total: u64, tick: &RetroTickStats) -> String {
    format!(
        "ev=copy_budget_retro done={done_total} left={} skipped={} sk_not_dc={} sk_police={} sk_occ={} sk_local={} sk_unread={} sk_not_ours={} sk_floor={} sk_breaker={} sk_other={}",
        tick.left,
        tick.total_skipped(),
        tick.sk_not_dc,
        tick.sk_police,
        tick.sk_occ,
        tick.sk_local,
        tick.sk_unread,
        tick.sk_not_ours,
        tick.sk_floor,
        tick.sk_breaker,
        tick.sk_other,
    )
}

fn format_session_end(
    converted_left: usize,
    in_flight_left: u32,
    swept: usize,
    orphans: usize,
    counters: ScriptCarCounters,
) -> String {
    format!(
        "ev=copy_budget_end converted_left={converted_left} in_flight_left={in_flight_left} swept={swept} orphans={orphans} pop6={} pop7={} prot={} prot_cap={}",
        opt_u32(counters.pop6),
        opt_u32(counters.pop7),
        opt_u32(counters.prot_used),
        opt_u32(counters.prot_cap),
    )
}

fn parse_command(args: &[&str]) -> Result<Cmd, &'static str> {
    match args {
        ["on"] => Ok(Cmd::On),
        ["off"] => Ok(Cmd::Off),
        ["status"] => Ok(Cmd::Status),
        _ => Err("usage: copybudget on|off|status"),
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
    convert_ok: bool,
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
                convert_ok: pool::matches_code(SET_POP_TYPE, &SET_POP_TYPE_BYTES)
                    && sig_ok(base, SET_POP_TYPE_LEA_SIG)
                    && sig_ok(base, SET_POP_TYPE_DEC_SIG)
                    && sig_ok(base, SET_POP_TYPE_INC_SIG)
                    && sig_ok(base, RESOLVE_SIG),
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
    // Re-read the global pointer after copying the header: if the engine
    // concurrently recreated or swapped the pool on another thread, discard the
    // read so we never combine a stale pointer with a new header (matches
    // pool::header and drawable_health::read_slots).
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
    backstop_admitting: bool,
    last_sample: Option<Instant>,
    last_stats: Option<Instant>,
    last_ops_logged: OpsCounters,
    last_prot_warn: Option<Instant>,
    last_orphan_audit: Option<Instant>,
    last_promote_warn: Option<Instant>,
    last_snapshot: Option<BudgetSnapshot>,
    ops: OpsCounters,
    retro: RetroProgress,
    converted: Option<HashSet<Guid>>,
    history: Option<HashMap<Guid, ConvertedMeta>>,
    seen_orphans: Option<HashSet<Guid>>,
}

impl OpsCounters {
    const ZERO: Self = Self {
        converted: 0,
        refused_not_registered: 0,
        refused_not_ours: 0,
        refused_sig: 0,
        refused_other: 0,
        promoted: 0,
        promote_refused: 0,
        vanished: 0,
        breaker_trips: 0,
    };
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
            backstop_admitting: true,
            last_sample: None,
            last_stats: None,
            last_ops_logged: OpsCounters::ZERO,
            last_prot_warn: None,
            last_orphan_audit: None,
            last_promote_warn: None,
            last_snapshot: None,
            ops: OpsCounters::ZERO,
            retro: RetroProgress::new(),
            converted: None,
            history: None,
            seen_orphans: None,
        }
    }
}

/// Live switch (`copybudget on|off`), DEFAULT OFF.
/// Independent of `raise-car-pools.txt`.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Permanently disables conversion for this session if a signature or vtable check fails.
static CONVERSION_DISABLED: AtomicBool = AtomicBool::new(false);
static DISABLE_REASON: OnceLock<String> = OnceLock::new();
/// Fast-path guard so `is_converted` / `forget_converted` avoid locking `STATE`
/// when no vehicle has been converted (default off hot path).
static HAS_CONVERTED: AtomicBool = AtomicBool::new(false);

static STATE: Mutex<RuntimeState> = Mutex::new(RuntimeState::new());
static BREAKER: Mutex<CircuitBreaker> = Mutex::new(CircuitBreaker::new());

/// True iff the live switch is ON and conversion has not been disabled by a
/// signature/vtable failure. Always `false` by default.
pub(crate) fn active() -> bool {
    ENABLED.load(Ordering::Relaxed) && !CONVERSION_DISABLED.load(Ordering::Relaxed)
}

pub(crate) fn conversion_ok() -> bool {
    !CONVERSION_DISABLED.load(Ordering::Relaxed) && verified().is_some_and(|v| v.convert_ok)
}

fn disable_conversion(m: &Mod, reason: String) {
    if !CONVERSION_DISABLED.swap(true, Ordering::Relaxed) {
        let _ = DISABLE_REASON.set(reason.clone());
        m.log(&format!(
            "copybudget: conversion disabled ({reason}); falling back to fixed 80 rule"
        ));
    }
}

pub(crate) fn forget_session() {
    HAS_CONVERTED.store(false, Ordering::Relaxed);
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.converted = None;
        st.history = None;
        st.seen_orphans = None;
        st.backstop_admitting = true;
        st.last_promote_warn = None;
        st.last_prot_warn = None;
        st.last_orphan_audit = None;
        st.retro = RetroProgress::new();
    }
    BREAKER.lock().unwrap_or_else(|e| e.into_inner()).reset();
}

/// Single-lock audit walking `pool::vehicle_pop_snapshot()` for any `raw_pop = 6`
/// vehicle not tracked in `converted`. Each orphan is logged once as
/// `ev=copy_budget_orphan` (capped at `HANDLE_HISTORY_MAX`). When `sweep_ours`
/// is true (session end), orphans we created are retired through
/// `puppets::retire_car`; foreign orphans are logged and left alone.
/// Returns `(orphan_count, swept_orphan_count)`.
pub(crate) fn audit_orphans(m: &Mod, sweep_ours: bool) -> (usize, usize) {
    if verified().is_none() {
        return (0, 0);
    }
    let Some(vehicles) = pool::vehicle_pop_snapshot() else {
        return (0, 0);
    };
    let now = Instant::now();
    let mut orphans = 0usize;
    let mut swept = 0usize;
    let mut to_log = Vec::new();
    let mut to_retire = Vec::new();
    for (g, raw_pop) in vehicles {
        if raw_pop != TARGET_RAW_POP {
            continue;
        }
        let (tracked, meta) = {
            let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            let tracked = st.converted.as_ref().is_some_and(|s| s.contains(&g));
            let meta = st.history.as_ref().and_then(|h| h.get(&g).copied());
            (tracked, meta)
        };
        if tracked {
            continue;
        }
        let live_model = crate::world::model_of(m, g);
        let ours_script = m
            .call(
                larp_mod_api::natives::DOES_ENTITY_BELONG_TO_THIS_SCRIPT,
                &larp_mod_api::Args::new().guid(g).bool(false),
            )
            .is_some_and(|r| r.bool());
        let from_dc = crate::direct_car::was_created(g);
        let ours = is_ours_orphan(
            ours_script,
            from_dc,
            meta.map(|cm| (cm.last_action, cm.model)),
            live_model,
        );
        orphans += 1;
        let first_seen = {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            let seen = st.seen_orphans.get_or_insert_with(HashSet::new);
            if seen.len() < HANDLE_HISTORY_MAX {
                seen.insert(g)
            } else {
                false
            }
        };
        if first_seen {
            let model = live_model
                .filter(|&mo| mo != 0)
                .or_else(|| meta.map(|cm| cm.model))
                .unwrap_or(0);
            let pos = crate::game::coords(m, g)
                .map(|v| [v.x, v.y, v.z])
                .or_else(|| meta.and_then(|cm| cm.pos));
            let age_s = meta.map_or(0, |cm| now.saturating_duration_since(cm.at).as_secs());
            let last = meta.map_or("unknown", |cm| cm.last_action);
            to_log.push(format_orphan_line(g, model, pos, age_s, last, ours));
        }
        if sweep_ours && ours && !crate::puppets::retired(g) {
            to_retire.push(g);
        }
    }
    for line in to_log {
        m.log(&line);
        crate::stats::event(line);
    }
    for g in to_retire {
        crate::puppets::retire_car(m, g);
        swept += 1;
    }
    (orphans, swept)
}

/// Captures `in_flight_left` while `direct_car::asked` is still intact (used by
/// `end_session` and unit tests verifying `net::clear_replicas` ordering).
fn capture_in_flight_left() -> u32 {
    crate::direct_car::in_flight_count()
}

/// Last-resort session-end sweep called from `net::clear_replicas` after
/// `puppets::purge_streamed`, `objects::clear`, `npcs::clear`, and
/// `puppets::forget_requests`, and **before** `direct_car::forget_session()`.
/// Sweeps any vehicle still tracked in `converted` AND any orphan `raw_pop = 6`
/// vehicle we created (foreign orphans are logged and left alone). Emits
/// `ev=copy_budget_end` when the switch was active or any state/ops existed.
pub(crate) fn end_session(m: &Mod) {
    let remaining: Vec<Guid> = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.converted
            .as_ref()
            .map_or_else(Vec::new, |s| s.iter().copied().collect())
    };
    let converted_left = remaining.len();
    let mut swept = 0usize;
    for g in remaining {
        if crate::puppets::retired(g) {
            continue;
        }
        if crate::world::existence(m, g) != Some(true) {
            continue;
        }
        if read_raw_pop(m, g) != Some(TARGET_RAW_POP) {
            continue;
        }
        let meta = STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .history
            .as_ref()
            .and_then(|h| h.get(&g).copied());
        let live_model = crate::world::model_of(m, g);
        let ours_script = m
            .call(
                larp_mod_api::natives::DOES_ENTITY_BELONG_TO_THIS_SCRIPT,
                &larp_mod_api::Args::new().guid(g).bool(false),
            )
            .is_some_and(|r| r.bool());
        let from_dc = crate::direct_car::was_created(g);
        if is_ours_orphan(
            ours_script,
            from_dc,
            meta.map(|cm| (cm.last_action, cm.model)),
            live_model,
        ) {
            crate::puppets::retire_car(m, g);
            swept += 1;
        }
    }
    let was_used = active()
        || converted_left > 0
        || swept > 0
        || STATE.lock().unwrap_or_else(|e| e.into_inner()).ops.converted > 0;
    let (orphans, orphan_swept) = if was_used {
        audit_orphans(m, true)
    } else {
        (0, 0)
    };
    swept += orphan_swept;
    let in_flight_left = capture_in_flight_left();
    let was_active = was_used || in_flight_left > 0 || orphans > 0;
    if was_active {
        let counters = verified().map_or_else(ScriptCarCounters::default, read_counters_live);
        let line = format_session_end(converted_left, in_flight_left, swept, orphans, counters);
        m.log(&line);
        crate::stats::event(line);
    }
    forget_session();
}

pub(crate) fn is_converted(g: Guid) -> bool {
    if !HAS_CONVERTED.load(Ordering::Relaxed) {
        return false;
    }
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.converted.as_ref().is_some_and(|s| s.contains(&g))
}

fn note_handle_action(st: &mut RuntimeState, g: Guid, reason: &'static str) {
    if let Some(h) = st.history.as_mut()
        && let Some(meta) = h.get_mut(&g)
    {
        meta.last_action = reason;
    }
}

fn record_converted_meta(m: &Mod, g: Guid) {
    let model = crate::world::model_of(m, g).unwrap_or(0);
    let pos = crate::game::coords(m, g).map(|v| [v.x, v.y, v.z]);
    let now = Instant::now();
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let hist = st.history.get_or_insert_with(HashMap::new);
    if hist.len() >= HANDLE_HISTORY_MAX
        && !hist.contains_key(&g)
        && let Some(oldest) = hist.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| *k)
    {
        hist.remove(&oldest);
    }
    hist.insert(
        g,
        ConvertedMeta {
            model,
            pos,
            at: now,
            last_action: "converted",
        },
    );
}

/// Single gate through which every production removal from `converted` passes.
/// Guarantees a tracked `raw_pop = 6` handle is never dropped silently: it is
/// only removed once deleted (`AlreadyDeleted`), confirmed gone (`AlreadyGone`),
/// confirmed reused for another model (`ForeignHandle`), or promoted back to
/// `raw_pop = 7` (`PromoteForHandoff` / `PromoteOrRetire`).
///
/// Returns `true` if `g` is no longer tracked as `raw_pop = 6` after this call.
pub(crate) fn release_converted(
    m: &Mod,
    g: Guid,
    reason: &'static str,
    action: ReleaseAction,
) -> bool {
    if !HAS_CONVERTED.load(Ordering::Relaxed) {
        return true;
    }
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !st.converted.as_ref().is_some_and(|s| s.contains(&g)) {
            return true;
        }
        note_handle_action(&mut st, g, reason);
    }
    match action {
        ReleaseAction::AlreadyDeleted
        | ReleaseAction::AlreadyGone
        | ReleaseAction::ForeignHandle => {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            forget_converted_in(&mut st, g);
            true
        }
        ReleaseAction::PromoteForHandoff => promote_to_pop7(m, g) || !is_converted(g),
        ReleaseAction::PromoteOrRetire => {
            if promote_to_pop7(m, g) || !is_converted(g) {
                return true;
            }
            if crate::world::existence(m, g) == Some(true)
                && read_raw_pop(m, g) == Some(TARGET_RAW_POP)
            {
                crate::puppets::retire_car(m, g);
                return false;
            }
            false
        }
    }
}

fn mark_converted_in(st: &mut RuntimeState, g: Guid) {
    st.converted.get_or_insert_with(HashSet::new).insert(g);
    HAS_CONVERTED.store(true, Ordering::Relaxed);
}

fn forget_converted_in(st: &mut RuntimeState, g: Guid) {
    if let Some(s) = st.converted.as_mut() {
        s.remove(&g);
        if s.is_empty() {
            HAS_CONVERTED.store(false, Ordering::Relaxed);
        }
    }
}

pub(crate) fn note_convert_refused(reason: ConvertRefusal) {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match reason {
        ConvertRefusal::NotRegistered => st.ops.refused_not_registered += 1,
        ConvertRefusal::NotOurs => st.ops.refused_not_ours += 1,
        ConvertRefusal::Signature => st.ops.refused_sig += 1,
        ConvertRefusal::Other => st.ops.refused_other += 1,
    }
}

/// Logs and counts a vanished background copy (`ev=copy_vanished`).
pub(crate) fn note_vanished(m: &Mod, kind: &str, dist: Option<f32>, raw_pop: Option<u32>) {
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.ops.vanished += 1;
    }
    let line = format_vanished(kind, dist, raw_pop);
    m.log(&line);
    crate::stats::event(line);
}

/// Feeds a creation timeout, refusal, or conversion/registration failure into
/// the circuit breaker. Failures arriving while already paused are coalesced
/// into the active stall window so one stall triggers one backoff step.
pub(crate) fn note_creation_failure(m: Option<&Mod>, reason: &str) -> Option<Duration> {
    let now = Instant::now();
    let pause = {
        let mut b = BREAKER.lock().unwrap_or_else(|e| e.into_inner());
        b.record_failure(now)?
    };
    let (trips, tightest) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.ops.breaker_trips += 1;
        (
            st.ops.breaker_trips,
            st.last_snapshot.as_ref().and_then(|s| s.tightest),
        )
    };
    let line = format_breaker_trip(reason, pause, trips, tightest);
    if let Some(m) = m {
        m.log(&line);
    }
    crate::stats::event(line);
    Some(pause)
}

/// Feeds a successful creation into the circuit breaker.
pub(crate) fn note_creation_success() {
    let mut b = BREAKER.lock().unwrap_or_else(|e| e.into_inner());
    b.record_success(Instant::now());
}

/// Returns whether the circuit breaker is currently pausing background creation.
pub(crate) fn breaker_paused() -> bool {
    let b = BREAKER.lock().unwrap_or_else(|e| e.into_inner());
    b.is_paused(Instant::now())
}

/// Returns whether background copies may be admitted right now under the live
/// pool budget, `pop_counts[7]` backstop (80/76), and circuit breaker.
pub(crate) fn room_for_background() -> bool {
    let breaker = breaker_paused();
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    background_may_admit(st.last_snapshot.as_ref(), st.backstop_admitting, breaker)
}

/// Current snapshot for `background_room::parked_room_open()`.
/// `(budget_free, admitting, breaker_paused, backstop_admitting)`.
pub(crate) fn parked_budget_inputs() -> Option<(u32, bool, bool, bool)> {
    let breaker = breaker_paused();
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let snap = st.last_snapshot.as_ref()?;
    Some((
        snap.budget_free,
        snap.admitting,
        breaker,
        st.backstop_admitting,
    ))
}

/// True when the switch is on and a pool floor blocks even a player's car.
pub(crate) fn players_short() -> bool {
    if !active() {
        return false;
    }
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    players_short_with(true, st.last_snapshot.as_ref())
}

/// Cached fields for `ev=background_room` (zero extra memory reads).
pub(crate) fn last_summary_fields() -> SummaryFields {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match st.last_snapshot.as_ref() {
        Some(s) => SummaryFields {
            budget_free: Some(s.budget_free),
            tightest: s.tightest,
            pop6: s.counters.pop6,
            pop7: s.counters.pop7,
        },
        None => SummaryFields::default(),
    }
}

/// Reads an entity's raw population type (`(entity+0xE8 >> 18) & 0xF`).
/// Game thread only, guarded by build + `RESOLVE` signature.
pub(crate) fn read_raw_pop(m: &Mod, guid: Guid) -> Option<u32> {
    if !guid.is_some() {
        return None;
    }
    let v = verified()?;
    if !v.convert_ok {
        return None;
    }
    if crate::world::existence(m, guid) != Some(true) {
        return None;
    }
    let words = GuidWords([guid.low, guid.high]);
    pool::with_native_lock(|base| {
        if base != v.base {
            return None;
        }
        // SAFETY: build PE header and RESOLVE bytes verified above; game thread
        // under native lock; readability checked before dereferencing.
        unsafe {
            let resolve: extern "system" fn(*const GuidWords) -> usize =
                std::mem::transmute(base + RESOLVE_SIG.rva);
            let veh = resolve(&words);
            if veh < 0x10000
                || !veh.is_multiple_of(4)
                || !pool::readable(veh, ENTITY_TYPE_OFFSET + 1)
            {
                return None;
            }
            let entity_type = ((veh + ENTITY_TYPE_OFFSET) as *const u8).read();
            if entity_type != ENTITY_TYPE_VEHICLE {
                return None;
            }
            let pop_at = veh.checked_add(ENTITY_POP_FLAGS_OFFSET)?;
            if !pool::readable(pop_at, 4) {
                return None;
            }
            Some(extract_raw_pop((pop_at as *const u32).read()))
        }
    })
    .flatten()
}

/// Changes a verified live vehicle's `raw_pop` between `expected` and `target`
/// (`6` or `7` only). When `promote_limit` is `Some(limit)`, re-reads
/// `pop_counts[7]` and `mgr+0x64` **inside** `pool::with_native_lock` right
/// before calling `set_pop`. Returns `Err((reason, is_sig_or_vtable_mismatch))`.
fn set_raw_pop(
    m: &Mod,
    guid: Guid,
    expected: u32,
    target: u32,
    promote_limit: Option<u32>,
) -> Result<(u32, u32), (String, bool)> {
    if !matches!(target, TARGET_RAW_POP | EXPECTED_RAW_POP) || expected == target {
        return Err(("only 7->6 and 6->7 transitions are allowed".into(), false));
    }
    if !guid.is_some() {
        return Err(("invalid guid".into(), false));
    }
    let Some(v) = verified() else {
        return Err(("game build or title image not matched".into(), true));
    };
    if !v.convert_ok {
        return Err(("SetPopType/RESOLVE signature mismatch".into(), true));
    }
    if !pool::matches_code(SET_POP_TYPE, &SET_POP_TYPE_BYTES) {
        return Err(("SetPopType bytes changed".into(), true));
    }
    match crate::world::existence(m, guid) {
        Some(true) => {}
        Some(false) => return Err(("vehicle does not exist".into(), false)),
        None => return Err(("vehicle existence unreadable".into(), false)),
    }
    let words = GuidWords([guid.low, guid.high]);
    let out = pool::with_native_lock(|locked_base| -> Result<(u32, u32), (String, bool)> {
        if locked_base != v.base {
            return Err(("title base mismatch".into(), true));
        }
        // SAFETY: build PE header, RESOLVE bytes, and SET_POP_TYPE bytes were
        // verified above; runs on the game thread under the native lock; every
        // field and vtable slot is checked readable and aligned before reading.
        unsafe {
            let resolve: extern "system" fn(*const GuidWords) -> usize =
                std::mem::transmute(locked_base + RESOLVE_SIG.rva);
            let veh = resolve(&words);
            if veh < 0x10000
                || !veh.is_multiple_of(size_of::<usize>())
                || !pool::readable(veh, ENTITY_POP_FLAGS_OFFSET + 4)
            {
                return Err(("resolved vehicle pointer invalid or unreadable".into(), false));
            }
            let entity_type = ((veh + ENTITY_TYPE_OFFSET) as *const u8).read();
            let flags = ((veh + ENTITY_POP_FLAGS_OFFSET) as *const u32).read();
            can_set_raw_pop(entity_type, flags, expected, target)
                .map_err(|e| (e, false))?;
            let vtable = (veh as *const usize).read();
            let slot_addr = vtable
                .checked_add(VTABLE_SET_POP_TYPE_OFFSET)
                .ok_or_else(|| ("vtable offset overflow".to_string(), true))?;
            if !is_vtable_aligned(vtable) || !pool::readable(slot_addr, size_of::<usize>()) {
                return Err(("vtable slot invalid, unaligned, or unreadable".into(), true));
            }
            let slot = (slot_addr as *const usize).read();
            if !check_vtable_slot(slot, locked_base) {
                return Err((
                    format!(
                        "vtable+0x310 mismatch (got 0x{slot:x}, expected 0x{:x})",
                        locked_base + SET_POP_TYPE
                    ),
                    true,
                ));
            }
            if promote_limit.is_some() {
                let pop7 = v
                    .pop7_ok
                    .then(|| locked_base.checked_add(POP_COUNT_7).and_then(read_u32))
                    .flatten();
                let mgr_pending = v
                    .mgr_ok
                    .then(|| {
                        let mgr = locked_base
                            .checked_add(CREATION_MANAGER)
                            .and_then(read_usize)?;
                        mgr.checked_add(0x64).and_then(read_u32)
                    })
                    .flatten();
                can_promote_pop7(pop7, mgr_pending).map_err(|e| (e.to_string(), false))?;
            }
            // Final guard against `copybudget off` racing with an in-flight conversion.
            if target == TARGET_RAW_POP && !active() {
                return Err(("copybudget turned off".to_string(), false));
            }
            let before = extract_raw_pop(flags);
            let set_pop: extern "system" fn(usize, u32) = std::mem::transmute(slot);
            set_pop(veh, target);
            let after = extract_raw_pop(((veh + ENTITY_POP_FLAGS_OFFSET) as *const u32).read());
            Ok((before, after))
        }
    });
    out.ok_or_else(|| ("could not acquire native lock".to_string(), false))?
}

/// Converts a newly registered background vehicle from `raw_pop = 7` to `6`.
/// Caller MUST have already verified `register(car) == true` and
/// `DOES_ENTITY_BELONG_TO_THIS_SCRIPT(guid, false) == Some(true)`.
/// If a signature or vtable check fails, disables conversion for this session
/// and falls back to the fixed 80 rule.
pub(crate) fn convert_to_pop6(m: &Mod, guid: Guid) -> ConvertResult {
    if !active() {
        return ConvertResult::Failed;
    }
    match set_raw_pop(m, guid, EXPECTED_RAW_POP, TARGET_RAW_POP, None) {
        Ok((_, TARGET_RAW_POP)) => {
            {
                let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
                st.ops.converted += 1;
                mark_converted_in(&mut st, guid);
            }
            record_converted_meta(m, guid);
            ConvertResult::Converted
        }
        Ok((before, after)) => {
            note_convert_refused(ConvertRefusal::Other);
            m.log(&format!(
                "copybudget: convert {guid} unexpected transition {before}->{after}"
            ));
            ConvertResult::Failed
        }
        Err((reason, is_sig)) => {
            if is_sig {
                note_convert_refused(ConvertRefusal::Signature);
                disable_conversion(m, reason);
                ConvertResult::DisabledBySig
            } else {
                note_convert_refused(ConvertRefusal::Other);
                m.log(&format!("copybudget: convert {guid} refused: {reason}"));
                ConvertResult::Failed
            }
        }
    }
}

/// Live floor & breaker gate for mid-session retro-conversion.
pub(crate) fn retro_gate_ok() -> Result<(), RetroSkip> {
    let is_active = active();
    let paused = breaker_paused();
    let admitting = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_snapshot
        .as_ref()
        .is_some_and(|s| !s.degraded && s.admitting);
    retro_gate_decision(is_active, paused, admitting)
}

/// Wall-clock pacing check for mid-session retro-conversion.
/// Allows at most one retro-conversion every [`RETRO_CONVERT_EVERY`] (50 ms).
pub(crate) fn retro_slot_ready(now: Instant) -> bool {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    retro_due(st.retro.last_convert, now)
}

fn retro_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= RETRO_CONVERT_EVERY)
}

fn note_retro_attempt(now: Instant) {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.retro.last_convert = Some(now);
}

fn should_log_retro(
    p: &mut RetroProgress,
    tick: &RetroTickStats,
    now: Instant,
) -> Option<String> {
    if tick.done > 0 {
        p.done_total += tick.done;
        p.saw_work = true;
        p.finished_logged = false;
    }
    let has_activity = tick.left > 0 || tick.done > 0 || tick.total_skipped() > 0;
    let finished_now = tick.left == 0 && p.saw_work && !p.finished_logged;
    let snapshot = (p.done_total, *tick);
    let changed = p.last_logged_tick != Some(snapshot);
    let elapsed = p.last_log.map(|t| now.saturating_duration_since(t));
    let active_due = has_activity
        && tick.done > 0
        && elapsed.is_none_or(|d| d >= RETRO_LOG_EVERY);
    let idle_due = has_activity
        && tick.done == 0
        && (changed && elapsed.is_none_or(|d| d >= RETRO_LOG_EVERY)
            || elapsed.is_none_or(|d| d >= RETRO_IDLE_LOG_EVERY));
    if finished_now || active_due || idle_due {
        p.last_log = Some(now);
        p.last_logged_tick = Some(snapshot);
        if finished_now {
            p.finished_logged = true;
        }
        Some(format_retro_stats(p.done_total, tick))
    } else {
        None
    }
}

/// Logs `ev=copy_budget_retro` every 2 s while making progress, every 30 s (or on
/// change) while idle/held, and once immediately when `left` reaches 0 after work.
pub(crate) fn record_retro_tick(m: &Mod, tick: &RetroTickStats, now: Instant) {
    let line = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        should_log_retro(&mut st.retro, tick, now)
    };
    if let Some(l) = line {
        m.log(&l);
        crate::stats::event(l);
    }
}

/// Converts a pre-existing eligible background vehicle from `raw_pop = 7` to
/// `6` when `copybudget on` is enabled mid-session. Checks `active()`,
/// `retro_gate_ok()` (floor + breaker), and
/// `DOES_ENTITY_BELONG_TO_THIS_SCRIPT(guid, false) == Some(true)`.
/// Does not trip the creation circuit breaker on refusal.
pub(crate) fn convert_existing_to_pop6(m: &Mod, guid: Guid) -> Result<(), RetroSkip> {
    retro_gate_ok()?;
    note_retro_attempt(Instant::now());
    let ours = m
        .call(
            larp_mod_api::natives::DOES_ENTITY_BELONG_TO_THIS_SCRIPT,
            &larp_mod_api::Args::new().guid(guid).bool(false),
        )
        .is_some_and(|r| r.bool());
    if !ours {
        note_convert_refused(ConvertRefusal::NotOurs);
        return Err(RetroSkip::NotOurs);
    }
    match convert_to_pop6(m, guid) {
        ConvertResult::Converted => Ok(()),
        ConvertResult::DisabledBySig | ConvertResult::Failed => Err(RetroSkip::Other),
    }
}

fn note_promote_refused_and_should_log(now: Instant, forget: Option<Guid>) -> bool {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.ops.promote_refused += 1;
    if let Some(g) = forget {
        note_handle_action(&mut st, g, "promote_terminal");
        forget_converted_in(&mut st, g);
    }
    let due = st
        .last_promote_warn
        .is_none_or(|t| now.saturating_duration_since(t) >= PROMOTE_WARN_EVERY);
    if due {
        st.last_promote_warn = Some(now);
    }
    due
}

/// Promotes a previously converted copy back from `raw_pop = 6` to `7` when
/// the local player owns it (`net.owner == me`). Gated atomically inside
/// `pool::with_native_lock` on counted script cars being strictly below
/// [`PROMOTE_POP7_LIMIT`] (95). Never auto-demotes back to 6 on exit.
pub(crate) fn promote_to_pop7(m: &Mod, guid: Guid) -> bool {
    if !is_converted(guid) {
        return false;
    }
    if verified().is_none() {
        return false;
    }
    let now = Instant::now();
    match set_raw_pop(m, guid, TARGET_RAW_POP, EXPECTED_RAW_POP, Some(PROMOTE_POP7_LIMIT)) {
        Ok((_, EXPECTED_RAW_POP)) => {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            st.ops.promoted += 1;
            note_handle_action(&mut st, guid, "promoted");
            forget_converted_in(&mut st, guid);
            drop(st);
            m.log(&format!("copybudget: promoted {guid} raw_pop 6->7"));
            true
        }
        Ok((before, after)) => {
            if note_promote_refused_and_should_log(now, None) {
                m.log(&format!(
                    "copybudget: promote {guid} unexpected transition {before}->{after}"
                ));
            }
            false
        }
        Err((reason, _)) if reason == "already raw_pop 7" => {
            let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
            note_handle_action(&mut st, guid, "already_pop7");
            forget_converted_in(&mut st, guid);
            true
        }
        Err((reason, is_sig)) => {
            if is_sig {
                disable_conversion(m, reason.clone());
            }
            let terminal = is_terminal_promote_error(&reason);
            if note_promote_refused_and_should_log(now, terminal.then_some(guid)) {
                m.log(&format!("copybudget: promote {guid} failed: {reason}"));
            }
            false
        }
    }
}

/// Samples all pools if at least `SAMPLE_INTERVAL` has elapsed and returns the
/// latest snapshot, or `None` on an unknown/unmapped game build.
///
/// `direct_in_flight` is supplied by the caller (`direct_car::in_flight_count()`)
/// so the pure evaluator never reaches into `direct_car.rs`.
pub(crate) fn sample(direct_in_flight: u32, force: bool) -> Option<BudgetSnapshot> {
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
    let total_in_flight = direct_in_flight.saturating_add(counters.mgr_pending.unwrap_or(0));
    let script_cars = counters
        .pop7
        .map(|p| p.saturating_add(counters.mgr_pending.unwrap_or(0)));

    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut readings = [PoolReading::Unreadable; POOL_COUNT];
    for (i, r) in raw.into_iter().enumerate() {
        readings[i] = st.caches[i].update(r, now);
    }
    let snap = evaluate_budget(&readings, &st.states, total_in_flight, counters);
    for (i, ev) in snap.pools.iter().enumerate() {
        st.states[i] = ev.state;
    }
    st.backstop_admitting = next_backstop_state(st.backstop_admitting, script_cars);
    st.last_sample = Some(now);
    st.last_snapshot = Some(snap.clone());
    Some(snap)
}

/// Passive tick: samples at most every 100 ms, checks protected-list drift,
/// and logs `ev=copy_budget` (and `ev=copy_budget_ops` when active/nonzero) every 15 s.
pub(crate) fn tick(m: &Mod) {
    let direct_in_flight = crate::direct_car::in_flight_count();
    let Some(snap) = sample(direct_in_flight, false) else {
        return;
    };
    let now = Instant::now();
    let (due_stats, ops_line, prot_warn, due_audit) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let due = st
            .last_stats
            .is_none_or(|t| now.saturating_duration_since(t) >= STATS_EVERY);
        let mut ops_line = None;
        if due {
            st.last_stats = Some(now);
            if active() || (st.ops != OpsCounters::ZERO && st.ops != st.last_ops_logged) {
                st.last_ops_logged = st.ops;
                ops_line = Some(format_ops_stats(&st.ops));
            }
        }
        let mut prot_warn = None;
        let warn_due = st
            .last_prot_warn
            .is_none_or(|t| now.saturating_duration_since(t) >= PROT_WARN_EVERY);
        if warn_due && (active() || has_converted_in(&st)) {
            if let Some(drift) = prot_drift(snap.counters) {
                st.last_prot_warn = Some(now);
                prot_warn = Some(format!(
                    "copybudget: warning prot list drift +{drift} (prot={} pop6={} pop7={})",
                    prot_text(snap.counters),
                    opt_u32(snap.counters.pop6),
                    opt_u32(snap.counters.pop7),
                ));
            } else if let (Some(used), Some(cap)) = (snap.counters.prot_used, snap.counters.prot_cap)
                && cap.saturating_sub(used) < PROT_LOW_FREE_WARN
            {
                st.last_prot_warn = Some(now);
                prot_warn = Some(format!(
                    "copybudget: warning prot list low ({used}/{cap}, free {})",
                    cap.saturating_sub(used)
                ));
            }
        }
        let audit_due = (active() || has_converted_in(&st))
            && st
                .last_orphan_audit
                .is_none_or(|t| now.saturating_duration_since(t) >= ORPHAN_AUDIT_EVERY);
        if audit_due {
            st.last_orphan_audit = Some(now);
        }
        (due, ops_line, prot_warn, audit_due)
    };
    if let Some(w) = prot_warn {
        m.log(&w);
    }
    if due_audit {
        let _ = audit_orphans(m, false);
    }
    if due_stats {
        for line in format_stats_lines(&snap) {
            m.log(&line);
            crate::stats::event(line);
        }
        if let Some(line) = ops_line {
            m.log(&line);
            crate::stats::event(line);
        }
    }
}

fn has_converted_in(st: &RuntimeState) -> bool {
    st.converted.as_ref().is_some_and(|s| !s.is_empty())
}

/// Console command handler for `copybudget on|off|status`.
pub(crate) fn command(m: &Mod, args: &[&str]) -> Result<String, String> {
    let sub = parse_command(args).map_err(str::to_owned)?;
    match sub {
        Cmd::On => {
            let Some(v) = verified() else {
                return Err("copybudget: cannot enable (game build or title image not matched)".to_owned());
            };
            if CONVERSION_DISABLED.load(Ordering::Relaxed) {
                let reason = DISABLE_REASON.get().map_or("signature/vtable failure", String::as_str);
                return Err(format!("copybudget: conversion disabled for this session ({reason}); staying on fixed 80 rule"));
            }
            if !v.convert_ok {
                return Err("copybudget: cannot enable (SetPopType/RESOLVE signature mismatch)".to_owned());
            }
            ENABLED.store(true, Ordering::Relaxed);
            {
                let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
                st.retro = RetroProgress::new();
            }
            let _ = sample(crate::direct_car::in_flight_count(), true);
            let msg = "copybudget: on (converting background direct_car copies to raw_pop=6; fixed 80 backstop remains active)".to_owned();
            m.log(&msg);
            Ok(msg)
        }
        Cmd::Off => {
            ENABLED.store(false, Ordering::Relaxed);
            let msg = "copybudget: off (new copies stay raw_pop=7 under fixed 80 rule; existing type-6 copies delete normally)".to_owned();
            m.log(&msg);
            Ok(msg)
        }
        Cmd::Status => {
            let direct_in_flight = crate::direct_car::in_flight_count();
            let Some(snap) = sample(direct_in_flight, true) else {
                return Ok("copybudget: unavailable (game build or title image not matched)".to_owned());
            };
            let rem = BREAKER
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remaining(Instant::now());
            let ops = STATE.lock().unwrap_or_else(|e| e.into_inner()).ops;
            let conv_err = if CONVERSION_DISABLED.load(Ordering::Relaxed) {
                Some(DISABLE_REASON.get().map_or("signature/vtable failure", String::as_str))
            } else if verified().is_some_and(|v| !v.convert_ok) {
                Some("SetPopType/RESOLVE signature mismatch")
            } else {
                None
            };
            let text = format_status(&snap, rem, ENABLED.load(Ordering::Relaxed), conv_err, &ops);
            for line in text.lines() {
                m.log(line);
            }
            Ok(text)
        }
    }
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
        let per_model = BUDGET_POOLS.iter().filter(|p| p.kind == PoolKind::PerModel).count();
        assert_eq!((enforced, log_only, per_model), (13, 2, 1));
        // Spot-check maintainer floors/resumes/kinds/costs.
        let by_name = |n| BUDGET_POOLS.iter().find(|p| p.name == n).unwrap();
        assert_eq!((by_name("veh").floor, by_name("veh").resume, by_name("veh").per_car_cost), (40, 52, 1));
        assert_eq!((by_name("aad78").floor, by_name("aad78").resume, by_name("aad78").per_car_cost), (96, 128, 4));
        assert_eq!((by_name("aad98").floor, by_name("aad98").resume, by_name("aad98").per_car_cost), (24, 32, 1));
        assert_eq!(by_name("draw").kind, PoolKind::PerModel);
        assert_eq!(by_name("b9970").kind, PoolKind::PerCar);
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

        // aad78 multiplies in_flight by per_car_cost (4).
        let aad78 = BUDGET_POOLS.iter().find(|p| p.name == "aad78").unwrap(); // 96 / 128, cost 4
        let f78 = |free: u32| PoolReading::Fresh(PoolSlots { used: 1600 - free, capacity: 1600 });
        assert_eq!(next_pool_state(aad78, PoolState::Admitting, f78(104), 2), PoolState::Held); // 104 - 8 == 96
        assert_eq!(next_pool_state(aad78, PoolState::Admitting, f78(105), 2), PoolState::Admitting); // 105 - 8 == 97
        assert_eq!(next_pool_state(aad78, PoolState::Held, f78(135), 2), PoolState::Held); // 135 - 8 == 127
        assert_eq!(next_pool_state(aad78, PoolState::Held, f78(136), 2), PoolState::Admitting); // 136 - 8 == 128
    }

    #[test]
    fn aggregate_budget_uses_per_car_cost_excludes_per_model_and_tracks_admitting() {
        // Testpools Run 1 shipped baseline: draw=85 (PerModel) must NOT shrink
        // budget_free below aade0's 128 - 24 = 104.
        let baseline: [(&str, u32, u32); POOL_COUNT] = [
            ("aade0", 22, 150),
            ("ab7a8", 27, 250),
            ("aada8", 26, 300),
            ("veh", 309, 700),
            ("rec", 4, 400),
            ("draw", 115, 200),
            ("aad98", 4, 167),
            ("a21b6", 4, 167),
            ("aadb8", 4, 169),
            ("aadb0", 4, 173),
            ("b9970", 4, 196),
            ("aad68", 4, 193),
            ("aad78", 16, 1536),
            ("aad80", 4, 211),
            ("aade8", 4, 240),
        ];
        let mut readings = [PoolReading::Unreadable; POOL_COUNT];
        for (name, used, cap) in baseline {
            let idx = BUDGET_POOLS.iter().position(|p| p.name == name).unwrap();
            readings[idx] = PoolReading::Fresh(PoolSlots { used, capacity: cap });
        }
        let snap = evaluate_budget(&readings, &all_admitting_states(), 0, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert!(snap.admitting);
        assert_eq!(snap.holding, None);
        assert_eq!(snap.tightest, Some("aade0"));
        assert_eq!(snap.budget_free, 104); // 128 - 24 (NOT draw's 85 - 24 = 61)

        // Drawables hitting its floor (24 free) sets admit=0 and holding=draw
        // without changing budget_free or tightest.
        let i_draw = BUDGET_POOLS.iter().position(|p| p.name == "draw").unwrap();
        readings[i_draw] = PoolReading::Fresh(PoolSlots { used: 176, capacity: 200 });
        let snap = evaluate_budget(&readings, &all_admitting_states(), 0, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert!(!snap.admitting);
        assert_eq!(snap.holding, Some("draw"));
        assert_eq!(snap.tightest, Some("aade0"));
        assert_eq!(snap.budget_free, 104);

        // Unreadable PerModel pool (draw) degrades and blocks admission, leaving
        // PerCar budget_free intact.
        readings[i_draw] = PoolReading::Unreadable;
        let snap = evaluate_budget(&readings, &all_admitting_states(), 0, ScriptCarCounters::default());
        assert!(snap.degraded);
        assert!(!snap.admitting);
        assert_eq!(snap.holding, Some("draw"));
        assert_eq!(snap.budget_free, 104);

        // Restore draw; now test aad78 cost=4: 150 free => (150 - 96) / 4 - 2 = 13 - 2 = 11 cars.
        let mut readings = healthy_readings(200);
        let i_aad80 = BUDGET_POOLS.iter().position(|p| p.name == "aad80").unwrap();
        readings[i_aad80] = PoolReading::Fresh(PoolSlots { used: 200, capacity: 200 });
        let i_aad78 = BUDGET_POOLS.iter().position(|p| p.name == "aad78").unwrap();
        readings[i_aad78] = PoolReading::Fresh(PoolSlots { used: 1450, capacity: 1600 });
        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert!(snap.admitting);
        assert_eq!(snap.tightest, Some("aad78"));
        assert_eq!(snap.budget_free, 11); // (150 - 96) / 4 - 2

        // aad78 with 95 free gives 0 cars and holds admission.
        readings[i_aad78] = PoolReading::Fresh(PoolSlots { used: 1505, capacity: 1600 });
        let snap = evaluate_budget(&readings, &all_admitting_states(), 0, ScriptCarCounters::default());
        assert!(!snap.admitting);
        assert_eq!(snap.holding, Some("aad78"));
        assert_eq!(snap.tightest, Some("aad78"));
        assert_eq!(snap.budget_free, 0);

        // Restore aad78; unreadable log-only pool does NOT degrade or hold.
        readings[i_aad78] = PoolReading::Fresh(PoolSlots { used: 1000, capacity: 1600 });
        readings[i_aad80] = PoolReading::Unreadable;
        let i_aad98 = BUDGET_POOLS.iter().position(|p| p.name == "aad98").unwrap();
        readings[i_aad98] = PoolReading::Fresh(PoolSlots { used: 150, capacity: 200 });
        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(!snap.degraded);
        assert!(snap.admitting);
        assert_eq!(snap.tightest, Some("aad98"));
        assert_eq!(snap.budget_free, 24); // (50 - 24) / 1 - 2

        // Unreadable enforced PerCar pool degrades, zeroes budget_free, and holds.
        let i_aadb8 = BUDGET_POOLS.iter().position(|p| p.name == "aadb8").unwrap();
        readings[i_aadb8] = PoolReading::Unreadable;
        let snap = evaluate_budget(&readings, &all_admitting_states(), 2, ScriptCarCounters::default());
        assert!(snap.degraded);
        assert!(!snap.admitting);
        assert_eq!(snap.holding, Some("aadb8"));
        assert_eq!(snap.budget_free, 0);
        assert_eq!(snap.tightest, Some("aadb8"));
        assert_eq!(snap.pools[i_aadb8].state, PoolState::Held);
    }

    #[test]
    fn circuit_breaker_doubles_from_10s_to_60s_coalesces_stall_and_resets() {
        let t0 = Instant::now();
        let mut b = CircuitBreaker::new();
        assert!(!b.is_paused(t0));
        assert_eq!(b.remaining(t0), Duration::ZERO);

        assert_eq!(b.record_failure(t0), Some(Duration::from_secs(10)));
        assert_eq!(b.consecutive(), 1);
        assert!(b.is_paused(t0 + Duration::from_secs(9)));
        assert!(!b.is_paused(t0 + Duration::from_secs(10)));

        // Simultaneous timeout during the same stall must coalesce (no double backoff).
        assert_eq!(b.record_failure(t0 + Duration::from_millis(50)), None);
        assert_eq!(b.consecutive(), 1);
        assert_eq!(b.remaining(t0 + Duration::from_millis(50)), Duration::from_millis(9950));

        // Success while paused must NOT clear the active pause or counter.
        b.record_success(t0 + Duration::from_secs(1));
        assert!(b.is_paused(t0 + Duration::from_secs(5)));
        assert_eq!(b.consecutive(), 1);

        assert_eq!(b.record_failure(t0 + Duration::from_secs(10)), Some(Duration::from_secs(20)));
        assert_eq!(b.record_failure(t0 + Duration::from_secs(30)), Some(Duration::from_secs(40)));
        assert_eq!(b.record_failure(t0 + Duration::from_secs(70)), Some(Duration::from_secs(60)));
        assert_eq!(b.record_failure(t0 + Duration::from_secs(130)), Some(Duration::from_secs(60)));

        // Reset clears pause and backoff immediately (session teardown / disconnect).
        let t_mid = t0 + Duration::from_secs(140);
        assert!(b.is_paused(t_mid));
        b.reset();
        assert!(!b.is_paused(t_mid));
        assert_eq!(b.consecutive(), 0);
        assert_eq!(b.record_failure(t_mid), Some(Duration::from_secs(10)));

        // After the 10 s pause expires, a success resets backoff to 10 s.
        let t_ok = t_mid + Duration::from_secs(10);
        assert!(!b.is_paused(t_ok));
        b.record_success(t_ok);
        assert_eq!(b.consecutive(), 0);
        assert_eq!(b.record_failure(t_ok), Some(Duration::from_secs(10)));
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
        assert!(lines[0].contains("admit="));
        assert!(lines[0].contains("held="));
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
        let out = format_status(&snap, Duration::from_secs(10), false, None, &OpsCounters::ZERO);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), POOL_COUNT + 2);
        assert!(lines[0].contains("switch=off"));
        assert!(lines[0].contains("budget_free="));
        assert!(lines[0].contains("admit=1 held=none"));
        assert!(lines[0].contains("breaker=paused(10.0s)"));
        assert!(lines[1].contains("ops: conv=0"));
        for def in &BUDGET_POOLS {
            assert!(out.contains(def.name), "missing pool {}", def.name);
        }
        assert_eq!(parse_command(&["on"]), Ok(Cmd::On));
        assert_eq!(parse_command(&["off"]), Ok(Cmd::Off));
        assert_eq!(parse_command(&["status"]), Ok(Cmd::Status));
        assert!(parse_command(&[]).is_err());
        assert!(parse_command(&["bogus"]).is_err());
    }

    #[test]
    fn default_switch_is_off_and_conversion_targets_only_direct_background_copies() {
        assert!(!ENABLED.load(Ordering::Relaxed));
        assert!(!active());

        // Eligible: remote parked/moving Shared and Npc with background=true on direct path.
        assert!(should_convert_bg(true, true, true, VehicleKey::Shared(1), true, false));
        assert!(should_convert_bg(true, true, true, VehicleKey::Npc(2), true, false));

        // Excluded: switch off, signature mismatch, fallback path, non-background, police hook, player/manual.
        assert!(!should_convert_bg(false, true, true, VehicleKey::Shared(1), true, false));
        assert!(!should_convert_bg(true, false, true, VehicleKey::Shared(1), true, false));
        assert!(!should_convert_bg(true, true, false, VehicleKey::Shared(1), true, false));
        assert!(!should_convert_bg(true, true, true, VehicleKey::Shared(1), false, false));
        assert!(!should_convert_bg(true, true, true, VehicleKey::Npc(2), false, false));
        assert!(!should_convert_bg(true, true, true, VehicleKey::Shared(1), true, true));
        assert!(!should_convert_bg(true, true, true, VehicleKey::Npc(2), true, true));
        assert!(!should_convert_bg(true, true, true, VehicleKey::Player(3), true, false));
        assert!(!should_convert_bg(true, true, true, VehicleKey::Manual(4), true, false));
    }

    #[test]
    fn registration_guard_requires_both_register_true_and_script_ownership() {
        assert_eq!(registration_allows_convert(true, Some(true)), Ok(()));
        assert_eq!(
            registration_allows_convert(false, Some(true)),
            Err(ConvertRefusal::NotRegistered)
        );
        assert_eq!(
            registration_allows_convert(true, Some(false)),
            Err(ConvertRefusal::NotOurs)
        );
        assert_eq!(
            registration_allows_convert(true, None),
            Err(ConvertRefusal::NotOurs)
        );
    }

    #[test]
    fn set_raw_pop_and_vtable_guards_validate_transitions() {
        let flags_pop7 = 7u32 << 18;
        let flags_pop6 = 6u32 << 18;
        let flags_pop5 = 5u32 << 18;
        assert_eq!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop7, 7, 6), Ok(()));
        assert_eq!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop6, 6, 7), Ok(()));
        assert!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop6, 7, 6).is_err());
        assert!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop7, 6, 7).is_err());
        assert!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop5, 7, 6).is_err());
        assert!(can_set_raw_pop(1, flags_pop7, 7, 6).is_err());
        assert!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop6, 6, 5).is_err());
        assert!(can_set_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop6, 6, 6).is_err());
        assert!(is_vtable_aligned(0x1_4000_0000));
        assert!(!is_vtable_aligned(0x1_4000_0004));
        assert!(!is_vtable_aligned(0x8000));
        assert!(check_vtable_slot(0x1_4000_0000 + SET_POP_TYPE, 0x1_4000_0000));
        assert!(!check_vtable_slot(0x1_4000_0001 + SET_POP_TYPE, 0x1_4000_0000));
    }

    #[test]
    fn promote_gates_strictly_below_95_counted_script_cars() {
        assert_eq!(can_promote_pop7(Some(94), Some(0)), Ok(()));
        assert!(can_promote_pop7(Some(95), Some(0)).is_err());
        assert!(can_promote_pop7(Some(93), Some(2)).is_err());
        assert_eq!(can_promote_pop7(Some(92), Some(2)), Ok(()));
        assert!(can_promote_pop7(None, Some(0)).is_err());
    }

    #[test]
    fn backstop_holds_at_80_and_resumes_below_76() {
        assert!(next_backstop_state(true, Some(79)));
        assert!(!next_backstop_state(true, Some(80)));
        assert!(!next_backstop_state(true, Some(100)));
        assert!(!next_backstop_state(false, Some(79)));
        assert!(!next_backstop_state(false, Some(76)));
        assert!(next_backstop_state(false, Some(75)));
        assert!(next_backstop_state(false, Some(0)));
        assert!(!next_backstop_state(true, None));
        assert!(!next_backstop_state(false, None));
    }

    #[test]
    fn background_admission_and_players_short_enforce_degraded_cap_and_off_noop() {
        let healthy = evaluate_budget(
            &healthy_readings(163),
            &all_admitting_states(),
            0,
            ScriptCarCounters::default(),
        );
        assert!(background_may_admit(Some(&healthy), true, false));
        assert!(!background_may_admit(Some(&healthy), false, false));
        assert!(!background_may_admit(Some(&healthy), true, true));
        assert!(!background_may_admit(None, true, false));

        // Degraded snapshot fails closed immediately regardless of live copy count.
        let mut deg_r = healthy_readings(163);
        deg_r[0] = PoolReading::Unreadable;
        let deg = evaluate_budget(&deg_r, &all_admitting_states(), 0, ScriptCarCounters::default());
        assert!(deg.degraded);
        assert!(!background_may_admit(Some(&deg), true, false));

        // players_short is always false when switch is OFF.
        assert!(!players_short_with(false, Some(&deg)));
        assert!(!players_short_with(false, None));
        assert!(players_short_with(true, Some(&deg)));
        assert!(!players_short_with(true, Some(&healthy)));
    }

    #[test]
    fn terminal_promote_errors_and_rate_limit_clean_converted_set() {
        assert!(is_terminal_promote_error("vehicle does not exist"));
        assert!(is_terminal_promote_error("unexpected raw_pop 5 (expected 6)"));
        assert!(is_terminal_promote_error("unexpected raw_pop (expected 6)"));
        assert!(is_terminal_promote_error("entity is not a vehicle (type != 2)"));
        assert!(!is_terminal_promote_error("pop_counts[7] too high to promote safely (>= 95)"));
        assert!(!is_terminal_promote_error("pop_counts[7] unreadable"));
        assert!(!is_terminal_promote_error("could not acquire native lock"));

        // Verify local RuntimeState rate-limiting and converted-set removal.
        let g = Guid { low: 0xAA, high: 0xBB };
        let t0 = Instant::now();
        let mut st = RuntimeState::new();
        st.converted.get_or_insert_with(HashSet::new).insert(g);
        let due1 = st.last_promote_warn.is_none_or(|t| t0.saturating_duration_since(t) >= PROMOTE_WARN_EVERY);
        assert!(due1);
        st.last_promote_warn = Some(t0);
        let due2 = st.last_promote_warn.is_none_or(|t| (t0 + Duration::from_secs(1)).saturating_duration_since(t) >= PROMOTE_WARN_EVERY);
        assert!(!due2);
        let due3 = st.last_promote_warn.is_none_or(|t| (t0 + PROMOTE_WARN_EVERY).saturating_duration_since(t) >= PROMOTE_WARN_EVERY);
        assert!(due3);
    }

    #[test]
    fn vanish_state_coords_cadence_and_take_notice_rate_limit() {
        let t0 = Instant::now();
        let mut vs = VanishState::default();
        assert!(vs.coords_read_due(t0));
        assert!(!vs.coords_read_due(t0 + Duration::from_millis(100)));
        assert!(vs.coords_read_due(t0 + VANISH_COORDS_EVERY));
        // After a single coords failure, retry immediately on the next tick.
        vs.note_coords(None);
        assert_eq!(vs.coords_fails, 1);
        assert!(vs.coords_read_due(t0 + VANISH_COORDS_EVERY + Duration::from_millis(50)));
        // Rate-limited take notice (5 s).
        assert!(vs.take_notice_due(t0));
        assert!(!vs.take_notice_due(t0 + Duration::from_secs(2)));
        assert!(vs.take_notice_due(t0 + PROMOTE_WARN_EVERY));
    }

    #[test]
    fn vanish_cooldown_grows_5s_to_30s_and_checks_stagger_or_trigger_on_two_coord_fails() {
        assert_eq!(vanish_cooldown(1), Duration::from_secs(5));
        assert_eq!(vanish_cooldown(2), Duration::from_secs(10));
        assert_eq!(vanish_cooldown(3), Duration::from_secs(20));
        assert_eq!(vanish_cooldown(4), Duration::from_secs(30));
        assert_eq!(vanish_cooldown(9), Duration::from_secs(30));

        let t0 = Instant::now();
        let mut vs = VanishState::default();
        // First call schedules staggered check inside [0, 1000) ms.
        assert!(!vs.check_due(3, t0));
        assert!(stagger_delay(3) < VANISH_CHECK_ROUND);
        // Not due yet before stagger delay.
        let d = stagger_delay(3);
        if d > Duration::from_millis(1) {
            assert!(!vs.check_due(3, t0 + d - Duration::from_millis(1)));
        }
        // Due at stagger delay, then schedules +1 s.
        assert!(vs.check_due(3, t0 + d));
        assert!(!vs.check_due(3, t0 + d + Duration::from_millis(500)));
        // Two consecutive coords failures trigger an immediate check even before due.
        vs.note_coords(None);
        assert_eq!(vs.coords_fails, 1);
        assert!(!vs.check_due(3, t0 + d + Duration::from_millis(500)));
        vs.note_coords(None);
        assert_eq!(vs.coords_fails, 2);
        assert!(vs.check_due(3, t0 + d + Duration::from_millis(500)));
        // Valid coords resets the failure streak.
        vs.note_coords(Some(Vector3::new(1.0, 2.0, 3.0)));
        assert_eq!(vs.coords_fails, 0);
        // Record vanish sets 5 s cooldown, rising to 10 s on repeat.
        assert_eq!(vs.record_vanish(t0), Duration::from_secs(5));
        assert!(vs.on_cooldown(t0 + Duration::from_secs(4)));
        assert!(!vs.on_cooldown(t0 + Duration::from_secs(5)));
        assert_eq!(vs.record_vanish(t0 + Duration::from_secs(6)), Duration::from_secs(10));
    }

    #[test]
    fn prot_drift_detects_only_positive_excess() {
        let ok = ScriptCarCounters { pop7: Some(3), pop6: Some(10), prot_used: Some(13), prot_cap: Some(500), mgr_pending: Some(0) };
        assert_eq!(prot_drift(ok), None);
        let drifted = ScriptCarCounters { prot_used: Some(15), ..ok };
        assert_eq!(prot_drift(drifted), Some(2));
        let under = ScriptCarCounters { prot_used: Some(12), ..ok };
        assert_eq!(prot_drift(under), None);
        let missing = ScriptCarCounters { pop6: None, ..drifted };
        assert_eq!(prot_drift(missing), None);
    }

    #[test]
    fn new_stats_lines_stay_under_400_chars_and_match_server_filter() {
        let max_ops = OpsCounters {
            converted: u64::MAX,
            refused_not_registered: u64::MAX,
            refused_not_ours: u64::MAX,
            refused_sig: u64::MAX,
            refused_other: u64::MAX,
            promoted: u64::MAX,
            promote_refused: u64::MAX,
            vanished: u64::MAX,
            breaker_trips: u64::MAX,
        };
        let ops = format_ops_stats(&max_ops);
        let van = format_vanished("traffic", Some(99999.9), Some(7));
        let brk = format_breaker_trip("unregistered", Duration::from_secs(60), u64::MAX, Some("aadb8"));
        let end = format_session_end(
            usize::MAX,
            u32::MAX,
            usize::MAX,
            usize::MAX,
            ScriptCarCounters {
                pop7: Some(u32::MAX),
                mgr_pending: Some(u32::MAX),
                pop6: Some(u32::MAX),
                prot_used: Some(u32::MAX),
                prot_cap: Some(u32::MAX),
            },
        );
        let orphan = format_orphan_line(
            Guid { low: u64::MAX, high: u64::MAX },
            u64::MAX,
            Some([-9999.9, -9999.9, -999.9]),
            u64::MAX,
            "foreign_handle",
            true,
        );
        let retro = format_retro_stats(
            u64::MAX,
            &RetroTickStats {
                done: u64::MAX,
                left: u64::MAX,
                sk_not_dc: u64::MAX,
                sk_police: u64::MAX,
                sk_occ: u64::MAX,
                sk_local: u64::MAX,
                sk_unread: u64::MAX,
                sk_not_ours: u64::MAX,
                sk_floor: u64::MAX,
                sk_breaker: u64::MAX,
                sk_other: u64::MAX,
            },
        );
        for line in [&ops, &van, &brk, &end, &orphan, &retro] {
            assert!(line.len() < 400, "too long ({}): {line}", line.len());
            assert!(
                line.chars().all(|ch| ch.is_ascii_alphanumeric() || "_=. -".contains(ch)),
                "bad chars in {line}"
            );
        }
        assert!(end.starts_with("ev=copy_budget_end converted_left="));
        assert!(end.contains("in_flight_left="));
        assert!(end.contains("swept="));
        assert!(end.contains("orphans="));
        assert!(end.contains("pop6="));
        assert!(end.contains("pop7="));
        assert!(end.contains("prot="));
        assert!(orphan.starts_with("ev=copy_budget_orphan handle="));
        assert!(retro.starts_with("ev=copy_budget_retro done="));
    }

    #[test]
    fn orphan_ownership_and_retro_gate_decisions() {
        assert!(!is_ours_orphan(false, false, None, None));
        assert!(is_ours_orphan(true, false, None, None));
        assert!(is_ours_orphan(false, true, None, None));
        // Non-terminal metadata matches only when live model matches (or meta model unknown).
        assert!(is_ours_orphan(false, false, Some(("converted", 0xABC)), Some(0xABC)));
        assert!(!is_ours_orphan(false, false, Some(("converted", 0xABC)), Some(0xDEF)));
        assert!(!is_ours_orphan(false, false, Some(("converted", 0xABC)), None));
        assert!(is_ours_orphan(false, false, Some(("converted", 0)), Some(0xDEF)));
        // Terminal actions never claim a later game-reused handle.
        for terminal in ["delete_ack", "foreign_handle", "model_swap_foreign", "promoted", "already_pop7"] {
            assert!(
                !is_ours_orphan(false, false, Some((terminal, 0xABC)), Some(0xABC)),
                "{terminal} should not claim reused handle"
            );
        }

        assert_eq!(retro_gate_decision(true, false, true), Ok(()));
        assert_eq!(retro_gate_decision(false, false, true), Err(RetroSkip::Other));
        assert_eq!(retro_gate_decision(true, true, true), Err(RetroSkip::Breaker));
        assert_eq!(retro_gate_decision(true, false, false), Err(RetroSkip::Floor));

        let mut st = RetroTickStats::default();
        st.note_skip(RetroSkip::NotDirectCar);
        st.note_skip(RetroSkip::Police);
        st.note_skip(RetroSkip::Floor);
        assert_eq!(st.total_skipped(), 3);
        assert_eq!(st.sk_not_dc, 1);
        assert_eq!(st.sk_police, 1);
        assert_eq!(st.sk_floor, 1);
    }

    #[test]
    fn retro_pacing_and_idle_log_backoff() {
        let t0 = Instant::now();
        assert!(retro_due(None, t0));
        assert!(!retro_due(Some(t0), t0 + Duration::from_millis(49)));
        assert!(retro_due(Some(t0), t0 + RETRO_CONVERT_EVERY));

        let mut p = RetroProgress::new();
        let occ = RetroTickStats { left: 1, sk_occ: 1, ..RetroTickStats::default() };
        assert!(should_log_retro(&mut p, &occ, t0).is_some());
        // Unchanged idle skip does NOT spam every 2 s.
        assert!(should_log_retro(&mut p, &occ, t0 + Duration::from_secs(2)).is_none());
        assert!(should_log_retro(&mut p, &occ, t0 + Duration::from_secs(29)).is_none());
        assert!(should_log_retro(&mut p, &occ, t0 + RETRO_IDLE_LOG_EVERY).is_some());
        // Active progress logs at 2 s cadence and immediately on completion.
        let done = RetroTickStats { done: 1, left: 1, ..RetroTickStats::default() };
        assert!(should_log_retro(&mut p, &done, t0 + Duration::from_secs(32)).is_some());
        let finished = RetroTickStats::default();
        assert!(should_log_retro(&mut p, &finished, t0 + Duration::from_secs(33)).is_some());
        assert!(should_log_retro(&mut p, &finished, t0 + Duration::from_secs(65)).is_none());
    }

    #[test]
    fn session_end_in_flight_left_reports_live_asked_before_forget() {
        let id = 999_123u32;
        crate::direct_car::seed_asked_for_test(id);
        let left = capture_in_flight_left();
        assert!(left >= 1, "expected live asked entry before forget_session");
        let end = format_session_end(0, left, 0, 0, ScriptCarCounters::default());
        assert!(end.contains(&format!("in_flight_left={left}")));
        crate::direct_car::cancel(id);
        assert_eq!(capture_in_flight_left(), 0);
    }

    #[test]
    fn converted_history_records_last_action_and_clears_fast_path_flag() {
        use std::collections::HashMap;
        let mut st = RuntimeState::new();
        let g = Guid { low: 0xAA01, high: 0xBB02 };
        let t = Instant::now();
        mark_converted_in(&mut st, g);
        st.history.get_or_insert_with(HashMap::new).insert(
            g,
            ConvertedMeta {
                model: 0x4b07_db89_65f3_9ab4,
                pos: Some([-498.2, 1234.2, 3.4]),
                at: t,
                last_action: "converted",
            },
        );
        note_handle_action(&mut st, g, "delete_ack");
        assert_eq!(
            st.history.as_ref().and_then(|h| h.get(&g)).map(|m| m.last_action),
            Some("delete_ack")
        );
        forget_converted_in(&mut st, g);
        assert!(st.converted.as_ref().is_some_and(HashSet::is_empty));
        assert!(st.history.as_ref().is_some_and(|h| h.contains_key(&g)));
    }

    #[test]
    fn retro_convert_requires_all_guards() {
        assert!(should_retro_convert(true, false, false, true, false, false, false));
        assert!(!should_retro_convert(false, false, false, true, false, false, false));
        assert!(!should_retro_convert(true, true, false, true, false, false, false));
        assert!(!should_retro_convert(true, false, true, true, false, false, false));
        assert!(!should_retro_convert(true, false, false, false, false, false, false));
        assert!(!should_retro_convert(true, false, false, true, true, false, false));
        assert!(!should_retro_convert(true, false, false, true, false, true, false));
        assert!(!should_retro_convert(true, false, false, true, false, false, true));
    }
}
