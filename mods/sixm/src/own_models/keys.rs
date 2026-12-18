//! Models under keys of their own: a server's named model gets a key no game model has, and the
//! game knows it as it knows its own models, with no stock prop given up for it.
//!
//! The game is given a model info for the key, a copy of a template model's (`like`), whose shape
//! comes from a drawable slot of its own. That slot streams the template's file, so the game
//! loads a copy of it for the key alone. The place hook ([`super::slots`]) then knows that copy's
//! blocks by their slot, and ours go in over them; the template's own blocks stay stock.
//!
//! Made on the game's thread under the native lock, once per key in a session: what is made stays
//! until the game exits (a new version of a model is a new key).
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::game_notice::{Code, holds};

/// `sub_1400BF810(key, &tagged, mode) -> info`: the model lookup.
const LOOKUP: Code = Code { rva: 0xB_F810, bytes: "56 57 55 53 48 85 C9 74 4B 44 8B 15" };
/// `sub_142677550(&module, &tagged, _, key)`: takes a free model info cell (zeroed, in use), writes
/// its tagged index and puts `key` in its bucket. Reads only the module number at `+0xC`.
const RESERVE: Code = Code { rva: 0x267_7550, bytes: "41 57 41 56 41 54 56 57 53 48 83 EC" };
/// `sub_145248D70(_, def) -> info`: the game's own maker of a model info of the def's type, in the
/// info pool (global `+0x98F14D0`: +0 the infos, +8 their stride). Ours must be there: the info's
/// deleting destructor gives its memory back to that pool by `(info - base) / stride` (seen live:
/// infos of our own memory, more than one, lost the GPU). The type is the def's vtable's `+8`.
const INFO_NEW: Code = Code { rva: 0x524_8D70, bytes: "56 48 83 EC 20 48 8B 02 48 8D 0D" };
/// The info pool: +0 the infos, +8 the stride.
const INFO_POOL: usize = 0x98F_14D0;
/// What of an info is the model's own (the rest the maker sets up: lists, counts): its bounds,
/// distances and flags, shape slot, key, dictionary, kind; and its type flags.
const DEFINITION: [(usize, usize); 2] = [(0x08, 0x90), (0x98, 0xA8)];
/// The drawable and fragment stores' allocate (their vtables' `+0xE0`): a free slot named `name`
/// (a shape slot is named by its model's key).
const ALLOCATE: Code = Code { rva: 0x63_9710, bytes: "41 56 56 57 53 48 83 EC 28 48 8B 41" };

/// The model store: +4 the bucket count; bucket `b` (`key % count`) at +8 + b*0x58. A bucket's
/// second map, sorted by key: +0x48 its entries {u64 key, u32 value, 4 unused}, +0x50 the count
/// (u16), +0x52 the room (u16). The value names the file that describes the model; the request
/// of a key it doesn't list loads nothing, and the object factory drops the key's objects.
const MODELS: usize = 0x76D_5CD0;
/// The info table: +0 its cells, +8 the stride.
const MODEL_TABLE: usize = 0x76D_5C98;
const DRAWABLE_STORE: usize = 0xA92_E7D0;
const FRAGMENT_STORE: usize = 0xA92_E8A0;
/// The module array and the model info module's number in it (module: +8 its first handle,
/// +0x38 its loaded bitmap by cell).
const MODULES: usize = 0xABC_D210;
const MODEL_INFO_MODULE: usize = 0xAB5_D128;
/// The streamer's tables by handle: the streaming entry (u32), the registered and dependency bits.
const STREAM_OF: usize = 0xABC_C598;
const REGISTERED_BITS: usize = 0xABC_C5A0;
const DEPENDENCY_BITS: usize = 0xABC_C5B0;
/// The stream manager; +0x16850 its loaded bitmap by handle.
const MANAGER: usize = 0x764_B240;

/// The size of a base model info: the info pool's stride.
const INFO_BYTES: usize = 0xC0;
const NO_SLOT: u32 = 0x3F_FFFF;

/// The keys made this session: key → (kind, shape slot).
static MADE: Mutex<Option<HashMap<u64, (u8, u32)>>> = Mutex::new(None);

/// The shape slot of `key`, made now if it isn't yet, from `like`'s info.
pub(super) fn make(key: u64, like: u64) -> Result<(u8, u32), String> {
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let made = made.get_or_insert_with(HashMap::new);
    if let Some(&s) = made.get(&key) {
        return Ok(s);
    }
    if crate::pool::title().is_none() || ![&LOOKUP, &RESERVE, &ALLOCATE, &INFO_NEW].into_iter().all(holds) {
        return Err("this game build can't take models of their own".into());
    }
    let s = crate::pool::with_native_lock(|base| {
        // SAFETY: the build and the three functions checked out above; every table read is
        // checked readable first (`at`), and written only where the game itself keeps it.
        unsafe { make_locked(base, key, like) }
    })
    .ok_or("the game's lock isn't there")??;
    made.insert(key, s);
    Ok(s)
}

/// The keys made this session.
pub(super) fn made() -> usize {
    MADE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or(0, HashMap::len)
}

/// Each key made: its shape slot, and what the store holds there (the loaded shape, or 0). Two
/// slots holding one shape would be one load given to both.
pub(super) fn report() -> String {
    let made: Vec<(u64, (u8, u32))> = MADE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map_or_else(Vec::new, |m| m.iter().map(|(k, v)| (*k, *v)).collect());
    let Some(base) = crate::pool::title() else { return "no game".into() };
    let mut held = HashMap::new();
    let mut rows = Vec::new();
    for (key, (kind, slot)) in &made {
        let store = base + if *kind == 1 { FRAGMENT_STORE } else { DRAWABLE_STORE };
        let shape = at::<usize>(store + 0x38).and_then(|o| at::<usize>(o + *slot as usize * 8)).unwrap_or(usize::MAX);
        if shape != 0 && shape != usize::MAX {
            *held.entry(shape).or_insert(0) += 1;
        }
        rows.push((*key, *slot, shape));
    }
    let shared = held.values().filter(|&&n| n > 1).count();
    let loaded = rows.iter().filter(|r| r.2 != 0 && r.2 != usize::MAX).count();
    let mut out = format!("{} key(s), {loaded} with a shape loaded, {shared} shape(s) held by more than one slot", rows.len());
    for (key, slot, shape) in rows {
        out += &format!("; {key:016x} slot {slot:#x} shape {shape:#x}{}", if held.get(&shape).is_some_and(|&n| n > 1) { " SHARED" } else { "" });
    }
    out
}

fn at<T: Copy>(a: usize) -> Result<T, String> {
    let mut b = [0u8; 16];
    let n = std::mem::size_of::<T>();
    if a == 0 || !crate::pool::copy(a, &mut b[..n]) {
        return Err(format!("unreadable game memory at {a:#x}"));
    }
    // SAFETY: n bytes were copied; T is plain data of at most 16 bytes.
    Ok(unsafe { (b.as_ptr() as *const T).read_unaligned() })
}

fn put<T: Copy>(a: usize, v: T) -> Result<(), String> {
    if !super::hook::writable_data(a, std::mem::size_of::<T>()) {
        return Err(format!("game memory at {a:#x} can't be written"));
    }
    // SAFETY: checked writable just now.
    unsafe { (a as *mut T).write_unaligned(v) };
    Ok(())
}

fn bit(map: usize, i: usize, on: bool) -> Result<(), String> {
    let word = map + (i >> 5) * 4;
    if !super::hook::writable_data(word, 4) {
        return Err(format!("game bitmap at {word:#x} can't be written"));
    }
    // SAFETY: an aligned u32 of a bitmap the game keeps, checked writable; others may set bits
    // beside ours, so atomically.
    let w = unsafe { &*(word as *const AtomicU32) };
    if on {
        w.fetch_or(1 << (i & 31), Ordering::SeqCst);
    } else {
        w.fetch_and(!(1 << (i & 31)), Ordering::SeqCst);
    }
    Ok(())
}

/// Handle `to` streams as `from` does: the same entry and bits.
fn stream_like(base: usize, to: u32, from: u32) -> Result<(), String> {
    let (to, from) = ((to & 0xFFF_FFFF) as usize, (from & 0xFFF_FFFF) as usize);
    let entries = at::<usize>(base + STREAM_OF)?;
    put(entries + to * 4, at::<u32>(entries + from * 4)?)?;
    for map in [REGISTERED_BITS, DEPENDENCY_BITS] {
        let map = at::<usize>(base + map)?;
        let on = at::<u32>(map + (from >> 5) * 4)? & (1 << (from & 31)) != 0;
        bit(map, to, on)?;
    }
    Ok(())
}

/// Where `key` goes in a sorted map's entries (16 bytes each), and the entry there if it is `key`.
fn sorted_at(entries: usize, n: usize, key: u64) -> Result<(usize, bool), String> {
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let k = at::<u64>(entries + mid * 16)?;
        if k == key {
            return Ok((mid, true));
        }
        if k < key { lo = mid + 1 } else { hi = mid }
    }
    Ok((lo, false))
}

/// The value `key` has in its bucket's sorted map.
fn file_of(base: usize, key: u64) -> Result<u32, String> {
    let bucket = bucket(base, key)?;
    let (entries, n) = (at::<usize>(bucket + 0x48)?, at::<u16>(bucket + 0x50)? as usize);
    match sorted_at(entries, n, key)? {
        (i, true) => at::<u32>(entries + i * 16 + 8),
        _ => Err(format!("the template {key:016x} names no file")),
    }
}

fn bucket(base: usize, key: u64) -> Result<usize, String> {
    let count = at::<u32>(base + MODELS + 4)?;
    if count == 0 {
        return Err("the model store is empty".into());
    }
    Ok(base + MODELS + 8 + 0x58 * (key % u64::from(count)) as usize)
}

/// Lists `key` with `file` in its bucket's sorted map, in key order. A full map gets new room of
/// ours, twice as large (the old room is left as it is: the game may still be reading it).
fn list(base: usize, key: u64, file: u32) -> Result<(), String> {
    let bucket = bucket(base, key)?;
    let (entries, n, room) = (at::<usize>(bucket + 0x48)?, at::<u16>(bucket + 0x50)? as usize, at::<u16>(bucket + 0x52)? as usize);
    let (i, there) = sorted_at(entries, n, key)?;
    if there {
        return put(entries + i * 16 + 8, file);
    }
    let mut all = vec![0u8; n * 16];
    if n > 0 && !crate::pool::copy(entries, &mut all) {
        return Err("the model map can't be read".into());
    }
    let mut ours = [0u8; 16];
    ours[..8].copy_from_slice(&key.to_le_bytes());
    ours[8..12].copy_from_slice(&file.to_le_bytes());
    all.splice(i * 16..i * 16, ours);
    if n < room && super::hook::writable_data(entries, (n + 1) * 16) {
        // SAFETY: checked writable for n+1 entries, inside the room the game gave the map.
        unsafe { std::ptr::copy_nonoverlapping(all.as_ptr(), entries as *mut u8, all.len()) };
    } else {
        let more = (room.max(8) * 2).clamp(n + 1, usize::from(u16::MAX));
        if n + 1 > more {
            return Err("the model map is full".into());
        }
        let mut fresh = vec![0u8; more * 16];
        fresh[..all.len()].copy_from_slice(&all);
        // Never freed: the game reads it for as long as it runs.
        let fresh = Box::leak(fresh.into_boxed_slice()).as_mut_ptr() as usize;
        put(bucket + 0x52, more as u16)?;
        put(bucket + 0x48, fresh)?;
    }
    put(bucket + 0x50, (n + 1) as u16)
}

/// # Safety
/// Under the native lock, in a build whose functions [`make`] checked.
unsafe fn make_locked(base: usize, key: u64, like: u64) -> Result<(u8, u32), String> {
    // SAFETY: the caller's: these are the checked functions of this build.
    let (lookup, reserve) = unsafe {
        (
            std::mem::transmute::<usize, extern "system" fn(u64, *mut u32, u64) -> usize>(base + LOOKUP.rva),
            std::mem::transmute::<usize, extern "system" fn(*const u32, *mut u32, usize, u64) -> usize>(base + RESERVE.rva),
        )
    };
    let mut tagged = u32::MAX;
    if lookup(key, &raw mut tagged, 0) != 0 {
        return Err(format!("the game has a model {key:016x} already"));
    }
    let mut like_tagged = u32::MAX;
    let info = lookup(like, &raw mut like_tagged, 0);
    if info == 0 {
        return Err(format!("the template {like:016x} isn't in this game"));
    }
    let kind = at::<u8>(info + 0x84)? & 7;
    let store = match kind {
        2 => base + DRAWABLE_STORE,
        1 => base + FRAGMENT_STORE,
        k => return Err(format!("the template's shape is of kind {k}, not a drawable or fragment")),
    };
    let like_slot = at::<u32>(info + 0x58)?;
    if like_slot & NO_SLOT == NO_SLOT {
        return Err("the template has no shape".into());
    }
    let file = file_of(base, like)?;
    let allocate = at::<usize>(at::<usize>(store)? + 0xE0)?;
    // The store's records by slot (+0x80): {u64 name, u32 slot, u32 next in the name map's chain}.
    let records = at::<usize>(store + 0x80)?;
    let theirs = records + (like_slot & NO_SLOT) as usize * 16;
    if at::<u64>(theirs)? != like || at::<u32>(theirs + 8)? != like_slot & NO_SLOT {
        return Err("the shape store's records aren't laid out as this build's".into());
    }
    if allocate != base + ALLOCATE.rva {
        return Err("the shape store isn't the one this build has".into());
    }
    // Everything the game is changed in, checked before anything is: a model is made whole or
    // not at all.
    let ours = bucket(base, key)?;
    if !super::hook::writable_data(ours + 0x48, 12) {
        return Err(format!("the model map at {:#x} can't be written", ours + 0x48));
    }
    let (cells, stride) = (at::<usize>(base + MODEL_TABLE)?, at::<u32>(base + MODEL_TABLE + 8)? as usize);
    let module = at::<usize>(at::<usize>(base + MODULES)? + 8 * at::<u32>(base + MODEL_INFO_MODULE)? as usize)?;
    let mfirst = at::<u32>(module + 8)?;
    let like_cell = (like_tagged & NO_SLOT) as usize;
    let first = at::<u32>(store + 8)?;
    let like_handle = (first + (like_slot & NO_SLOT)) as usize;
    let (entries, loaded) = (at::<usize>(base + STREAM_OF)?, at::<usize>(at::<usize>(base + MANAGER)? + 0x16850)?);
    for (a, n) in [
        (cells + like_cell * stride, 8),
        (entries + like_handle * 4, 4),
        (entries + (mfirst as usize + like_cell) * 4, 4),
        (loaded + ((mfirst as usize + like_cell) >> 5) * 4, 4),
        (at::<usize>(module + 0x38)? + (like_cell >> 5) * 4, 4),
        (at::<usize>(base + REGISTERED_BITS)? + (like_handle >> 5) * 4, 4),
        (at::<usize>(base + DEPENDENCY_BITS)? + (like_handle >> 5) * 4, 4),
    ] {
        if !super::hook::writable_data(a, n) {
            return Err(format!("the game's model tables at {a:#x} can't be written"));
        }
    }
    // The template's info is one of the pool's, of the stride the pool keeps.
    let pool = at::<usize>(base + INFO_POOL)?;
    let (infos, istride) = (at::<usize>(pool)?, at::<u32>(pool + 8)? as usize);
    if istride != INFO_BYTES || info < infos || (info - infos) % istride != 0 {
        return Err("the template's info isn't one of the info pool's".into());
    }
    let mut copy = vec![0u8; INFO_BYTES];
    if !crate::pool::copy(info, &mut copy) {
        return Err("the template's info can't be read".into());
    }
    copy[0x60..0x68].copy_from_slice(&key.to_le_bytes());
    // Listed first: a key listed without a model is one the game never finds.
    list(base, key, file)?;

    // Its own shape slot, streaming the template's file.
    // SAFETY: checked to be the store's own allocate above.
    let allocate: extern "system" fn(usize, *mut u32, usize, u64) -> usize = unsafe { std::mem::transmute(allocate) };
    let mut h = u32::MAX;
    allocate(store, &raw mut h, 0, key);
    if h == u32::MAX || h & NO_SLOT == NO_SLOT {
        return Err("the shape store has no free slot".into());
    }
    let slot = h & NO_SLOT;
    // The slot's record holds our name (the key) and links the store's name map: the store's own
    // allocate made it.
    if at::<u64>(records + slot as usize * 16)? != key || at::<u32>(records + slot as usize * 16 + 8)? != slot {
        return Err("the shape store's records aren't laid out as this build's".into());
    }
    stream_like(base, first + slot, first + (like_slot & NO_SLOT))?;
    copy[0x58..0x5C].copy_from_slice(&((like_slot & !NO_SLOT) | slot).to_le_bytes());

    // Its info, made by the game in its pool, of the template's type, given the template's
    // definition. The maker takes a def and asks only its type, its vtable's `+8`.
    let type_of = (base + INFO_NEW.rva + 0xF).wrapping_add_signed(at::<i32>(base + INFO_NEW.rva + 0xB)? as isize);
    let vtable = [0usize, type_of];
    let def = [vtable.as_ptr() as usize];
    // SAFETY: the checked maker; `def` lives across the call and is all it reads of it.
    let new_info: extern "system" fn(usize, *const usize) -> usize = unsafe { std::mem::transmute(base + INFO_NEW.rva) };
    let clone = new_info(0, def.as_ptr());
    if clone == 0 || clone < infos || (clone - infos) % istride != 0 {
        return Err("the model info pool is full".into());
    }
    if at::<usize>(clone)? != at::<usize>(info)? {
        return Err("the game made an info of another type than the template's".into());
    }
    for (from, to) in DEFINITION {
        if !super::hook::writable_data(clone + from, to - from) {
            return Err("the new model info can't be written".into());
        }
        // SAFETY: checked writable; ours alone until the cell below names it.
        unsafe { std::ptr::copy_nonoverlapping(copy[from..to].as_ptr(), (clone + from) as *mut u8, to - from) };
    }
    let module_no = [0u32, 0, 0, (like_tagged >> 22) & 0x3F];
    reserve(module_no.as_ptr(), &raw mut tagged, 0, key);
    let cell = (tagged & NO_SLOT) as usize;
    if tagged == u32::MAX || cell == NO_SLOT as usize {
        return Err("the model store has no free cell".into());
    }
    put(clone + 0x5C, tagged)?;
    put(cells + cell * stride, clone)?;
    let handle = mfirst + cell as u32;
    stream_like(base, handle, mfirst + (like_tagged & NO_SLOT))?;
    // Not loaded: a request loads it, and its shape, for real.
    bit(loaded, handle as usize, false)?;
    bit(at::<usize>(module + 0x38)?, cell, false)?;
    let mut back = u32::MAX;
    if lookup(key, &raw mut back, 0) != clone {
        return Err("the game doesn't find the model after all".into());
    }
    Ok((kind, slot))
}
