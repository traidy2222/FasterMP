//! Guarded native pictures for the proven private keyed drawable layout.
use std::{collections::BTreeMap, sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}}};
use sixm_script::model_picture::{self as pic, Picture};

const FILL: usize = 0x501_F4A0;
const STUB: usize = 0x520_4E60;
const ENTRY: usize = 0x34_BEB0;
const VIEW: usize = 0x61E_CDA0;
const TEXTURE: usize = 0x61E_CDB0;
const FILL_BYTES: [u8; 26] = [0x56,0x53,0x44,0x0f,0xb7,0x5c,0x24,0x50,0x8a,0x44,0x24,0x40,
    0x44,0x8a,0x54,0x24,0x58,0x8a,0x5c,0x24,0x38,0x40,0x8a,0x74,0x24,0x48];
const JMP: [u8; 5] = [0xe9,0x4b,0x70,0x14,0xfb];
const ENTRY_BYTES: [u8; 16] = [0x41,0x57,0x41,0x56,0x41,0x55,0x41,0x54,0x56,0x57,0x55,0x53,0x48,0x83,0xec,0x68];
const SHADER: usize = 0x8b0;
const LIST: usize = 0x428;
const MAX_TEXTURES: usize = 16;
const RESERVED_NAME: u64 = 0x5a5a_7e57_0000_0000;
const MAX_GPU: usize = 256 << 20;
const MAX_MADE: usize = 128;
const MAX_STAGED: usize = 128 << 20;
const MAX_PROBES: usize = 128;
const FACTORY_PER_FRAME: usize = 1;
const TEMPLATE: u64 = 0x441b_6c55_5b26_8ee6;
static STAGED: AtomicUsize = AtomicUsize::new(0);
static MODE: OnceLock<Mode> = OnceLock::new();

#[derive(Clone, Copy)]
struct Mode { srgb: bool, mips: bool }
fn mode() -> Mode {
    *MODE.get_or_init(|| match std::env::var("SIXM_OWN_TEXTURE_MODE").as_deref() {
        Ok("rgba8") => Mode { srgb: false, mips: false },
        Ok("rgba8-mips") => Mode { srgb: false, mips: true },
        Ok("srgb-mips") => Mode { srgb: true, mips: true },
        _ => Mode { srgb: true, mips: false },
    })
}

fn mips(p: &mut Picture) -> u32 {
    let (mut w, mut h) = (p.width as usize, p.height as usize);
    let mut from = 0;
    let mut levels = 1;
    while w > 1 || h > 1 {
        let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
        for y in 0..nh {
            for x in 0..nw {
                let x1 = (x*2+1).min(w-1);
                let y1 = (y*2+1).min(h-1);
                let [a,b,c,d] = [(y*2*w+x*2), (y*2*w+x1), (y1*w+x*2), (y1*w+x1)].map(|i| from + i*4);
                for k in 0..4 {
                    p.rgba.push(((u16::from(p.rgba[a+k])+u16::from(p.rgba[b+k])
                        +u16::from(p.rgba[c+k])+u16::from(p.rgba[d+k])+2)/4) as u8);
                }
            }
        }
        from += w*h*4;
        (w,h) = (nw,nh);
        levels += 1;
    }
    levels
}

struct Pixels { picture: Picture, levels: u32, charge: usize }
impl Drop for Pixels {
    fn drop(&mut self) { STAGED.fetch_sub(self.charge, Relaxed); }
}
pub(super) struct Source {
    digest: String,
    pixels: Mutex<Option<Pixels>>,
}

impl Source {
    pub(super) fn decode(digest: String, bytes: &[u8]) -> Result<Self, String> {
        let mut picture = pic::picture(bytes)?;
        let levels = if mode().mips { mips(&mut picture) } else { 1 };
        let charge = picture.rgba.capacity();
        STAGED.fetch_update(Relaxed, Relaxed, |n| n.checked_add(charge).filter(|v| *v <= MAX_STAGED))
            .map_err(|_| "own-picture decoded cache is full")?;
        Ok(Self { digest, pixels: Mutex::new(Some(Pixels { picture, levels, charge })) })
    }
}

pub(super) type Route = (u64, u64, Arc<Source>);

#[derive(Default)]
struct Runtime {
    cached: BTreeMap<String, Result<usize, &'static str>>,
    keys: BTreeMap<u64, String>,
    names: BTreeMap<u32, String>,
    bytes: usize,
    made: usize,
    writes: usize,
    cursor: usize,
    refused: BTreeMap<&'static str, usize>,
}
static RUNTIME: Mutex<Option<Runtime>> = Mutex::new(None);
fn locked() -> std::sync::MutexGuard<'static, Option<Runtime>> {
    RUNTIME.lock().unwrap_or_else(|e| e.into_inner())
}
pub(super) fn status() -> String {
    let r = locked();
    let (made, bytes, writes, refused) = r.as_ref().map_or((0, 0, 0, String::new()), |a| {
        let reasons = a.refused.iter().map(|(why, n)| format!("{why}: {n}")).collect::<Vec<_>>().join(", ");
        (a.made, a.bytes, a.writes, reasons)
    });
    format!("; own pictures: {made} made, {bytes} uploaded bytes, {writes} view binds, {} staged bytes; refused [{}]",
        STAGED.load(Relaxed), refused)
}

fn matches_guard(fill: &[u8], stub: &[u8], entry: &[u8]) -> bool {
    fill == FILL_BYTES && stub == JMP && entry == ENTRY_BYTES
        && (STUB + JMP.len()).checked_add_signed(i32::from_le_bytes(JMP[1..].try_into().unwrap()) as isize) == Some(ENTRY)
}

fn check_guard(base: usize) -> bool {
    let (mut a, mut b, mut c) = ([0; FILL_BYTES.len()], [0; JMP.len()], [0; ENTRY_BYTES.len()]);
    crate::pool::copy(base + FILL, &mut a) && crate::pool::copy(base + STUB, &mut b)
        && crate::pool::copy(base + ENTRY, &mut c) && matches_guard(&a, &b, &c)
}

fn get<const N: usize>(at: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    (at > 0x10000 && at.checked_add(N).is_some() && crate::pool::copy(at, &mut bytes)).then_some(bytes)
}
fn word(at: usize) -> Option<usize> { Some(usize::from_le_bytes(get(at)?)) }

fn count(header: u64) -> Option<usize> {
    let b = header.to_le_bytes();
    let n = usize::from(b[1]);
    (b[0] == 1 && (1..=MAX_TEXTURES).contains(&n) && usize::from(b[4]) > n).then_some(n)
}
fn slot(header: u64, rows: &[u8]) -> Option<usize> {
    let n = count(header)?;
    if rows.len() != (n+1)*16 || rows.chunks_exact(16).enumerate().any(|(i, row)| {
        u16::from_le_bytes([row[8],row[9]]) as usize != if i == n { 0 } else { i }
    }) { return None; }
    pic::diffuse_slot(rows, n)
}

/// The known layout spans at least the shader prefix at +8b0..+8c8.
/// No range obtained from a page alone counts as belonging to the drawable.
fn same_allocation(drawable: usize, list: usize, n: usize) -> bool {
    drawable.checked_add(LIST) == Some(list) && list.is_multiple_of(8)
        && n <= MAX_TEXTURES
        && list.checked_add((n+1)*8).zip(drawable.checked_add(SHADER)).is_some_and(|(end, limit)| end <= limit)
}

fn diffuse(base: usize, owned: (u8, u32), like: u64) -> Result<Option<usize>, &'static str> {
    if like != TEMPLATE { return Err("unverified template"); }
    let Some(drawable) = super::keys::owned_drawable(base, owned) else { return Ok(None) };
    let (_, donor) = super::bounds::stock_drawable(base, like);
    if drawable == donor { return Err("template drawable is shared"); }
    let group = word(drawable.checked_add(0x10).ok_or("bad drawable")?).ok_or("no shader group")?;
    let array = word(group.checked_add(0x10).ok_or("bad shader group")?).ok_or("no shaders")?;
    if u16::from_le_bytes(get(group.checked_add(0x18).ok_or("bad count")?).ok_or("no shader count")?) != 1 {
        return Err("unverified shader group");
    }
    let shader = word(array).ok_or("no shader")?;
    if drawable.checked_add(SHADER) != Some(shader) { return Err("shader is not private"); }
    let list = word(shader + 0x10).ok_or("no slot list")?;
    let fx = word(shader).ok_or("no effect instance")?;
    let def = word(fx).ok_or("no effect definition")?;
    let header = word(def).ok_or("unreadable effect")? as u64;
    let n = count(header).ok_or("bad texture count")?;
    if !same_allocation(drawable, list, n) || word(list + n*8) != Some(0) {
        return Err("slot list is not private or has the wrong extent");
    }
    let rows_at = word(def.checked_add(0x50).ok_or("bad effect table")?).ok_or("no effect rows")?;
    let mut rows = [0u8; (MAX_TEXTURES+1)*16];
    let rows = &mut rows[..(n+1)*16];
    if rows_at <= 0x10000 || rows_at.checked_add(rows.len()).is_none() || !crate::pool::copy(rows_at, rows) {
        return Err("unreadable effect rows");
    }
    let i = slot(header, rows).ok_or("no verified DiffuseTex")?;
    let at = list + i*8;
    let value = word(at).ok_or("unreadable DiffuseTex slot")?;
    // The original diffuse is a tagged stream reference. A checked plain view
    // may be ours from an older DLL; only the pointer slot, never the view, is written.
    if value >> 63 == 0 && word(value) != Some(base + VIEW) { return Err("unexpected DiffuseTex slot"); }
    if !super::hook::writable_data(at, 8) { return Err("DiffuseTex slot isn't writable"); }
    Ok(Some(at))
}

#[repr(C, align(16))]
struct Aligned([u8; 16]);
fn make(base: usize, p: &Pixels, index: u32) -> Result<usize, &'static str> {
    let id = RESERVED_NAME | u64::from(index);
    let mut dims = Aligned([0; 16]);
    let zero = Aligned([0; 16]);
    let pic = &p.picture;
    let rd = [pic.rgba.as_ptr() as u64, pic.rgba.len() as u64, 0, 0, 0, 0];
    type Fill = extern "system" fn(*mut u8,u32,u32,u32,u32,u32,u32,u32,u32);
    type Make = extern "system" fn(u64,*const u8,u32,u32,*const u64,u32,u32,*const u8,usize,usize)->usize;
    // SAFETY: both entry prefixes and the signed jump target checked this tick
    // under the native lock. The measured ABI copies the pixels before return.
    let fill: Fill = unsafe { std::mem::transmute(base + FILL) };
    let make: Make = unsafe { std::mem::transmute(base + ENTRY) };
    fill(dims.0.as_mut_ptr(), if mode().srgb { 0x1d } else { 0x1c }, pic.width,pic.height,p.levels,0,255,1,1);
    let texture = make(id,dims.0.as_ptr(),0,2,rd.as_ptr(),8,0,zero.0.as_ptr(),0,0);
    if word(texture) != Some(base + TEXTURE) { return Err("factory texture has the wrong class"); }
    let view = word(texture.checked_add(0x28).ok_or("bad texture pointer")?).ok_or("factory made no view")?;
    if word(view) != Some(base + VIEW) || word(view.checked_add(8).ok_or("bad view pointer")?) != Some(texture) {
        return Err("factory view does not match texture");
    }
    Ok(view)
}

pub(super) fn tick(routes: &[Route]) {
    if routes.is_empty() { return; }
    // Acquire the key book before the native lock, matching the registration
    // path's order. Revalidate the slot contents only under the native lock.
    let owned: Vec<_> = routes.iter().map(|(key, _, _)| super::keys::known_slot(*key)).collect();
    let _ = crate::pool::with_native_lock(|base| {
        let mut state = locked();
        let r = state.get_or_insert_with(Runtime::default);
        r.refused.clear();
        if !check_guard(base) {
            r.refused.insert("factory build guard mismatch", routes.len());
            return;
        }
        let mut made_now = 0;
        let start = r.cursor % routes.len();
        let probes = routes.len().min(MAX_PROBES);
        for i in 0..probes {
            let index = (start+i) % routes.len();
            let (key, like, source) = &routes[index];
            let Some(owned) = owned[index] else { continue; };
            let at = match diffuse(base, owned, *like) {
                Ok(Some(at)) => at,
                Ok(None) => continue,
                Err(why) => { *r.refused.entry(why).or_default() += 1; continue; }
            };
            if (!r.keys.contains_key(key) && r.keys.len() >= 2048)
                || r.keys.get(key).is_some_and(|old| old != &source.digest) {
                *r.refused.entry("picture changed without a new key").or_default() += 1;
                continue;
            }
            let mut pixels = source.pixels.lock().unwrap_or_else(|e| e.into_inner());
            let view = match r.cached.get(&source.digest).copied() {
                Some(found) => { pixels.take(); found }
                None if r.cached.len() >= MAX_MADE => Err("session picture count reached"),
                None if made_now >= FACTORY_PER_FRAME => continue,
                None => {
                    let Some(p) = pixels.as_ref() else { continue };
                    let bytes = p.picture.rgba.len();
                    if r.bytes.checked_add(bytes).is_none_or(|n| n > MAX_GPU) {
                        Err("session picture bytes reached")
                    } else {
                        // Charge even unconfirmed allocations. The native has no proven release.
                        let Ok(index) = u32::from_str_radix(&source.digest[..8],16) else { continue };
                        if r.names.get(&index).is_some_and(|name| name != &source.digest) {
                            *r.refused.entry("picture name collision").or_default() += 1;
                            continue;
                        }
                        r.names.insert(index,source.digest.clone());
                        r.bytes += bytes;
                        made_now += 1;
                        let view = make(base, p, index);
                        r.cached.insert(source.digest.clone(), view);
                        if view.is_ok() { r.made += 1; }
                        pixels.take();
                        view
                    }
                }
            };
            match view {
                Ok(view) if word(view) == Some(base + VIEW) => {
                    if word(at) != Some(view) {
                        // SAFETY: an aligned, checked writable entry in this key's
                        // own drawable; native lock also held for this publication.
                        unsafe { (at as *mut usize).write_volatile(view); }
                        r.writes = r.writes.saturating_add(1);
                    }
                    r.keys.entry(*key).or_insert_with(|| source.digest.clone());
                }
                Ok(_) => { *r.refused.entry("cached view no longer valid").or_default() += 1; }
                Err(why) => { *r.refused.entry(why).or_default() += 1; }
            }
        }
        r.cursor = (start + if probes == routes.len() {1} else {probes}) % routes.len();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn checks_factory_stub_and_real_entry() {
        assert!(matches_guard(&FILL_BYTES,&JMP,&ENTRY_BYTES));
        let mut j=JMP; j[4]^=1;
        assert!(!matches_guard(&FILL_BYTES,&j,&ENTRY_BYTES));
        assert!(!matches_guard(&FILL_BYTES,&JMP,&ENTRY_BYTES[..9]));
    }

    #[test] fn verifies_private_slots_and_rows() {
        let h = 0x00f0012700000501;
        let mut rows=[0;96];
        for i in 0..5 { rows[i*16+8]=i as u8; }
        rows[16..20].copy_from_slice(&pic::joaat(b"DiffuseTex").to_le_bytes());
        assert_eq!(slot(h,&rows),Some(1));
        rows[5*16+8]=5;
        assert_eq!(slot(h,&rows),None);
        assert!(same_allocation(0x20000,0x20428,5));
        assert!(!same_allocation(0x20000,0x30428,5));
        assert!(!same_allocation(usize::MAX,0x20428,5));
    }

    #[test] fn mip_chain_keeps_first_level() {
        let mut p = Picture { width: 2,height: 2,rgba: vec![0,0,0,255,4,0,0,255,8,0,0,255,12,0,0,255] };
        assert_eq!(mips(&mut p),2);
        assert_eq!(&p.rgba[16..],&[6,0,0,255]);
    }
}
