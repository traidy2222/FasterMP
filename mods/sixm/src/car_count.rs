//! Developer diagnostic for the game's 100 script-vehicle counter (`title+0xA4ACA50`).
//!
//! Default off: nothing runs and no memory or game state is touched unless the
//! `carcount` console command is invoked. Does not patch the `0x65` compare,
//! does not write any counter directly, and never modifies normal copy creation.
//!
//! Build 1.0.2.1 findings re-verified against the executable:
//! - `title+0xA4ACA34` (`0xA4A82D0 + 0x4764`) is `u32 pop_counts[11]`, indexed
//!   by `raw_pop = (entity+0xE8 >> 18) & 0xF`.
//! - `title+0xA4ACA4C` is `pop_counts[6]` (script enum 7).
//! - `title+0xA4ACA50` is `pop_counts[7]` (script enum 8, checked against `0x65`
//!   at `title+0x1642A88`).
//! - `title+0xA4AC190` is the protected list header (cap `+0x00` = 500, count `+0x04`).
//! - `title+0xABBE8C8` is the vehicle pool pointer (also copied to `POOLS[2]`
//!   at `title+0xABBE7D0` by `title+0x1D32DE9`).
//! - Vehicle vtable `+0x310` (`title+0xCB6F80`, `extern "system" fn(veh, new_pop)`)
//!   moves a vehicle from `old_pop` to `new_pop`, preserving bits 22..25 and
//!   leaving `0xA4AC190` membership unchanged when both are in `{6, 7}`.
//!   Note: `0xCB6FAD` uses `movsxd rsi, edx` without masking `0xF`, so only pass `6`.

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, Vector3, game, script};

use crate::{direct_car, pool, story, world};

// Exact build identity (matches paint_factory.rs for 1.0.2.1).
const PE_TIMESTAMP: u32 = 0x6AF7_83D4;
const PE_SIZE_OF_IMAGE: u32 = 0x0B06_D000;

// Counter array and protected list globals.
const POP_COUNT_6: usize = 0x0A4A_CA4C;
const POP_COUNT_7: usize = 0x0A4A_CA50;
const CREATION_MANAGER: usize = 0x0A92_2F10;
const PROTECTED_LIST: usize = 0x0A4A_C190;
const VEHICLE_POOL_GLOBAL: usize = 0x0ABB_E8C8;
const VEHICLE_POOL_ELEM_SIZE: u32 = 0x100;
const VEHICLE_POOL_MAX_CAP: u32 = 4096;
const RECORD_POOL_GLOBAL: usize = 0x07BC_4FD8;
const RECORD_POOL_ELEM_SIZE: u32 = 0x78;
const RECORD_POOL_EMPTY: u32 = 0x1FFFE;
const RECORD_POOL_MASK: u32 = 0x1FFFF;
// Three component pools that track every mod-created car 1:1 (verified build 1.0.2.1).
// All three trap with `int3` when free_head == 0x1FFFE.
const POOL_AADE0_GLOBAL: usize = 0x099A_ADE0;
const POOL_AADE0_ELEM_SIZE: u32 = 0xA00;
const POOL_AB7A8_GLOBAL: usize = 0x099A_B7A8;
const POOL_AB7A8_ELEM_SIZE: u32 = 0x1E0;
const POOL_AADA8_GLOBAL: usize = 0x099A_ADA8;
const POOL_AADA8_ELEM_SIZE: u32 = 0x560;

// Verified code addresses and bytes.
const SET_POP_TYPE: usize = 0x00CB_6F80;
const VTABLE_SET_POP_TYPE_OFFSET: usize = 0x310;
const SET_POP_TYPE_BYTES: [u8; 16] = [
    0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20, 0x8B, 0x81, 0xE8, 0x00, 0x00, 0x00, 0x41, 0xB8, 0x12,
];
const SET_POP_TYPE_LEA: (usize, [u8; 7]) = (
    0x00CB_6FA6,
    [0x4C, 0x8D, 0x15, 0x23, 0x13, 0x7F, 0x09],
);
const SET_POP_TYPE_DEC: (usize, [u8; 9]) = (
    0x00CB_6FB9,
    [0xF0, 0x43, 0xFF, 0x8C, 0x82, 0x64, 0x47, 0x00, 0x00],
);
const SET_POP_TYPE_INC: (usize, [u8; 9]) = (
    0x00CB_6FFB,
    [0xF0, 0x41, 0xFF, 0x84, 0xB2, 0x64, 0x47, 0x00, 0x00],
);
const LIMIT_CHECK: (usize, [u8; 15]) = (
    0x0164_2A80,
    [0x8B, 0x05, 0xCA, 0x9F, 0xE6, 0x08, 0x01, 0xC8, 0x83, 0xF8, 0x65, 0x0F, 0x92, 0xC0, 0xC3],
);
const LIMIT_CHECK_MGR: (usize, [u8; 10]) = (
    0x0164_2A70,
    [0x48, 0x8B, 0x05, 0x99, 0x04, 0x2E, 0x09, 0x03, 0x48, 0x64],
);
const VEH_POOL_STORE: (usize, [u8; 7]) = (
    0x024D_E331,
    [0x48, 0x89, 0x3D, 0x90, 0x05, 0x6E, 0x08],
);
const VEH_POOL_SIZE_IMM: (usize, [u8; 6]) = (
    0x024D_E31E,
    [0x41, 0xB8, 0x00, 0x01, 0x00, 0x00],
);
const VEH_POOL_COPY_SRC: (usize, [u8; 7]) = (
    0x01D3_2DE9,
    [0x48, 0x8B, 0x05, 0xD8, 0xBA, 0xE8, 0x08],
);
const VEH_POOL_COPY_DST: (usize, [u8; 7]) = (
    0x01D3_2DFC,
    [0x48, 0x89, 0x05, 0xCD, 0xB9, 0xE8, 0x08],
);
const PROT_LIST_INIT: (usize, [u8; 7]) = (
    0x05EC_C183,
    [0x48, 0x89, 0x05, 0x06, 0x00, 0x5E, 0x04],
);
const PROT_LIST_LEA: (usize, [u8; 7]) = (
    0x00CB_7096,
    [0x48, 0x8D, 0x0D, 0xF3, 0x50, 0x7F, 0x09],
);
const RECORD_POOL_LEA: (usize, [u8; 7]) = (
    0x00CB_594D,
    [0x48, 0x8B, 0x0D, 0x84, 0xF6, 0xF0, 0x06],
);
const RECORD_POOL_INC: (usize, [u8; 4]) = (0x00CB_599A, [0xF0, 0xFF, 0x41, 0x10]);
const RECORD_POOL_SIZE_IMM: (usize, [u8; 6]) = (
    0x05B4_9FC4,
    [0x41, 0xB8, 0x78, 0x00, 0x00, 0x00],
);
const P_AADE0_HASH: (usize, [u8; 6]) = (0x05B0_817D, [0x41, 0xB8, 0xCF, 0xB4, 0xC9, 0x69]);
const P_AADE0_SIZE: (usize, [u8; 6]) = (0x05B0_81C4, [0x41, 0xB8, 0x00, 0x0A, 0x00, 0x00]);
const P_AADE0_STORE: (usize, [u8; 7]) = (0x05B0_81DC, [0x48, 0x89, 0x3D, 0xFD, 0x2B, 0xEA, 0x03]);
const P_AADE0_TRAP: (usize, [u8; 1]) = (0x0142_1821, [0xCC]);
const P_AB7A8_HASH: (usize, [u8; 6]) = (0x05B1_153D, [0x41, 0xB8, 0xB9, 0x1A, 0x3C, 0x34]);
const P_AB7A8_SIZE: (usize, [u8; 6]) = (0x05B1_1584, [0x41, 0xB8, 0xE0, 0x01, 0x00, 0x00]);
const P_AB7A8_STORE: (usize, [u8; 7]) = (0x05B1_159C, [0x48, 0x89, 0x3D, 0x05, 0xA2, 0xE9, 0x03]);
const P_AB7A8_TRAP: (usize, [u8; 1]) = (0x011C_3EC8, [0xCC]);
const P_AADA8_HASH: (usize, [u8; 6]) = (0x05B0_841D, [0x41, 0xB8, 0x3C, 0xBC, 0xAF, 0x15]);
const P_AADA8_SIZE: (usize, [u8; 6]) = (0x05B0_8464, [0x41, 0xB8, 0x60, 0x05, 0x00, 0x00]);
const P_AADA8_STORE: (usize, [u8; 7]) = (0x05B0_847C, [0x48, 0x89, 0x3D, 0x25, 0x29, 0xEA, 0x03]);
const P_AADA8_TRAP: (usize, [u8; 1]) = (0x0133_0144, [0xCC]);
const RESOLVE: (usize, [u8; 8]) = (
    0x00D3_5050,
    [0x56, 0x48, 0x83, 0xEC, 0x20, 0xE8, 0x76, 0x22],
);

// Entity layout.
const ENTITY_TYPE_OFFSET: usize = 0x30;
const ENTITY_TYPE_VEHICLE: u8 = 2;
const ENTITY_POP_FLAGS_OFFSET: usize = 0xE8;
const EXPECTED_RAW_POP: u32 = 7;
const TARGET_RAW_POP: u32 = 6;

// Diagnostic limits.
const STRESS_MAX: u32 = 130;
/// Matches `puppets.rs` background budget (`DIRECT_IN_FLIGHT - 1`).
const MAX_IN_FLIGHT: usize = 2;
const SUBMIT_SPACING: Duration = Duration::from_millis(150);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const ONE_OBSERVE_FOR: Duration = Duration::from_secs(60);
const DELETE_WATCH_FOR: Duration = Duration::from_secs(5);
/// Matches `title+0xBF970`'s ambient floor `max(cap, 40) - 40`.
const VEHICLE_POOL_MIN_FREE: u32 = 40;
/// Above `drawable_health.rs`'s background hold of 20 free.
const DRAWABLES_MIN_FREE: u32 = 24;
/// Above `direct_car::register`'s 16-free floor so new cars stay registered.
const RECORD_POOL_MIN_FREE: u32 = 24;
/// Safety floor for the three component pools (`0x99AADE0`, `0x99AB7A8`, `0x99AADA8`).
/// All three trap with `int3` at 0 free.
const COMPONENT_POOL_MIN_FREE: u32 = 24;
const MODEL_LOAD_TIMEOUT: Duration = Duration::from_secs(10);

// 24 distinct ordinary road car models from apps/sixm-server/resources/peds/vehicles.txt
// (Kerosene, github.com/ACDevkit/Kerosene, MIT licence).
const TRAFFIC_MODELS: &[(&str, u64)] = &[
    ("tulip", 0x3d45_e1e6_9ec0_9232),
    ("tulip2", 0x606b_3275_2096_2239),
    ("buccaneer", 0x5e9e_7a5f_19dc_7a1a),
    ("chino", 0x6b51_dde7_9631_8472),
    ("dominator", 0x01a1_ae9a_b238_0f78),
    ("ruiner", 0xfd75_43f3_1248_ca3a),
    ("stallion", 0x48ae_8b3a_d2bc_f538),
    ("akane", 0x81c1_7fd1_616d_25f4),
    ("animus", 0xda58_f0e6_efc4_0711),
    ("asterope2", 0x3e06_c578_06fd_ecd2),
    ("blista2", 0x2c2a_ed8c_dc20_8c27),
    ("buffalo", 0x4a10_7770_fe63_d53a),
    ("cypher", 0x321b_763d_0586_6bad),
    ("emperor", 0x8db3_b5e2_06ea_ca67),
    ("futo", 0x4c40_15fe_b328_af2c),
    ("intruder", 0xf859_babf_ba96_80c7),
    ("penumbra", 0xf213_540d_1a44_a7f7),
    ("primo", 0x334a_71c4_c0f2_e29e),
    ("stanier", 0x7237_3068_d9e0_599e),
    ("sugoi", 0x370b_e17e_0b6b_7ed5),
    ("sultan", 0x17e4_7fd6_41c9_4862),
    ("willard", 0xb30f_87fe_30ca_5ac0),
    ("aleutian", 0x96ce_d66c_2114_14ed),
    ("baller2", 0xac66_da55_bed1_eb5f),
];
const GRID_COLUMNS: usize = 10;
const GRID_SPACING_X: f32 = 6.5;
const GRID_SPACING_Y: f32 = 8.5;
const GRID_START_AHEAD: f32 = 10.0;

#[repr(C, align(16))]
struct GuidWords([u64; 2]);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cmd {
    Status,
    One,
    OneNoReg,
    Stress { count: u32, cycle_models: bool },
    Clean,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PoolSlots {
    pub used: u32,
    pub capacity: u32,
}

impl PoolSlots {
    fn free(self) -> u32 {
        self.capacity.saturating_sub(self.used)
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct CountsSnapshot {
    pop7: Option<u32>,
    in_flight: Option<u32>,
    pop6: Option<u32>,
    prot_used: Option<u32>,
    prot_cap: Option<u32>,
    veh_pool: Option<PoolSlots>,
    drawables: Option<PoolSlots>,
    record_pool: Option<PoolSlots>,
    p_aade0: Option<PoolSlots>,
    p_ab7a8: Option<PoolSlots>,
    p_aada8: Option<PoolSlots>,
}

impl CountsSnapshot {
    fn fmt_line(self) -> String {
        let opt = |v: Option<u32>| v.map_or_else(|| "?".into(), |n| n.to_string());
        let prot = match (self.prot_used, self.prot_cap) {
            (Some(u), Some(c)) => format!("{u}/{c}"),
            _ => "?".into(),
        };
        let fmt_pool = |p: Option<PoolSlots>| {
            p.map_or_else(|| "?".into(), |s| format!("{}/{} (free {})", s.used, s.capacity, s.free()))
        };
        format!(
            "pop7={} in_flight={} pop6={} prot={} veh_pool={} drawables={} record_pool={} p_aade0={} p_ab7a8={} p_aada8={}",
            opt(self.pop7),
            opt(self.in_flight),
            opt(self.pop6),
            prot,
            fmt_pool(self.veh_pool),
            fmt_pool(self.drawables),
            fmt_pool(self.record_pool),
            fmt_pool(self.p_aade0),
            fmt_pool(self.p_ab7a8),
            fmt_pool(self.p_aada8),
        )
    }
}

/// Pure command parser.
pub(crate) fn parse_command<'a>(mut args: impl Iterator<Item = &'a str>) -> Result<Cmd, String> {
    let sub = args.next().unwrap_or("status");
    let extra = args.next();
    match sub {
        "status" if extra.is_none() => Ok(Cmd::Status),
        "one" if extra.is_none() => Ok(Cmd::One),
        "one_noreg" if extra.is_none() => Ok(Cmd::OneNoReg),
        "clean" if extra.is_none() => Ok(Cmd::Clean),
        "stress" => {
            let n_str = extra.ok_or("usage: carcount stress <1..=130> [models]")?;
            let cycle_models = match args.next() {
                None => false,
                Some("models") => true,
                Some(_) => return Err("usage: carcount stress <1..=130> [models]".into()),
            };
            if args.next().is_some() {
                return Err("usage: carcount stress <1..=130> [models]".into());
            }
            let n: u32 = n_str
                .parse()
                .map_err(|_| "carcount stress expects a whole number 1..=130".to_string())?;
            if n == 0 || n > STRESS_MAX {
                return Err(format!("carcount stress count must be 1..={STRESS_MAX}"));
            }
            Ok(Cmd::Stress {
                count: n,
                cycle_models,
            })
        }
        _ => Err("usage: carcount status | one | one_noreg | stress <1..=130> [models] | clean".into()),
    }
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

fn supported_build(base: usize) -> Result<(), String> {
    let mut mz = [0u8; 2];
    let mut off_buf = [0u8; 4];
    if !pool::copy(base, &mut mz) || !pool::copy(base + 0x3C, &mut off_buf) {
        return Err("title PE header unreadable".into());
    }
    let pe_off = u32::from_le_bytes(off_buf);
    if pe_off > 0x300 {
        return Err(format!("unexpected PE header offset 0x{pe_off:x}"));
    }
    let pe_at = base
        .checked_add(pe_off as usize)
        .ok_or("PE header address overflow")?;
    let mut pe = [0u8; 84];
    if !pool::copy(pe_at, &mut pe) {
        return Err("title PE header body unreadable".into());
    }
    if !pe_matches(&mz, &pe) {
        return Err("unsupported game build (expected 1.0.2.1 PE signature)".into());
    }
    Ok(())
}

/// Verifies every instruction sequence this diagnostic reads or calls.
fn verify_code_with(check: impl Fn(usize, &[u8]) -> bool) -> Result<(), String> {
    let required: &[(&str, usize, &[u8])] = &[
        ("SetPopType", SET_POP_TYPE, &SET_POP_TYPE_BYTES),
        ("SetPopType lea", SET_POP_TYPE_LEA.0, &SET_POP_TYPE_LEA.1),
        ("SetPopType dec", SET_POP_TYPE_DEC.0, &SET_POP_TYPE_DEC.1),
        ("SetPopType inc", SET_POP_TYPE_INC.0, &SET_POP_TYPE_INC.1),
        ("limit check", LIMIT_CHECK.0, &LIMIT_CHECK.1),
        ("limit check mgr", LIMIT_CHECK_MGR.0, &LIMIT_CHECK_MGR.1),
        ("vehicle pool store", VEH_POOL_STORE.0, &VEH_POOL_STORE.1),
        ("vehicle pool size", VEH_POOL_SIZE_IMM.0, &VEH_POOL_SIZE_IMM.1),
        ("vehicle pool copy src", VEH_POOL_COPY_SRC.0, &VEH_POOL_COPY_SRC.1),
        ("vehicle pool copy dst", VEH_POOL_COPY_DST.0, &VEH_POOL_COPY_DST.1),
        ("protected list init", PROT_LIST_INIT.0, &PROT_LIST_INIT.1),
        ("protected list lea", PROT_LIST_LEA.0, &PROT_LIST_LEA.1),
        ("record pool lea", RECORD_POOL_LEA.0, &RECORD_POOL_LEA.1),
        ("record pool inc", RECORD_POOL_INC.0, &RECORD_POOL_INC.1),
        ("record pool size", RECORD_POOL_SIZE_IMM.0, &RECORD_POOL_SIZE_IMM.1),
        ("pool_aade0 hash", P_AADE0_HASH.0, &P_AADE0_HASH.1),
        ("pool_aade0 size", P_AADE0_SIZE.0, &P_AADE0_SIZE.1),
        ("pool_aade0 store", P_AADE0_STORE.0, &P_AADE0_STORE.1),
        ("pool_aade0 trap", P_AADE0_TRAP.0, &P_AADE0_TRAP.1),
        ("pool_ab7a8 hash", P_AB7A8_HASH.0, &P_AB7A8_HASH.1),
        ("pool_ab7a8 size", P_AB7A8_SIZE.0, &P_AB7A8_SIZE.1),
        ("pool_ab7a8 store", P_AB7A8_STORE.0, &P_AB7A8_STORE.1),
        ("pool_ab7a8 trap", P_AB7A8_TRAP.0, &P_AB7A8_TRAP.1),
        ("pool_aada8 hash", P_AADA8_HASH.0, &P_AADA8_HASH.1),
        ("pool_aada8 size", P_AADA8_SIZE.0, &P_AADA8_SIZE.1),
        ("pool_aada8 store", P_AADA8_STORE.0, &P_AADA8_STORE.1),
        ("pool_aada8 trap", P_AADA8_TRAP.0, &P_AADA8_TRAP.1),
        ("entity resolve", RESOLVE.0, &RESOLVE.1),
    ];
    for &(name, rva, expected) in required {
        if !check(rva, expected) {
            return Err(format!("signature mismatch at {name} (title+0x{rva:x})"));
        }
    }
    Ok(())
}

fn check_call_signatures() -> Result<usize, String> {
    static VERIFIED: OnceLock<Result<(), String>> = OnceLock::new();
    let base = pool::title().ok_or("unsupported title (pool::title failed)")?;
    let res = VERIFIED.get_or_init(|| {
        supported_build(base)?;
        verify_code_with(|rva, bytes| pool::matches_code(rva, bytes))
    });
    res.clone().map(|()| base)
}

fn check_vtable_slot(slot_value: usize, base: usize) -> bool {
    base.checked_add(SET_POP_TYPE) == Some(slot_value)
}

fn extract_raw_pop(flags: u32) -> u32 {
    (flags >> 18) & 0xF
}

fn can_convert_raw_pop(entity_type: u8, flags: u32) -> Result<(), &'static str> {
    if entity_type != ENTITY_TYPE_VEHICLE {
        return Err("entity is not a vehicle (type != 2)");
    }
    let raw_pop = extract_raw_pop(flags);
    if raw_pop != EXPECTED_RAW_POP {
        return Err(if raw_pop == TARGET_RAW_POP {
            "already raw_pop 6"
        } else {
            "unexpected raw_pop (expected 7)"
        });
    }
    Ok(())
}

fn parse_vehicle_pool_header(buf: &[u8; 52]) -> Option<PoolSlots> {
    let word = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    let ptr_present = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap()) >= 0x10000;
    let size = word(8);
    let capacity = word(12);
    let used = word(16);
    let mask = word(48);
    if !ptr_present(0)
        || !ptr_present(40)
        || size != VEHICLE_POOL_ELEM_SIZE
        || capacity == 0
        || capacity > VEHICLE_POOL_MAX_CAP
        || used > capacity
        || mask == 0
    {
        return None;
    }
    Some(PoolSlots { used, capacity })
}

fn can_convert_ownership(ours: Option<bool>) -> Result<(), &'static str> {
    match ours {
        Some(true) => Ok(()),
        Some(false) => Err("car is not registered to our script"),
        None => Err("car script ownership unreadable"),
    }
}

fn parse_std_pool_header(buf: &[u8; 52], expected_size: u32) -> Option<PoolSlots> {
    let word = |at: usize| u32::from_le_bytes(buf[at..at + 4].try_into().unwrap());
    let ptr_present = |at: usize| u64::from_le_bytes(buf[at..at + 8].try_into().unwrap()) >= 0x10000;
    let size = word(8);
    let capacity = word(12);
    let used = word(16);
    let head = word(32);
    let mask = word(48);
    if !ptr_present(0)
        || !ptr_present(40)
        || size != expected_size
        || mask != RECORD_POOL_MASK
        || capacity == 0
        || capacity > RECORD_POOL_EMPTY
        || used > capacity
        || (head != RECORD_POOL_EMPTY && head >= capacity)
        || (head == RECORD_POOL_EMPTY) != (used == capacity)
    {
        return None;
    }
    Some(PoolSlots { used, capacity })
}

fn parse_record_pool_header(buf: &[u8; 52]) -> Option<PoolSlots> {
    parse_std_pool_header(buf, RECORD_POOL_ELEM_SIZE)
}

fn stress_should_stop(counts: CountsSnapshot) -> Option<&'static str> {
    let checks: &[(Option<PoolSlots>, u32, &'static str, &'static str)] = &[
        (
            counts.veh_pool,
            VEHICLE_POOL_MIN_FREE,
            "vehicle pool unreadable",
            "vehicle pool below safe free margin",
        ),
        (
            counts.drawables,
            DRAWABLES_MIN_FREE,
            "drawables pool unreadable",
            "drawables pool below safe free margin",
        ),
        (
            counts.record_pool,
            RECORD_POOL_MIN_FREE,
            "record pool unreadable",
            "record pool below safe free margin",
        ),
        (
            counts.p_aade0,
            COMPONENT_POOL_MIN_FREE,
            "pool 0x99AADE0 unreadable",
            "pool 0x99AADE0 below safe free margin",
        ),
        (
            counts.p_ab7a8,
            COMPONENT_POOL_MIN_FREE,
            "pool 0x99AB7A8 unreadable",
            "pool 0x99AB7A8 below safe free margin",
        ),
        (
            counts.p_aada8,
            COMPONENT_POOL_MIN_FREE,
            "pool 0x99AADA8 unreadable",
            "pool 0x99AADA8 below safe free margin",
        ),
    ];
    for &(pool, min_free, unread_msg, low_msg) in checks {
        let Some(s) = pool else { return Some(unread_msg) };
        if s.free() < min_free {
            return Some(low_msg);
        }
    }
    None
}

fn format_startup_probe_entry(raw_ptr: Option<u64>, slots: Option<PoolSlots>) -> String {
    match raw_ptr {
        None => "unreadable".into(),
        Some(0) => "null".into(),
        Some(p) => match slots {
            Some(s) => format!("set(0x{p:x},cap={},used={})", s.capacity, s.used),
            None => format!("set(0x{p:x},cap=?)"),
        },
    }
}

fn convert_failure_stop_reason(conv: Result<(u32, u32), &str>) -> Option<&'static str> {
    match conv {
        Ok((_, TARGET_RAW_POP)) => None,
        _ => Some("convert failed"),
    }
}

fn is_vtable_aligned(vtable: usize) -> bool {
    vtable >= 0x10000 && vtable % size_of::<usize>() == 0
}

fn grid_offset(index: usize) -> (f32, f32) {
    let col = (index % GRID_COLUMNS) as f32;
    let row = (index / GRID_COLUMNS) as f32;
    let right = (col - (GRID_COLUMNS as f32 - 1.0) * 0.5) * GRID_SPACING_X;
    let forward = GRID_START_AHEAD + row * GRID_SPACING_Y;
    (right, forward)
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

fn read_counts() -> CountsSnapshot {
    let Some(base) = pool::title() else {
        return CountsSnapshot::default();
    };
    let read_if = |rva, sig: &[u8], f: &dyn Fn() -> Option<u32>| {
        if pool::matches_code(rva, sig) { f() } else { None }
    };
    let pop7 = read_if(LIMIT_CHECK.0, &LIMIT_CHECK.1, &|| {
        base.checked_add(POP_COUNT_7).and_then(read_u32)
    });
    let in_flight = read_if(LIMIT_CHECK_MGR.0, &LIMIT_CHECK_MGR.1, &|| {
        let mgr = base.checked_add(CREATION_MANAGER).and_then(read_usize)?;
        mgr.checked_add(0x64).and_then(read_u32)
    });
    let pop6 = read_if(SET_POP_TYPE_LEA.0, &SET_POP_TYPE_LEA.1, &|| {
        base.checked_add(POP_COUNT_6).and_then(read_u32)
    });
    let (prot_used, prot_cap) = if pool::matches_code(PROT_LIST_INIT.0, &PROT_LIST_INIT.1)
        && pool::matches_code(PROT_LIST_LEA.0, &PROT_LIST_LEA.1)
    {
        let cap = base.checked_add(PROTECTED_LIST).and_then(read_u32);
        let used = base.checked_add(PROTECTED_LIST + 4).and_then(read_u32);
        match (used, cap) {
            (Some(u), Some(c)) if c > 0 && u <= c => (Some(u), Some(c)),
            _ => (None, None),
        }
    } else {
        (None, None)
    };
    let veh_pool = read_vehicle_pool(base);
    let drawables = crate::crashfix::drawables_slots().map(|(used, capacity)| PoolSlots { used, capacity });
    let record_pool = read_record_pool(base);
    let p_aade0 = read_component_pool(
        base,
        POOL_AADE0_GLOBAL,
        POOL_AADE0_ELEM_SIZE,
        &[P_AADE0_HASH, P_AADE0_SIZE],
        P_AADE0_STORE,
        P_AADE0_TRAP,
    );
    let p_ab7a8 = read_component_pool(
        base,
        POOL_AB7A8_GLOBAL,
        POOL_AB7A8_ELEM_SIZE,
        &[P_AB7A8_HASH, P_AB7A8_SIZE],
        P_AB7A8_STORE,
        P_AB7A8_TRAP,
    );
    let p_aada8 = read_component_pool(
        base,
        POOL_AADA8_GLOBAL,
        POOL_AADA8_ELEM_SIZE,
        &[P_AADA8_HASH, P_AADA8_SIZE],
        P_AADA8_STORE,
        P_AADA8_TRAP,
    );
    CountsSnapshot {
        pop7,
        in_flight,
        pop6,
        prot_used,
        prot_cap,
        veh_pool,
        drawables,
        record_pool,
        p_aade0,
        p_ab7a8,
        p_aada8,
    }
}

fn read_component_pool(
    base: usize,
    global_rva: usize,
    elem_size: u32,
    sigs6: &[(usize, [u8; 6]); 2],
    store_sig: (usize, [u8; 7]),
    trap_sig: (usize, [u8; 1]),
) -> Option<PoolSlots> {
    if !sigs6.iter().all(|(rva, s)| pool::matches_code(*rva, s))
        || !pool::matches_code(store_sig.0, &store_sig.1)
        || !pool::matches_code(trap_sig.0, &trap_sig.1)
    {
        return None;
    }
    let global = base.checked_add(global_rva)?;
    let p = read_usize(global)?;
    let mut buf = [0u8; 52];
    if !pool::copy(p, &mut buf) || read_usize(global) != Some(p) {
        return None;
    }
    parse_std_pool_header(&buf, elem_size)
}

/// Read-only, fail-closed probe of the three component pool pointers.
/// Logs once per launch at `crashfix_apply` and once at `world_loaded`.
pub(crate) fn probe_startup_pools(m: &Mod, base: usize, phase: &str) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static PROBED_APPLY: AtomicBool = AtomicBool::new(false);
    static PROBED_WORLD: AtomicBool = AtomicBool::new(false);
    let flag = match phase {
        "crashfix_apply" => &PROBED_APPLY,
        "world_loaded" => &PROBED_WORLD,
        _ => return,
    };
    if flag.swap(true, Ordering::Relaxed) {
        return;
    }
    let probe_one = |global_rva: usize, elem_size: u32, store_sig: (usize, [u8; 7]), sigs6: &[(usize, [u8; 6]); 2], trap_sig: (usize, [u8; 1])| {
        if !sigs6.iter().all(|(rva, s)| pool::matches_code(*rva, s))
            || !pool::matches_code(store_sig.0, &store_sig.1)
            || !pool::matches_code(trap_sig.0, &trap_sig.1)
        {
            return "sig_mismatch".to_string();
        }
        let Some(addr) = base.checked_add(global_rva) else {
            return "unreadable".to_string();
        };
        let mut raw = [0u8; 8];
        if !pool::copy(addr, &mut raw) {
            return "unreadable".to_string();
        }
        let ptr = u64::from_le_bytes(raw);
        let slots = if ptr >= 0x10000 {
            let mut buf = [0u8; 52];
            pool::copy(ptr as usize, &mut buf)
                .then(|| parse_std_pool_header(&buf, elem_size))
                .flatten()
        } else {
            None
        };
        format_startup_probe_entry(Some(ptr), slots)
    };
    let aade0 = probe_one(POOL_AADE0_GLOBAL, POOL_AADE0_ELEM_SIZE, P_AADE0_STORE, &[P_AADE0_HASH, P_AADE0_SIZE], P_AADE0_TRAP);
    let ab7a8 = probe_one(POOL_AB7A8_GLOBAL, POOL_AB7A8_ELEM_SIZE, P_AB7A8_STORE, &[P_AB7A8_HASH, P_AB7A8_SIZE], P_AB7A8_TRAP);
    let aada8 = probe_one(POOL_AADA8_GLOBAL, POOL_AADA8_ELEM_SIZE, P_AADA8_STORE, &[P_AADA8_HASH, P_AADA8_SIZE], P_AADA8_TRAP);
    m.log(&format!(
        "carcount startup_probe phase={phase} p_aade0={aade0} p_ab7a8={ab7a8} p_aada8={aada8}"
    ));
}

fn read_record_pool(base: usize) -> Option<PoolSlots> {
    if !pool::matches_code(RECORD_POOL_LEA.0, &RECORD_POOL_LEA.1)
        || !pool::matches_code(RECORD_POOL_INC.0, &RECORD_POOL_INC.1)
        || !pool::matches_code(RECORD_POOL_SIZE_IMM.0, &RECORD_POOL_SIZE_IMM.1)
    {
        return None;
    }
    let global = base.checked_add(RECORD_POOL_GLOBAL)?;
    let p = read_usize(global)?;
    let mut buf = [0u8; 52];
    if !pool::copy(p, &mut buf) || read_usize(global) != Some(p) {
        return None;
    }
    parse_record_pool_header(&buf)
}

fn read_vehicle_pool(base: usize) -> Option<PoolSlots> {
    if !pool::matches_code(VEH_POOL_STORE.0, &VEH_POOL_STORE.1)
        || !pool::matches_code(VEH_POOL_SIZE_IMM.0, &VEH_POOL_SIZE_IMM.1)
        || !pool::matches_code(VEH_POOL_COPY_SRC.0, &VEH_POOL_COPY_SRC.1)
        || !pool::matches_code(VEH_POOL_COPY_DST.0, &VEH_POOL_COPY_DST.1)
    {
        return None;
    }
    let global = base.checked_add(VEHICLE_POOL_GLOBAL)?;
    let p = read_usize(global)?;
    let mut buf = [0u8; 52];
    if !pool::copy(p, &mut buf) || read_usize(global) != Some(p) {
        return None;
    }
    parse_vehicle_pool_header(&buf)
}

/// Converts a tracked, live vehicle from raw pop type 7 to raw pop type 6.
/// Never called on anything not in [`Tracker::cars`].
fn convert_to_pop6(m: &Mod, guid: Guid) -> Result<(u32, u32), String> {
    if !guid.is_some() {
        return Err("invalid guid".into());
    }
    let base = check_call_signatures()?;
    // Also re-check SetPopType bytes right before calling on the game thread.
    if !pool::matches_code(SET_POP_TYPE, &SET_POP_TYPE_BYTES) {
        return Err("SetPopType bytes changed".into());
    }
    match world::existence(m, guid) {
        Some(true) => {}
        Some(false) => return Err("vehicle does not exist".into()),
        None => return Err("vehicle existence unreadable".into()),
    }
    let words = GuidWords([guid.low, guid.high]);
    let out = pool::with_native_lock(|locked_base| -> Result<(u32, u32), String> {
        if locked_base != base {
            return Err("title base mismatch".into());
        }
        // SAFETY: build PE header, RESOLVE bytes, and SET_POP_TYPE bytes were
        // verified above; runs on the game thread under the native lock; every
        // field and vtable slot is checked readable before dereferencing.
        unsafe {
            let resolve: extern "system" fn(*const GuidWords) -> usize =
                std::mem::transmute(base + RESOLVE.0);
            let veh = resolve(&words);
            if veh < 0x10000 || veh % size_of::<usize>() != 0 || !pool::readable(veh, ENTITY_POP_FLAGS_OFFSET + 4) {
                return Err("resolved vehicle pointer invalid or unreadable".into());
            }
            let entity_type = ((veh + ENTITY_TYPE_OFFSET) as *const u8).read();
            let flags = ((veh + ENTITY_POP_FLAGS_OFFSET) as *const u32).read();
            can_convert_raw_pop(entity_type, flags).map_err(|e| e.to_string())?;
            let vtable = (veh as *const usize).read();
            let slot_addr = vtable
                .checked_add(VTABLE_SET_POP_TYPE_OFFSET)
                .ok_or("vtable offset overflow")?;
            if !is_vtable_aligned(vtable) || !pool::readable(slot_addr, size_of::<usize>()) {
                return Err("vtable slot invalid, unaligned, or unreadable".into());
            }
            let slot = (slot_addr as *const usize).read();
            if !check_vtable_slot(slot, base) {
                return Err(format!(
                    "vtable+0x310 mismatch (got 0x{slot:x}, expected 0x{:x})",
                    base + SET_POP_TYPE
                ));
            }
            let before = extract_raw_pop(flags);
            let set_pop: extern "system" fn(usize, u32) = std::mem::transmute(slot);
            set_pop(veh, TARGET_RAW_POP);
            let after = extract_raw_pop(((veh + ENTITY_POP_FLAGS_OFFSET) as *const u32).read());
            Ok((before, after))
        }
    });
    out.ok_or_else(|| "could not acquire native lock".to_string())?
}

fn read_raw_pop(guid: Guid) -> Option<u32> {
    if !guid.is_some() {
        return None;
    }
    let base = check_call_signatures().ok()?;
    let words = GuidWords([guid.low, guid.high]);
    pool::with_native_lock(|locked_base| {
        if locked_base != base {
            return None;
        }
        // SAFETY: RESOLVE verified, game thread, under native lock, readable checked.
        unsafe {
            let resolve: extern "system" fn(*const GuidWords) -> usize =
                std::mem::transmute(base + RESOLVE.0);
            let veh = resolve(&words);
            if veh < 0x10000 || veh % 4 != 0 || !pool::readable(veh + ENTITY_POP_FLAGS_OFFSET, 4) {
                return None;
            }
            Some(extract_raw_pop(
                ((veh + ENTITY_POP_FLAGS_OFFSET) as *const u32).read(),
            ))
        }
    })
    .flatten()
}

/// Pure tracking state for cars created by `carcount`.
#[derive(Default)]
struct Tracker {
    pending: Vec<(u32, Instant)>,
    cars: Vec<Guid>,
    /// Subset of `cars` created by `one_noreg` that have not yet been registered.
    unregistered: Vec<Guid>,
}

impl Tracker {
    fn add_pending(&mut self, id: u32, now: Instant) {
        if !self.pending.iter().any(|&(p, _)| p == id) {
            self.pending.push((id, now));
        }
    }

    fn take_pending(&mut self, id: u32) -> bool {
        if let Some(pos) = self.pending.iter().position(|&(p, _)| p == id) {
            self.pending.swap_remove(pos);
            true
        } else {
            false
        }
    }

    fn add_car(&mut self, guid: Guid) -> bool {
        if !guid.is_some() || self.cars.contains(&guid) {
            return false;
        }
        self.cars.push(guid);
        true
    }

    fn add_unregistered(&mut self, guid: Guid) -> bool {
        if !self.add_car(guid) {
            return false;
        }
        if !self.unregistered.contains(&guid) {
            self.unregistered.push(guid);
        }
        true
    }

    fn mark_registered(&mut self, guid: Guid) {
        self.unregistered.retain(|&g| g != guid);
    }

    fn owns(&self, guid: Guid) -> bool {
        self.cars.contains(&guid)
    }

    fn drain_all(&mut self) -> (Vec<u32>, Vec<Guid>, Vec<Guid>) {
        let pending = self.pending.drain(..).map(|(id, _)| id).collect();
        let cars = std::mem::take(&mut self.cars);
        let unreg = std::mem::take(&mut self.unregistered);
        (pending, cars, unreg)
    }

    fn clear_empty(&mut self) {
        self.pending.clear();
        self.cars.clear();
        self.unregistered.clear();
    }
}

enum Job {
    Idle,
    OneWaiting {
        id: u32,
        since: Instant,
    },
    OneObserving {
        guid: Guid,
        started: Instant,
        last_log: Option<Instant>,
        secs_logged: u64,
    },
    OneDeleting {
        guid: Guid,
        asked_at: Instant,
        delete_acked: bool,
    },
    NoregWaiting {
        id: u32,
        since: Instant,
    },
    NoregPreReg {
        guid: Guid,
        created_at: Instant,
        /// 0: next tick (+1 frame), 1: +1s, 2: +5s then register
        step: u8,
    },
    NoregPostReg {
        guid: Guid,
        reg_at: Instant,
        /// 0: +1s, 1: +5s then convert + delete
        step: u8,
    },
    Stress {
        target: u32,
        cycle_models: bool,
        model_cursor: usize,
        model_wait: Option<(usize, Instant)>,
        models_skipped: u32,
        unique_models: Vec<u64>,
        origin: Vector3,
        heading_rad: f32,
        next_idx: u32,
        last_submit: Option<Instant>,
        created: u32,
        converted: u32,
        convert_failed: u32,
        failed: u32,
        refused: u32,
        timed_out: u32,
        peak_pop7: u32,
        stopped_reason: Option<&'static str>,
        last_log: Instant,
    },
}

impl Default for Job {
    fn default() -> Self {
        Self::Idle
    }
}

#[derive(Default)]
struct State {
    tracker: Tracker,
    job: Job,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(State::default))
}

fn format_job_summary(job: &Job, tracker: &Tracker) -> String {
    match job {
        Job::Idle => format!("idle (tracked={})", tracker.cars.len()),
        Job::OneWaiting { id, .. } => format!("one:waiting id={id}"),
        Job::OneObserving {
            guid, secs_logged, ..
        } => format!("one:observing {guid} {secs_logged}/60s"),
        Job::OneDeleting { guid, .. } => format!("one:deleting {guid}"),
        Job::NoregWaiting { id, .. } => format!("one_noreg:waiting id={id}"),
        Job::NoregPreReg { guid, step, .. } => format!("one_noreg:pre_reg {guid} step={step}"),
        Job::NoregPostReg { guid, step, .. } => format!("one_noreg:post_reg {guid} step={step}"),
        Job::Stress {
            target,
            cycle_models,
            models_skipped,
            unique_models,
            next_idx,
            created,
            converted,
            convert_failed,
            failed,
            refused,
            timed_out,
            peak_pop7,
            stopped_reason,
            ..
        } => format!(
            "stress: {next_idx}/{target} models={cycle_models} unique_models={} models_skipped={models_skipped} created={created} converted={converted} convert_failed={convert_failed} failed={failed} refused={refused} timed_out={timed_out} peak_pop7={peak_pop7} in_flight={} tracked={} stopped={stopped_reason:?}",
            unique_models.len(),
            tracker.pending.len(),
            tracker.cars.len()
        ),
    }
}

pub(crate) fn command<'a>(m: &Mod, args: impl Iterator<Item = &'a str>) -> Result<String, String> {
    let cmd = parse_command(args)?;
    match cmd {
        Cmd::Status => {
            let sig = match check_call_signatures() {
                Ok(_) => "ok".to_string(),
                Err(e) => format!("UNSUPPORTED ({e})"),
            };
            let counts = read_counts();
            let job = with_state(|s| format_job_summary(&s.job, &s.tracker));
            let line = format!(
                "carcount status: sig={sig} directcars={} {} job=[{job}]",
                if direct_car::available() { "on" } else { "off" },
                counts.fmt_line()
            );
            m.log(&line);
            Ok(line)
        }
        Cmd::Clean => Ok(cleanup(m, "clean")),
        Cmd::One => start_one(m),
        Cmd::OneNoReg => start_one_noreg(m),
        Cmd::Stress {
            count,
            cycle_models,
        } => start_stress(m, count, cycle_models),
    }
}

fn is_state_idle() -> bool {
    let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    g.as_ref().is_none_or(|s| matches!(s.job, Job::Idle))
}

fn is_ours(m: &Mod, g: Guid) -> Option<bool> {
    m.call(
        larp_mod_api::natives::DOES_ENTITY_BELONG_TO_THIS_SCRIPT,
        &larp_mod_api::Args::new().guid(g).bool(false),
    )
    .map(|r| r.bool())
}

fn ensure_ready_to_spawn(m: &Mod) -> Result<(), String> {
    if !story::free(m) {
        return Err("carcount spawn tests are disabled in story mode".into());
    }
    if !direct_car::available() {
        return Err("directcars queue is unavailable or turned off".into());
    }
    check_call_signatures()?;
    let counts = read_counts();
    if let Some(reason) = stress_should_stop(counts) {
        return Err(format!("refusing to start: {reason} ({})", counts.fmt_line()));
    }
    Ok(())
}

fn start_one(m: &Mod) -> Result<String, String> {
    ensure_ready_to_spawn(m)?;
    if !with_state(|s| matches!(s.job, Job::Idle)) {
        return Err("a carcount run is already active; run `carcount clean` first".into());
    }
    let player = game::player_ped(m).ok_or("no player ped")?;
    let (at, heading) = world::ahead_of(m, player, 8.0).ok_or("no player position")?;
    let model = world::DEFAULT_CAR;
    if !world::load_model(m, model) {
        return Err("model is loading; run `carcount one` again in a moment".into());
    }
    let before = read_counts();
    let id = direct_car::submit(None, model, [at.x, at.y, at.z], heading)
        .ok_or_else(|| format!("direct_car::submit refused ({})", before.fmt_line()))?;
    with_state(|s| {
        s.tracker.add_pending(id, Instant::now());
        s.job = Job::OneWaiting {
            id,
            since: Instant::now(),
        };
    });
    let msg = format!("carcount one: submitted req={id} model={model:016x} before=[{}]", before.fmt_line());
    m.log(&msg);
    Ok(msg)
}

fn start_one_noreg(m: &Mod) -> Result<String, String> {
    ensure_ready_to_spawn(m)?;
    if !direct_car::owner_thread_ready() {
        return Err("owner script thread not learnt yet; wait a tick and retry".into());
    }
    if !with_state(|s| matches!(s.job, Job::Idle)) {
        return Err("a carcount run is already active; run `carcount clean` first".into());
    }
    let player = game::player_ped(m).ok_or("no player ped")?;
    let (at, heading) = world::ahead_of(m, player, 8.0).ok_or("no player position")?;
    let model = world::DEFAULT_CAR;
    if !world::load_model(m, model) {
        return Err("model is loading; run `carcount one_noreg` again in a moment".into());
    }
    let before = read_counts();
    let id = direct_car::submit(None, model, [at.x, at.y, at.z], heading)
        .ok_or_else(|| format!("direct_car::submit refused ({})", before.fmt_line()))?;
    with_state(|s| {
        s.tracker.add_pending(id, Instant::now());
        s.job = Job::NoregWaiting {
            id,
            since: Instant::now(),
        };
    });
    let msg = format!(
        "carcount one_noreg: submitted req={id} model={model:016x} before=[{}]",
        before.fmt_line()
    );
    m.log(&msg);
    Ok(msg)
}

fn start_stress(m: &Mod, target: u32, cycle_models: bool) -> Result<String, String> {
    ensure_ready_to_spawn(m)?;
    if !with_state(|s| matches!(s.job, Job::Idle)) {
        return Err("a carcount run is already active; run `carcount clean` first".into());
    }
    let player = game::player_ped(m).ok_or("no player ped")?;
    let origin = game::coords(m, player).ok_or("no player position")?;
    let heading_rad = game::heading(m, player).ok_or("no player heading")?;
    if !cycle_models && !world::load_model(m, world::DEFAULT_CAR) {
        return Err("model is loading; run `carcount stress` again in a moment".into());
    }
    let before = read_counts();
    let initial_pop7 = before.pop7.unwrap_or(0);
    with_state(|s| {
        s.job = Job::Stress {
            target,
            cycle_models,
            model_cursor: 0,
            model_wait: None,
            models_skipped: 0,
            unique_models: Vec::new(),
            origin,
            heading_rad,
            next_idx: 0,
            last_submit: None,
            created: 0,
            converted: 0,
            convert_failed: 0,
            failed: 0,
            refused: 0,
            timed_out: 0,
            peak_pop7: initial_pop7,
            stopped_reason: None,
            last_log: Instant::now(),
        };
    });
    let msg = format!(
        "carcount stress: starting target={target} cycle_models={cycle_models} pool_floors=[veh:{VEHICLE_POOL_MIN_FREE},draw:{DRAWABLES_MIN_FREE},rec:{RECORD_POOL_MIN_FREE},comp:{COMPONENT_POOL_MIN_FREE}] max_in_flight={MAX_IN_FLIGHT} before=[{}]",
        before.fmt_line()
    );
    m.log(&msg);
    Ok(msg)
}

/// Deletes every car created by `carcount` and abandons any in-flight requests.
/// Never touches any car `carcount` did not create.
pub(crate) fn cleanup(m: &Mod, reason: &str) -> String {
    let (pending, cars, unreg, was_active) = {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(s) = g.as_mut() else {
            return format!("carcount clean ({reason}): nothing tracked");
        };
        let active = !matches!(s.job, Job::Idle);
        s.job = Job::Idle;
        let (p, c, u) = s.tracker.drain_all();
        s.tracker.clear_empty();
        (p, c, u, active)
    };
    if !was_active && pending.is_empty() && cars.is_empty() {
        return format!("carcount clean ({reason}): nothing tracked");
    }
    let before = read_counts();
    for id in &pending {
        direct_car::abandon(*id);
    }
    let mut asked = 0usize;
    let mut already_gone = 0usize;
    let mut refused = 0usize;
    let mut noted_leftovers = 0usize;
    let mut not_acked = Vec::new();
    let mut still_unreg = Vec::new();
    for g in &cars {
        if world::existence(m, *g) == Some(false) {
            direct_car::disposition(*g, "carcount_gone", true);
            already_gone += 1;
            continue;
        }
        let mut was_unreg = unreg.contains(g);
        if was_unreg {
            let reg_ok = direct_car::register_guid(*g);
            let ours = is_ours(m, *g);
            m.log(&format!(
                "carcount clean ({reason}): registering unregistered guid={g} reg_ok={reg_ok} ours={ours:?}"
            ));
            if ours == Some(true) {
                was_unreg = false;
            }
        }
        if !was_unreg && world::delete(m, *g, true) {
            direct_car::disposition(*g, "carcount_deleted", true);
            asked += 1;
        } else {
            refused += 1;
            if reason == "unload" {
                crate::leftovers::note(m, *g, true);
                noted_leftovers += 1;
            } else {
                not_acked.push(*g);
                if was_unreg {
                    still_unreg.push(*g);
                }
            }
        }
    }
    if !not_acked.is_empty() {
        with_state(|s| {
            for g in not_acked {
                if still_unreg.contains(&g) {
                    s.tracker.add_unregistered(g);
                } else {
                    s.tracker.add_car(g);
                }
            }
        });
    }
    let after = read_counts();
    let msg = format!(
        "carcount clean ({reason}): abandoned_pending={} already_gone={already_gone} delete_asked={asked} delete_not_acked={refused} noted_leftovers={noted_leftovers} before=[{}] after=[{}]",
        pending.len(),
        before.fmt_line(),
        after.fmt_line()
    );
    m.log(&msg);
    msg
}

pub(crate) fn tick(m: &Mod) {
    if game::player_ped(m).is_some()
        && let Some(base) = pool::title_at_hand()
    {
        probe_startup_pools(m, base, "world_loaded");
    }
    if is_state_idle() {
        return;
    }
    if !story::free(m) {
        cleanup(m, "entered_story");
        return;
    }
    // Check job kind without holding the mutex across game calls.
    let phase = with_state(|s| match &s.job {
        Job::Idle => 0,
        Job::OneWaiting { .. } => 1,
        Job::OneObserving { .. } => 2,
        Job::OneDeleting { .. } => 3,
        Job::Stress { .. } => 4,
        Job::NoregWaiting { .. } => 5,
        Job::NoregPreReg { .. } => 6,
        Job::NoregPostReg { .. } => 7,
    });
    match phase {
        1 => tick_one_waiting(m),
        2 => tick_one_observing(m),
        3 => tick_one_deleting(m),
        4 => tick_stress(m),
        5 => tick_noreg_waiting(m),
        6 => tick_noreg_pre_reg(m),
        7 => tick_noreg_post_reg(m),
        _ => {}
    }
}

fn tick_noreg_waiting(m: &Mod) {
    let Some((id, since)) = with_state(|s| match s.job {
        Job::NoregWaiting { id, since } => Some((id, since)),
        _ => None,
    }) else {
        return;
    };
    match direct_car::take_unregistered(id) {
        Some(Some(g)) => {
            let now = Instant::now();
            with_state(|s| {
                s.tracker.take_pending(id);
                s.tracker.add_unregistered(g);
                s.job = Job::NoregPreReg {
                    guid: g,
                    created_at: now,
                    step: 0,
                };
            });
            let ours = is_ours(m, g);
            let counts = read_counts();
            m.log(&format!(
                "carcount one_noreg: phase=created_unreg t=0 guid={g} ours={ours:?} [{}]",
                counts.fmt_line()
            ));
        }
        Some(None) => {
            with_state(|s| {
                s.tracker.take_pending(id);
                s.job = Job::Idle;
            });
            m.log(&format!(
                "carcount one_noreg: req={id} failed (no car) [{}]",
                read_counts().fmt_line()
            ));
        }
        None if since.elapsed() > REQUEST_TIMEOUT => {
            direct_car::abandon(id);
            with_state(|s| {
                s.tracker.take_pending(id);
                s.job = Job::Idle;
            });
            m.log(&format!(
                "carcount one_noreg: req={id} timed out after {} s",
                REQUEST_TIMEOUT.as_secs()
            ));
        }
        None => {}
    }
}

fn noreg_pre_step_due(step: u8, elapsed: Duration) -> bool {
    match step {
        0 => true,
        1 => elapsed >= Duration::from_secs(1),
        _ => elapsed >= Duration::from_secs(5),
    }
}

fn noreg_post_step_due(step: u8, elapsed: Duration) -> bool {
    match step {
        0 => elapsed >= Duration::from_secs(1),
        _ => elapsed >= Duration::from_secs(5),
    }
}

fn tick_noreg_pre_reg(m: &Mod) {
    let Some((guid, created_at, step)) = with_state(|s| match s.job {
        Job::NoregPreReg {
            guid,
            created_at,
            step,
        } => Some((guid, created_at, step)),
        _ => None,
    }) else {
        return;
    };
    let elapsed = created_at.elapsed();
    if !noreg_pre_step_due(step, elapsed) {
        return;
    }
    let label = match step {
        0 => "+1frame",
        1 => "+1s",
        _ => "+5s",
    };
    let ours = is_ours(m, guid);
    let counts = read_counts();
    m.log(&format!(
        "carcount one_noreg: phase=pre_reg step={label} elapsed_ms={} guid={guid} ours={ours:?} [{}]",
        elapsed.as_millis(),
        counts.fmt_line()
    ));
    if step < 2 {
        with_state(|s| {
            if let Job::NoregPreReg { step: st, .. } = &mut s.job {
                *st = step + 1;
            }
        });
        return;
    }
    let reg_ok = direct_car::register_guid(guid);
    let ours_after = is_ours(m, guid);
    let counts_after = read_counts();
    m.log(&format!(
        "carcount one_noreg: phase=registered t=+0 reg_ok={reg_ok} ours={ours_after:?} guid={guid} [{}]",
        counts_after.fmt_line()
    ));
    if ours_after != Some(true) {
        m.log(&format!(
            "carcount one_noreg: register failed (leaving raw_pop=7, NEVER converting); cleaning up guid={guid}"
        ));
        cleanup(m, "one_noreg_reg_failed");
        return;
    }
    with_state(|s| {
        s.tracker.mark_registered(guid);
        s.job = Job::NoregPostReg {
            guid,
            reg_at: Instant::now(),
            step: 0,
        };
    });
}

fn tick_noreg_post_reg(m: &Mod) {
    let Some((guid, reg_at, step)) = with_state(|s| match s.job {
        Job::NoregPostReg { guid, reg_at, step } => Some((guid, reg_at, step)),
        _ => None,
    }) else {
        return;
    };
    let elapsed = reg_at.elapsed();
    if !noreg_post_step_due(step, elapsed) {
        return;
    }
    let label = if step == 0 { "+1s" } else { "+5s" };
    let ours = is_ours(m, guid);
    let counts = read_counts();
    m.log(&format!(
        "carcount one_noreg: phase=post_reg step={label} elapsed_ms={} guid={guid} ours={ours:?} [{}]",
        elapsed.as_millis(),
        counts.fmt_line()
    ));
    if step == 0 {
        with_state(|s| {
            if let Job::NoregPostReg { step: st, .. } = &mut s.job {
                *st = 1;
            }
        });
        return;
    }
    if let Err(why) = can_convert_ownership(ours) {
        m.log(&format!(
            "carcount one_noreg: SKIPPED convert guid={guid} reason={why} (leaving raw_pop=7)"
        ));
    } else {
        match convert_to_pop6(m, guid) {
            Ok((old_p, new_p)) => m.log(&format!(
                "carcount one_noreg: phase=converted guid={guid} raw_pop={old_p}->{new_p} [{}]",
                read_counts().fmt_line()
            )),
            Err(e) => m.log(&format!(
                "carcount one_noreg: CONVERT FAILED guid={guid} err={e} [{}]",
                read_counts().fmt_line()
            )),
        }
    }
    let deleted = world::delete(m, guid, true);
    if deleted {
        direct_car::disposition(guid, "carcount_noreg_deleted", true);
    }
    m.log(&format!(
        "carcount one_noreg: phase=delete_requested guid={guid} delete_asked={deleted} [{}]",
        read_counts().fmt_line()
    ));
    with_state(|s| {
        s.job = Job::OneDeleting {
            guid,
            asked_at: Instant::now(),
            delete_acked: deleted,
        };
    });
}

fn tick_one_waiting(m: &Mod) {
    let Some((id, since)) = with_state(|s| match s.job {
        Job::OneWaiting { id, since } => Some((id, since)),
        _ => None,
    }) else {
        return;
    };
    match direct_car::take(id, false, |_| true) {
        Some(Some(g)) => {
            with_state(|s| {
                s.tracker.take_pending(id);
                s.tracker.add_car(g);
            });
            let ours = is_ours(m, g);
            let before = read_counts();
            m.log(&format!("carcount one: created req={id} guid={g} ours={ours:?} before_convert=[{}]", before.fmt_line()));
            // Safety: only convert if we still track this exact guid AND it belongs to our script.
            let owns = with_state(|s| s.tracker.owns(g));
            if owns {
                match can_convert_ownership(ours) {
                    Ok(()) => match convert_to_pop6(m, g) {
                        Ok((old_pop, new_pop)) => {
                            let after = read_counts();
                            m.log(&format!(
                                "carcount one: converted guid={g} raw_pop={old_pop}->{new_pop} after_convert=[{}]",
                                after.fmt_line()
                            ));
                        }
                        Err(e) => {
                            let after = read_counts();
                            m.log(&format!(
                                "carcount one: CONVERT FAILED guid={g} err={e} after=[{}]",
                                after.fmt_line()
                            ));
                        }
                    },
                    Err(why) => {
                        m.log(&format!(
                            "carcount one: SKIPPED convert guid={g} reason={why} (leaving raw_pop=7)"
                        ));
                    }
                }
            }
            let now = Instant::now();
            with_state(|s| {
                s.job = Job::OneObserving {
                    guid: g,
                    started: now,
                    last_log: None,
                    secs_logged: 0,
                };
            });
        }
        Some(None) => {
            with_state(|s| {
                s.tracker.take_pending(id);
                s.job = Job::Idle;
            });
            m.log(&format!("carcount one: req={id} failed (no car) [{}]", read_counts().fmt_line()));
        }
        None if since.elapsed() > REQUEST_TIMEOUT => {
            direct_car::abandon(id);
            with_state(|s| {
                s.tracker.take_pending(id);
                s.job = Job::Idle;
            });
            m.log(&format!("carcount one: req={id} timed out after {} s", REQUEST_TIMEOUT.as_secs()));
        }
        None => {}
    }
}

fn tick_one_observing(m: &Mod) {
    let Some((guid, started, last_log)) = with_state(|s| match s.job {
        Job::OneObserving {
            guid,
            started,
            last_log,
            ..
        } => Some((guid, started, last_log)),
        _ => None,
    }) else {
        return;
    };
    if last_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
        let exists = world::existence(m, guid);
        let pop_native = script::entity::get_entity_population_type(m, guid);
        let mission = script::entity::is_entity_a_mission_entity(m, guid);
        let raw_pop = if exists == Some(true) { read_raw_pop(guid) } else { None };
        let dist = game::player_ped(m)
            .and_then(|p| game::coords(m, p))
            .zip(game::coords(m, guid))
            .map_or_else(|| "?".into(), |(a, b)| format!("{:.1}", a.distance(b)));
        let counts = read_counts();
        let elapsed_s = started.elapsed().as_secs();
        m.log(&format!(
            "carcount one: t={elapsed_s}s guid={guid} exists={exists:?} pop_native={pop_native:?} raw_pop={raw_pop:?} mission={mission:?} dist_m={dist} [{}]",
            counts.fmt_line()
        ));
        with_state(|s| {
            if let Job::OneObserving {
                last_log: ll,
                secs_logged: sl,
                ..
            } = &mut s.job
            {
                *ll = Some(Instant::now());
                *sl = elapsed_s;
            }
        });
    }
    if started.elapsed() >= ONE_OBSERVE_FOR {
        let owns = with_state(|s| s.tracker.owns(guid));
        let before = read_counts();
        let deleted = if owns {
            let ok = world::delete(m, guid, true);
            if ok {
                direct_car::disposition(guid, "carcount_one_deleted", true);
            }
            ok
        } else {
            false
        };
        let after = read_counts();
        m.log(&format!(
            "carcount one: 60s done, delete_asked={deleted} before_delete=[{}] after_delete=[{}]",
            before.fmt_line(),
            after.fmt_line()
        ));
        with_state(|s| {
            s.job = Job::OneDeleting {
                guid,
                asked_at: Instant::now(),
                delete_acked: deleted,
            };
        });
    }
}

fn tick_one_deleting(m: &Mod) {
    let Some((guid, asked_at, delete_acked)) = with_state(|s| match s.job {
        Job::OneDeleting {
            guid,
            asked_at,
            delete_acked,
        } => Some((guid, asked_at, delete_acked)),
        _ => None,
    }) else {
        return;
    };
    let exists = world::existence(m, guid);
    if exists == Some(false) || asked_at.elapsed() >= DELETE_WATCH_FOR {
        let keep = exists != Some(false) && !delete_acked;
        with_state(|s| {
            if !keep {
                s.tracker.cars.retain(|&g| g != guid);
            }
            s.job = Job::Idle;
        });
        m.log(&format!(
            "carcount one: finished guid={guid} exists={exists:?} delete_acked={delete_acked} kept_tracked={keep} final=[{}]",
            read_counts().fmt_line()
        ));
    }
}

fn tick_stress(m: &Mod) {
    let now = Instant::now();
    // 1. Drain completed/timed-out in-flight requests first.
    let pending: Vec<(u32, Instant)> = with_state(|s| s.tracker.pending.clone());
    for (id, since) in pending {
        match direct_car::take(id, false, |_| true) {
            Some(Some(g)) => {
                let already_halted = with_state(|s| {
                    s.tracker.take_pending(id);
                    s.tracker.add_car(g);
                    if let Job::Stress {
                        created,
                        stopped_reason,
                        ..
                    } = &mut s.job
                    {
                        *created += 1;
                        matches!(*stopped_reason, Some("convert failed") | Some("car not registered to our script"))
                    } else {
                        true
                    }
                });
                if already_halted {
                    m.log(&format!(
                        "carcount stress: skipping convert for late in-flight guid={g} (run already stopped)"
                    ));
                    continue;
                }
                let ours = is_ours(m, g);
                if let Err(why) = can_convert_ownership(ours) {
                    let counts = read_counts();
                    with_state(|s| {
                        if let Job::Stress {
                            convert_failed,
                            stopped_reason,
                            peak_pop7,
                            ..
                        } = &mut s.job
                        {
                            *convert_failed += 1;
                            if stopped_reason.is_none() {
                                *stopped_reason = Some("car not registered to our script");
                            }
                            if let Some(p7) = counts.pop7 {
                                *peak_pop7 = (*peak_pop7).max(p7);
                            }
                        }
                    });
                    m.log(&format!(
                        "carcount stress: STOPPING early: guid={g} ours={ours:?} ({why}) [{}]",
                        counts.fmt_line()
                    ));
                    continue;
                }
                let conv = convert_to_pop6(m, g);
                let counts = read_counts();
                let fail_reason = convert_failure_stop_reason(conv.as_ref().copied().map_err(String::as_str));
                with_state(|s| {
                    if let Job::Stress {
                        converted,
                        convert_failed,
                        peak_pop7,
                        stopped_reason,
                        ..
                    } = &mut s.job
                    {
                        match fail_reason {
                            None => *converted += 1,
                            Some(reason) => {
                                *convert_failed += 1;
                                if stopped_reason.is_none() {
                                    *stopped_reason = Some(reason);
                                }
                            }
                        }
                        if let Some(p7) = counts.pop7 {
                            *peak_pop7 = (*peak_pop7).max(p7);
                        }
                    }
                });
                if let Err(e) = conv {
                    m.log(&format!(
                        "carcount stress: STOPPING early: convert failed guid={g} err={e} [{}]",
                        counts.fmt_line()
                    ));
                } else if let Ok((old_p, new_p)) = conv && new_p != TARGET_RAW_POP {
                    m.log(&format!(
                        "carcount stress: STOPPING early: unexpected raw_pop after convert guid={g} {old_p}->{new_p} [{}]",
                        counts.fmt_line()
                    ));
                }
            }
            Some(None) => {
                with_state(|s| {
                    s.tracker.take_pending(id);
                    if let Job::Stress { failed, .. } = &mut s.job {
                        *failed += 1;
                    }
                });
            }
            None if since.elapsed() > REQUEST_TIMEOUT => {
                direct_car::abandon(id);
                with_state(|s| {
                    s.tracker.take_pending(id);
                    if let Job::Stress { timed_out, .. } = &mut s.job {
                        *timed_out += 1;
                    }
                });
            }
            None => {}
        }
    }

    // 2. Sample pool & counters, stop early if pool margin is low or unreadable.
    let counts = read_counts();
    let stop_now = stress_should_stop(counts);
    let (target, cycle_models, model_cursor, model_wait, origin, heading_rad, next_idx, last_submit, already_stopped, should_log) =
        with_state(|s| {
            let Job::Stress {
                target,
                cycle_models,
                model_cursor,
                model_wait,
                origin,
                heading_rad,
                next_idx,
                last_submit,
                peak_pop7,
                stopped_reason,
                last_log,
                ..
            } = &mut s.job
            else {
                return (0, false, 0, None, Vector3::new(0.0, 0.0, 0.0), 0.0, 0, None, Some("not_stress"), false);
            };
            if let Some(p7) = counts.pop7 {
                *peak_pop7 = (*peak_pop7).max(p7);
            }
            if stopped_reason.is_none() && let Some(reason) = stop_now {
                *stopped_reason = Some(reason);
                m.log(&format!("carcount stress: STOPPING early: {reason} [{}]", counts.fmt_line()));
            }
            let log_due = last_log.elapsed() >= Duration::from_secs(2);
            if log_due {
                *last_log = now;
            }
            (
                *target,
                *cycle_models,
                *model_cursor,
                *model_wait,
                *origin,
                *heading_rad,
                *next_idx,
                *last_submit,
                *stopped_reason,
                log_due,
            )
        });

    if should_log {
        let summary = with_state(|s| format_job_summary(&s.job, &s.tracker));
        m.log(&format!("carcount {summary} [{}]", counts.fmt_line()));
    }

    // 3. Submit next car if within creation budget and not stopped.
    let in_flight = with_state(|s| s.tracker.pending.len());
    if already_stopped.is_none()
        && next_idx < target
        && in_flight < MAX_IN_FLIGHT
        && last_submit.is_none_or(|t| t.elapsed() >= SUBMIT_SPACING)
    {
        let (model_name, model) = if cycle_models {
            let idx = model_cursor % TRAFFIC_MODELS.len();
            TRAFFIC_MODELS[idx]
        } else {
            ("tulip", world::DEFAULT_CAR)
        };
        if !world::load_model(m, model) {
            let timed_out = match model_wait {
                Some((cur, started)) if cur == model_cursor => started.elapsed() >= MODEL_LOAD_TIMEOUT,
                _ => {
                    with_state(|s| {
                        if let Job::Stress { model_wait: mw, .. } = &mut s.job {
                            *mw = Some((model_cursor, now));
                        }
                    });
                    false
                }
            };
            if timed_out && cycle_models {
                m.log(&format!(
                    "carcount stress: model {model_name} ({model:016x}) failed to load in {} s; skipping",
                    MODEL_LOAD_TIMEOUT.as_secs()
                ));
                with_state(|s| {
                    if let Job::Stress {
                        model_cursor: mc,
                        model_wait: mw,
                        models_skipped,
                        ..
                    } = &mut s.job
                    {
                        *mc += 1;
                        *mw = None;
                        *models_skipped += 1;
                    }
                });
            }
        } else {
            let (right, forward) = grid_offset(next_idx as usize);
            let (sin_h, cos_h) = heading_rad.sin_cos();
            // Matches world.rs heading convention: forward = (-sin h, cos h), right = (cos h, sin h).
            let at = [
                origin.x + (-sin_h * forward) + (cos_h * right),
                origin.y + (cos_h * forward) + (sin_h * right),
                origin.z + 0.5,
            ];
            let heading_deg = heading_rad.to_degrees();
            match direct_car::submit(None, model, at, heading_deg) {
                Some(id) => {
                    with_state(|s| {
                        s.tracker.add_pending(id, now);
                        if let Job::Stress {
                            next_idx,
                            last_submit,
                            model_cursor: mc,
                            model_wait: mw,
                            unique_models,
                            ..
                        } = &mut s.job
                        {
                            *next_idx += 1;
                            *last_submit = Some(now);
                            *mw = None;
                            if cycle_models {
                                *mc += 1;
                            }
                            if !unique_models.contains(&model) {
                                unique_models.push(model);
                            }
                        }
                    });
                }
                None => {
                    with_state(|s| {
                        if let Job::Stress {
                            next_idx,
                            refused,
                            last_submit,
                            model_cursor: mc,
                            model_wait: mw,
                            ..
                        } = &mut s.job
                        {
                            *next_idx += 1;
                            *refused += 1;
                            *last_submit = Some(now);
                            *mw = None;
                            if cycle_models {
                                *mc += 1;
                            }
                        }
                    });
                    m.log(&format!(
                        "carcount stress: submit REFUSED at idx={next_idx} model={model_name} [{}]",
                        read_counts().fmt_line()
                    ));
                }
            }
        }
    }

    // 4. Finish when done submitting (or stopped) and no requests remain in flight.
    let finished = with_state(|s| match &s.job {
        Job::Stress {
            target,
            next_idx,
            stopped_reason,
            ..
        } => (stopped_reason.is_some() || *next_idx >= *target) && s.tracker.pending.is_empty(),
        _ => false,
    });
    if finished {
        let summary = with_state(|s| {
            let text = format_job_summary(&s.job, &s.tracker);
            s.job = Job::Idle;
            text
        });
        m.log(&format!("carcount stress: DONE {summary} [{}]", read_counts().fmt_line()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_parser_accepts_expected_forms_and_caps_stress() {
        let parse = |s: &str| parse_command(s.split_whitespace());
        assert_eq!(parse(""), Ok(Cmd::Status));
        assert_eq!(parse("status"), Ok(Cmd::Status));
        assert_eq!(parse("one"), Ok(Cmd::One));
        assert_eq!(parse("one_noreg"), Ok(Cmd::OneNoReg));
        assert_eq!(parse("clean"), Ok(Cmd::Clean));
        assert_eq!(parse("stress 1"), Ok(Cmd::Stress { count: 1, cycle_models: false }));
        assert_eq!(parse("stress 20"), Ok(Cmd::Stress { count: 20, cycle_models: false }));
        assert_eq!(parse("stress 130"), Ok(Cmd::Stress { count: 130, cycle_models: false }));
        assert_eq!(parse("stress 60 models"), Ok(Cmd::Stress { count: 60, cycle_models: true }));

        assert!(parse("stress").is_err());
        assert!(parse("stress 0").is_err());
        assert!(parse("stress 131").is_err());
        assert!(parse("stress -5").is_err());
        assert!(parse("stress abc").is_err());
        assert!(parse("stress 10 extra").is_err());
        assert!(parse("stress 10 models extra").is_err());
        assert!(parse("one_noreg extra").is_err());
        assert!(parse("status extra").is_err());
        assert!(parse("bogus").is_err());
    }

    #[test]
    fn pe_and_signature_checks_fail_closed() {
        let mut pe = [0u8; 84];
        pe[0..4].copy_from_slice(b"PE\0\0");
        pe[8..12].copy_from_slice(&PE_TIMESTAMP.to_le_bytes());
        pe[80..84].copy_from_slice(&PE_SIZE_OF_IMAGE.to_le_bytes());
        assert!(pe_matches(b"MZ", &pe));
        assert!(!pe_matches(b"XX", &pe));

        let mut wrong_ts = pe;
        wrong_ts[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        assert!(!pe_matches(b"MZ", &wrong_ts));

        let mut wrong_size = pe;
        wrong_size[80..84].copy_from_slice(&0x0B00_0000u32.to_le_bytes());
        assert!(!pe_matches(b"MZ", &wrong_size));

        assert!(verify_code_with(|_, _| true).is_ok());
        assert!(verify_code_with(|rva, _| rva != SET_POP_TYPE).is_err());
        assert!(verify_code_with(|rva, _| rva != LIMIT_CHECK.0).is_err());
        assert!(verify_code_with(|rva, _| rva != VEH_POOL_STORE.0).is_err());
        assert!(verify_code_with(|rva, _| rva != PROT_LIST_INIT.0).is_err());
        assert!(verify_code_with(|rva, _| rva != RECORD_POOL_LEA.0).is_err());
        assert!(verify_code_with(|rva, _| rva != RECORD_POOL_INC.0).is_err());
        assert!(verify_code_with(|rva, _| rva != RECORD_POOL_SIZE_IMM.0).is_err());
        assert!(verify_code_with(|rva, _| rva != P_AADE0_HASH.0).is_err());
        assert!(verify_code_with(|rva, _| rva != P_AADE0_TRAP.0).is_err());
        assert!(verify_code_with(|rva, _| rva != P_AB7A8_HASH.0).is_err());
        assert!(verify_code_with(|rva, _| rva != P_AB7A8_TRAP.0).is_err());
        assert!(verify_code_with(|rva, _| rva != P_AADA8_HASH.0).is_err());
        assert!(verify_code_with(|rva, _| rva != P_AADA8_TRAP.0).is_err());
        assert!(verify_code_with(|rva, _| rva != RESOLVE.0).is_err());
        assert_eq!(PROT_LIST_INIT.0, 0x05EC_C183);
        assert_eq!(PROT_LIST_INIT.1[0], 0x48);
    }

    #[test]
    fn vtable_slot_and_raw_pop_guards() {
        let base = 0x1_4000_0000usize;
        assert!(check_vtable_slot(base + SET_POP_TYPE, base));
        assert!(!check_vtable_slot(base + SET_POP_TYPE + 1, base));
        assert!(!check_vtable_slot(0, base));
        assert!(is_vtable_aligned(0x1_4000_0000));
        assert!(!is_vtable_aligned(0x1_4000_0004));
        assert!(!is_vtable_aligned(0));

        assert_eq!(can_convert_ownership(Some(true)), Ok(()));
        assert!(can_convert_ownership(Some(false)).is_err());
        assert!(can_convert_ownership(None).is_err());

        assert_eq!(convert_failure_stop_reason(Ok((7, 6))), None);
        assert_eq!(convert_failure_stop_reason(Ok((7, 5))), Some("convert failed"));
        assert_eq!(convert_failure_stop_reason(Err("boom")), Some("convert failed"));

        let flags_pop7 = 7u32 << 18;
        let flags_pop6 = 6u32 << 18;
        let flags_pop5 = 5u32 << 18;
        assert_eq!(extract_raw_pop(flags_pop7), 7);
        assert_eq!(extract_raw_pop(flags_pop6 | (7u32 << 22)), 6);
        assert_eq!(can_convert_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop7), Ok(()));
        assert!(can_convert_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop6).is_err());
        assert!(can_convert_raw_pop(ENTITY_TYPE_VEHICLE, flags_pop5).is_err());
        assert!(can_convert_raw_pop(1, flags_pop7).is_err());
    }

    #[test]
    fn vehicle_pool_header_and_margin_decisions() {
        let make = |items: u64, size: u32, cap: u32, used: u32, flags: u64, mask: u32| {
            let mut b = [0u8; 52];
            b[0..8].copy_from_slice(&items.to_le_bytes());
            b[8..12].copy_from_slice(&size.to_le_bytes());
            b[12..16].copy_from_slice(&cap.to_le_bytes());
            b[16..20].copy_from_slice(&used.to_le_bytes());
            b[40..48].copy_from_slice(&flags.to_le_bytes());
            b[48..52].copy_from_slice(&mask.to_le_bytes());
            b
        };
        assert_eq!(
            parse_vehicle_pool_header(&make(0x2_0000, 0x100, 300, 55, 0x3_0000, 0x1FFFF)),
            Some(PoolSlots { used: 55, capacity: 300 })
        );
        // Wrong elem size, zero cap, used > cap, missing pointers, zero mask all fail closed.
        assert_eq!(parse_vehicle_pool_header(&make(0x2_0000, 0x200, 300, 55, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_vehicle_pool_header(&make(0x2_0000, 0x100, 0, 0, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_vehicle_pool_header(&make(0x2_0000, 0x100, 100, 101, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_vehicle_pool_header(&make(0, 0x100, 300, 55, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_vehicle_pool_header(&make(0x2_0000, 0x100, 300, 55, 0, 0x1FFFF)), None);
        assert_eq!(parse_vehicle_pool_header(&make(0x2_0000, 0x100, 300, 55, 0x3_0000, 0)), None);
        assert_eq!(parse_vehicle_pool_header(&make(0x2_0000, 0x100, 5000, 1, 0x3_0000, 0x1FFFF)), None);

        let ok = CountsSnapshot {
            pop7: Some(2),
            in_flight: Some(0),
            pop6: Some(0),
            prot_used: Some(2),
            prot_cap: Some(500),
            veh_pool: Some(PoolSlots { used: 260, capacity: 300 }),
            drawables: Some(PoolSlots { used: 176, capacity: 200 }),
            record_pool: Some(PoolSlots { used: 76, capacity: 100 }),
            p_aade0: Some(PoolSlots { used: 112, capacity: 136 }),
            p_ab7a8: Some(PoolSlots { used: 205, capacity: 229 }),
            p_aada8: Some(PoolSlots { used: 256, capacity: 280 }),
        };
        assert_eq!(stress_should_stop(ok), None);
        assert_eq!(stress_should_stop(CountsSnapshot { veh_pool: None, ..ok }), Some("vehicle pool unreadable"));
        assert_eq!(
            stress_should_stop(CountsSnapshot { veh_pool: Some(PoolSlots { used: 261, capacity: 300 }), ..ok }),
            Some("vehicle pool below safe free margin")
        );
        assert_eq!(stress_should_stop(CountsSnapshot { drawables: None, ..ok }), Some("drawables pool unreadable"));
        assert_eq!(
            stress_should_stop(CountsSnapshot { drawables: Some(PoolSlots { used: 177, capacity: 200 }), ..ok }),
            Some("drawables pool below safe free margin")
        );
        assert_eq!(stress_should_stop(CountsSnapshot { record_pool: None, ..ok }), Some("record pool unreadable"));
        assert_eq!(
            stress_should_stop(CountsSnapshot { record_pool: Some(PoolSlots { used: 77, capacity: 100 }), ..ok }),
            Some("record pool below safe free margin")
        );
        assert_eq!(stress_should_stop(CountsSnapshot { p_aade0: None, ..ok }), Some("pool 0x99AADE0 unreadable"));
        assert_eq!(
            stress_should_stop(CountsSnapshot { p_aade0: Some(PoolSlots { used: 113, capacity: 136 }), ..ok }),
            Some("pool 0x99AADE0 below safe free margin")
        );
        assert_eq!(stress_should_stop(CountsSnapshot { p_ab7a8: None, ..ok }), Some("pool 0x99AB7A8 unreadable"));
        assert_eq!(
            stress_should_stop(CountsSnapshot { p_ab7a8: Some(PoolSlots { used: 206, capacity: 229 }), ..ok }),
            Some("pool 0x99AB7A8 below safe free margin")
        );
        assert_eq!(stress_should_stop(CountsSnapshot { p_aada8: None, ..ok }), Some("pool 0x99AADA8 unreadable"));
        assert_eq!(
            stress_should_stop(CountsSnapshot { p_aada8: Some(PoolSlots { used: 257, capacity: 280 }), ..ok }),
            Some("pool 0x99AADA8 below safe free margin")
        );

        let make_rec = |items: u64, size: u32, cap: u32, used: u32, head: u32, flags: u64, mask: u32| {
            let mut b = [0u8; 52];
            b[0..8].copy_from_slice(&items.to_le_bytes());
            b[8..12].copy_from_slice(&size.to_le_bytes());
            b[12..16].copy_from_slice(&cap.to_le_bytes());
            b[16..20].copy_from_slice(&used.to_le_bytes());
            b[32..36].copy_from_slice(&head.to_le_bytes());
            b[40..48].copy_from_slice(&flags.to_le_bytes());
            b[48..52].copy_from_slice(&mask.to_le_bytes());
            b
        };
        assert_eq!(
            parse_record_pool_header(&make_rec(0x2_0000, 0x78, 256, 40, 12, 0x3_0000, 0x1FFFF)),
            Some(PoolSlots { used: 40, capacity: 256 })
        );
        assert_eq!(
            parse_std_pool_header(&make_rec(0x2_0000, POOL_AADE0_ELEM_SIZE, 136, 10, 5, 0x3_0000, 0x1FFFF), POOL_AADE0_ELEM_SIZE),
            Some(PoolSlots { used: 10, capacity: 136 })
        );
        assert_eq!(
            parse_std_pool_header(&make_rec(0x2_0000, POOL_AB7A8_ELEM_SIZE, 229, 10, 5, 0x3_0000, 0x1FFFF), POOL_AB7A8_ELEM_SIZE),
            Some(PoolSlots { used: 10, capacity: 229 })
        );
        assert_eq!(
            parse_std_pool_header(&make_rec(0x2_0000, POOL_AADA8_ELEM_SIZE, 280, 10, 5, 0x3_0000, 0x1FFFF), POOL_AADA8_ELEM_SIZE),
            Some(PoolSlots { used: 10, capacity: 280 })
        );
        assert_eq!(
            parse_std_pool_header(&make_rec(0x2_0000, 0x100, 136, 10, 5, 0x3_0000, 0x1FFFF), POOL_AADE0_ELEM_SIZE),
            None
        );
        assert_eq!(
            parse_record_pool_header(&make_rec(0x2_0000, 0x78, 256, 256, 0x1FFFE, 0x3_0000, 0x1FFFF)),
            Some(PoolSlots { used: 256, capacity: 256 })
        );
        assert_eq!(parse_record_pool_header(&make_rec(0x2_0000, 0x80, 256, 40, 12, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_record_pool_header(&make_rec(0x2_0000, 0x78, 256, 40, 12, 0x3_0000, 0xFFFF)), None);
        assert_eq!(parse_record_pool_header(&make_rec(0x2_0000, 0x78, 256, 40, 0x1FFFE, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_record_pool_header(&make_rec(0x2_0000, 0x78, 256, 256, 0, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_record_pool_header(&make_rec(0x2_0000, 0x78, 256, 40, 256, 0x3_0000, 0x1FFFF)), None);
        assert_eq!(parse_record_pool_header(&make_rec(0x2_0000, 0x78, 0, 0, 0x1FFFE, 0x3_0000, 0x1FFFF)), None);
    }

    #[test]
    fn startup_probe_formatting_and_traffic_models_are_valid() {
        assert_eq!(format_startup_probe_entry(None, None), "unreadable");
        assert_eq!(format_startup_probe_entry(Some(0), None), "null");
        assert_eq!(
            format_startup_probe_entry(Some(0x1234_0000), Some(PoolSlots { used: 10, capacity: 136 })),
            "set(0x12340000,cap=136,used=10)"
        );
        assert_eq!(
            format_startup_probe_entry(Some(0x1234_0000), None),
            "set(0x12340000,cap=?)"
        );
        assert!((20..=30).contains(&TRAFFIC_MODELS.len()));
        let mut seen = std::collections::HashSet::new();
        for &(name, hash) in TRAFFIC_MODELS {
            assert!(!name.is_empty());
            assert!(hash != 0);
            assert!(seen.insert(hash), "duplicate model {name}");
        }
        assert!(noreg_pre_step_due(0, Duration::ZERO));
        assert!(!noreg_pre_step_due(1, Duration::from_millis(500)));
        assert!(noreg_pre_step_due(1, Duration::from_secs(1)));
        assert!(!noreg_pre_step_due(2, Duration::from_secs(4)));
        assert!(noreg_pre_step_due(2, Duration::from_secs(5)));
        assert!(!noreg_post_step_due(0, Duration::from_millis(500)));
        assert!(noreg_post_step_due(0, Duration::from_secs(1)));
        assert!(noreg_post_step_due(1, Duration::from_secs(5)));
    }

    #[test]
    fn tick_does_not_initialize_state_before_use() {
        let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        assert!(g.is_none());
        drop(g);
        assert!(is_state_idle());
        let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        assert!(g.is_none());
    }

    #[test]
    fn tracker_owns_only_created_cars_and_drains_cleanly() {
        let mut t = Tracker::default();
        let now = Instant::now();
        let g1 = Guid { low: 10, high: 1 };
        let g2 = Guid { low: 11, high: 2 };
        let outsider = Guid { low: 99, high: 9 };

        t.add_pending(41, now);
        t.add_pending(41, now);
        t.add_pending(42, now);
        assert_eq!(t.pending.len(), 2);
        assert!(t.take_pending(41));
        assert!(!t.take_pending(41));

        assert!(t.add_car(g1));
        assert!(!t.add_car(g1));
        assert!(!t.add_car(Guid::NONE));
        assert!(t.add_unregistered(g2));
        assert!(t.owns(g1) && t.owns(g2) && !t.owns(outsider));
        assert_eq!(t.unregistered, vec![g2]);
        t.mark_registered(g2);
        assert!(t.unregistered.is_empty());
        let g3 = Guid { low: 12, high: 3 };
        assert!(t.add_unregistered(g3));

        let (p, c, u) = t.drain_all();
        assert_eq!(p, vec![42]);
        assert_eq!(c, vec![g1, g2, g3]);
        assert_eq!(u, vec![g3]);
        assert!(t.pending.is_empty() && t.cars.is_empty() && t.unregistered.is_empty());
        assert!(!t.owns(g1));
    }

    #[test]
    fn grid_places_cars_without_overlap() {
        let mut pts: Vec<(f32, f32)> = Vec::new();
        for i in 0..STRESS_MAX as usize {
            let (x, y) = grid_offset(i);
            assert!(x.is_finite() && y.is_finite());
            for &(ox, oy) in &pts {
                let d = ((x - ox).powi(2) + (y - oy).powi(2)).sqrt();
                assert!(d >= 6.0, "cars too close: {i} d={d}");
            }
            pts.push((x, y));
        }
    }
}
