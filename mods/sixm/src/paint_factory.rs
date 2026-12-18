// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), crates/gottwoapples-game/src/vehicle.rs and vehicle/read.rs, by TideOPL, GPL-3.0-or-later.
//! Read-only exact-build diagnostic and vehicle mod-component reader (Xbox 1.0.2.1).
//! Only call on the game/script thread for a locally obtained vehicle GUID, never
//! from the renderer or while already holding the script-native lock.
//! Do not use the factory selector byte alone to overwrite any replica's appearance.

use larp_mod_api::Guid;

const RESOLVE: usize = 0x00d3_5050;
const LOCK: usize = 0x4b40;
const UNLOCK: usize = 0x04d9_dab0;
const NATIVE_LOCK: usize = 0x0aad_44e0;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn ReadProcessMemory(process: isize, at: *const u8, to: *mut u8, size: usize, got: *mut usize) -> i32;
}

// Only copies bytes from our own process. A stale/unmapped address is unknown.
fn bytes<const N: usize>(at: usize) -> Option<[u8; N]> {
    if at < 0x10000 || at.checked_add(N).is_none() { return None; }
    let mut out = [0; N];
    let mut got = 0;
    let ok = unsafe { ReadProcessMemory(-1, at as *const u8, out.as_mut_ptr(), N, &mut got) };
    (ok != 0 && got == N).then_some(out)
}
fn ptr(at: usize) -> Option<usize> {
    let p = usize::from_le_bytes(bytes(at)?);
    (p >= 0x10000).then_some(p)
}
fn supported(base: usize) -> bool {
    let Some(pe) = base.checked_add(0x3c).and_then(bytes::<4>).map(u32::from_le_bytes)
        .filter(|off| *off <= 0x300).and_then(|off| base.checked_add(off as usize))
        else { return false; };
    if bytes::<2>(base) != Some(*b"MZ") || bytes::<4>(pe) != Some(*b"PE\0\0")
        || bytes::<4>(pe+8) != Some(0x6af7_83d4u32.to_le_bytes())
        || bytes::<4>(pe+80) != Some(0x0b06_d000u32.to_le_bytes()) { return false; }
    // Source GUID lookup and component reader; per-instance context mapping;
    // palette fallback selector load. pool::title independently checks lock pair.
    [(RESOLVE, [0x56,0x48,0x83,0xec,0x20,0xe8,0x76,0x22]),
     (0x04e6_8150,[0x89,0xc8,0x25,0,0,0x3e,0,0x3d]),
     (0x0030_0273,[0x8b,0x8e,0x9c,0,0,0,0xe8,0x42]),
     (0x01a1_fec0,[0x48,0x83,0xec,0x28,0xe8,0x87,0x82,0x44]),
     (0x0377_688b,[0x0f,0xb6,0x50,0x51,0xe8,0xdc,0x38,0x98]),
     (0x04ab_3603,[0xe8,0x48,0x1a,0x28,0xfc,0x48,0x85,0xc0])]
        .iter().all(|(off, expected)| base.checked_add(*off).and_then(bytes::<8>) == Some(*expected))
}

pub(super) fn catalog_supported() -> bool {
    let Some(base) = crate::pool::title() else { return false };
    supported(base)
        && base.checked_add(0x04a8_58d0).and_then(bytes::<8>)
            == Some([0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x83, 0x79])
        && base.checked_add(0x04aa_dd78).and_then(bytes::<8>)
            == Some([0x41, 0x89, 0x07, 0xb0, 0x01, 0x81, 0xe1, 0xff])
}

// Mirrors the reads of 0x04e68150 without calling it on a missing ECS table.
// That getter uses a u32 indexed mapping, then component slot 0x1e.
fn index_in_map(id: u32, stride: u32) -> Option<usize> {
    if (id & 0x003e_0000) != 0x0004_0000 || stride <= 0x1e { return None; }
    (id & 0x0001_ffff).checked_mul(stride)?.checked_add(0x1e).map(|v| v as usize)
}
fn appearance_at(base: usize, entity: usize) -> Option<(u8, Option<u32>)> {
    // Specific type-2 vehicle render path at 0x00300253, not a shared model.
    if bytes::<1>(entity.checked_add(0x30)?)? != [2] { return None; }
    let id = u32::from_le_bytes(bytes(entity.checked_add(0x9c)?)?);
    let stride = u32::from_le_bytes(bytes(base.checked_add(0x0abb_dfe4)?)?);
    let map = ptr(base.checked_add(0x0abb_dff0)?)?;
    let slot = index_in_map(id, stride)?.checked_mul(2)?;
    let idx = u16::from_le_bytes(bytes(map.checked_add(slot)?)?);
    if idx == u16::MAX { return None; }
    let desc = ptr(base.checked_add(0x0abb_e000)?)?;
    let array = ptr(desc.checked_add(0x1e0)?)?;
    let size = usize::from_le_bytes(bytes(desc.checked_add(0x1e8)?)?);
    if size <= 0x61 { return None; }
    let component = array.checked_add((idx as usize).checked_mul(size)?)?;
    // 0x01a1fec0 returns component+0x10. The renderer reads context+0x51
    // ONLY on the factory fallback; an overridden material may ignore this.
    let selector = bytes::<1>(component.checked_add(0x61)?)?[0];
    let kit = if size >= 0x2e4 {
        component.checked_add(0x2e0).and_then(bytes::<4>).map(u32::from_le_bytes)
            .filter(|v| *v != 0 && *v != u32::MAX)
    } else { None };
    Some((selector, kit))
}

#[repr(C, align(16))]
struct GuidWords([u64; 2]);

/// For the F9 paint diagnostic only. Raw 0 and 255 remain visible; neither is
/// interpreted as a colour. There are no writes, renderer hooks or breakpoints.
pub(super) fn factory_selector(car: Guid) -> Option<u8> {
    appearance(car).map(|(selector, _)| selector)
}

pub(super) fn fitted_kit(car: Guid) -> Option<u32> {
    appearance(car)?.1
}

fn appearance(car: Guid) -> Option<(u8, Option<u32>)> {
    if car.low == 0 { return None; }
    let base = crate::pool::title()?;
    if !supported(base) { return None; }
    let words = GuidWords([car.low, car.high]);
    // Same native lock and Guid-by-reference resolver used by 0x04a82780 /
    // 0x04ab35e0. No logging, callbacks, allocation or suspension under lock.
    unsafe {
        let lock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(LOCK)?);
        let unlock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(UNLOCK)?);
        let resolve: extern "system" fn(*const GuidWords) -> usize = std::mem::transmute(base.checked_add(RESOLVE)?);
        let token = base.checked_add(NATIVE_LOCK)?;
        lock(token);
        let entity = resolve(&words);
        let result = if entity < 0x10000 { None } else { appearance_at(base, entity) };
        unlock(token);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::index_in_map;
    #[test]
    fn only_known_vehicle_kind_and_valid_non_overflowing_slot() {
        assert_eq!(index_in_map(0x40003, 0x40), Some(3 * 0x40 + 0x1e));
        assert_eq!(index_in_map(0x60003, 0x40), None);
        assert_eq!(index_in_map(0x40003, 0x1e), None);
        assert_eq!(index_in_map(0x5ffff, u32::MAX), None);
    }
}


/// Searches one of the title's sorted shop stores (`0x0AB83EB8` items,
/// `0x0A922F18` presets, `0x0A922F20` kits) relative to `db` (`0x0AB83EC0`) for
/// an entry matching `key` (`+0x20`) with valid flag `+0x19 == 1`. Refuses
/// unsorted stores (`+0x20 != [1, 0]`) so lookups under the native lock stay
/// O(log N) and bounded. Read-only; call under the native lock.
fn lookup_shop_store(store: usize, db: usize, key: u32) -> Option<usize> {
    if bytes::<2>(store.checked_add(0x20)?)? != [1, 0] { return None; }
    let count = u32::from_le_bytes(bytes(store.checked_add(0x14)?)?) as usize;
    if count == 0 || count > 1_000_000 { return None; }
    let list = ptr(store.checked_add(0x18)?)?;
    let (mut lo, mut hi) = (0, count);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let offset = u32::from_le_bytes(bytes(list.checked_add(mid.checked_mul(4)?)?)?) as usize;
        if offset == 0 { return None; }
        let entry = db.checked_add(offset)?;
        let entry_key = u32::from_le_bytes(bytes(entry.checked_add(0x20)?)?);
        match entry_key.cmp(&key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                return (bytes::<1>(entry.checked_add(0x19)?)? == [1]).then_some(entry);
            }
        }
    }
    None
}

/// Resolve the receiver's own catalog item to the same metadata field the
/// vehicle slot reader compares. No opaque network bytes become pointers.
pub(super) fn catalog_slot(item: u32) -> Option<u32> {
    let base = crate::pool::title()?;
    if !catalog_supported() || item == 0 || item == u32::MAX
        || base.checked_add(0x0124_4e09).and_then(bytes::<8>)
            != Some([0x49, 0x8b, 0x45, 0x10, 0x8b, 0x48, 0x0c, 0xe8])
    { return None; }
    // Only bounded arithmetic and read-only copies under the native lock.
    unsafe {
        let lock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(LOCK)?);
        let unlock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(UNLOCK)?);
        let token = base.checked_add(NATIVE_LOCK)?;
        lock(token);
        let result = (|| {
            let cat = ptr(base.checked_add(0x0ab8_3eb8)?)?;
            if bytes::<2>(cat.checked_add(0x20)?)? != [1, 0] { return None; }
            let db = ptr(base.checked_add(0x0ab8_3ec0)?)?;
            let entry = lookup_shop_store(cat, db, item)?;
            let metadata = ptr(entry.checked_add(0x10)?)?;
            Some(u32::from_le_bytes(bytes(metadata.checked_add(0x0c)?)?))
        })();
        unlock(token);
        result
    }
}

pub(super) fn writer_supported() -> bool {
    let Some(base) = crate::pool::title() else { return false };
    catalog_supported()
        && base.checked_add(0x04ab_e032).and_then(bytes::<8>)
            == Some([0xe8, 0x19, 0xa1, 0x3a, 0, 0x48, 0x89, 0xc1])
        && base.checked_add(0x04a7_e3ba).and_then(bytes::<8>)
            == Some([0x8b, 0x50, 0x10, 0xc5, 0xf8, 0x29, 0x01, 0xe8])
}

/// Verified 1.0.2.1 entity and `CVehicleModComp` (ECS column `0x1E`) offsets.
/// Confidence: high — verified statically against `game_scarlett_master.exe`
/// (PE timestamp `0x6af7_83d4`, `SizeOfImage 0x0b06_d000`) via `0x04e6_8150`
/// (`get_veh_mod_comp`), `0x0124_4dc0` (`get_veh_mod_by_cat`), `0x04ab_04a0`
/// (`_GET_MOD_ITEMS_ON_VEHICLE`), and `0x0381_5be0` (preset apply).
const OFF_ENTITY_MODEL_INFO: usize = 0x20;
const OFF_ENTITY_DRAW_HANDLER: usize = 0x28;
const OFF_ENTITY_TYPE: usize = 0x30;
const OFF_ENTITY_ID: usize = 0x9c;
const OFF_VEH_CLASS_BYTE: usize = 0xfa;
const OFF_MODEL_INFO_VEH_TYPE: usize = 0x1dc;
const OFF_MOD_COMP_KIT: usize = 0x2e0;
const OFF_MOD_COMP_PRESET: usize = 0x2e4;
const OFF_MOD_COMP_COUNT: usize = 0x304;
const OFF_MOD_COMP_ARR: usize = 0x308;
const MOD_COMP_MIN_SIZE: usize = 0x310;
const OFF_MOD_ITEM_DEF: usize = 0x10;
const OFF_MOD_ITEM_HASH: usize = 0x20;
const OFF_MOD_DEF_SLOT: usize = 0x0c;
const MAX_RAW_MOD_ITEMS: usize = 256;

/// Pure classification gate matching `CVehicleModelInfo + 0x1DC` (`Car = 0`,
/// `Quad = 2`, `Motorcycle = 7`) and `CVehicle + 0xFA` (`<= 6` road/bike).
/// Aircraft, boats, trains, bicycles, and unknown classes return `false` so
/// road-only mod components are never touched on non-road vehicles.
pub(super) const fn is_road_or_bike_raw(veh_type: Option<u8>, class_byte: Option<u8>) -> bool {
    matches!(veh_type, Some(0 | 2 | 7)) && matches!(class_byte, Some(c) if c <= 6)
}

/// Read-only snapshot of a live vehicle's readiness and `CVehicleModComp` state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ModCompSnapshot {
    pub road_or_bike: bool,
    pub has_draw_handler: bool,
    pub comp: usize,
    pub kit: u32,
    pub preset: u32,
    pub parts: Vec<(u32, u32)>,
    pub parts_complete: bool,
}

/// Whether this running image matches the verified 1.0.2.1 `CVehicleModComp`
/// reader and item-slot metadata layout (`0x04e6_8150` + `0x0124_4e09`).
pub(super) fn looks_supported() -> bool {
    let Some(base) = crate::pool::title() else { return false };
    supported(base)
        && base.checked_add(0x0124_4e09).and_then(bytes::<8>)
            == Some([0x49, 0x8b, 0x45, 0x10, 0x8b, 0x48, 0x0c, 0xe8])
}

/// Whether the preset worker (title+0x3815BE0) is the one that was read: it
/// checks the hash and the car's model against the preset catalog itself.
pub(super) fn preset_supported() -> bool {
    let Some(base) = crate::pool::title() else { return false };
    base.checked_add(0x0381_5be0).and_then(bytes::<16>)
        == Some([0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x78])
        && base.checked_add(0x04ab_d8e0).and_then(bytes::<8>)
            == Some([0x56, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8b, 0x01])
}

/// Whether this build's vehicle-creation preset mode (`req+0x46 = 1`, `req+0x00 = preset`)
/// and preset/kit stores (`0x0A922F18`, `0x0A922F20`, base `0x0AB83EC0`) match 1.0.2.1:
/// - `0x04AB91F0`: resolves preset -> kit -> 64-bit model hash when `req+0x46 == 1`;
/// - `0x04AB8C31`: copies `*(u32*)(req+0x00)` to `params+0x120` when `req+0x46 != 0`;
/// - `0x03815CB1`: checks preset entry `+0x28` against the vehicle's 64-bit model hash.
pub(super) fn preset_create_supported() -> bool {
    let Some(base) = crate::pool::title() else { return false };
    supported(base)
        && preset_supported()
        && base.checked_add(0x04ab_91f0).and_then(bytes::<16>)
            == Some([0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x80, 0x7a, 0x46, 0x01, 0x75, 0x72, 0x4c, 0x8b, 0x05, 0x15])
        && base.checked_add(0x04ab_8c31).and_then(bytes::<14>)
            == Some([0x80, 0x7f, 0x46, 0x00, 0x74, 0x02, 0x8b, 0x17, 0x89, 0x96, 0x20, 0x01, 0x00, 0x00])
        && base.checked_add(0x0381_5cb1).and_then(bytes::<16>)
            == Some([0x49, 0x8b, 0x45, 0x28, 0x48, 0x8b, 0x4f, 0x20, 0x48, 0x85, 0xc9, 0x74, 0x06, 0x48, 0x8b, 0x49])
}

const MAX_PRESET_CACHE: usize = 512;

/// Bounded positive + negative cache for `(model, preset)` catalog verdicts so
/// repeated lookups and refusals avoid re-entering the native lock.
#[derive(Default)]
struct PresetCache {
    verdicts: std::collections::HashMap<(u64, u32), bool>,
}

impl PresetCache {
    fn get(&self, model: u64, preset: u32) -> Option<bool> {
        self.verdicts.get(&(model, preset)).copied()
    }

    fn insert(&mut self, model: u64, preset: u32, ok: bool) {
        if self.verdicts.len() >= MAX_PRESET_CACHE && !self.verdicts.contains_key(&(model, preset)) {
            self.verdicts.clear();
        }
        self.verdicts.insert((model, preset), ok);
    }

    #[cfg(test)]
    fn lookup_or(
        &mut self,
        model: u64,
        preset: u32,
        probe: impl FnOnce(u64, u32) -> Option<bool>,
    ) -> bool {
        if let Some(cached) = self.get(model, preset) {
            return cached;
        }
        let Some(ok) = probe(model, preset) else {
            return false;
        };
        self.insert(model, preset, ok);
        ok
    }

    fn clear(&mut self) {
        self.verdicts.clear();
    }
}

static PRESET_CACHE: std::sync::Mutex<Option<PresetCache>> = std::sync::Mutex::new(None);

/// Clears cached `(model, preset)` catalog verdicts on session reset.
pub(super) fn reset_preset_cache() {
    if let Some(cache) = PRESET_CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        cache.clear();
    }
}

/// Checks whether `preset` is a valid catalog preset for `model` in the title's
/// own sorted preset store (`0x0A922F18`) and kit store (`0x0A922F20`).
///
/// Both `entry+0x28 == model` (checked by `0x03815BE0` at construction time)
/// and `kit_meta+0x18 == model` (resolved by `0x04AB91F0` when `req+0x46 == 1`)
/// must match so an untrusted or wrong-model preset can never spawn another
/// model or fail validation. Both acceptances and refusals are cached per
/// `(model, preset)`. Read-only under the native lock; call on the game thread
/// without holding the native lock.
pub(super) fn preset_for_model(model: u64, preset: u32) -> bool {
    if model == 0 || preset == 0 || preset == u32::MAX {
        return false;
    }
    if let Some(cached) = PRESET_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|c| c.get(model, preset))
    {
        return cached;
    }
    let Some(base) = crate::pool::title() else { return false };
    if !preset_create_supported() {
        return false;
    }
    let verdict = unsafe {
        let Some(lock_at) = base.checked_add(LOCK) else { return false };
        let Some(unlock_at) = base.checked_add(UNLOCK) else { return false };
        let Some(token) = base.checked_add(NATIVE_LOCK) else { return false };
        let lock: extern "system" fn(usize) = std::mem::transmute(lock_at);
        let unlock: extern "system" fn(usize) = std::mem::transmute(unlock_at);
        lock(token);
        let ok = (|| -> Option<bool> {
            let db = ptr(base.checked_add(0x0ab8_3ec0)?)?;
            let preset_store = ptr(base.checked_add(0x0a92_2f18)?)?;
            let kit_store = ptr(base.checked_add(0x0a92_2f20)?)?;
            let Some(entry) = lookup_shop_store(preset_store, db, preset) else {
                return Some(false);
            };
            let entry_model = u64::from_le_bytes(bytes(entry.checked_add(0x28)?)?);
            if entry_model != model {
                return Some(false);
            }
            let meta = ptr(entry.checked_add(0x10)?)?;
            let kit_hash = u32::from_le_bytes(bytes(meta.checked_add(0x10)?)?);
            if kit_hash == 0 {
                return Some(false);
            }
            let Some(kit_entry) = lookup_shop_store(kit_store, db, kit_hash) else {
                return Some(false);
            };
            let kit_meta = ptr(kit_entry.checked_add(0x10)?)?;
            let kit_model = u64::from_le_bytes(bytes(kit_meta.checked_add(0x18)?)?);
            Some(kit_model == model)
        })();
        unlock(token);
        ok
    };
    if let Some(ok) = verdict {
        PRESET_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(PresetCache::default)
            .insert(model, preset, ok);
        ok
    } else {
        false
    }
}

struct RawModRead {
    road_or_bike: bool,
    has_draw_handler: bool,
    comp: usize,
    kit: u32,
    preset: u32,
    count: usize,
}

fn read_mod_comp_at(
    base: usize,
    entity: usize,
    out_parts: &mut [(u32, u32); MAX_RAW_MOD_ITEMS],
) -> Option<RawModRead> {
    if bytes::<1>(entity.checked_add(OFF_ENTITY_TYPE)?)? != [2] {
        return None;
    }
    let class_byte = bytes::<1>(entity.checked_add(OFF_VEH_CLASS_BYTE)?)?[0];
    let veh_type = ptr(entity.checked_add(OFF_ENTITY_MODEL_INFO)?)
        .and_then(|mi| mi.checked_add(OFF_MODEL_INFO_VEH_TYPE))
        .and_then(bytes::<1>)
        .map(|b| b[0]);
    let has_draw_handler = ptr(entity.checked_add(OFF_ENTITY_DRAW_HANDLER)?).is_some();
    let road_or_bike = is_road_or_bike_raw(veh_type, Some(class_byte));
    if !road_or_bike {
        return Some(RawModRead {
            road_or_bike: false,
            has_draw_handler,
            comp: 0,
            kit: 0,
            preset: 0,
            count: 0,
        });
    }

    let id = u32::from_le_bytes(bytes(entity.checked_add(OFF_ENTITY_ID)?)?);
    let stride = u32::from_le_bytes(bytes(base.checked_add(0x0abb_dfe4)?)?);
    let map = ptr(base.checked_add(0x0abb_dff0)?)?;
    let Some(slot) = index_in_map(id, stride).and_then(|s| s.checked_mul(2)) else {
        return Some(RawModRead {
            road_or_bike: true,
            has_draw_handler,
            comp: 0,
            kit: 0,
            preset: 0,
            count: 0,
        });
    };
    let idx = u16::from_le_bytes(bytes(map.checked_add(slot)?)?);
    if idx == u16::MAX {
        return Some(RawModRead {
            road_or_bike: true,
            has_draw_handler,
            comp: 0,
            kit: 0,
            preset: 0,
            count: 0,
        });
    }
    let desc = ptr(base.checked_add(0x0abb_e000)?)?;
    let array = ptr(desc.checked_add(0x1e0)?)?;
    let size = usize::from_le_bytes(bytes(desc.checked_add(0x1e8)?)?);
    if size < MOD_COMP_MIN_SIZE {
        return Some(RawModRead {
            road_or_bike: true,
            has_draw_handler,
            comp: 0,
            kit: 0,
            preset: 0,
            count: 0,
        });
    }
    let comp = array.checked_add((idx as usize).checked_mul(size)?)?;
    let kit = u32::from_le_bytes(bytes(comp.checked_add(OFF_MOD_COMP_KIT)?)?);
    let preset = u32::from_le_bytes(bytes(comp.checked_add(OFF_MOD_COMP_PRESET)?)?);
    let raw_count = u32::from_le_bytes(bytes(comp.checked_add(OFF_MOD_COMP_COUNT)?)?) as usize;
    if raw_count > MAX_RAW_MOD_ITEMS {
        return None;
    }
    let mut written = 0usize;
    if raw_count > 0 {
        let arr = ptr(comp.checked_add(OFF_MOD_COMP_ARR)?)?;
        for i in 0..raw_count {
            let Some(item) = arr.checked_add(i * 8).and_then(ptr) else {
                continue;
            };
            let Some(hash) = item
                .checked_add(OFF_MOD_ITEM_HASH)
                .and_then(bytes::<4>)
                .map(u32::from_le_bytes)
                .filter(|&h| h != 0)
            else {
                continue;
            };
            let slot_hash = item
                .checked_add(OFF_MOD_ITEM_DEF)
                .and_then(ptr)
                .and_then(|def| def.checked_add(OFF_MOD_DEF_SLOT))
                .and_then(bytes::<4>)
                .map(u32::from_le_bytes)
                .unwrap_or(0);
            out_parts[written] = (slot_hash, hash);
            written += 1;
        }
    }
    Some(RawModRead {
        road_or_bike: true,
        has_draw_handler,
        comp,
        kit,
        preset,
        count: written,
    })
}

/// Lightweight read of only `(kit, preset)` from a live road/bike vehicle's
/// `CVehicleModComp` (no fitted-parts walk or heap allocation), used once at
/// share/enroll time and for creation readback diagnostics.
pub(super) fn inspect_kit_and_preset(car: Guid) -> Option<(u32, u32)> {
    if car.low == 0 {
        return None;
    }
    let base = crate::pool::title()?;
    if !looks_supported() {
        return None;
    }
    let words = GuidWords([car.low, car.high]);
    unsafe {
        let lock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(LOCK)?);
        let unlock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(UNLOCK)?);
        let resolve: extern "system" fn(*const GuidWords) -> usize =
            std::mem::transmute(base.checked_add(RESOLVE)?);
        let token = base.checked_add(NATIVE_LOCK)?;
        lock(token);
        let result = (|| -> Option<(u32, u32)> {
            let entity = resolve(&words);
            if entity < 0x10000 { return None; }
            if bytes::<1>(entity.checked_add(OFF_ENTITY_TYPE)?)? != [2] { return None; }
            let class_byte = bytes::<1>(entity.checked_add(OFF_VEH_CLASS_BYTE)?)?[0];
            let veh_type = ptr(entity.checked_add(OFF_ENTITY_MODEL_INFO)?)
                .and_then(|mi| mi.checked_add(OFF_MODEL_INFO_VEH_TYPE))
                .and_then(bytes::<1>)
                .map(|b| b[0]);
            if !is_road_or_bike_raw(veh_type, Some(class_byte)) { return None; }
            let id = u32::from_le_bytes(bytes(entity.checked_add(OFF_ENTITY_ID)?)?);
            let stride = u32::from_le_bytes(bytes(base.checked_add(0x0abb_dfe4)?)?);
            let map = ptr(base.checked_add(0x0abb_dff0)?)?;
            let slot = index_in_map(id, stride)?.checked_mul(2)?;
            let idx = u16::from_le_bytes(bytes(map.checked_add(slot)?)?);
            if idx == u16::MAX { return None; }
            let desc = ptr(base.checked_add(0x0abb_e000)?)?;
            let array = ptr(desc.checked_add(0x1e0)?)?;
            let size = usize::from_le_bytes(bytes(desc.checked_add(0x1e8)?)?);
            if size < MOD_COMP_MIN_SIZE { return None; }
            let comp = array.checked_add((idx as usize).checked_mul(size)?)?;
            let kit = u32::from_le_bytes(bytes(comp.checked_add(OFF_MOD_COMP_KIT)?)?);
            let preset = u32::from_le_bytes(bytes(comp.checked_add(OFF_MOD_COMP_PRESET)?)?);
            Some((kit, preset))
        })();
        unlock(token);
        result
    }
}

/// Reads readiness flags and `CVehicleModComp` (kit, preset, fitted `(slot, item)`
/// parts) for `car` without allocating under the title's native lock.
pub(super) fn inspect_mod_comp(car: Guid) -> Option<ModCompSnapshot> {
    if car.low == 0 {
        return None;
    }
    let base = crate::pool::title()?;
    if !looks_supported() {
        return None;
    }
    let words = GuidWords([car.low, car.high]);
    let mut stack_parts = [(0u32, 0u32); MAX_RAW_MOD_ITEMS];
    // Same native lock and Guid-by-reference resolver as `appearance`.
    // Zero heap allocation, logging, or callbacks under lock.
    let raw = unsafe {
        let lock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(LOCK)?);
        let unlock: extern "system" fn(usize) = std::mem::transmute(base.checked_add(UNLOCK)?);
        let resolve: extern "system" fn(*const GuidWords) -> usize =
            std::mem::transmute(base.checked_add(RESOLVE)?);
        let token = base.checked_add(NATIVE_LOCK)?;
        lock(token);
        let entity = resolve(&words);
        let result = if entity < 0x10000 {
            None
        } else {
            read_mod_comp_at(base, entity, &mut stack_parts)
        };
        unlock(token);
        result
    }?;
    let (parts, parts_complete) =
        larp_net::order_vehicle_looks_parts(stack_parts[..raw.count].iter().copied());
    Some(ModCompSnapshot {
        road_or_bike: raw.road_or_bike,
        has_draw_handler: raw.has_draw_handler,
        comp: raw.comp,
        kit: raw.kit,
        preset: raw.preset,
        parts,
        parts_complete,
    })
}

#[cfg(test)]
mod looks_class_tests {
    use super::{MAX_PRESET_CACHE, PresetCache, is_road_or_bike_raw, lookup_shop_store};

    #[test]
    fn road_and_bike_gate_rejects_aircraft_boats_and_unknown_classes() {
        for vt in [0u8, 2, 7] {
            for cls in 0..=6u8 {
                assert!(is_road_or_bike_raw(Some(vt), Some(cls)), "vt={vt} cls={cls}");
            }
            assert!(!is_road_or_bike_raw(Some(vt), Some(7)));
            assert!(!is_road_or_bike_raw(Some(vt), None));
        }
        // Planes, helis, blimps, boats, bicycles, trains, unknown.
        for vt in [1u8, 3, 4, 5, 6, 8, 9, 10, 11, 12, 13, 14, 99] {
            assert!(!is_road_or_bike_raw(Some(vt), Some(0)));
            assert!(!is_road_or_bike_raw(Some(vt), Some(15)));
            assert!(!is_road_or_bike_raw(Some(vt), None));
        }
        assert!(!is_road_or_bike_raw(None, Some(0)));
        assert!(!is_road_or_bike_raw(None, None));
    }

    #[test]
    fn preset_cache_remembers_acceptances_and_refusals_and_bounds_growth() {
        let mut cache = PresetCache::default();
        let mut probes = 0usize;

        // Positive result cached.
        assert!(cache.lookup_or(0x1111, 0xAAAA, |_, _| { probes += 1; Some(true) }));
        assert!(cache.lookup_or(0x1111, 0xAAAA, |_, _| { probes += 1; Some(false) }));
        assert_eq!(probes, 1);

        // Negative result (refusal) cached so repeated bogus hashes do not re-probe.
        assert!(!cache.lookup_or(0x1111, 0xDEAD, |_, _| { probes += 1; Some(false) }));
        assert!(!cache.lookup_or(0x1111, 0xDEAD, |_, _| { probes += 1; Some(true) }));
        assert_eq!(probes, 2);

        // Different model for the same preset hash is cached independently.
        assert!(!cache.lookup_or(0x2222, 0xAAAA, |_, _| { probes += 1; Some(false) }));
        assert_eq!(probes, 3);

        // Unavailable title/store (None) does not poison the negative cache.
        assert!(!cache.lookup_or(0x3333, 0xBBBB, |_, _| { probes += 1; None }));
        assert!(cache.lookup_or(0x3333, 0xBBBB, |_, _| { probes += 1; Some(true) }));
        assert_eq!(probes, 5);

        // Bounded capacity under spam.
        for i in 0..(MAX_PRESET_CACHE as u32 + 10) {
            cache.insert(0x4444, i, false);
        }
        assert!(cache.verdicts.len() <= MAX_PRESET_CACHE);
    }

    #[test]
    fn shop_store_lookup_refuses_unsorted_stores_and_binary_searches_sorted_stores() {
        // Synthetic in-process db + entry + store layout matching 1.0.2.1.
        let mut db = vec![0u8; 0x200];
        let entry_off = 0x40usize;
        db[entry_off + 0x19] = 1; // valid flag
        db[entry_off + 0x20..entry_off + 0x24].copy_from_slice(&0x1234_5678u32.to_le_bytes());

        let offsets: [u32; 1] = [entry_off as u32];
        let mut store = [0u8; 0x30];
        store[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
        store[0x18..0x20].copy_from_slice(&(offsets.as_ptr() as usize).to_le_bytes());

        // Unsorted flag [0, 0] -> refused immediately without scanning.
        store[0x20..0x22].copy_from_slice(&[0, 0]);
        assert_eq!(lookup_shop_store(store.as_ptr() as usize, db.as_ptr() as usize, 0x1234_5678), None);

        // Sorted flag [1, 0] -> binary search finds the valid entry and rejects misses.
        store[0x20..0x22].copy_from_slice(&[1, 0]);
        assert_eq!(
            lookup_shop_store(store.as_ptr() as usize, db.as_ptr() as usize, 0x1234_5678),
            Some(db.as_ptr() as usize + entry_off)
        );
        assert_eq!(lookup_shop_store(store.as_ptr() as usize, db.as_ptr() as usize, 0x9999_9999), None);
    }
}