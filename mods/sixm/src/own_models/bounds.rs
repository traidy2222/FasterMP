//! Grown parts that leave their stock part's box: the boxes the game culls by, made to hold them.
//!
//! The game keeps a box and a sphere in a model's info (copied into each object when it is
//! placed) and in its drawable (looked at each frame), and a box per part in the model. With only
//! the stock ones, a larger shape vanishes as soon as its stock box leaves the view (seen live
//! 2026-12-18). Here, on the game's thread, the drawables of the models placed by map files are
//! walked; a part whose corner buffer holds one of our grown blocks has every box around it grown
//! to hold the shape, never shrunk: the model info's, the drawable's, the model's per-part pairs
//! and the part's corner buffer's (+50/+60). An object keeps the boxes it was made with, so map
//! objects fit their model right before they are made ([`super::fit_model`]).
//!
//! Every address is read only if readable, written only if writable, and the walk stops at the
//! first hop that isn't as expected.
use super::swaps::{bounds, layout};

/// The game's model keys, model infos and drawables (title RVAs, measured with the probe).
const MODELS: usize = 0x76D_5CD0;
const MODEL_TABLE: usize = 0x76D_5C98;
const DRAWABLES: usize = 0xA92_E7D0;

/// One grown corner block: its length, its first bytes (header and transform, the same in the
/// game's copy) and the shape's box in the part's own space.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Shape {
    pub len: usize,
    pub head: Vec<u8>,
    pub low: [f32; 3],
    pub high: [f32; 3],
    /// Its collision: convex boxes from the part's lod-0 triangles (none for other lods).
    pub pieces: std::sync::Arc<Vec<super::collision::Piece>>,
}

impl Shape {
    /// The shape of a grown corner block, if it reads as one.
    pub(super) fn of(block: &[u8]) -> Option<Shape> {
        let (n, _) = layout(block).ok()?;
        let (low, high) = bounds(block, n)?;
        Some(Shape { len: block.len(), head: block.get(..128)?.to_vec(), low, high, pieces: Default::default() })
    }
}

fn get<T: Copy>(at: usize) -> Option<T> {
    // SAFETY: readable just now; the game's memory, read only.
    crate::pool::readable(at, size_of::<T>()).then(|| unsafe { (at as *const T).read_unaligned() })
}
fn ptr(at: usize) -> Option<usize> {
    get::<usize>(at).filter(|p| *p > 0x1_0000 && *p < 0x7FFF_FFFF_FFFF)
}
fn slot(data: usize, stride: usize, bitmap: usize, index: u32) -> Option<usize> {
    let i = (index & 0x3F_FFFF) as usize;
    if i == 0x3F_FFFF || get::<u8>(bitmap + (i >> 3))? & (1 << (i & 7)) == 0 {
        return None;
    }
    Some(data + stride * i)
}
fn index_of(base: usize, key: u64) -> Option<u32> {
    let s = base + MODELS;
    let n = u64::from(get::<u32>(s + 4)?);
    let bucket = s + 8 + 0x58 * (key % n.max(1)) as usize;
    let (count, keys, indices) = (get::<u32>(bucket + 4)? as usize, ptr(bucket + 8)?, ptr(bucket + 0x18)?);
    (0..count.min(4096)).find(|i| get::<u64>(keys + i * 8) == Some(key)).and_then(|i| get::<u32>(indices + i * 4))
}
fn info(base: usize, index: u32) -> Option<usize> {
    let t = base + MODEL_TABLE;
    let (data, stride, bits) = (ptr(t)?, get::<u32>(t + 8)?, ptr(t + 0x28)?);
    ptr(slot(data, stride as usize, bits, index)?)
}
fn drawable(base: usize, info: usize) -> Option<usize> {
    if get::<u8>(info + 0x84)? & 0xF != 0xA {
        return None;
    }
    let t = base + DRAWABLES;
    let (data, stride, bits) = (ptr(t + 0x38)?, get::<u32>(t + 0x40)?, ptr(t + 0x60)?);
    ptr(slot(data, stride as usize, bits, get::<u32>(info + 0x58)?)?)
}

/// Grows the box (min at `at`, max at `at + 0x10`) to hold `low..high`. Whether it changed.
pub(super) fn grow_box(at: usize, low: [f32; 3], high: [f32; 3]) -> Option<bool> {
    grow_box_with(at, low, high, &mut super::hook::writable)
}

/// [`grow_box`], with `writable` the proof that the box may be written.
fn grow_box_with(at: usize, low: [f32; 3], high: [f32; 3], writable: &mut dyn FnMut(usize, usize) -> bool) -> Option<bool> {
    // Read first: the bytes are there now, whatever a kept region proof says.
    let old = get::<[f32; 7]>(at)?;
    if !writable(at, 0x1C) {
        return None;
    }
    if (0..3).any(|a| !old[a].is_finite() || !old[a+4].is_finite() || old[a] > old[a+4]) { return None; }
    let mut changed = false;
    for a in 0..3 {
        let (lo, hi) = (old[a], old[a+4]);
        // SAFETY: writable, checked above.
        unsafe {
            if low[a] < lo {
                ((at + 4 * a) as *mut f32).write_unaligned(low[a]);
                changed = true;
            }
            if high[a] > hi {
                ((at + 0x10 + 4 * a) as *mut f32).write_unaligned(high[a]);
                changed = true;
            }
        }
    }
    Some(changed)
}

/// Whether `at` holds a box with some size (min at +0, max at +0x10): a title's buffer, not
/// bytes that only look like one.
pub(super) fn holds_box(at: usize) -> bool {
    let lane = |o: usize| get::<f32>(at + o).filter(|v| v.is_finite());
    let pairs: Option<Vec<(f32, f32)>> = (0..3).map(|a| Some((lane(4 * a)?, lane(0x10 + 4 * a)?))).collect();
    pairs.is_some_and(|p| p.iter().all(|(lo, hi)| lo <= hi) && p.iter().any(|(lo, hi)| lo < hi))
}

/// The sphere at `at` (centre, radius) made to hold the box after it (min at +0x10, max at +0x20),
/// as the game keeps them together. A sphere that holds the whole box from its own centre stays;
/// else it becomes the box's own.
#[cfg(test)]
fn fit_sphere(at: usize) -> Option<()> {
    fit_sphere_with(at, &mut super::hook::writable)
}

/// [`fit_sphere`], with `writable` the proof that the sphere may be written.
fn fit_sphere_with(at: usize, writable: &mut dyn FnMut(usize, usize) -> bool) -> Option<()> {
    if !crate::pool::readable(at, 0x10) || !writable(at, 0x10) {
        return None;
    }
    let lo: [f32; 3] = [0, 1, 2].map(|a| get::<f32>(at + 0x10 + 4 * a).unwrap_or(f32::NAN));
    let hi: [f32; 3] = [0, 1, 2].map(|a| get::<f32>(at + 0x20 + 4 * a).unwrap_or(f32::NAN));
    let centre = [0, 1, 2].map(|a| (lo[a] + hi[a]) / 2.);
    let radius = (0..3).map(|a| (hi[a] - lo[a]).powi(2)).sum::<f32>().sqrt() / 2.;
    if !radius.is_finite() {
        return Some(());
    }
    // The box's farthest corner from the old sphere's own centre: a box off to one side can leave
    // it even when the old radius is the larger.
    let old: [f32; 3] = [0, 1, 2].map(|a| get::<f32>(at + 4 * a).unwrap_or(f32::NAN));
    let far = (0..3).map(|a| (lo[a] - old[a]).abs().max((hi[a] - old[a]).abs()).powi(2)).sum::<f32>().sqrt();
    if far <= get::<f32>(at + 12)? {
        return Some(());
    }
    // SAFETY: writable, checked above.
    unsafe {
        for (a, c) in centre.iter().enumerate() {
            ((at + 4 * a) as *mut f32).write_unaligned(*c);
        }
        ((at + 12) as *mut f32).write_unaligned(radius);
    }
    Some(())
}

/// The engine copies grown buffers, so addresses alone do not identify
/// their bytes. Index the existing length/header proof, not a raw pointer.
struct ShapeIndex<'a> {
    by_header: std::collections::HashMap<(usize, [u8; 128]), usize>,
    lengths: std::collections::HashSet<usize>,
    shapes: &'a [&'a Shape],
}
impl<'a> ShapeIndex<'a> {
    fn new(shapes: &'a [&'a Shape]) -> Self {
        let mut by_header = std::collections::HashMap::with_capacity(shapes.len());
        let mut lengths = std::collections::HashSet::new();
        for (i, s) in shapes.iter().enumerate() {
            let Ok(head) = <[u8; 128]>::try_from(s.head.as_slice()) else { continue };
            lengths.insert(s.len);
            by_header.entry((s.len, head)).or_insert(i);
        }
        Self { by_header, lengths, shapes }
    }
}
/// What a part's corner buffer holds, as [`fit`] reads it.
#[derive(Debug)]
enum PartShape<'a> {
    /// One of the grown shapes (its index), with where the buffer's bytes are.
    Ours(usize, &'a Shape, usize),
    /// Read whole and not one of ours: a stock part.
    Stock,
    /// Not read yet (the buffer, or the bytes of one as long as a grown shape): a walk that
    /// meets one is not complete.
    Unread,
}

fn shape_at<'a>(v: usize, shapes: &ShapeIndex<'a>) -> PartShape<'a> {
    let (Some(count), Some(stride)) = (get::<u32>(v + 8), get::<u16>(v + 12)) else { return PartShape::Unread };
    let Some(len) = (count as usize).checked_mul(usize::from(stride & 0xFFF)) else { return PartShape::Stock };
    if !shapes.lengths.contains(&len) { return PartShape::Stock; }
    let Some(memory) = ptr(v + 0x18) else { return PartShape::Unread };
    let mut head = [0; 128];
    if !crate::pool::copy(memory, &mut head) { return PartShape::Unread; }
    match shapes.by_header.get(&(len, head)) {
        Some(&i) => PartShape::Ours(i, shapes.shapes[i], memory),
        None => PartShape::Stock,
    }
}

/// Cache identity is a snapshot, not permission to dereference later.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    index: u32,
    stream: u32,
    pub info: usize,
    pub drawable: usize,
    lods: [usize; 4],
}

pub(super) fn binding(base: usize, key: u64) -> Option<Binding> {
    let index = index_of(base, key)?;
    let info = info(base, index)?;
    let stream = get(info + 0x58)?;
    let drawable = drawable(base, info)?;
    let lods = get(drawable + 0x50)?;
    Some(Binding { index, stream, info, drawable, lods })
}

/// A stock model's info and loaded drawable (0, 0 when it isn't found or loaded): a few reads.
pub(super) fn stock_drawable(base: usize, key: u64) -> (usize, usize) {
    let Some(info) = index_of(base, key).and_then(|i| info(base, i)) else { return (0, 0) };
    (info, drawable(base, info).unwrap_or(0))
}

/// What a part's box at `at` (min at +0, max at +0x10) reads as.
#[derive(Debug, PartialEq)]
enum PartBox {
    /// A box with some size, as a collision piece (thickened where flat).
    Solid(super::collision::Piece),
    /// Read whole, with no size: a part with nothing to collide with.
    Empty,
    /// Not readable, not finite or out of reach: not known yet.
    Unread,
}

/// The box at `at`, without an allocation.
fn part_box(at: usize) -> PartBox {
    let Some(raw) = get::<[f32; 8]>(at) else { return PartBox::Unread };
    let (low, high) = ([raw[0], raw[1], raw[2]], [raw[4], raw[5], raw[6]]);
    if low.iter().chain(&high).any(|v| !v.is_finite() || v.abs() > super::format::MOST_REACH) {
        return PartBox::Unread;
    }
    if !(0..3).all(|a| low[a] <= high[a]) {
        return PartBox::Unread;
    }
    if (0..3).all(|a| low[a] == high[a]) {
        return PartBox::Empty;
    }
    PartBox::Solid(super::collision::thick(super::collision::Piece { low, high }))
}

fn piece_at(at: usize) -> Option<super::collision::Piece> {
    match part_box(at) {
        PartBox::Solid(p) => Some(p),
        _ => None,
    }
}

/// At most this many part slots are looked at in one model's walk.
const MOST_PROBES: usize = 4096;

/// How far a walk over a model's parts got.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Walk {
    /// Every part seen: the pieces are the model's.
    Complete,
    /// Past a fixed limit (64 models, 256 parts in one, [`MOST_PROBES`] slots): the model is built
    /// that way, so every walk ends the same; its whole box stands for it for good.
    Capped,
    /// Something not read yet (a list, a model, a part, a box): its whole box for now, walked
    /// again later.
    NotYet,
}

/// A stock model placed solid by a map file: collision pieces from drawable `d`'s own boxes, and
/// how far the walk got ([`Walk`]). Its drawable carries no bound (see
/// [`super::collision`]) and its triangles are gone once it has loaded, but each finest-level
/// part's corner buffer keeps its box (+50/+60, in the model's own space): one piece per part, the
/// same box once. More boxes than [`MOST_PIECES`] are merged (neighbours into one box around them)
/// until they fit, so every part stays covered.
///
/// A walk that can't see every part takes the drawable's own box (+30/+40), one box around all of
/// it, so no part is left open: for good when the model is past a fixed limit ([`Walk::Capped`]),
/// for now when something isn't read yet ([`Walk::NotYet`]). So does a model with no part box. The
/// same box is found once each, through a set: no search over the ones found.
///
/// [`MOST_PIECES`]: super::collision::MOST_PIECES
pub(super) fn stock_pieces(d: usize) -> (Vec<super::collision::Piece>, Walk) {
    use super::collision::MOST_PIECES;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut probes = 0;
    let walk = 'walk: {
        let Some(list) = ptr(d + 0x50) else { break 'walk Walk::NotYet };
        let (Some(models), Some(count)) = (ptr(list), get::<u16>(list + 8)) else { break 'walk Walk::NotYet };
        if count > 64 {
            break 'walk Walk::Capped;
        }
        // The limits first, from the counts alone: a capped model costs no part reads.
        let mut lists = [(0usize, 0usize); 64];
        for i in 0..usize::from(count) {
            let Some(model) = ptr(models + 8 * i) else { break 'walk Walk::NotYet };
            let (Some(n), Some(parts)) = (get::<u16>(model + 0x36), ptr(model + 8)) else { break 'walk Walk::NotYet };
            if n > 256 {
                break 'walk Walk::Capped;
            }
            probes += usize::from(n);
            if probes > MOST_PROBES {
                break 'walk Walk::Capped;
            }
            lists[i] = (parts, usize::from(n));
        }
        for &(parts, n) in &lists[..usize::from(count)] {
            for j in 0..n {
                let Some(v) = ptr(parts + 8 * j).and_then(|p| ptr(p + 8)) else { break 'walk Walk::NotYet };
                match part_box(v + 0x50) {
                    PartBox::Solid(p) => {
                        if seen.insert([p.low, p.high].map(|c| c.map(f32::to_bits))) {
                            out.push(p);
                        }
                    }
                    PartBox::Empty => {}
                    PartBox::Unread => break 'walk Walk::NotYet,
                }
            }
        }
        Walk::Complete
    };
    if out.is_empty() || walk != Walk::Complete {
        let whole: Vec<_> = piece_at(d + 0x30).into_iter().collect();
        // No box of its own to stand for it: nothing found yet.
        let walk = if whole.is_empty() { Walk::NotYet } else { walk };
        return (whole, walk);
    }
    if out.len() > MOST_PIECES {
        out = merged(out, MOST_PIECES);
    }
    (out, Walk::Complete)
}

/// `pieces` in at most `most` boxes, each around the pieces whose centres share a cell of a grid
/// made coarser until they fit: every piece stays inside one.
fn merged(pieces: Vec<super::collision::Piece>, most: usize) -> Vec<super::collision::Piece> {
    use super::collision::Piece;
    let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
    for p in &pieces {
        for a in 0..3 {
            lo[a] = lo[a].min(p.low[a]);
            hi[a] = hi[a].max(p.high[a]);
        }
    }
    let longest = (0..3).map(|a| hi[a] - lo[a]).fold(0f32, f32::max).max(1e-3);
    let mut cell = longest / (most as f32).cbrt();
    loop {
        let mut cells: std::collections::BTreeMap<[i64; 3], Piece> = Default::default();
        for p in &pieces {
            let at = [0, 1, 2].map(|a| (((p.low[a] + p.high[a]) / 2. - lo[a]) / cell).floor() as i64);
            cells.entry(at)
                .and_modify(|c| {
                    for a in 0..3 {
                        c.low[a] = c.low[a].min(p.low[a]);
                        c.high[a] = c.high[a].max(p.high[a]);
                    }
                })
                .or_insert(*p);
        }
        if cells.len() <= most || cell > longest * 2. {
            return cells.into_values().take(most.max(1)).collect();
        }
        cell *= 1.25;
    }
}

/// What [`fit`] did for one model.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Fitted {
    /// Final for this drawable and shape set: every part read, every grown part's boxes written,
    /// the model's own boxes hold them, and a keyed model's every distinct shape was found. Only a
    /// complete fit may stand for a later one ([`super::fit_model`] fits again otherwise): a walk
    /// that met a part still streaming in is partial, however many parts it did find.
    pub complete: bool,
    /// Grown parts found in its drawable.
    pub parts: usize,
    /// Its model info's box grew: objects placed before carry the old one.
    pub info_grew: bool,
    /// Its drawable's box grew (each time it loads).
    pub drawable_grew: bool,
    /// A grown part's corner buffer box grew (each time it loads).
    pub buffer_grew: bool,
    /// The model info and drawable walked (0 if not found).
    pub info: usize,
    pub drawable: usize,
    /// The box around its grown parts (when it has any), that its own boxes were grown to hold.
    pub low: [f32; 3],
    pub high: [f32; 3],
    /// The collision pieces of its grown parts, each part once.
    pub pieces: Vec<super::collision::Piece>,
}

/// Whether the model info's and drawable's boxes still hold `f`'s grown parts: a complete fit
/// kept from before stands for a fresh one only while they do (a drawable streamed out and back
/// in at the same address comes back with its stock box).
pub(super) fn still_holds(f: &Fitted) -> bool {
    let holds = |at: usize| get::<[f32; 7]>(at)
        .is_some_and(|b| (0..3).all(|a| b[a] <= f.low[a] && b[a + 4] >= f.high[a]));
    f.parts == 0 || (holds(f.info + 0x30) && holds(f.drawable + 0x30))
}

/// The shapes a model's boxes must hold: those published so far, and how many of its declared
/// parts are still to come (their grown corners not built yet, or their key not bound yet). A
/// fit is complete only once none is.
#[derive(Default)]
pub(super) struct Wanted<'a> {
    pub shapes: Vec<&'a Shape>,
    pub pending: usize,
}

/// Where a walk paused ([`fit`]), with what it found so far: the next call for the same drawable
/// and shapes goes on from there.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Progress {
    /// The next part to look at: level, model, part.
    at: (usize, usize, usize),
    probes: usize,
    whole: bool,
    seen: std::collections::BTreeSet<usize>,
    solid: std::collections::BTreeSet<usize>,
    low: [f32; 3],
    high: [f32; 3],
    out: Fitted,
}

impl Progress {
    /// What the walk found so far: partial.
    pub(super) fn found(&self) -> Fitted {
        Fitted { complete: false, ..self.out.clone() }
    }
}

/// What one call of [`fit`] got to.
#[derive(Debug, PartialEq)]
pub(super) enum Fit {
    Done(Fitted),
    /// Out of time: what was found so far (never complete) and where to go on.
    Paused(Box<Progress>),
}

/// What a fit may use: whether the model is still the one bound, whether a region may be
/// written, and whether its time is up.
pub(super) struct Ctx<'a> {
    pub current: &'a dyn Fn() -> bool,
    pub writable: &'a mut dyn FnMut(usize, usize) -> bool,
    pub spent: &'a dyn Fn() -> bool,
}

/// Grows the boxes of model `key` around the grown parts in its drawable, from `from` (a walk
/// paused before) or from the start.
pub(super) fn fit(base: usize, key: u64, expected: Binding, wanted: &Wanted<'_>, from: Option<Box<Progress>>,
    writable: &mut dyn FnMut(usize, usize) -> bool, spent: &dyn Fn() -> bool) -> Fit {
    let current = || binding(base, key) == Some(expected);
    fit_walk(expected, super::is_keyed(key), wanted, from, Ctx { current: &current, writable, spent })
}

/// [`fit`] on the drawable and model info of `expected`, as long as `current` says it is still
/// the model's. Bounded: at most 64 models and [`MOST_PROBES`] part slots are looked at, and once
/// `spent` says so it pauses before the next part (at least one part a call, so it always moves).
fn fit_walk(expected: Binding, keyed: bool, wanted: &Wanted<'_>, from: Option<Box<Progress>>, cx: Ctx<'_>) -> Fit {
    let Ctx { current, writable, spent } = cx;
    if wanted.shapes.is_empty() || !current() { return Fit::Done(Fitted::default()); }
    let (info, d) = (expected.info, expected.drawable);
    let shapes = ShapeIndex::new(&wanted.shapes);
    let mut p = from.unwrap_or_else(|| Box::new(Progress {
        whole: true, low: [f32::MAX; 3], high: [f32::MIN; 3],
        out: Fitted { info, drawable: d, ..Fitted::default() }, ..Progress::default()
    }));
    let start = p.at;
    let mut stepped = false;
    for level in start.0..expected.lods.len() {
        let list = expected.lods[level];
        if list == 0 { continue; }
        if ptr(d + 0x50 + 8 * level) != Some(list) { return Fit::Done(Fitted::default()); }
        let (Some(models), Some(count)) = (ptr(list), get::<u16>(list + 8)) else { p.whole = false; continue };
        if count > 64 { return Fit::Done(Fitted::default()); }
        for i in (if level == start.0 { start.1 } else { 0 })..usize::from(count) {
            let Some(model) = ptr(models + 8 * i) else { p.whole = false; continue };
            let (Some(n), Some(parts)) = (get::<u16>(model + 0x36), ptr(model + 8)) else { p.whole = false; continue };
            let first = if (level, i) == (start.0, start.1) { start.2 } else { 0 };
            if first == 0 {
                p.probes += usize::from(n);
            }
            if n > 256 || p.probes > MOST_PROBES { return Fit::Done(Fitted::default()); }
            let n = usize::from(n);
            for j in first..n {
                if stepped && spent() {
                    p.at = (level, i, j);
                    return Fit::Paused(p);
                }
                stepped = true;
                let Some(part) = ptr(parts + 8 * j) else { p.whole = false; continue };
                let Some(v) = ptr(part + 8) else { p.whole = false; continue };
                let (shape, s, memory) = match shape_at(v, &shapes) {
                    PartShape::Ours(shape, s, memory) => (shape, s, memory),
                    PartShape::Stock => continue,
                    PartShape::Unread => { p.whole = false; continue }
                };
                let current_part = || current() && ptr(list) == Some(models)
                    && ptr(models + 8 * i) == Some(model) && ptr(model + 8) == Some(parts)
                    && ptr(parts + 8 * j) == Some(part) && ptr(part + 8) == Some(v)
                    && ptr(v + 0x18) == Some(memory);
                if !current_part() { return Fit::Done(Fitted::default()); }
                let wrote = grow_box_with(v + 0x50, s.low, s.high, writable);
                if wrote == Some(true) { p.out.buffer_grew = true; }
                let mut part_ok = wrote.is_some();
                if let Some(pairs) = ptr(model + 0x18) {
                    if !current_part() || ptr(model + 0x18) != Some(pairs) { return Fit::Done(Fitted::default()); }
                    part_ok &= grow_box_with(pairs + 0x20 * (j + usize::from(n >= 2)), s.low, s.high, writable).is_some();
                    if n >= 2 {
                        if !current_part() || ptr(model + 0x18) != Some(pairs) { return Fit::Done(Fitted::default()); }
                        part_ok &= grow_box_with(pairs, s.low, s.high, writable).is_some();
                    }
                }
                if part_ok { p.seen.insert(shape); } else { p.whole = false; }
                p.out.parts += 1;
                if !s.pieces.is_empty() && p.solid.insert(std::sync::Arc::as_ptr(&s.pieces) as usize) {
                    p.out.pieces.extend(s.pieces.iter().copied());
                }
                for a in 0..3 {
                    p.low[a] = p.low[a].min(s.low[a]);
                    p.high[a] = p.high[a].max(s.high[a]);
                }
            }
        }
    }
    if stepped && spent() && p.out.parts != 0 {
        // The model's own boxes next time: every part is walked.
        p.at = (expected.lods.len(), 0, 0);
        return Fit::Paused(p);
    }
    let Progress { whole, seen, low, high, mut out, .. } = *p;
    // A keyed model is whole only with every declared part published and found.
    let all_found = !keyed || (wanted.pending == 0 && seen.len() == shapes.by_header.len());
    if out.parts == 0 {
        // Nothing grown in it: final for a stock model walked whole; a keyed model's shape
        // is not in yet.
        out.complete = whole && !keyed && current();
        return Fit::Done(out);
    }
    if !current() { return Fit::Done(Fitted::default()); }
    (out.low, out.high) = (low, high);
    let mut envelope = false;
    if let Some(grew) = grow_box_with(d + 0x30, low, high, writable) {
        if !current() { return Fit::Done(Fitted::default()); }
        envelope = fit_sphere_with(d + 0x20, writable).is_some();
        out.drawable_grew = grew;
    }
    if !current() { return Fit::Done(Fitted::default()); }
    if let Some(grew) = grow_box_with(info + 0x30, low, high, writable) {
        if !current() { return Fit::Done(Fitted::default()); }
        envelope &= fit_sphere_with(info + 0x20, writable).is_some();
        out.info_grew = grew;
    } else { envelope = false; }
    out.complete = whole && envelope && all_found;
    Fit::Done(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Memory laid out as a loaded drawable: +30 its box, +50 its finest level's model list;
    /// each model's parts, each part's corner buffer with its box at +50.
    struct Fake(Vec<Vec<u8>>);
    impl Fake {
        fn block(&mut self, n: usize) -> usize {
            self.0.push(vec![0u8; n]);
            self.0.last().unwrap().as_ptr() as usize
        }
        fn put<T: Copy>(at: usize, v: T) {
            // SAFETY: inside a block this test made.
            unsafe { (at as *mut T).write_unaligned(v) }
        }
        fn boxed(at: usize, low: [f32; 3], high: [f32; 3]) {
            for a in 0..3 {
                Self::put(at + 4 * a, low[a]);
                Self::put(at + 0x10 + 4 * a, high[a]);
            }
        }
        /// A drawable with these models, each a list of part boxes.
        fn drawable(&mut self, own: Option<([f32; 3], [f32; 3])>, models: &[Vec<([f32; 3], [f32; 3])>]) -> usize {
            let d = self.block(0x60);
            if let Some((lo, hi)) = own {
                Self::boxed(d + 0x30, lo, hi);
            }
            let list = self.block(0x10);
            let array = self.block(8 * models.len().max(1));
            Self::put(d + 0x50, list);
            Self::put(list, array);
            Self::put(list + 8, models.len() as u16);
            for (i, parts) in models.iter().enumerate() {
                let model = self.block(0x40);
                let slots = self.block(8 * parts.len().max(1));
                Self::put(array + 8 * i, model);
                Self::put(model + 8, slots);
                Self::put(model + 0x36, parts.len() as u16);
                for (j, (lo, hi)) in parts.iter().enumerate() {
                    let (part, buffer) = (self.block(0x10), self.block(0x70));
                    Self::put(slots + 8 * j, part);
                    Self::put(part + 8, buffer);
                    Self::boxed(buffer + 0x50, *lo, *hi);
                }
            }
            d
        }
    }

    fn boxes(p: &[super::super::collision::Piece]) -> Vec<([f32; 3], [f32; 3])> {
        p.iter().map(|p| (p.low, p.high)).collect()
    }

    /// The corner buffer of `model`'s part `j`, as the walk finds it.
    fn buffer(d: usize, model: usize, j: usize) -> usize {
        let list = ptr(d + 0x50).unwrap();
        let m = ptr(ptr(list).unwrap() + 8 * model).unwrap();
        ptr(ptr(ptr(m + 8).unwrap() + 8 * j).unwrap() + 8).unwrap()
    }

    #[test]
    fn stock_pieces_from_part_boxes() {
        let mut f = Fake(Vec::new());
        let a = ([-0.5, -0.5, 0.], [0.5, 0.5, 2.]);
        let b = ([-1., -0.2, 0.], [1., 0.2, 0.]);
        let own = ([-9.; 3], [9.; 3]);
        // The same box in two models counts once; a flat one is thickened; an empty part is fine.
        let d = f.drawable(Some(own), &[vec![a, b], vec![a, ([0.; 3], [0.; 3])]]);
        let (p, walk) = stock_pieces(d);
        assert_eq!(walk, Walk::Complete);
        assert_eq!(p.len(), 2);
        assert_eq!((p[0].low, p[0].high), a);
        assert!(p[1].high[2] > p[1].low[2]);
        // No part with a box: the drawable's own, and that is the whole model.
        let d = f.drawable(Some(([-1., -2., 0.], [1., 2., 3.])), &[vec![([0.; 3], [0.; 3])]]);
        assert_eq!(stock_pieces(d), (vec![super::super::collision::Piece { low: [-1., -2., 0.], high: [1., 2., 3.] }], Walk::Complete));
        // Nothing at all: no pieces.
        assert!(stock_pieces(f.drawable(None, &[])).0.is_empty());
    }

    #[test]
    fn a_part_not_read_yet_takes_the_whole_box_until_it_is() {
        let mut f = Fake(Vec::new());
        let (a, own) = (([-0.5, -0.5, 0.], [0.5, 0.5, 2.]), ([-9.; 3], [9.; 3]));
        let d = f.drawable(Some(own), &[vec![a, ([f32::NAN; 3], [1.; 3])]]);
        // One part unread: never the other part's box alone, and not yet (walked again).
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::NotYet));
        // Readable now: both parts, complete.
        Fake::boxed(buffer(d, 0, 1) + 0x50, [1., 1., 0.], [2., 2., 1.]);
        let (p, walk) = stock_pieces(d);
        assert_eq!(walk, Walk::Complete);
        assert_eq!(boxes(&p).len(), 2);
        // A part slot with no part in it is not read either.
        let d = f.drawable(Some(own), &[vec![a, a]]);
        let slots = ptr(ptr(ptr(ptr(d + 0x50).unwrap()).unwrap()).unwrap() + 8).unwrap();
        Fake::put(slots + 8, 0usize);
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::NotYet));
        // No part list yet: the whole box, not yet.
        let d = f.drawable(Some(own), &[]);
        Fake::put(d + 0x50, 0usize);
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::NotYet));
        // A part unread and no box of the model's own: nothing yet.
        let d = f.drawable(None, &[vec![([f32::NAN; 3], [1.; 3])]]);
        assert_eq!(stock_pieces(d), (vec![], Walk::NotYet));
    }

    #[test]
    fn past_any_list_limit_takes_the_whole_box_for_good() {
        let mut f = Fake(Vec::new());
        let own = ([-1., -1., 0.], [9., 300., 2.]);
        let parts = |n: usize| (0..n).map(|j| ([0., j as f32, 0.], [0.5, j as f32 + 0.5, 1.])).collect::<Vec<_>>();
        // 257 parts in one model, well under the slot budget: capped, the whole box for good.
        let d = f.drawable(Some(own), &[parts(257)]);
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::Capped));
        // 65 models.
        let d = f.drawable(Some(own), &vec![parts(1); 65]);
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::Capped));
        // 17 models of 256 slots: past MOST_PROBES.
        let d = f.drawable(Some(own), &vec![parts(256); 17]);
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::Capped));
        // 256 parts: all walked.
        assert_eq!(stock_pieces(f.drawable(Some(own), &[parts(256)])).1, Walk::Complete);
    }

    #[test]
    fn a_capped_model_is_told_from_its_counts_without_reading_parts() {
        let mut f = Fake(Vec::new());
        let own = ([-1.; 3], [1.; 3]);
        let parts = |n: usize| (0..n).map(|j| ([0., j as f32, 0.], [0.5, j as f32 + 0.5, 1.])).collect::<Vec<_>>();
        // Every part box of the first models unreadable, and the last model past the slot budget:
        // capped all the same, so none of the unread parts was looked at.
        let d = f.drawable(Some(own), &vec![parts(256); 17]);
        for m in 0..16 {
            for j in 0..256 {
                Fake::boxed(buffer(d, m, j) + 0x50, [f32::NAN; 3], [1.; 3]);
            }
        }
        assert_eq!((boxes(&stock_pieces(d).0), stock_pieces(d).1), (vec![own], Walk::Capped));
        // The same two boxes many times over: each kept once.
        let d = f.drawable(Some(own), &vec![vec![([0.; 3], [1.; 3]), ([2.; 3], [3.; 3])]; 64]);
        assert_eq!(stock_pieces(d).0.len(), 2);
    }

    #[test]
    fn stock_pieces_over_the_cap_are_merged_and_cover_every_part() {
        use super::super::collision::MOST_PIECES;
        let mut f = Fake(Vec::new());
        let parts = |m: usize| (0..256).map(|j| ([m as f32, j as f32 * 0.1, 0.], [m as f32 + 0.5, j as f32 * 0.1 + 0.05, 1.])).collect::<Vec<_>>();
        // Three models of 256 distinct boxes: 768, merged to fit, none left open.
        let all: Vec<_> = (0..3).flat_map(parts).collect();
        let d = f.drawable(None, &[parts(0), parts(1), parts(2)]);
        let (p, walk) = stock_pieces(d);
        assert_eq!(walk, Walk::Complete);
        assert!(!p.is_empty() && p.len() <= MOST_PIECES, "{}", p.len());
        for (lo, hi) in all {
            assert!(p.iter().any(|q| (0..3).all(|a| q.low[a] <= lo[a] && q.high[a] >= hi[a])), "{lo:?} not covered");
        }
    }

    #[test]
    fn boxes_only_grow_and_spheres_follow() {
        // A sphere, then a box: as the game keeps them at +20/+30/+40.
        let mut rec = vec![0f32; 16];
        rec[..4].copy_from_slice(&[0., 0., 1., 1.2]);
        rec[4..7].copy_from_slice(&[-0.4, -0.4, 0.]);
        rec[8..11].copy_from_slice(&[0.4, 0.4, 2.2]);
        let at = rec.as_mut_ptr() as usize;
        assert_eq!(grow_box(at + 0x10, [-1., -0.2, 0.], [1., 0.2, 4.5]), Some(true));
        fit_sphere(at);
        assert_eq!(&rec[4..7], &[-1., -0.4, 0.]);
        assert_eq!(&rec[8..11], &[1., 0.4, 4.5]);
        assert!((rec[2] - 2.25).abs() < 1e-6 && rec[3] > 2.3);
        // Inside already: nothing changes, the sphere never shrinks.
        let before = rec.clone();
        assert_eq!(grow_box(at + 0x10, [0.; 3], [0.1; 3]), Some(false));
        fit_sphere(at);
        assert_eq!(rec, before);
        // Grown to one side only: the old sphere is larger than the new box's but no longer holds
        // it from where it is, so it follows the box.
        let mut one = vec![0f32; 16];
        one[..4].copy_from_slice(&[0., 0., 0., 3.]);
        one[4..7].copy_from_slice(&[-0.5, -0.5, -0.5]);
        one[8..11].copy_from_slice(&[0.5, 0.5, 0.5]);
        let o = one.as_mut_ptr() as usize;
        assert_eq!(grow_box(o + 0x10, [0., 0., 0.], [4., 0.5, 0.5]), Some(true));
        fit_sphere(o);
        let (c, r) = ([one[0], one[1], one[2]], one[3]);
        assert!(r < 3. || c != [0., 0., 0.], "the old sphere would leave x = 4 out");
        for corner in [[-0.5, -0.5, -0.5], [4., 0.5, 0.5], [4., -0.5, -0.5]] {
            let d = (0..3).map(|a| (corner[a] - c[a]).powi(2)).sum::<f32>().sqrt();
            assert!(d <= r + 1e-5, "{corner:?} outside the sphere ({c:?}, {r})");
        }
        // Not a box: left alone.
        rec[4] = f32::NAN;
        assert_eq!(grow_box(at + 0x10, [-9.; 3], [9.; 3]), None);
    }

    #[test]
    fn a_grown_part_is_known_by_its_block() {
        let block: Vec<u8> = (0..200u8).collect();
        let shape = Shape { len: 200, head: block[..128].to_vec(), low: [0.; 3], high: [1.; 3], pieces: Default::default() };
        // A buffer of the game's: count, stride, then where its bytes are.
        let mut buffer = [0u8; 0x20];
        buffer[8..12].copy_from_slice(&50u32.to_le_bytes());
        buffer[12..14].copy_from_slice(&0xF004u16.to_le_bytes());
        buffer[0x18..0x20].copy_from_slice(&(block.as_ptr() as usize).to_le_bytes());
        let shapes = [shape];
        assert!(matches!(shape_at(buffer.as_ptr() as usize, &ShapeIndex::new(&[&shapes[0]])), PartShape::Ours(..)));
        let other: Vec<u8> = (1..201u8).collect();
        buffer[0x18..0x20].copy_from_slice(&(other.as_ptr() as usize).to_le_bytes());
        assert!(matches!(shape_at(buffer.as_ptr() as usize, &ShapeIndex::new(&[&shapes[0]])), PartShape::Stock));
        // Two parts grown to the same length: each buffer is known as its own, whichever is first.
        let second = Shape { len: 200, head: other[..128].to_vec(), low: [2.; 3], high: [3.; 3], pieces: Default::default() };
        let both = [shapes[0].clone(), second];
        assert_eq!(ours(shape_at(buffer.as_ptr() as usize, &ShapeIndex::new(&[&both[0], &both[1]]))), Some([2.; 3]));
        buffer[0x18..0x20].copy_from_slice(&(block.as_ptr() as usize).to_le_bytes());
        assert_eq!(ours(shape_at(buffer.as_ptr() as usize, &ShapeIndex::new(&[&both[0], &both[1]]))), Some([0.; 3]));
        // As long as a grown shape, its bytes not there yet: not known, never taken for stock.
        buffer[0x18..0x20].copy_from_slice(&0usize.to_le_bytes());
        assert!(matches!(shape_at(buffer.as_ptr() as usize, &ShapeIndex::new(&[&both[0], &both[1]])), PartShape::Unread));
        // Another length: stock, without its bytes read.
        buffer[8..12].copy_from_slice(&51u32.to_le_bytes());
        assert!(matches!(shape_at(buffer.as_ptr() as usize, &ShapeIndex::new(&[&both[0], &both[1]])), PartShape::Stock));
    }

    fn ours(p: PartShape<'_>) -> Option<[f32; 3]> {
        match p { PartShape::Ours(_, s, _) => Some(s.low), _ => None }
    }

    /// A model to fit: its info (sphere +20, box +30) and drawable (sphere +20, box +30, levels
    /// +50) with one level of one model whose parts' corner buffers are `parts` long (count 50,
    /// stride 4: 200 bytes) and hold the bytes at `memory` (0: not there yet).
    struct Model { info: usize, d: usize, buffers: Vec<usize> }
    fn model(f: &mut Fake, memory: &[usize]) -> Model {
        let unit = ([-0.5; 3], [0.5; 3]);
        let (info, d) = (f.block(0x60), f.block(0x80));
        for at in [info, d] {
            Fake::put(at + 0x20, [0f32, 0., 0., 0.9]);
            Fake::boxed(at + 0x30, unit.0, unit.1);
        }
        let (list, array, m) = (f.block(0x10), f.block(8), f.block(0x40));
        let slots = f.block(8 * memory.len());
        Fake::put(d + 0x50, list);
        Fake::put(list, array);
        Fake::put(list + 8, 1u16);
        Fake::put(array, m);
        Fake::put(m + 8, slots);
        Fake::put(m + 0x36, memory.len() as u16);
        let buffers = memory.iter().enumerate().map(|(j, &at)| {
            let (part, buffer) = (f.block(0x10), f.block(0x70));
            Fake::put(slots + 8 * j, part);
            Fake::put(part + 8, buffer);
            Fake::put(buffer + 8, 50u32);
            Fake::put(buffer + 12, 0xF004u16);
            Fake::put(buffer + 0x18, at);
            Fake::boxed(buffer + 0x50, unit.0, unit.1);
            buffer
        }).collect();
        Model { info, d, buffers }
    }
    fn bound(m: &Model) -> Binding {
        Binding { index: 1, stream: 2, info: m.info, drawable: m.d, lods: get(m.d + 0x50).unwrap() }
    }
    fn grown(bytes: &[u8], low: f32, high: f32) -> Shape {
        Shape { len: 200, head: bytes[..128].to_vec(), low: [low; 3], high: [high; 3], pieces: Default::default() }
    }

    fn done(f: Fit) -> Fitted {
        match f { Fit::Done(f) => f, Fit::Paused(p) => panic!("paused at {:?}", p.at) }
    }
    /// A whole walk with no clock, checking regions as the game's hook does.
    fn walk(m: &Model, keyed: bool, current: bool, wanted: &Wanted<'_>) -> Fitted {
        let current = move || current;
        done(fit_walk(bound(m), keyed, wanted, None,
            Ctx { current: &current, writable: &mut super::super::hook::writable, spent: &|| false }))
    }

    #[test]
    fn a_part_still_streaming_in_leaves_the_fit_partial_until_it_is_in() {
        let (a, b): (Vec<u8>, Vec<u8>) = ((0..200u8).collect(), (1..201u8).collect());
        let shapes = [grown(&a, -2., 2.), grown(&b, -3., 5.)];
        let wanted = Wanted { shapes: shapes.iter().collect(), pending: 0 };
        let mut f = Fake(Vec::new());
        // The second grown part's bytes are not there yet.
        let m = model(&mut f, &[a.as_ptr() as usize, 0]);
        let first = walk(&m, true, true, &wanted);
        assert_eq!((first.parts, first.complete), (1, false), "one part in: found, but partial");
        assert!(still_holds(&first));
        // The same for a stock model's replacement: a part not read yet is never final.
        assert!(!walk(&m, false, true, &wanted).complete);
        // In now: both found, the boxes hold both, complete.
        Fake::put(m.buffers[1] + 0x18, b.as_ptr() as usize);
        let then = walk(&m, true, true, &wanted);
        assert_eq!((then.parts, then.complete), (2, true));
        assert_eq!((then.low, then.high), ([-3.; 3], [5.; 3]));
        assert!(still_holds(&then));
        // Streamed out and back in at the same address, its stock box again: no longer held.
        Fake::boxed(m.d + 0x30, [-0.5; 3], [0.5; 3]);
        assert!(!still_holds(&then));
        // Every keyed shape present but one part's boxes not writable (not a box): partial.
        let m = model(&mut f, &[a.as_ptr() as usize, b.as_ptr() as usize]);
        Fake::boxed(m.buffers[0] + 0x50, [f32::NAN; 3], [1.; 3]);
        assert!(!walk(&m, true, true, &wanted).complete);
        // A part slot with nothing in it yet: partial.
        let m = model(&mut f, &[a.as_ptr() as usize, b.as_ptr() as usize]);
        let slots = ptr(ptr(ptr(ptr(m.d + 0x50).unwrap()).unwrap()).unwrap() + 8).unwrap();
        Fake::put(slots + 8, 0usize);
        assert!(!walk(&m, true, true, &wanted).complete);
        // A keyed model with none of its shapes in: not final; a stock model with none: final.
        let stock = f.block(200);
        let m = model(&mut f, &[stock]);
        assert_eq!(walk(&m, true, true, &wanted), Fitted { info: m.info, drawable: m.d, ..Fitted::default() });
        assert!(walk(&m, false, true, &wanted).complete);
        // Not the model's any more: nothing, and nothing final.
        assert_eq!(walk(&m, false, false, &wanted), Fitted::default());
    }

    #[test]
    fn a_keyed_model_is_complete_only_with_every_declared_part() {
        let (a, b): (Vec<u8>, Vec<u8>) = ((0..200u8).collect(), (1..201u8).collect());
        let shapes = [grown(&a, -2., 2.), grown(&b, -3., 5.)];
        let mut f = Fake(Vec::new());
        let m = model(&mut f, &[a.as_ptr() as usize, b.as_ptr() as usize]);
        // Every published shape found, but a third declared part's corners aren't built yet.
        let waiting = Wanted { shapes: shapes.iter().collect(), pending: 1 };
        let partial = walk(&m, true, true, &waiting);
        assert_eq!((partial.parts, partial.complete), (2, false));
        // It came in (here: settled without a shape of its own): complete.
        let all = Wanted { shapes: shapes.iter().collect(), pending: 0 };
        assert!(walk(&m, true, true, &all).complete);
        // Only one of the two published: partial, whatever else is settled.
        let one = Wanted { shapes: vec![&shapes[0]], pending: 0 };
        let m = model(&mut f, &[a.as_ptr() as usize]);
        assert!(walk(&m, true, true, &one).complete);
        assert!(!walk(&m, true, true, &all).complete);
    }

    /// Writability checks that take long (a slow VirtualQuery, here a stand-in that costs 2 ms of
    /// a clock of the test's own, so a busy machine can't change the outcome): a walk stops at its
    /// deadline, never more than one part (or the model's own boxes) past it, and later calls go
    /// on from there to the same complete fit.
    #[test]
    fn a_slow_region_check_never_keeps_a_walk_past_its_deadline() {
        use std::time::Duration;
        const PARTS: usize = 40;
        const SLOW: Duration = Duration::from_millis(2);
        const DEADLINE: Duration = Duration::from_millis(5);
        let a: Vec<u8> = (0..200u8).collect();
        let shapes = [grown(&a, -2., 2.)];
        let wanted = Wanted { shapes: shapes.iter().collect(), pending: 0 };
        let mut f = Fake(Vec::new());
        let m = model(&mut f, &vec![a.as_ptr() as usize; PARTS]);
        let (clock, checks) = (std::cell::Cell::new(Duration::ZERO), std::cell::Cell::new(0));
        let mut slow = |at: usize, len: usize| {
            checks.set(checks.get() + 1);
            clock.set(clock.get() + SLOW);
            super::super::hook::writable(at, len)
        };
        let (mut from, mut calls) = (None, 0);
        let fitted = loop {
            calls += 1;
            assert!(calls <= PARTS + 2, "the walk never ends");
            let began = clock.get();
            let spent = || clock.get() - began >= DEADLINE;
            let step = fit_walk(bound(&m), true, &wanted, from.take(),
                Ctx { current: &|| true, writable: &mut slow, spent: &spent });
            // The deadline and at most one unit past it: a part (one box here) or the model's
            // own boxes and spheres (four checks).
            let took = clock.get() - began;
            assert!(took < DEADLINE + SLOW * 4, "{took:?} in call {calls}");
            match step {
                Fit::Done(f) => break f,
                Fit::Paused(p) => {
                    assert!(!p.found().complete);
                    from = Some(p);
                }
            }
        };
        // 40 checks of 2 ms in one go would be 80 ms; cut into pieces of a few ms instead.
        assert!(calls >= 10, "{calls}");
        assert_eq!((fitted.parts, fitted.complete), (PARTS, true));
        assert_eq!((fitted.low, fitted.high), ([-2.; 3], [2.; 3]));
        // Every part's box checked once, then the drawable's and info's boxes and spheres.
        assert_eq!(checks.get(), PARTS + 4);
    }
}
