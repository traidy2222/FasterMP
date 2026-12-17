//! `car.handling()`: the handling numbers of the car you are in, read only.
//!
//! The game keeps a car's handling in sections: `ChassisHandlingData`
//! (`0xB4E0F8B0`), `WheelsHandlingData` (`0xEDF48412`), `SuspensionHandlingData`
//! (`0xC746F5ED`), `DrivetrainHandlingData` (`0x6FDD2F18`) and
//! `EngineHandlingData` (`0x88D3A1A3`), each name proven by its joaat. A car reaches them through its section map: a hash
//! table found from the car's entity id, whose value is an index into a list
//! of section pointers. This reads that table the way the title's own code
//! does (the tyre-burst check takes the wheels section from it), copies
//! the named fields out and writes nothing.
//!
//! It runs only on the one game build whose code was read (GTA VI Xbox Series
//! 1.0.2.1, PE stamp `0x6af7_83d4`, `SizeOfImage 0x0b06_d000`). The build stamp,
//! the first bytes of the three functions it calls and the size and name hash of
//! each section's format record are all checked first, as `vehicle_lights.rs`
//! checks its lights part. If any check fails, or any pointer is odd, it gives
//! nothing and says why. Every read of memory goes through `ReadProcessMemory` on
//! our own process, so an unmapped page is a refusal and not a crash. Three of
//! the game's own functions are also called (see `read_live`): the guid to
//! entity resolver and the two getters. What goes in is checked first, and what
//! comes out is only read.
//!
//! Only fields whose offset and name were both read in the title's format table
//! are given. Values are as the game stores them (no unit is changed).

use std::sync::{Mutex, OnceLock};

use larp_mod_api::{Guid, Mod, game};

use crate::world;

// ---------------------------------------------------------------------------
// The exact build and what is read from it
// ---------------------------------------------------------------------------

#[cfg_attr(test, allow(dead_code))]
const PE_TIMESTAMP_1021: u32 = 0x6AF7_83D4;
#[cfg_attr(test, allow(dead_code))]
const PE_IMAGE_SIZE_1021: u32 = 0x0B06_D000;
/// Entity guid to `CVehicle*`: the function every vehicle native starts with.
#[cfg_attr(test, allow(dead_code))]
const RESOLVE_VEH: usize = 0x00D3_5050;
#[cfg_attr(test, allow(dead_code))]
const RESOLVE_VEH_BYTES: [u8; 8] = [0x56, 0x48, 0x83, 0xEC, 0x20, 0xE8, 0x76, 0x22];
/// Entity id to the car's section map ("C17").
#[cfg_attr(test, allow(dead_code))]
const GET_C17: usize = 0x04FE_37F0;
#[cfg_attr(test, allow(dead_code))]
const GET_C17_BYTES: [u8; 24] = [
    0x89, 0xC8, 0x25, 0x00, 0x00, 0x3E, 0x00, 0x3D, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3A, 0x81, 0xE1,
    0xFF, 0xFF, 0x01, 0x00, 0x0F, 0xAF, 0x0D, 0xD9,
];
/// Entity id to the car's gearbox part ("C10").
#[cfg_attr(test, allow(dead_code))]
const GET_C10: usize = 0x0505_6860;
#[cfg_attr(test, allow(dead_code))]
const GET_C10_BYTES: [u8; 24] = [
    0x89, 0xC8, 0x25, 0x00, 0x00, 0x3E, 0x00, 0x3D, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3A, 0x81, 0xE1,
    0xFF, 0xFF, 0x01, 0x00, 0x0F, 0xAF, 0x0D, 0x69,
];
#[cfg_attr(test, allow(dead_code))]
const OFF_ENTITY_TYPE: usize = 0x30;
#[cfg_attr(test, allow(dead_code))]
const OFF_ENTITY_ID: usize = 0x9C;
/// What both getters check first on the entity id they are given: the kind bits
/// (`and eax, 0x3E0000; cmp eax, 0x40000`, the opening bytes that
/// `GET_C17_BYTES` and `GET_C10_BYTES` pin). The same test as `carinput.rs`.
#[cfg_attr(test, allow(dead_code))]
const ID_KIND_MASK: u32 = 0x003E_0000;
#[cfg_attr(test, allow(dead_code))]
const ID_KIND_VEHICLE: u32 = 0x0004_0000;

/// C17: the hash table's group count (a power of two) and its groups.
const C17_COUNT: usize = 0x30;
const C17_GROUPS: usize = 0x38;
/// C17: the list of section pointers a table value indexes.
const C17_LIST: usize = 0x28;
/// A group is 16 control bytes then 16 entries of `{u32 key, u32 value}`.
const GROUP_SIZE: usize = 0x90;
const GROUP_ENTRIES: usize = 0x10;
/// A control byte of this value marks an empty slot: a probe stops at it.
const EMPTY: u8 = 0x80;
/// The key of a section is the `u32` at this offset of the object the title keeps
/// a pointer to in the section's format record.
const KEY_OFFSET: usize = 0x68;
/// Bounds that no real table passes: a bad pointer is refused, never followed far.
const MAX_GROUPS: u32 = 1 << 16;
const MAX_LIST_INDEX: u32 = 4096;

/// C10: the gear count, and the pointer to one section.
const C10_GEAR_COUNT: usize = 0xE4;
const C10_SECTION: usize = 0x18;
const MAX_GEARS: u32 = 20;
/// Drivetrain: the gear ratios list, 16 bytes. Its layout is not proven, so only
/// the trace shows the raw words.
const DRIVETRAIN_GEARS: usize = 0xB8;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    F32,
    Vec3,
}

struct Field {
    name: &'static str,
    at: usize,
    kind: Kind,
}

struct Section {
    name: &'static str,
    /// Where the title keeps the pointer to this section's format object (an
    /// offset in the image), and the name hash and size of its record, which sit
    /// 0x10 and 0x14 further on.
    record: usize,
    hash: u32,
    size: u32,
    fields: &'static [Field],
}

const fn f(name: &'static str, at: usize) -> Field {
    Field {
        name,
        at,
        kind: Kind::F32,
    }
}

const CHASSIS: &[Field] = &[
    f("mass", 0x08),
    f("drag", 0x0C),
    Field {
        name: "inertia",
        at: 0x30,
        kind: Kind::Vec3,
    },
];
const WHEELS: &[Field] = &[
    f("steering_lock", 0x08),
    // `fDriveBias`: the FRONT share of the drive, 0 to 1. The two fields after
    // it (`fDriveBiasFront`, `fDriveBiasRear`) are not read: the game's own
    // handling file holds nothing in them on any car.
    f("drive_bias", 0x60),
    f("brake_force", 0xB4),
    f("brake_bias", 0xB8),
    f("handbrake_force", 0xCC),
    f("abs_bias", 0xDC),
    f("traction_bias", 0x100),
    f("wheel_mass", 0x188),
    f("front_toe", 0x19C),
    f("rear_toe", 0x1A0),
];
const SUSPENSION: &[Field] = &[
    f("compression_damping", 0x08),
    f("rebound_damping", 0x0C),
    f("upper_limit", 0x8C),
    f("lower_limit", 0x90),
    f("raise", 0x9C),
    f("anti_roll", 0xAC),
];
const DRIVETRAIN: &[Field] = &[f("speed_limiter", 0xA4), f("final_drive", 0xD8)];
const ENGINE: &[Field] = &[f("inertia", 0x18)];

/// The section's name in the answer, then the record it is checked against. For
/// the suspension that record is `SuspensionInfo` (`0xBDAF2DC0`, 0xF0 bytes): ONE
/// axle's record. The section the game's handling file names is
/// `SuspensionHandlingData` (`0xC746F5ED`, 0x48 bytes), which holds an ARRAY of
/// these, one per axle, each with an `Axles` bitset. Which of the two the
/// car's map holds under this key is not known until a run: see `SUSPENSION_BOX`.
const SECTIONS: &[Section] = &[
    Section {
        name: "chassis",
        record: 0x06DC_9DC8,
        hash: 0xB4E0_F8B0,
        size: 0xD0,
        fields: CHASSIS,
    },
    Section {
        name: "wheels",
        record: 0x06DC_9BC0,
        hash: 0xEDF4_8412,
        size: 0x210,
        fields: WHEELS,
    },
    Section {
        name: "suspension",
        record: 0x06C3_C4F8,
        hash: 0xBDAF_2DC0,
        size: 0xF0,
        fields: SUSPENSION,
    },
    Section {
        name: "drivetrain",
        record: 0x06C3_E460,
        hash: 0x6FDD_2F18,
        size: 0xF8,
        fields: DRIVETRAIN,
    },
    Section {
        name: "engine",
        record: 0x06D7_A268,
        hash: 0x88D3_A1A3,
        size: 0x160,
        fields: ENGINE,
    },
];
const DRIVETRAIN_AT: usize = 3;
#[cfg(test)]
const SUSPENSION_AT: usize = 2;

/// The container the game's file names `SuspensionHandlingData` (`0xC746F5ED`).
/// Not read for numbers: its array's in-memory layout and the `Axles` offset are
/// not proven. The trace only asks whether the car's map holds it, and where, and
/// shows the array's 16 raw bytes (`+0x08`) and the one bitset of the axle record
/// (`+0xD8`, the only bitset in it [INFERRED to be `Axles`]), so one run settles
/// whether `suspension` is one axle or the container, and how front and rear sit.
const SUSPENSION_BOX: Section = Section {
    name: "suspension_box",
    record: 0x06C3_C930,
    hash: 0xC746_F5ED,
    size: 0x48,
    fields: &[],
};
const BOX_ARRAY: usize = 0x08;
const AXLE_BITSET: usize = 0xD8;

// ---------------------------------------------------------------------------
// Memory, read through a trait so a test can lay a fake car out in a buffer
// ---------------------------------------------------------------------------

pub(crate) trait Mem {
    /// Fills `out` from `at`, or says it could not (unmapped, or too low).
    fn read(&self, at: usize, out: &mut [u8]) -> bool;
}

fn rd<const N: usize>(mem: &dyn Mem, at: usize) -> Option<[u8; N]> {
    at.checked_add(N)?;
    let mut out = [0u8; N];
    mem.read(at, &mut out).then_some(out)
}
fn rd_u32(mem: &dyn Mem, at: usize) -> Option<u32> {
    rd(mem, at).map(u32::from_le_bytes)
}
fn rd_u64(mem: &dyn Mem, at: usize) -> Option<u64> {
    rd(mem, at).map(u64::from_le_bytes)
}
fn rd_f32(mem: &dyn Mem, at: usize) -> Option<f32> {
    rd(mem, at)
        .map(f32::from_le_bytes)
        .filter(|v| v.is_finite())
}
/// A pointer the title could really hold: not null, not in the first 64 KiB.
fn ptr(v: u64) -> Option<usize> {
    usize::try_from(v).ok().filter(|p| *p >= 0x10000)
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadProcessMemory(
        process: isize,
        at: *const u8,
        to: *mut u8,
        size: usize,
        got: *mut usize,
    ) -> i32;
}

/// Our own process, read with `ReadProcessMemory` so an unmapped page returns 0
/// instead of faulting.
#[cfg_attr(test, allow(dead_code))]
struct Own;
impl Mem for Own {
    #[cfg(windows)]
    fn read(&self, at: usize, out: &mut [u8]) -> bool {
        if at < 0x10000 || at.checked_add(out.len()).is_none() {
            return false;
        }
        let mut got = 0;
        // SAFETY: reads only our own process, into a buffer of exactly this size.
        let ok = unsafe {
            ReadProcessMemory(-1, at as *const u8, out.as_mut_ptr(), out.len(), &mut got)
        };
        ok != 0 && got == out.len()
    }
    #[cfg(not(windows))]
    fn read(&self, _at: usize, _out: &mut [u8]) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// The section map
// ---------------------------------------------------------------------------

/// The 32-bit finaliser the title hashes a section key with.
fn mix(mut h: u32) -> u32 {
    h ^= h >> 16;
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    h ^ (h >> 16)
}

/// The list index the car's section map holds for `key`, as the title's lookup
/// finds it: a group by the hash, the 7-bit tag in its control bytes, the key in
/// the matching entry, the next group when none is empty.
fn section_index(mem: &dyn Mem, c17: usize, key: u32) -> Option<u32> {
    let groups = rd_u32(mem, c17.checked_add(C17_COUNT)?)?;
    if groups == 0 || !groups.is_power_of_two() || groups > MAX_GROUPS {
        return None;
    }
    let base = ptr(rd_u64(mem, c17.checked_add(C17_GROUPS)?)?)?;
    let h = mix(key);
    let tag = (h & 0x7F) as u8;
    let mut group = (h >> 7) & (groups - 1);
    for _ in 0..groups {
        let at = base.checked_add(group as usize * GROUP_SIZE)?;
        let bytes: [u8; GROUP_SIZE] = rd(mem, at)?;
        for i in 0..GROUP_ENTRIES {
            let entry = GROUP_ENTRIES + i * 8;
            if bytes[i] == tag
                && u32::from_le_bytes(bytes[entry..entry + 4].try_into().ok()?) == key
            {
                return Some(u32::from_le_bytes(
                    bytes[entry + 4..entry + 8].try_into().ok()?,
                ));
            }
        }
        if bytes[..GROUP_ENTRIES].contains(&EMPTY) {
            return None;
        }
        group = (group + 1) & (groups - 1);
    }
    None
}

/// The section the car's map holds for `key`: its address, or `None`.
fn section_ptr(mem: &dyn Mem, c17: usize, key: u32) -> Option<usize> {
    let index = section_index(mem, c17, key).filter(|i| *i < MAX_LIST_INDEX)?;
    let list = ptr(rd_u64(mem, c17.checked_add(C17_LIST)?)?)?;
    ptr(rd_u64(mem, list.checked_add(index as usize * 8)?)?)
}

/// The key of a section, from the object the title keeps for it.
fn section_key(mem: &dyn Mem, base: usize, s: &Section) -> Result<u32, String> {
    let bad = || format!("The {} section's record is not as expected.", s.name);
    let record = base.checked_add(s.record).ok_or_else(bad)?;
    if rd_u32(mem, record + 0x10) != Some(s.hash) || rd_u32(mem, record + 0x14) != Some(s.size) {
        return Err(bad());
    }
    let object = rd_u64(mem, record).and_then(ptr).ok_or_else(bad)?;
    rd_u32(mem, object.checked_add(KEY_OFFSET).ok_or_else(bad)?)
        .filter(|k| *k != 0)
        .ok_or_else(bad)
}

// ---------------------------------------------------------------------------
// What a read gives
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Val {
    Num(f32),
    Vec3([f32; 3]),
    Whole(u32),
}

/// Addresses only, for the G54 check: nothing the game holds as a value.
#[derive(Default, Clone, PartialEq, Debug)]
pub(crate) struct Probe {
    /// The car's section map and the list of section pointers it holds.
    pub c17: usize,
    pub list: usize,
    /// Each section's address, by name, as the map gave it.
    pub slots: Vec<(&'static str, usize)>,
    /// The section the gearbox part points at, and whether it is the drivetrain.
    pub c10_section: usize,
    pub c10_is_drivetrain: bool,
    /// The 16 raw bytes at the drivetrain's gear list, as two words.
    pub gear_words: Option<[u64; 2]>,
    /// Where the car's map holds the `SuspensionHandlingData` container, if it
    /// does, and the raw 16 bytes of its array (as two words).
    pub box_slot: Option<usize>,
    pub box_array_words: Option<[u64; 2]>,
    /// The raw bitset word at `+0xD8` of the section read as `suspension`.
    pub axle_word: Option<u32>,
}

#[derive(Default, Clone, Debug)]
pub(crate) struct Reading {
    pub sections: Vec<(&'static str, Vec<(&'static str, Val)>)>,
    /// Sections this car's map did not give or that read oddly.
    pub missing: Vec<&'static str>,
    pub probe: Probe,
}

fn read_fields(mem: &dyn Mem, at: usize, fields: &[Field]) -> Option<Vec<(&'static str, Val)>> {
    fields
        .iter()
        .map(|fl| {
            let p = at.checked_add(fl.at)?;
            let v = match fl.kind {
                Kind::F32 => Val::Num(rd_f32(mem, p)?),
                Kind::Vec3 => {
                    Val::Vec3([rd_f32(mem, p)?, rd_f32(mem, p + 4)?, rd_f32(mem, p + 8)?])
                }
            };
            Some((fl.name, v))
        })
        .collect()
}

/// Reads one car, given its section map (`c17`) and gearbox part (`c10`), with
/// the image at `base`. Sections are independent: one that fails is named in
/// `missing`, and the others still read. Fails only when nothing can be read.
fn read_car(mem: &dyn Mem, base: usize, c17: usize, c10: usize) -> Result<Reading, String> {
    let mut out = Reading::default();
    out.probe.c17 = c17;
    out.probe.list = rd_u64(mem, c17 + C17_LIST).and_then(ptr).unwrap_or(0);
    for (n, s) in SECTIONS.iter().enumerate() {
        let at = section_key(mem, base, s)
            .ok()
            .and_then(|key| section_ptr(mem, c17, key));
        let fields = at.and_then(|at| {
            out.probe.slots.push((s.name, at));
            let mut fields = read_fields(mem, at, s.fields)?;
            if n == DRIVETRAIN_AT {
                let count = rd_u32(mem, c10 + C10_GEAR_COUNT).filter(|c| *c <= MAX_GEARS)?;
                fields.push(("gear_count", Val::Whole(count)));
            }
            Some(fields)
        });
        match fields {
            Some(fields) => out.sections.push((s.name, fields)),
            None => out.missing.push(s.name),
        }
    }
    if out.sections.is_empty() {
        return Err("This car's handling sections could not be read.".into());
    }
    let slot = |name| {
        out.probe
            .slots
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, a)| *a)
    };
    let axle_word = slot("suspension")
        .and_then(|a| a.checked_add(AXLE_BITSET))
        .and_then(|at| rd_u32(mem, at));
    out.probe.axle_word = axle_word;
    out.probe.box_slot = section_key(mem, base, &SUSPENSION_BOX)
        .ok()
        .and_then(|key| section_ptr(mem, c17, key));
    out.probe.box_array_words = out.probe.box_slot.and_then(|b| {
        let at = b.checked_add(BOX_ARRAY)?;
        Some([rd_u64(mem, at)?, rd_u64(mem, at + 8)?])
    });
    let drivetrain = out
        .probe
        .slots
        .iter()
        .find(|(n, _)| *n == "drivetrain")
        .map(|(_, a)| *a);
    out.probe.c10_section = rd_u64(mem, c10 + C10_SECTION).and_then(ptr).unwrap_or(0);
    out.probe.c10_is_drivetrain = drivetrain.is_some_and(|d| d == out.probe.c10_section);
    out.probe.gear_words = drivetrain.and_then(|d| {
        let at = d.checked_add(DRIVETRAIN_GEARS)?;
        Some([rd_u64(mem, at)?, rd_u64(mem, at + 8)?])
    });
    Ok(out)
}

// ---------------------------------------------------------------------------
// The build check and the live read
// ---------------------------------------------------------------------------

/// Whether the image at `base` is the build this was written against: the PE
/// stamp and size, and the first bytes of the three functions called.
fn build_ok(mem: &dyn Mem, base: usize) -> bool {
    let Some(pe) = rd_u32(mem, base + 0x3C)
        .filter(|off| *off <= 0x300)
        .and_then(|off| base.checked_add(off as usize))
    else {
        return false;
    };
    rd::<2>(mem, base) == Some(*b"MZ")
        && rd::<4>(mem, pe) == Some(*b"PE\0\0")
        && rd_u32(mem, pe + 8) == Some(PE_TIMESTAMP_1021)
        && rd_u32(mem, pe + 80) == Some(PE_IMAGE_SIZE_1021)
        && rd::<8>(mem, base + RESOLVE_VEH) == Some(RESOLVE_VEH_BYTES)
        && rd::<24>(mem, base + GET_C17) == Some(GET_C17_BYTES)
        && rd::<24>(mem, base + GET_C10) == Some(GET_C10_BYTES)
}

#[repr(C, align(16))]
#[cfg_attr(test, allow(dead_code))]
struct GuidWords([u64; 2]);

/// Whether `id` is the id of a vehicle: the test the getters make first.
#[cfg_attr(test, allow(dead_code))]
fn is_vehicle_id(id: u32) -> bool {
    id & ID_KIND_MASK == ID_KIND_VEHICLE
}

/// The car's own handling, under the title's native lock. Read only.
#[cfg(not(test))]
fn read_live(veh: Guid) -> Result<Reading, String> {
    if !veh.is_some() {
        return Err("The car could not be found.".to_owned());
    }
    let words = GuidWords([veh.low, veh.high]);
    crate::pool::with_native_lock(|base| {
        let mem = Own;
        if !build_ok(&mem, base) {
            return Err("Handling is not read on this game build.".to_owned());
        }
        // SAFETY: the build stamp and the first bytes of all three functions were
        // checked just above, and this runs under the native lock, so the car
        // cannot go between the steps. Memory is only READ, through
        // `ReadProcessMemory`, but three game functions are CALLED here:
        //  - the resolver takes a guid and gives the entity or 0. Every vehicle
        //    native starts with it on a script's guid, `carinput.rs` calls it the
        //    same way, and the burnout native built on it gives 0 for a missing
        //    guid. This read has not been checked against the resolver's own code,
        //    so it trusts nothing it returns: the entity must be at least 0x10000,
        //    readable, of the vehicle type, or the read stops.
        //  - the two getters take an entity id and give a pointer. The id is the
        //    one just read from that live entity, and it is checked for the
        //    vehicle kind first (the test they make as their first instructions).
        //    What they return must be at least 0x10000 and is then only read,
        //    never called or written.
        let (c17, c10) = unsafe {
            let resolve: extern "system" fn(*const GuidWords) -> usize =
                std::mem::transmute(base + RESOLVE_VEH);
            let entity = resolve(&words);
            let is_car = entity >= 0x10000 && rd::<1>(&mem, entity + OFF_ENTITY_TYPE) == Some([2]);
            let id = is_car
                .then(|| rd_u32(&mem, entity + OFF_ENTITY_ID))
                .flatten()
                .filter(|id| is_vehicle_id(*id));
            let Some(id) = id else {
                return Err("The car could not be found.".to_owned());
            };
            let get17: extern "system" fn(u32) -> usize = std::mem::transmute(base + GET_C17);
            let get10: extern "system" fn(u32) -> usize = std::mem::transmute(base + GET_C10);
            (get17(id), get10(id))
        };
        if c17 < 0x10000 || c10 < 0x10000 {
            return Err("This car has no handling sections.".to_owned());
        }
        read_car(&mem, base, c17, c10)
    })
    .unwrap_or_else(|| Err("The game is not ready.".to_owned()))
}

/// Unit tests run outside the game process: never scan the test runner's
/// address space, so the read says it cannot.
#[cfg(test)]
fn read_live(_veh: Guid) -> Result<Reading, String> {
    Err("Handling is not read on this game build.".to_owned())
}

/// The last reads, one per car, all from one frame. A script that polls every
/// frame reads a car's memory once per frame; a second ask in that frame gets
/// the same answer for free. Cleared when the frame changes, so nothing is
/// older than the frame it was read in.
#[derive(Default)]
struct FrameCache {
    frame: u64,
    cars: Vec<(Guid, Result<Reading, String>)>,
}

/// Cars a frame can hold: the player is in one, so one in practice.
const FRAME_CACHE_CARS: usize = 4;

impl FrameCache {
    /// The cached answer for `car` in `frame`, else `read`'s, kept for the rest
    /// of the frame. The bool says whether `read` was called.
    fn get(
        &mut self,
        frame: u64,
        car: Guid,
        read: impl FnOnce() -> Result<Reading, String>,
    ) -> (Result<Reading, String>, bool) {
        if self.frame != frame {
            self.cars.clear();
            self.frame = frame;
        }
        if let Some((_, got)) = self.cars.iter().find(|(g, _)| *g == car) {
            return (got.clone(), false);
        }
        let got = read();
        if self.cars.len() >= FRAME_CACHE_CARS {
            drop(self.cars.remove(0));
        }
        self.cars.push((car, got.clone()));
        (got, true)
    }
}

static FRAME_CACHE: Mutex<Option<FrameCache>> = Mutex::new(None);

/// The car the player is in, or why not. Read once per car per frame.
pub(crate) fn current(m: &Mod) -> Result<(Reading, Option<u64>), String> {
    let car = game::player_ped(m)
        .and_then(|me| world::vehicle_of(m, me))
        .ok_or("You are not in a car.")?;
    let model = world::model_of(m, car);
    let (reading, fresh) = FRAME_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(FrameCache::default)
        .get(m.tick_count(), car, || read_live(car));
    let reading = reading?;
    if fresh {
        trace(m, &reading, model);
    }
    Ok((reading, model))
}

/// Whether `SIXM_HANDLING_TRACE=1` was set when the game started: a local check
/// of the section map (G54), off in a normal run.
pub(crate) fn trace_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("SIXM_HANDLING_TRACE").as_deref() == Ok("1"))
}

fn trace(m: &Mod, r: &Reading, model: Option<u64>) {
    if !trace_on() {
        return;
    }
    m.log(&format!("handling-trace: {}", trace_line(r, model)));
}

/// One line of addresses for a read: the map, its list, each section's address,
/// and the checks the plan asks for. No handling value is in it.
pub(crate) fn trace_line(r: &Reading, model: Option<u64>) -> String {
    let p = &r.probe;
    let slots: Vec<String> = p.slots.iter().map(|(n, a)| format!("{n}={a:#x}")).collect();
    let gears = p
        .gear_words
        .map_or("unread".to_owned(), |[a, b]| format!("{a:#x},{b:#x}"));
    format!(
        "model {} c17 {:#x} list {:#x} {} gearbox-section {:#x} is-drivetrain {} gear-list-words {} suspension-box {} box-array-words {} axle-word {} missing {:?}",
        model.map_or("?".to_owned(), |m| format!("{m:#x}")),
        p.c17,
        p.list,
        slots.join(" "),
        p.c10_section,
        p.c10_is_drivetrain,
        gears,
        p.box_slot.map_or("none".to_owned(), |a| format!("{a:#x}")),
        p.box_array_words
            .map_or("unread".to_owned(), |[a, b]| format!("{a:#x},{b:#x}")),
        p.axle_word
            .map_or("unread".to_owned(), |w| format!("{w:#x}")),
        r.missing,
    )
}

// ---------------------------------------------------------------------------
// Tests: a fake car laid out in a buffer, with made-up numbers
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A sparse address space: regions of bytes at addresses.
    #[derive(Default)]
    struct Fake(BTreeMap<usize, Vec<u8>>);
    impl Mem for Fake {
        fn read(&self, at: usize, out: &mut [u8]) -> bool {
            if at < 0x10000 {
                return false;
            }
            self.0
                .range(..=at)
                .next_back()
                .is_some_and(|(start, bytes)| {
                    let off = at - start;
                    off + out.len() <= bytes.len() && {
                        out.copy_from_slice(&bytes[off..off + out.len()]);
                        true
                    }
                })
        }
    }
    impl Fake {
        fn put(&mut self, at: usize, bytes: Vec<u8>) {
            self.0.insert(at, bytes);
        }
        fn put_u32(&mut self, at: usize, v: u32) {
            self.put(at, v.to_le_bytes().to_vec());
        }
        fn put_u64(&mut self, at: usize, v: u64) {
            self.put(at, v.to_le_bytes().to_vec());
        }
    }

    const BASE: usize = 0x1000_0000;
    const MAP: usize = 0x2000_0000;
    const GROUPS_AT: usize = 0x2100_0000;
    const LIST: usize = 0x2200_0000;
    const BOX: usize = 0x3000_0000;
    const GEARBOX: usize = 0x2300_0000;

    /// A section map with `groups` groups, filled from `(key, index)` by the same
    /// rule the lookup reads: a group by the hash, the next one when it is full.
    fn table(fake: &mut Fake, groups: u32, entries: &[(u32, u32)]) {
        let mut bytes = vec![0u8; groups as usize * GROUP_SIZE];
        for g in 0..groups as usize {
            bytes[g * GROUP_SIZE..g * GROUP_SIZE + GROUP_ENTRIES].fill(EMPTY);
        }
        for (key, index) in entries {
            let h = mix(*key);
            let mut g = ((h >> 7) & (groups - 1)) as usize;
            loop {
                let at = g * GROUP_SIZE;
                if let Some(i) = bytes[at..at + GROUP_ENTRIES]
                    .iter()
                    .position(|b| *b == EMPTY)
                {
                    bytes[at + i] = (h & 0x7F) as u8;
                    let e = at + GROUP_ENTRIES + i * 8;
                    bytes[e..e + 4].copy_from_slice(&key.to_le_bytes());
                    bytes[e + 4..e + 8].copy_from_slice(&index.to_le_bytes());
                    break;
                }
                g = (g + 1) & (groups as usize - 1);
            }
        }
        fake.put(GROUPS_AT, bytes);
        fake.put_u32(MAP + C17_COUNT, groups);
        fake.put_u64(MAP + C17_GROUPS, GROUPS_AT as u64);
    }

    /// A whole fake car: every section's record and key, a map holding them, and
    /// a section buffer per section with `mark + offset` in each named float.
    /// The numbers are made up for the test.
    fn car(slots_per_section: u32) -> Fake {
        let mut fake = Fake::default();
        let mut entries = vec![];
        let mut list = vec![0u8; 16 * 8];
        for (i, s) in SECTIONS.iter().enumerate() {
            let object = BOX + i * 0x100;
            let key = 0x1000 + i as u32 * 0x111;
            fake.put_u32(object + KEY_OFFSET, key);
            let mut record = vec![0u8; 0x18];
            record[..8].copy_from_slice(&(object as u64).to_le_bytes());
            record[0x10..0x14].copy_from_slice(&s.hash.to_le_bytes());
            record[0x14..0x18].copy_from_slice(&s.size.to_le_bytes());
            fake.put(BASE + s.record, record);
            let at = 0x4000_0000 + i * 0x1000;
            let mut data = vec![0u8; s.size as usize];
            for fl in s.fields {
                let n = if fl.kind == Kind::Vec3 { 3 } else { 1 };
                for k in 0..n {
                    let v = (i as f32 + 1.0) * 100.0 + fl.at as f32 + k as f32 * 0.5;
                    data[fl.at + k * 4..fl.at + k * 4 + 4].copy_from_slice(&v.to_le_bytes());
                }
            }
            fake.put(at, data);
            let index = i as u32 * slots_per_section + 1;
            list[index as usize * 8..index as usize * 8 + 8]
                .copy_from_slice(&(at as u64).to_le_bytes());
            entries.push((key, index));
        }
        fake.put(LIST, list);
        fake.put_u64(MAP + C17_LIST, LIST as u64);
        table(&mut fake, 4, &entries);
        // The gearbox part: a count, and the section it points at.
        fake.put_u32(GEARBOX + C10_GEAR_COUNT, 6);
        fake.put_u64(
            GEARBOX + C10_SECTION,
            (0x4000_0000 + DRIVETRAIN_AT * 0x1000) as u64,
        );
        fake
    }

    fn get<'a>(r: &'a Reading, section: &str, name: &str) -> Option<&'a Val> {
        r.sections
            .iter()
            .find(|(s, _)| *s == section)?
            .1
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, v)| v)
    }

    #[test]
    fn the_mix_is_the_titles_32_bit_finaliser() {
        // Known values of the standard finaliser.
        assert_eq!(mix(1), 0x514E_28B7);
        assert_eq!(mix(0), 0);
        assert_eq!(mix(0xEDF4_8412), 0x0DDB_5DA0);
    }

    #[test]
    fn a_car_reads_each_field_at_its_offset() {
        let fake = car(1);
        let r = read_car(&fake, BASE, MAP, GEARBOX).unwrap();
        assert!(r.missing.is_empty());
        // Section 0 (chassis): 100 + offset; the vector reads three floats.
        assert_eq!(get(&r, "chassis", "mass"), Some(&Val::Num(108.0)));
        assert_eq!(
            get(&r, "chassis", "inertia"),
            Some(&Val::Vec3([148.0, 148.5, 149.0]))
        );
        // Section 1 (wheels): 200 + offset.
        assert_eq!(
            get(&r, "wheels", "brake_force"),
            Some(&Val::Num(200.0 + 0xB4 as f32))
        );
        assert_eq!(
            get(&r, "wheels", "rear_toe"),
            Some(&Val::Num(200.0 + 0x1A0 as f32))
        );
        // The drivetrain also has the car's own gear count, from the gearbox part.
        assert_eq!(
            get(&r, "drivetrain", "final_drive"),
            Some(&Val::Num(400.0 + 0xD8 as f32))
        );
        assert_eq!(get(&r, "drivetrain", "gear_count"), Some(&Val::Whole(6)));
        assert_eq!(
            get(&r, "engine", "inertia"),
            Some(&Val::Num(500.0 + 0x18 as f32))
        );
    }

    #[test]
    fn the_drive_split_is_the_wheels_front_share_and_only_that() {
        let r = read_car(&car(1), BASE, MAP, GEARBOX).unwrap();
        // Wheels +0x60 is given as `drive_bias`; the fields after it are not.
        assert_eq!(
            get(&r, "wheels", "drive_bias"),
            Some(&Val::Num(200.0 + 0x60 as f32))
        );
        assert!(get(&r, "wheels", "drive_bias_front").is_none());
        assert!(get(&r, "drivetrain", "drive_bias_front").is_none());
        assert!(
            SECTIONS
                .iter()
                .flat_map(|s| s.fields)
                .all(|fl| fl.name != "drive_bias_front")
        );
    }

    #[test]
    fn the_probe_shows_whether_the_map_holds_the_suspension_container() {
        // No container record in the fake car: none, and the read still works.
        let r = read_car(&car(1), BASE, MAP, GEARBOX).unwrap();
        assert_eq!(r.probe.box_slot, None);
        assert!(trace_line(&r, None).contains("suspension-box none"));
        // With the container's record and a map entry laid out, it is found, and
        // its array's raw words and the axle record's bitset word are shown.
        let mut fake = car(1);
        let object = BOX + 0x900;
        let key = 0x7777;
        fake.put_u32(object + KEY_OFFSET, key);
        let mut record = vec![0u8; 0x18];
        record[..8].copy_from_slice(&(object as u64).to_le_bytes());
        record[0x10..0x14].copy_from_slice(&SUSPENSION_BOX.hash.to_le_bytes());
        record[0x14..0x18].copy_from_slice(&SUSPENSION_BOX.size.to_le_bytes());
        fake.put(BASE + SUSPENSION_BOX.record, record);
        let at = 0x4800_0000;
        let mut data = vec![0u8; SUSPENSION_BOX.size as usize];
        data[BOX_ARRAY..BOX_ARRAY + 8].copy_from_slice(&0x11u64.to_le_bytes());
        data[BOX_ARRAY + 8..BOX_ARRAY + 16].copy_from_slice(&0x22u64.to_le_bytes());
        fake.put(at, data);
        // `car(1)` puts section i at list index i + 1; the container goes at 12.
        let mut list = vec![0u8; 16 * 8];
        for i in 0..SECTIONS.len() {
            let section = 0x4000_0000 + i * 0x1000;
            list[(i + 1) * 8..(i + 1) * 8 + 8].copy_from_slice(&(section as u64).to_le_bytes());
        }
        list[12 * 8..13 * 8].copy_from_slice(&(at as u64).to_le_bytes());
        fake.put(LIST, list);
        let mut entries: Vec<(u32, u32)> = (0..SECTIONS.len())
            .map(|i| (0x1000 + i as u32 * 0x111, i as u32 + 1))
            .collect();
        entries.push((key, 12));
        table(&mut fake, 4, &entries);
        // The suspension section's bitset word: a made-up 4.
        let mut data = vec![0u8; SECTIONS[SUSPENSION_AT].size as usize];
        for fl in SECTIONS[SUSPENSION_AT].fields {
            data[fl.at..fl.at + 4].copy_from_slice(&1.0f32.to_le_bytes());
        }
        data[AXLE_BITSET..AXLE_BITSET + 4].copy_from_slice(&4u32.to_le_bytes());
        fake.put(0x4000_0000 + SUSPENSION_AT * 0x1000, data);
        let r = read_car(&fake, BASE, MAP, GEARBOX).unwrap();
        assert!(r.missing.is_empty(), "{:?}", r.missing);
        assert_eq!(r.probe.box_slot, Some(at));
        assert_eq!(r.probe.box_array_words, Some([0x11, 0x22]));
        assert_eq!(r.probe.axle_word, Some(4));
        let line = trace_line(&r, None);
        assert!(
            line.contains("box-array-words 0x11,0x22") && line.contains("axle-word 0x4"),
            "{line}"
        );
    }

    #[test]
    fn the_probe_names_addresses_and_whether_the_gearbox_points_at_the_drivetrain() {
        let fake = car(1);
        let r = read_car(&fake, BASE, MAP, GEARBOX).unwrap();
        assert_eq!((r.probe.c17, r.probe.list), (MAP, LIST));
        assert_eq!(r.probe.slots.len(), SECTIONS.len());
        assert!(r.probe.c10_is_drivetrain);
        let line = trace_line(&r, Some(0xAB));
        assert!(
            line.contains("model 0xab") && line.contains("is-drivetrain true"),
            "{line}"
        );
        // A gearbox pointing elsewhere is said so, not assumed.
        let mut other = car(1);
        other.put_u64(GEARBOX + C10_SECTION, 0x5000_0000);
        let r = read_car(&other, BASE, MAP, GEARBOX).unwrap();
        assert!(!r.probe.c10_is_drivetrain);
    }

    #[test]
    fn a_key_in_a_full_group_is_found_in_the_next_one() {
        // One group holds 16: put 20 keys in 2 groups so some spill over.
        let mut fake = Fake::default();
        let entries: Vec<(u32, u32)> = (0..20).map(|k| (0x9000 + k, k + 1)).collect();
        table(&mut fake, 2, &entries);
        for (key, index) in &entries {
            assert_eq!(
                section_index(&fake, MAP, *key),
                Some(*index),
                "key {key:#x}"
            );
        }
        assert_eq!(section_index(&fake, MAP, 0xDEAD_0001), None);
    }

    #[test]
    fn an_index_out_of_range_is_refused() {
        let mut fake = Fake::default();
        table(&mut fake, 2, &[(0x77, MAX_LIST_INDEX)]);
        fake.put_u64(MAP + C17_LIST, LIST as u64);
        fake.put(LIST, vec![1; 8]);
        assert_eq!(section_index(&fake, MAP, 0x77), Some(MAX_LIST_INDEX));
        assert_eq!(section_ptr(&fake, MAP, 0x77), None);
    }

    #[test]
    fn a_bad_table_gives_nothing() {
        let mut fake = car(1);
        // A group count that is not a power of two, and one that is huge.
        for bad in [0u32, 3, MAX_GROUPS * 2] {
            fake.put_u32(MAP + C17_COUNT, bad);
            assert_eq!(section_index(&fake, MAP, 0x1000), None, "count {bad}");
        }
        // The groups pointer is null, or points at nothing mapped.
        fake.put_u32(MAP + C17_COUNT, 4);
        for bad in [0u64, 0x7000_0000] {
            fake.put_u64(MAP + C17_GROUPS, bad);
            assert_eq!(section_index(&fake, MAP, 0x1000), None, "groups {bad:#x}");
        }
        // Nothing mapped at all: a read, a refusal, no panic.
        let r = read_car(&Fake::default(), BASE, MAP, GEARBOX);
        assert!(r.is_err());
        assert!(read_car(&fake, BASE, 0, GEARBOX).is_err());
    }

    #[test]
    fn a_full_table_with_no_empty_slot_ends_after_one_lap() {
        let mut fake = Fake::default();
        let mut bytes = vec![0u8; GROUP_SIZE];
        bytes[..GROUP_ENTRIES].fill(0x7F);
        fake.put(GROUPS_AT, bytes);
        fake.put_u32(MAP + C17_COUNT, 1);
        fake.put_u64(MAP + C17_GROUPS, GROUPS_AT as u64);
        assert_eq!(section_index(&fake, MAP, 0x42), None);
    }

    #[test]
    fn a_section_whose_record_changed_is_missing_and_the_rest_still_read() {
        let mut fake = car(1);
        let wheels = &SECTIONS[1];
        fake.put_u32(BASE + wheels.record + 0x14, wheels.size + 8);
        let r = read_car(&fake, BASE, MAP, GEARBOX).unwrap();
        assert_eq!(r.missing, vec!["wheels"]);
        assert!(get(&r, "wheels", "brake_force").is_none());
        assert!(get(&r, "chassis", "mass").is_some());
    }

    #[test]
    fn an_unreadable_or_non_number_field_drops_its_section_only() {
        let mut fake = car(1);
        // A NaN in the suspension section.
        let at = 0x4000_0000 + 2 * 0x1000;
        let mut data = vec![0u8; SECTIONS[2].size as usize];
        data[0x8C..0x90].copy_from_slice(&f32::NAN.to_le_bytes());
        fake.put(at, data);
        let r = read_car(&fake, BASE, MAP, GEARBOX).unwrap();
        assert_eq!(r.missing, vec!["suspension"]);
        // A section buffer too short for its last field.
        let mut short = car(1);
        short.put(0x4000_0000 + 0x1000 * 4, vec![0; 0x18]);
        let r = read_car(&short, BASE, MAP, GEARBOX).unwrap();
        assert_eq!(r.missing, vec!["engine"]);
    }

    #[test]
    fn a_gear_count_no_gearbox_has_is_refused() {
        let mut fake = car(1);
        fake.put_u32(GEARBOX + C10_GEAR_COUNT, MAX_GEARS + 1);
        let r = read_car(&fake, BASE, MAP, GEARBOX).unwrap();
        assert_eq!(r.missing, vec!["drivetrain"]);
    }

    #[test]
    fn two_cars_of_a_model_that_share_a_list_show_the_same_list_address() {
        // What G54 looks at: the list address on each car's map.
        let shared = car(1);
        let a = read_car(&shared, BASE, MAP, GEARBOX).unwrap();
        let b = read_car(&shared, BASE, MAP, GEARBOX).unwrap();
        assert_eq!(a.probe.list, b.probe.list);
    }

    /// The image of a build, laid out as `build_ok` reads it.
    fn image(stamp: u32, size: u32) -> Fake {
        let mut fake = Fake::default();
        let mut head = vec![0u8; 0x100];
        head[..2].copy_from_slice(b"MZ");
        head[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        head[0x80..0x84].copy_from_slice(b"PE\0\0");
        head[0x88..0x8C].copy_from_slice(&stamp.to_le_bytes());
        head[0xD0..0xD4].copy_from_slice(&size.to_le_bytes());
        fake.put(BASE, head);
        fake.put(BASE + RESOLVE_VEH, RESOLVE_VEH_BYTES.to_vec());
        fake.put(BASE + GET_C17, GET_C17_BYTES.to_vec());
        fake.put(BASE + GET_C10, GET_C10_BYTES.to_vec());
        fake
    }

    #[test]
    fn the_build_check_passes_only_the_one_build() {
        assert!(build_ok(
            &image(PE_TIMESTAMP_1021, PE_IMAGE_SIZE_1021),
            BASE
        ));
        assert!(!build_ok(
            &image(PE_TIMESTAMP_1021 + 1, PE_IMAGE_SIZE_1021),
            BASE
        ));
        assert!(!build_ok(
            &image(PE_TIMESTAMP_1021, PE_IMAGE_SIZE_1021 + 1),
            BASE
        ));
        assert!(!build_ok(&Fake::default(), BASE));
    }

    #[test]
    fn each_function_the_read_calls_is_checked_by_its_own_bytes() {
        for (at, len) in [(RESOLVE_VEH, 8), (GET_C17, 24), (GET_C10, 24)] {
            let mut fake = image(PE_TIMESTAMP_1021, PE_IMAGE_SIZE_1021);
            let mut bytes = vec![0u8; len];
            let mut real = [0u8; 24];
            assert!(fake.read(BASE + at, &mut real[..len]));
            bytes.copy_from_slice(&real[..len]);
            let last = len - 1;
            bytes[last] ^= 1;
            fake.put(BASE + at, bytes);
            assert!(!build_ok(&fake, BASE), "function at {at:#x}");
        }
    }

    #[test]
    fn the_two_getters_differ_in_their_checked_bytes() {
        // The first eight bytes are the same in both; the rest tells them apart.
        assert_eq!(GET_C17_BYTES[..8], GET_C10_BYTES[..8]);
        assert_ne!(GET_C17_BYTES, GET_C10_BYTES);
    }

    #[test]
    fn only_a_vehicle_id_goes_to_the_getters() {
        // The pinned opening of both getters is `and eax, MASK; cmp eax, KIND`.
        for bytes in [GET_C17_BYTES, GET_C10_BYTES] {
            assert_eq!(bytes[2], 0x25);
            assert_eq!(bytes[3..7], ID_KIND_MASK.to_le_bytes());
            assert_eq!(bytes[7], 0x3D);
            assert_eq!(bytes[8..12], ID_KIND_VEHICLE.to_le_bytes());
        }
        assert!(is_vehicle_id(ID_KIND_VEHICLE | 0x1234));
        assert!(!is_vehicle_id(0));
        assert!(!is_vehicle_id(0x0002_0000 | 0x1234));
        assert!(!is_vehicle_id(0x0008_0000));
        assert!(!is_vehicle_id(u32::MAX));
    }

    fn guid(n: u64) -> Guid {
        Guid { low: n, high: 1 }
    }

    #[test]
    fn a_car_is_read_once_per_frame() {
        let mut cache = FrameCache::default();
        let mut reads = 0;
        let mut ask = |cache: &mut FrameCache, frame, n| {
            let (got, fresh) = cache.get(frame, guid(n), || {
                reads += 1;
                Ok(Reading::default())
            });
            assert!(got.is_ok());
            fresh
        };
        // Polled many times in one frame: one read.
        assert!(ask(&mut cache, 10, 1));
        for _ in 0..50 {
            assert!(!ask(&mut cache, 10, 1));
        }
        // Another car in the same frame is its own read, and is kept too.
        assert!(ask(&mut cache, 10, 2));
        assert!(!ask(&mut cache, 10, 2) && !ask(&mut cache, 10, 1));
        // A new frame reads again, once.
        assert!(ask(&mut cache, 11, 1));
        assert!(!ask(&mut cache, 11, 1));
        assert_eq!(reads, 3);
    }

    #[test]
    fn a_refusal_is_kept_for_the_frame_and_the_cache_stays_small() {
        let mut cache = FrameCache::default();
        let mut reads = 0;
        for _ in 0..5 {
            let (got, _) = cache.get(7, guid(1), || {
                reads += 1;
                Err("The game is not ready.".to_owned())
            });
            assert_eq!(got.unwrap_err(), "The game is not ready.");
        }
        assert_eq!(reads, 1);
        for n in 0..20 {
            let _ = cache.get(7, guid(100 + n), || Ok(Reading::default()));
        }
        assert!(cache.cars.len() <= FRAME_CACHE_CARS);
    }

    #[test]
    fn off_the_game_the_live_read_says_why_and_reads_nothing() {
        let why = read_live(Guid { low: 1, high: 2 }).unwrap_err();
        assert!(why.contains("not read on this game build"), "{why}");
        // A real pointer read of an unmapped address is a refusal, not a fault.
        assert!(!Own.read(0x10, &mut [0u8; 4]));
        assert!(!Own.read(usize::MAX - 2, &mut [0u8; 4]));
    }
}
