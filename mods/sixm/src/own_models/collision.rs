//! Own models' collision: a grown model's shape made solid, as the model's own collision.
//!
//! The models map files place carry no collision of their own: their drawables have no bound
//! (+C8), so the game makes no physics for their objects and everything walks through them. Their
//! collision in the stock world comes from the area's static collision, which a placed object
//! never has (measured live 2026-12-18: every map object, stock or grown, let the player fall
//! through). Here a grown model gets one before its first object is made ([`super::fit_model`]):
//!
//! - [`pieces`]: the model's lod-0 triangles, sampled into a grid and merged into boxes. The game
//!   collides with a mesh bound as one convex hull, so a shape with holes (a knot, an arch, a U)
//!   is made of convex pieces: boxes, as many as it takes up to [`MOST_PIECES`].
//! - [`install`]: those boxes as a composite bound, written in this DLL's memory as the game
//!   writes its own (a box bound per piece, the composite's child list and its two matrix
//!   lists), put on the drawable at +C8. Then the game's own archetype maker runs for the model
//!   and its archetype gets the type and include flags stock map collision has: with the maker's
//!   defaults the player passes through (measured live). Objects made after that collide with the
//!   shape; the ones made before keep none.
//!
//! The bound's memory is never given back: its reference count is held far above anything the
//! game takes, so the game never frees it. A model with a bound of its own, or whose archetype
//! already exists, is left as it is. `models collision off` stops it for models not yet done.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether grown models get collision (`models collision on|off`).
pub(super) static ON: AtomicBool = AtomicBool::new(true);

/// A model's collision is at most this many boxes; finer grids that need more are coarsened.
pub(super) const MOST_PIECES: usize = 384;
/// Grid cells along the model's longest side, at the finest.
const CELLS: f32 = 24.0;
/// No cell is smaller than this (metres).
const SMALLEST_CELL: f32 = 0.08;
/// No box's half side is thinner than this: the game's margin is 0.04.
const THINNEST: f32 = 0.06;

/// One convex piece: a box in the model's own space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Piece {
    pub low: [f32; 3],
    pub high: [f32; 3],
}

/// The boxes that make `triangles` (corner positions, three per triangle) solid.
pub(super) fn pieces(triangles: &[[[f32; 3]; 3]]) -> Vec<Piece> {
    let finite = |t: &&[[f32; 3]; 3]| t.iter().flatten().all(|v| v.is_finite() && v.abs() <= super::format::MOST_REACH);
    let tris: Vec<[[f32; 3]; 3]> = triangles.iter().filter(finite).copied().collect();
    if tris.is_empty() {
        return Vec::new();
    }
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for v in tris.iter().flatten() {
        for a in 0..3 {
            lo[a] = lo[a].min(v[a]);
            hi[a] = hi[a].max(v[a]);
        }
    }
    let longest = (0..3).map(|a| hi[a] - lo[a]).fold(0f32, f32::max);
    let mut cell = (longest / CELLS).max(SMALLEST_CELL);
    for _ in 0..12 {
        let p = grid(&tris, lo, hi, cell);
        if p.len() <= MOST_PIECES {
            return p;
        }
        cell *= 1.4;
    }
    vec![thick(Piece { low: lo, high: hi })]
}

fn thick(mut p: Piece) -> Piece {
    for a in 0..3 {
        let (c, h) = ((p.low[a] + p.high[a]) / 2., ((p.high[a] - p.low[a]) / 2.).max(THINNEST));
        p.low[a] = c - h;
        p.high[a] = c + h;
    }
    p
}

/// Cells the triangles touch, merged greedily into boxes (along x, then y, then z).
fn grid(tris: &[[[f32; 3]; 3]], lo: [f32; 3], hi: [f32; 3], cell: f32) -> Vec<Piece> {
    let n = [0, 1, 2].map(|a| (((hi[a] - lo[a]) / cell).ceil() as usize).clamp(1, 512));
    let at = |x: usize, y: usize, z: usize| (z * n[1] + y) * n[0] + x;
    let mut full = vec![false; n[0] * n[1] * n[2]];
    let index = |v: f32, a: usize| (((v - lo[a]) / cell) as usize).min(n[a] - 1);
    for [a, b, c] in tris {
        let edge = |p: &[f32; 3], q: &[f32; 3]| ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt();
        let longest = edge(a, b).max(edge(b, c)).max(edge(c, a));
        let steps = ((longest / (cell * 0.5)).ceil() as usize).clamp(1, 1024);
        for i in 0..=steps {
            for j in 0..=steps - i {
                let (u, w) = (i as f32 / steps as f32, j as f32 / steps as f32);
                let p = [0, 1, 2].map(|k| a[k] + (b[k] - a[k]) * u + (c[k] - a[k]) * w);
                full[at(index(p[0], 0), index(p[1], 1), index(p[2], 2))] = true;
            }
        }
    }
    let mut used = vec![false; full.len()];
    let free = |used: &[bool], i: usize| full[i] && !used[i];
    let mut out = Vec::new();
    for z in 0..n[2] {
        for y in 0..n[1] {
            for x in 0..n[0] {
                if !free(&used, at(x, y, z)) {
                    continue;
                }
                let mut dx = 1;
                while x + dx < n[0] && free(&used, at(x + dx, y, z)) {
                    dx += 1;
                }
                let mut dy = 1;
                while y + dy < n[1] && (x..x + dx).all(|i| free(&used, at(i, y + dy, z))) {
                    dy += 1;
                }
                let mut dz = 1;
                while z + dz < n[2] && (y..y + dy).all(|j| (x..x + dx).all(|i| free(&used, at(i, j, z + dz)))) {
                    dz += 1;
                }
                for k in z..z + dz {
                    for j in y..y + dy {
                        for i in x..x + dx {
                            used[at(i, j, k)] = true;
                        }
                    }
                }
                let low = [x, y, z].iter().enumerate().map(|(a, &v)| lo[a] + v as f32 * cell).collect::<Vec<_>>();
                let size = [dx, dy, dz];
                out.push(thick(Piece {
                    low: [low[0], low[1], low[2]],
                    high: [0, 1, 2].map(|a| low[a] + size[a] as f32 * cell),
                }));
            }
        }
    }
    out
}

/// Title RVAs (this build): the bound vtables, the archetype maker and the native lock.
const BOX_VTABLE: usize = 0x667_B090;
const COMPOSITE_VTABLE: usize = 0x667_B360;
const ARCHETYPE_VTABLE: usize = 0x662_2850;
const MAKE_ARCHETYPE: usize = 0xB_7520;
/// The maker's first bytes: push r14/rsi/rdi/rbp/rbx, sub rsp,20h.
const MAKE_ARCHETYPE_BYTES: [u8; 10] = [0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x20];
const LOCK: usize = 0x4B40;
const UNLOCK: usize = 0x4D9_DAB0;
const NATIVE_LOCK: usize = 0xAAD_44E0;
/// Type and include flags of stock map collision's archetypes (read live from one).
const TYPE_FLAGS: u32 = 0x3E;
const INCLUDE_FLAGS: u32 = 0x1000;
/// Held on our bounds: the game takes and gives back one per user, never this many.
const HELD: i32 = 1 << 24;

/// Models given collision this run (model key, composite address).
static DONE: Mutex<Vec<(u64, usize)>> = Mutex::new(Vec::new());

/// The bytes of a box bound holding `p`, centred on its own origin (placed by its matrix).
fn box_bytes(base: usize, p: &Piece) -> [u8; 0x70] {
    let mut b = [0u8; 0x70];
    let h = [0, 1, 2].map(|a| (p.high[a] - p.low[a]) / 2.);
    let put = |b: &mut [u8; 0x70], at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    put(&mut b, 0, &((base + BOX_VTABLE) as u64).to_le_bytes());
    b[0x10] = 3;
    b[0x11] = 0x89;
    put(&mut b, 0x14, &(h[0] * h[0] + h[1] * h[1] + h[2] * h[2]).sqrt().to_le_bytes());
    put(&mut b, 0x18, &0xC21C_1AECu32.to_le_bytes());
    put(&mut b, 0x1C, &2u32.to_le_bytes());
    for a in 0..3 {
        put(&mut b, 0x20 + 4 * a, &h[a].to_le_bytes());
        put(&mut b, 0x30 + 4 * a, &(-h[a]).to_le_bytes());
    }
    put(&mut b, 0x2C, &0.04f32.to_le_bytes());
    put(&mut b, 0x3C, &HELD.to_le_bytes());
    for (i, v) in [0.226f32, 0.0417, 0.226, 0.392].iter().enumerate() {
        put(&mut b, 0x60 + 4 * i, &v.to_le_bytes());
    }
    b
}

/// A composite bound of `pieces`, as one block: header, child list, the two matrix lists, boxes.
/// The block's address is the composite's.
fn composite(base: usize, pieces: &[Piece]) -> Option<&'static mut [u8]> {
    let n = pieces.len();
    if n == 0 || n > MOST_PIECES {
        return None;
    }
    let (list, now, before, boxes) = (0xB0, 0xB0 + (8 * n).next_multiple_of(16), 0, 0);
    let before = before + now + 0x40 * n;
    let boxes = boxes + before + 0x40 * n;
    let size = boxes + 0x70 * n;
    let layout = std::alloc::Layout::from_size_align(size, 16).ok()?;
    // SAFETY: a non-zero size; the block is never freed (the game holds it as a bound).
    let at = unsafe { std::alloc::alloc_zeroed(layout) };
    if at.is_null() {
        return None;
    }
    // SAFETY: just allocated, `size` bytes, ours alone.
    let block: &'static mut [u8] = unsafe { std::slice::from_raw_parts_mut(at, size) };
    let start = at as usize;
    let put = |b: &mut [u8], at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for (i, p) in pieces.iter().enumerate() {
        put(block, boxes + 0x70 * i, &box_bytes(base, p));
        put(block, list + 8 * i, &((start + boxes + 0x70 * i) as u64).to_le_bytes());
        let c = [0, 1, 2].map(|a| (p.low[a] + p.high[a]) / 2.);
        let m: [f32; 16] = [1., 0., 0., 0., 0., 1., 0., 0., 0., 0., 1., 0., c[0], c[1], c[2], 1.];
        let m: Vec<u8> = m.iter().flat_map(|v| v.to_le_bytes()).collect();
        put(block, now + 0x40 * i, &m);
        put(block, before + 0x40 * i, &m);
        for a in 0..3 {
            lo[a] = lo[a].min(p.low[a]);
            hi[a] = hi[a].max(p.high[a]);
        }
    }
    let centre = [0, 1, 2].map(|a| (lo[a] + hi[a]) / 2.);
    let radius = (0..3).map(|a| ((hi[a] - lo[a]) / 2.).powi(2)).sum::<f32>().sqrt();
    put(block, 0, &((base + COMPOSITE_VTABLE) as u64).to_le_bytes());
    block[0x10] = 6;
    block[0x11] = 1;
    put(block, 0x14, &radius.to_le_bytes());
    for a in 0..3 {
        put(block, 0x20 + 4 * a, &hi[a].to_le_bytes());
        put(block, 0x30 + 4 * a, &lo[a].to_le_bytes());
        put(block, 0x40 + 4 * a, &centre[a].to_le_bytes());
        put(block, 0x50 + 4 * a, &centre[a].to_le_bytes());
    }
    put(block, 0x2C, &0.04f32.to_le_bytes());
    put(block, 0x3C, &HELD.to_le_bytes());
    for (off, v) in [(0x70, list), (0x78, now), (0x80, before)] {
        put(block, off, &((start + v) as u64).to_le_bytes());
    }
    put(block, 0x98, &(n as u16).to_le_bytes());
    put(block, 0x9A, &(n as u16).to_le_bytes());
    block[0x9C] = 4;
    Some(block)
}

fn read<T: Copy>(at: usize) -> Option<T> {
    // SAFETY: readable just now; read only.
    crate::pool::readable(at, size_of::<T>()).then(|| unsafe { (at as *const T).read_unaligned() })
}

/// Gives the model (`info`, its `drawable`) the collision `pieces`, if it has none of its own.
/// What happened, for the log.
pub(super) fn install(base: usize, key: u64, info: usize, drawable: usize, pieces: &[Piece]) -> Result<String, &'static str> {
    if !ON.load(Ordering::Relaxed) || pieces.is_empty() {
        return Err("off");
    }
    let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
    if done.iter().any(|(k, _)| *k == key) {
        return Err("done");
    }
    if read::<[u8; 10]>(base + MAKE_ARCHETYPE) != Some(MAKE_ARCHETYPE_BYTES) {
        return Err("not this game build: no collision");
    }
    let slot = drawable + 0xC8;
    if !(super::hook::writable(slot, 8) && super::hook::writable(info + 8, 8)) {
        return Err("model not writable: no collision");
    }
    if read::<usize>(slot) != Some(0) {
        return Err("the model has collision of its own: kept");
    }
    if read::<usize>(info + 8) != Some(0) {
        return Err("the model's physics is made already: no collision for it this run");
    }
    let block = composite(base, pieces).ok_or("no memory for its collision")?;
    let comp = block.as_ptr() as usize;
    // SAFETY: the title's memory, writable (checked); the maker is this build's (first bytes
    // checked) and runs under the native lock, as the game's own object setup runs it.
    let arch = unsafe {
        (slot as *mut usize).write_volatile(comp);
        let lock: extern "system" fn(usize) = std::mem::transmute(base + LOCK);
        let unlock: extern "system" fn(usize) = std::mem::transmute(base + UNLOCK);
        let make: extern "system" fn(usize, u32) -> u8 = std::mem::transmute(base + MAKE_ARCHETYPE);
        lock(base + NATIVE_LOCK);
        make(info, 1);
        unlock(base + NATIVE_LOCK);
        read::<usize>(info + 8).unwrap_or(0)
    };
    if arch == 0 || read::<usize>(arch) != Some(base + ARCHETYPE_VTABLE) || read::<usize>(arch + 0x20) != Some(comp) {
        // The bound stays on the drawable (held, never freed); objects get no flags of ours.
        done.push((key, comp));
        return Err("the game made no archetype for it: collision may not hold the player");
    }
    if super::hook::writable(arch + 0x28, 8) {
        // SAFETY: the archetype just made, writable (checked).
        unsafe {
            ((arch + 0x28) as *mut u32).write_volatile(TYPE_FLAGS);
            ((arch + 0x2C) as *mut u32).write_volatile(INCLUDE_FLAGS);
        }
    }
    done.push((key, comp));
    Ok(format!("{} box(es)", pieces.len()))
}

/// Models given collision so far.
pub(super) fn count() -> usize {
    DONE.lock().unwrap_or_else(|e| e.into_inner()).len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad(lo: [f32; 2], hi: [f32; 2], z: f32) -> [[[f32; 3]; 3]; 2] {
        let [a, b, c, d] = [[lo[0], lo[1], z], [hi[0], lo[1], z], [hi[0], hi[1], z], [lo[0], hi[1], z]];
        [[a, b, c], [a, c, d]]
    }

    fn inside(ps: &[Piece], p: [f32; 3]) -> bool {
        ps.iter().any(|b| (0..3).all(|a| b.low[a] - 1e-4 <= p[a] && p[a] <= b.high[a] + 1e-4))
    }

    #[test]
    fn a_u_keeps_its_gap() {
        // A U of three 1 x 3 m floor strips, as two triangles each: the middle stays open.
        let mut t = Vec::new();
        for (lo, hi) in [([0., 0.], [1., 3.]), ([1., 0.], [2., 1.]), ([2., 0.], [3., 3.])] {
            t.extend(quad(lo, hi, 0.));
        }
        let p = pieces(&t);
        assert!(!p.is_empty() && p.len() <= MOST_PIECES);
        assert!(inside(&p, [0.5, 2.5, 0.]) && inside(&p, [2.5, 2.5, 0.]) && inside(&p, [1.5, 0.5, 0.]));
        assert!(!inside(&p, [1.5, 2.2, 0.]), "the U's gap is open");
    }

    #[test]
    fn a_flat_floor_is_one_thin_box() {
        let p = pieces(&quad([0., 0.], [4., 4.], 1.));
        assert_eq!(p.len(), 1, "a full grid merges into one box");
        assert!((p[0].high[2] - p[0].low[2]) >= 2. * THINNEST - 1e-6);
        assert!(inside(&p, [2., 2., 1.]));
    }

    #[test]
    fn nothing_odd_makes_pieces() {
        assert!(pieces(&[]).is_empty());
        assert!(pieces(&[[[f32::NAN, 0., 0.], [1., 0., 0.], [0., 1., 0.]]]).is_empty());
    }

    #[test]
    fn a_busy_shape_stays_under_the_most_pieces() {
        // A scatter of small triangles all over a 10 m cube: coarsened until it fits.
        let mut t = Vec::new();
        let mut s = 12345u32;
        let mut r = || {
            s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (s >> 8) as f32 / (1 << 24) as f32 * 10.
        };
        for _ in 0..4000 {
            let a = [r(), r(), r()];
            t.push([a, [a[0] + 0.05, a[1], a[2]], [a[0], a[1] + 0.05, a[2]]]);
        }
        let p = pieces(&t);
        assert!(!p.is_empty() && p.len() <= MOST_PIECES, "{} pieces", p.len());
        assert!(t.iter().all(|tri| inside(&p, tri[0])), "every triangle is held");
    }

    #[test]
    fn the_composite_block_is_laid_out_as_the_game_reads_it() {
        let ps = [Piece { low: [0., 0., 0.], high: [1., 1., 1.] }, Piece { low: [2., 0., 0.], high: [3., 1., 2.] }];
        let b = composite(0x1000, &ps).unwrap();
        let at = b.as_ptr() as usize;
        let q = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
        let f = |o: usize| f32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        assert_eq!(q(0), 0x1000 + COMPOSITE_VTABLE);
        assert_eq!((b[0x10], u16::from_le_bytes([b[0x9A], b[0x9B]])), (6, 2));
        assert_eq!([f(0x20), f(0x24), f(0x28)], [3., 1., 2.]);
        assert_eq!([f(0x30), f(0x34), f(0x38)], [0., 0., 0.]);
        let (list, now, before) = (q(0x70), q(0x78), q(0x80));
        assert!(list % 8 == 0 && now % 16 == 0 && before % 16 == 0);
        let child = q(list - at + 8);
        assert_eq!(q(child - at), 0x1000 + BOX_VTABLE);
        assert_eq!(f(child - at + 0x28), 1., "the second box is 2 m tall: half 1");
        assert_eq!([f(now - at + 0x70), f(now - at + 0x74), f(now - at + 0x78)], [2.5, 0.5, 1.], "its matrix puts it at its centre");
        assert_eq!(i32::from_le_bytes(b[0x3C..0x40].try_into().unwrap()), HELD);
    }
}
