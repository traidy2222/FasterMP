//! `tex`: a picture of your own on a world texture, for you only. The
//! pixels go to the runner's texture override exports (`larp_texture_*`,
//! version 2: Vodka or Jaxe with the patch), which paint the texture where
//! the runner uploads it. Nothing in title memory changes. A runner without
//! the exports answers every command with why.
//!
//! A texture is named by the runner's id, `<path hash>:<index>`: the hash
//! of the texture store's path and the texture's place in that store.
//! `tex pick` finds the id of a texture on screen by colouring.
//!
//! A texture can also be named the way the game does: by its name
//! (`givemechecker`) or that name's 64-bit hash, which stays the same when
//! a game update renumbers the stores. The hash is turned into the runner's
//! id live, from the title's registered mip files (read only, through
//! `pool::copy`), so no table ships.

mod holders;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::pool;

/// `g_tex_mip_files` (`larp_game::mips`, checked in the tests): pointers to
/// the registered mip files' 56-byte records (+0 the file's texinfos, +0x10
/// its sorted name hashes, +0x20 their count, +0x24 its path's hash).
const FILES: usize = 0x929_CF20;
/// A texinfo's file index is a byte.
const MOST_FILES: usize = 256;
const MOST_HASHES: usize = 4_000_000;

pub(crate) use holders::{Holder, Id, Paint, Picture};

/// Every override this game holds, and who holds it.
static BOOK: Mutex<Option<holders::Book>> = Mutex::new(None);

/// The runner's exports, for the book.
struct Exports;
impl holders::Runner for Exports {
    fn replace(&mut self, ids: &[Id], width: u32, height: u32, rgba: &[u8]) -> Result<i32, String> {
        runner::replace_many(ids, width, height, rgba)
    }
    fn clear(&mut self, ids: &[Id]) -> Result<i32, String> {
        runner::clear_many(ids)
    }
}

fn with_book<R>(f: impl FnOnce(&mut holders::Book, &mut dyn holders::Runner) -> R) -> R {
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    f(book.get_or_insert_with(Default::default), &mut Exports)
}

/// Paints for `who` (see [`holders::Book::paint`]): the textures painted now.
pub(crate) fn paint(who: &Holder, paints: &[Paint]) -> Result<i32, String> {
    let painted = with_book(|b, r| b.paint(r, who, paints))?;
    if *who != Holder::Pick {
        // Taken over by hand or by a script: no longer the pick's to answer.
        // Only once the book has them: a refused request leaves the pick's
        // colours the pick's, so `tex pick stop` still gives them back.
        for p in paints {
            runner::pick_forget(&p.ids);
        }
    }
    Ok(painted)
}

/// Gives back those of `ids` that `who` holds, or anyone's with no `who`.
pub(crate) fn give_back(ids: &[Id], who: Option<&Holder>) -> Result<usize, String> {
    with_book(|b, r| b.give_back(r, ids, who))
}

/// Every frame: tries a failed give-back again, at most once a second
/// ([`holders::Book::retry`]).
pub(crate) fn tick() {
    with_book(|b, r| b.retry(r, std::time::Instant::now()));
}

/// The mod is going, with no tick to come: ends the pick and clears every
/// override this game made ([`holders::Book::retire`]). The textures the
/// runner still refused to clear, which keep a picture until the game ends.
pub(crate) fn unload() -> usize {
    runner::pick_end();
    with_book(|b, r| b.retire(r))
}

/// What `who` holds now.
pub(crate) fn held_by(who: &Holder) -> Vec<Id> {
    with_book(|b, _| b.held_by(who))
}

/// Whether anyone holds `id`.
fn held(id: Id) -> bool {
    with_book(|b, _| b.holder(id).is_some())
}

/// The largest picture the runner takes, a side.
pub(crate) const MOST_SIDE: u32 = 8192;

pub(crate) const USAGE: &str = "tex replace <path:index|texture name|0x hash> <file.bmp> | tex clear <path:index|texture name|0x hash> | tex name <texture name|0x hash> (its game hash and id) | tex held (what is painted, and what waits on the runner) | tex pick [min px, 128 | min-max] then tex pick magenta|green|cyan|yellow|none, tex pick stop (find a texture by its colour). Needs a runner with the texture override patch";

/// The pick's colours, in the order the pick paints them.
const PICK_COLOURS: [&str; 4] = ["magenta", "green", "cyan", "yellow"];

const PICK_HELP: &str = "tex pick: find a texture by colour. tex pick [min | min-max] (sizes in px, default 128, e.g. tex pick 128-255) paints the textures on screen magenta, green, cyan or yellow; then tex pick magenta|green|cyan|yellow (m/g/c/y) for the colour your thing has, tex pick none if it has none, tex pick stop to undo";

/// What a `tex pick` word asks for.
#[derive(Debug, PartialEq)]
enum PickWord {
    /// Sizes from, to (longer side, texels).
    Start(u32, u32),
    Colour(i32),
    Stop,
}

fn pick_word(word: Option<&str>) -> Option<PickWord> {
    let Some(w) = word else {
        return Some(PickWord::Start(128, u32::MAX));
    };
    let w = w.to_ascii_lowercase();
    if let Ok(min) = w.parse::<u32>() {
        return Some(PickWord::Start(min, u32::MAX));
    }
    if let Some((a, b)) = w.split_once('-')
        && let (Ok(min), Ok(max)) = (a.parse::<u32>(), b.parse::<u32>())
        && min <= max
    {
        return Some(PickWord::Start(min, max));
    }
    Some(match w.as_str() {
        "m" | "magenta" | "pink" | "purple" => PickWord::Colour(0),
        "g" | "green" => PickWord::Colour(1),
        "c" | "cyan" | "blue" | "teal" => PickWord::Colour(2),
        "y" | "yellow" => PickWord::Colour(3),
        "n" | "none" | "no" => PickWord::Colour(-1),
        "stop" | "done" | "off" | "end" => PickWord::Stop,
        _ => return None,
    })
}

/// The line after a pick step: `left` textures in the pick.
fn pick_line(left: i32) -> Result<String, String> {
    if left <= 0 {
        return Ok("pick ended, every colour given back (the thing isn't a streamed texture of that size: try another size, e.g. `tex pick 64-255`, or it isn't streamed at all)".into());
    }
    if left == 1 {
        let (path, index) = runner::pick_left(1)?.first().copied().ok_or("pick ended")?;
        // The game's hash is what a resource should use: it stays the same
        // when a game update renumbers the stores.
        let key = hash_of_id(path, index)
            .map_or_else(|| format!("{path:08x}:{index}"), |h| format!("{h:#018x}"));
        return Ok(format!(
            "found {} (magenta now). Next: tex replace {key} <file.bmp>, or tex pick stop to give it back",
            named(path, index)
        ));
    }
    let k = runner::pick_colours()?.clamp(1, 4) as usize;
    let mut line = format!(
        "{left} textures left in {} (painting takes a second or two). Look at the thing, then tex pick <colour>, or tex pick none if it has none of them",
        PICK_COLOURS[..k].join("/")
    );
    if left <= 8 {
        let ids: Vec<String> = runner::pick_left(8)?
            .iter()
            .map(|(p, i)| named(*p, *i))
            .collect();
        line += &format!(" ({})", ids.join(", "));
    }
    Ok(line)
}

/// The game's 64-bit name of a texture (the key its texture stores and
/// models use): the first 64 bits of MurmurHash3 x64-128, seed 0, of the
/// name in lower case with backslashes as `/`. Only the length's low byte
/// is mixed in at the end (ViceViewerVI's notes; it matters past 255 bytes
/// only, not checked here).
pub(crate) fn name_hash(name: &str) -> u64 {
    let s = name.to_ascii_lowercase().replace('\\', "/");
    let d = s.as_bytes();
    const C1: u64 = 0x87c3_7b91_1142_53d5;
    const C2: u64 = 0x4cf5_ad43_2745_937f;
    let fmix = |mut k: u64| {
        k ^= k >> 33;
        k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
        k ^= k >> 33;
        k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    };
    let (mut h1, mut h2) = (0u64, 0u64);
    let blocks = d.len() / 16;
    for b in d[..blocks * 16].chunks_exact(16) {
        let k1 = u64::from_le_bytes(b[..8].try_into().unwrap());
        let k2 = u64::from_le_bytes(b[8..].try_into().unwrap());
        h1 ^= k1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
        h1 = h1
            .rotate_left(27)
            .wrapping_add(h2)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);
        h2 ^= k2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
        h2 = h2
            .rotate_left(31)
            .wrapping_add(h1)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
    }
    let tail = &d[blocks * 16..];
    let (mut t1, mut t2) = (0u64, 0u64);
    for (i, &b) in tail.iter().enumerate() {
        if i < 8 {
            t1 |= u64::from(b) << (8 * i);
        } else {
            t2 |= u64::from(b) << (8 * (i - 8));
        }
    }
    if tail.len() > 8 {
        h2 ^= t2.wrapping_mul(C2).rotate_left(33).wrapping_mul(C1);
    }
    if !tail.is_empty() {
        h1 ^= t1.wrapping_mul(C1).rotate_left(31).wrapping_mul(C2);
    }
    let len = u64::from(d.len() as u8);
    h1 ^= len;
    h2 ^= len;
    h1 = h1.wrapping_add(h2);
    h2 = h2.wrapping_add(h1);
    h1 = fmix(h1);
    h2 = fmix(h2);
    h1.wrapping_add(h2)
}

/// The game's name hash a text names: `0x` and up to 16 hex digits, or a
/// texture's name (letters, digits, `_`, `-`, `.`, `/` and backslashes).
pub(crate) fn hash_of_text(text: &str) -> Result<u64, String> {
    let text = text.trim();
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return u64::from_str_radix(hex, 16)
            .map_err(|_| format!("{text:?} is no 64-bit hash (0x and 1 to 16 hex digits)"));
    }
    let name_char = |c: char| c.is_ascii_alphanumeric() || "_-./\\".contains(c);
    if text.is_empty() || text.len() > 255 || !text.chars().all(name_char) {
        return Err(format!(
            "{text:?} is no texture id (path:index), 0x hash or texture name"
        ));
    }
    Ok(name_hash(text))
}

/// The registered names: each name hash's runner id and back. Read once,
/// and again when a name is missing (a file can register later), at most
/// every few seconds.
struct Known {
    at: Instant,
    ids: HashMap<u64, (u32, u32)>,
    hashes: HashMap<(u32, u32), u64>,
}

static KNOWN: Mutex<Option<Known>> = Mutex::new(None);
const REREAD: Duration = Duration::from_secs(5);

fn read(at: usize, len: usize) -> Option<Vec<u8>> {
    let mut v = vec![0; len];
    pool::copy(at, &mut v).then_some(v)
}

/// Every registered mip file: its path hash and its sorted name hashes.
fn registered(title: usize) -> Vec<(u32, Vec<u64>)> {
    let mut files = Vec::new();
    let mut total = 0;
    for f in 0..MOST_FILES {
        let Some(record) = read(title + FILES + f * 8, 8)
            .map(|b| u64::from_le_bytes(b[..8].try_into().unwrap()) as usize)
            .filter(|&r| r != 0)
        else {
            continue;
        };
        let Some(b) = read(record, 56) else { continue };
        let list = u64::from_le_bytes(b[0x10..0x18].try_into().unwrap()) as usize;
        let count = u32::from_le_bytes(b[0x20..0x24].try_into().unwrap()) as usize;
        let path = u32::from_le_bytes(b[0x24..0x28].try_into().unwrap());
        if count == 0 || count > 200_000 || total + count > MOST_HASHES {
            continue;
        }
        let Some(h) = read(list, count * 8) else {
            continue;
        };
        total += count;
        let hashes = h
            .chunks_exact(8)
            .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
            .collect();
        files.push((path, hashes));
    }
    files
}

/// The runner's id of each name hash: its file's path hash and its place in
/// that file's list. A hash in two files keeps the first.
fn table(files: &[(u32, Vec<u64>)], at: Instant) -> Known {
    let mut ids = HashMap::new();
    let mut hashes = HashMap::new();
    for (path, list) in files {
        for (k, &hash) in list.iter().enumerate() {
            if let std::collections::hash_map::Entry::Vacant(e) = ids.entry(hash) {
                e.insert((*path, k as u32));
                hashes.insert((*path, k as u32), hash);
            }
        }
    }
    Known { at, ids, hashes }
}

/// `f` on the names known, read with `load` the first time, and again on a
/// miss when `reread` and the last read is [`REREAD`] old.
fn lookup<R>(
    known: &mut Option<Known>,
    reread: bool,
    now: Instant,
    load: impl FnOnce() -> Result<Vec<(u32, Vec<u64>)>, String>,
    f: impl Fn(&Known) -> Option<R>,
) -> Result<Option<R>, String> {
    if let Some(r) = known.as_ref().and_then(&f) {
        return Ok(Some(r));
    }
    if known
        .as_ref()
        .is_some_and(|k| !reread || now.duration_since(k.at) < REREAD)
    {
        return Ok(None);
    }
    Ok(f(known.insert(table(&load()?, now))))
}

fn with_known<R>(reread: bool, f: impl Fn(&Known) -> Option<R>) -> Result<Option<R>, String> {
    let mut k = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    let load = || {
        let title = pool::title().ok_or("not the game build these addresses are for")?;
        Ok(registered(title))
    };
    lookup(&mut k, reread, Instant::now(), load, f)
}

/// The runner's id (`path:index`) of the texture the game knows by `hash`.
pub(crate) fn id_of_hash(hash: u64) -> Result<(u32, u32), String> {
    with_known(true, |k| k.ids.get(&hash).copied())?
        .ok_or_else(|| format!("no streamed texture named {hash:#018x} is registered"))
}

/// The game's name hash of a runner id, when known.
pub(crate) fn hash_of_id(path: u32, index: u32) -> Option<u64> {
    with_known(false, |k| k.hashes.get(&(path, index)).copied())
        .ok()
        .flatten()
}

/// `path:index`, with the game's name hash after it when known.
fn named(path: u32, index: u32) -> String {
    match hash_of_id(path, index) {
        Some(h) => format!("{path:08x}:{index} ({h:#018x})"),
        None => format!("{path:08x}:{index}"),
    }
}

/// A texture by its runner id, its game hash or its name, as the runner's id.
pub(crate) fn target_id(text: &str) -> Result<(u32, u32), String> {
    if let Some(id) = parse_id(text.trim()) {
        return Ok(id);
    }
    id_of_hash(hash_of_text(text)?).map_err(|e| format!("{}: {e}", text.trim()))
}

pub(crate) fn parse_id(text: &str) -> Option<(u32, u32)> {
    let (p, i) = text.split_once(':')?;
    Some((
        u32::from_str_radix(p.trim_start_matches("0x"), 16).ok()?,
        i.parse().ok()?,
    ))
}

/// An uncompressed 24- or 32-bit BMP of at most `most` a side as RGBA rows,
/// top first. The size and the whole pixel span are checked before anything
/// is allocated.
pub(crate) fn bmp(bytes: &[u8], most: u32) -> Result<(u32, u32, Vec<u8>), String> {
    let u16_ = |o: usize| {
        bytes
            .get(o..o + 2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
    };
    let u32_ = |o: usize| {
        bytes
            .get(o..o + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    };
    if bytes.get(0..2) != Some(b"BM") {
        return Err("not a BMP".into());
    }
    let start = u32_(10).ok_or("short")? as usize;
    let width = u32_(18).ok_or("short")? as i32;
    let height = u32_(22).ok_or("short")? as i32;
    let bits = u16_(28).ok_or("short")?;
    let compression = u32_(30).ok_or("short")?;
    if !(bits == 24 || bits == 32) || !(compression == 0 || (compression == 3 && bits == 32)) {
        return Err(format!(
            "{bits}-bit, compression {compression}: only uncompressed 24/32-bit BMPs"
        ));
    }
    let (w, h) = (width.unsigned_abs(), height.unsigned_abs());
    if w == 0 || h == 0 || w > most || h > most {
        return Err(format!("{w}x{h}: 1 to {most} a side"));
    }
    let px = usize::from(bits / 8);
    let row = (w as usize * px).next_multiple_of(4);
    // The last row ends here; every row before it is a whole `row` long.
    let span = row * (h as usize - 1) + w as usize * px;
    if start < 54 || start.checked_add(span).is_none_or(|end| end > bytes.len()) {
        return Err("pixels cut short".into());
    }
    let mut rgba = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h as usize {
        let src_y = if height > 0 { h as usize - 1 - y } else { y };
        let line = bytes
            .get(start + src_y * row..start + src_y * row + w as usize * px)
            .ok_or("pixels cut short")?;
        for x in 0..w as usize {
            let p = &line[x * px..x * px + px];
            let o = (y * w as usize + x) * 4;
            rgba[o..o + 4].copy_from_slice(&[p[2], p[1], p[0], if px == 4 { p[3] } else { 255 }]);
        }
    }
    Ok((w, h, rgba))
}

/// The runner's texture override exports (`larp_texture_*`, version 2:
/// list, override and clear, each override or clear taking a list of
/// (path, index) ids), and the pick built on them.
pub(crate) mod runner {
    use std::sync::Mutex;

    /// The export version this speaks.
    const VERSION: u32 = 2;
    const NONE: &str =
        "this runner has no texture override (needs a runner with the larp_texture patch)";

    type Version = unsafe extern "C" fn() -> u32;
    type List = unsafe extern "C" fn(u32, u32, *mut Listed, u32) -> i32;
    type Override = unsafe extern "C" fn(*const u32, u32, *const u8, u32, u32) -> i32;
    type Clear = unsafe extern "C" fn(*const u32, u32) -> i32;

    /// One texture of `larp_texture_list` (the runner's `LarpTexture`).
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Listed {
        path: u32,
        index: u32,
        width: u32,
        height: u32,
        format: u32,
        overridden: u32,
    }

    fn find(what: &str) -> Option<usize> {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
        let name = format!("larp_texture_{what}\0");
        // SAFETY: the process's own module; a NUL-terminated name.
        unsafe {
            let exe = GetModuleHandleW(std::ptr::null());
            GetProcAddress(exe, name.as_ptr()).map(|f| f as usize)
        }
    }

    /// The export `what` as `T`, once the runner says it speaks [`VERSION`].
    fn export<T: Copy>(what: &str) -> Result<T, String> {
        let v = find("api_version").ok_or(NONE)?;
        // SAFETY: the export's signature.
        let v: Version = unsafe { std::mem::transmute(v) };
        let have = unsafe { v() };
        if have != VERSION {
            return Err(format!(
                "this runner's texture override is version {have}, this SixM speaks {VERSION} (update the runner build)"
            ));
        }
        let f = find(what).ok_or(NONE)?;
        // SAFETY: T is the export's fn type; same size as a pointer.
        Ok(unsafe { std::mem::transmute_copy(&f) })
    }

    fn flat(ids: &[(u32, u32)]) -> Vec<u32> {
        ids.iter().flat_map(|&(p, i)| [p, i]).collect()
    }

    /// Paints `ids` with an image (`rgba`: `width` x `height`). The textures
    /// painted now (0: the runner paints them over the next frames).
    pub(crate) fn replace_many(
        ids: &[(u32, u32)],
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<i32, String> {
        let f: Override = export("override")?;
        let ids = flat(ids);
        // SAFETY: the export's contract; `rgba` holds width * height * 4 bytes.
        Ok(unsafe {
            f(
                ids.as_ptr(),
                (ids.len() / 2) as u32,
                rgba.as_ptr(),
                width,
                height,
            )
        })
    }

    /// Takes the overrides of `ids` away. The number that had one.
    pub(crate) fn clear_many(ids: &[(u32, u32)]) -> Result<i32, String> {
        if ids.is_empty() {
            return Ok(0);
        }
        let f: Clear = export("clear")?;
        let ids = flat(ids);
        // SAFETY: the export's contract.
        Ok(unsafe { f(ids.as_ptr(), (ids.len() / 2) as u32) })
    }

    fn list(min: u32, max: u32) -> Result<Vec<Listed>, String> {
        let f: List = export("list")?;
        // SAFETY: a null list of none asks only for the count.
        let n = unsafe { f(min, max, std::ptr::null_mut(), 0) }.max(0) as usize;
        let mut out = vec![Listed::default(); n + 64];
        // SAFETY: `out` holds that many.
        let got = unsafe { f(min, max, out.as_mut_ptr(), out.len() as u32) }.max(0) as usize;
        out.truncate(got.min(out.len()));
        Ok(out)
    }

    /// A colour picture's DXGI format: BC1, BC2, BC3, BC7, RGBA8, BGRA8
    /// (a sign's art is never a normal map, mask or HDR texture).
    fn colour_format(f: u32) -> bool {
        matches!(f, 27..=29 | 70..=78 | 87 | 90 | 91 | 97..=99)
    }

    /// The pick: every streamed colour texture on screen painted in one of
    /// four colours; each answer keeps that colour's textures (split again)
    /// and gives the rest back, until one is left.
    struct Pick {
        groups: Vec<Vec<(u32, u32)>>,
        left: Vec<(u32, u32)>,
    }
    static PICK: Mutex<Option<Pick>> = Mutex::new(None);
    /// Magenta, green, cyan, yellow.
    const COLOURS: [[u8; 4]; 4] = [
        [255, 0, 255, 255],
        [0, 255, 0, 255],
        [0, 255, 255, 255],
        [255, 255, 0, 255],
    ];
    /// More than this is too much to paint (and copy aside) at once.
    const MOST: usize = 12_000;

    /// Round the list, so neighbours in a file (often a model's set) land in
    /// different colours.
    fn groups(left: &[(u32, u32)]) -> Vec<Vec<(u32, u32)>> {
        let n = left.len().min(COLOURS.len());
        let mut g = vec![Vec::new(); n];
        for (i, id) in left.iter().enumerate() {
            g[i % n].push(*id);
        }
        g
    }

    /// Paints the groups for the pick. A texture someone else holds keeps
    /// its picture.
    fn paint(groups: &[Vec<(u32, u32)>]) -> Result<(), String> {
        let paints: Vec<super::Paint> = groups
            .iter()
            .zip(&COLOURS)
            .map(|(ids, c)| super::Paint {
                ids: ids.clone(),
                picture: super::Arc::new(super::Picture {
                    width: 1,
                    height: 1,
                    rgba: c.to_vec(),
                }),
            })
            .collect();
        super::paint(&super::Holder::Pick, &paints).map(|_| ())
    }

    fn give_back(ids: &[(u32, u32)]) -> Result<usize, String> {
        super::give_back(ids, Some(&super::Holder::Pick))
    }

    /// Starts a pick (ending one that runs). The textures in it, or minus
    /// their number when there are too many.
    pub(super) fn pick_start(min: u32, max: u32) -> Result<i32, String> {
        pick_stop()?;
        let mut left: Vec<(u32, u32)> = list(min, max)?
            .into_iter()
            .filter(|t| {
                t.overridden == 0 && colour_format(t.format) && !super::held((t.path, t.index))
            })
            .map(|t| (t.path, t.index))
            .collect();
        left.sort_unstable();
        left.dedup();
        if left.len() > MOST {
            return Ok(-(left.len() as i32));
        }
        let groups = groups(&left);
        paint(&groups)?;
        let n = left.len() as i32;
        *PICK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Pick { groups, left });
        Ok(n)
    }

    /// The colour the thing looked at has (0-3), or -1 for none of them
    /// (ends the pick). The textures left.
    pub(super) fn pick_answer(colour: i32) -> Result<i32, String> {
        let mut g = PICK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(p) = g.as_mut() else { return Ok(0) };
        let Some(chosen) = usize::try_from(colour)
            .ok()
            .and_then(|c| p.groups.get(c))
            .cloned()
        else {
            drop(g);
            pick_stop()?;
            return Ok(0);
        };
        let gone: Vec<(u32, u32)> = p
            .left
            .iter()
            .filter(|id| !chosen.contains(id))
            .copied()
            .collect();
        p.left = chosen;
        p.groups = groups(&p.left);
        let n = p.left.len() as i32;
        let groups = p.groups.clone();
        drop(g);
        give_back(&gone)?;
        paint(&groups)?;
        Ok(n)
    }

    pub(super) fn pick_colours() -> Result<i32, String> {
        Ok(PICK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |p| p.groups.len() as i32))
    }

    pub(super) fn pick_left(most: usize) -> Result<Vec<(u32, u32)>, String> {
        Ok(PICK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|p| p.left.iter().take(most).copied().collect())
            .unwrap_or_default())
    }

    /// Ends the pick: every texture it painted gets its texels back.
    pub(super) fn pick_stop() -> Result<i32, String> {
        let taken = PICK.lock().unwrap_or_else(|e| e.into_inner()).take();
        let Some(p) = taken else { return Ok(0) };
        give_back(&p.left)?;
        Ok(p.left.len() as i32)
    }

    /// Forgets the pick without a runner call (the book clears its colours).
    pub(super) fn pick_end() {
        PICK.lock().unwrap_or_else(|e| e.into_inner()).take();
    }

    /// Textures overridden by hand or by a script leave the pick.
    pub(super) fn pick_forget(ids: &[(u32, u32)]) {
        if let Some(p) = PICK.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            p.left.retain(|x| !ids.contains(x));
            for g in &mut p.groups {
                g.retain(|x| !ids.contains(x));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn groups_go_round_the_list() {
            let ids: Vec<(u32, u32)> = (0..6).map(|i| (1, i)).collect();
            let g = groups(&ids);
            assert_eq!(g.len(), 4);
            assert_eq!(g[0], vec![(1, 0), (1, 4)]);
            assert_eq!(g[3], vec![(1, 3)]);
            assert_eq!(groups(&ids[..2]).len(), 2);
        }

        #[test]
        fn colour_formats() {
            for f in [28, 71, 72, 74, 77, 87, 91, 98] {
                assert!(colour_format(f), "{f}");
            }
            for f in [80, 83, 95, 10, 61] {
                assert!(!colour_format(f), "{f}");
            }
        }
    }
}

pub(crate) fn command<'a>(mut w: impl Iterator<Item = &'a str>) -> Result<String, String> {
    match w.next() {
        Some("replace") => {
            let (path, index) = target_id(w.next().ok_or(USAGE)?)?;
            let file = w.collect::<Vec<_>>().join(" ");
            let file = file.trim().trim_matches('"');
            if file.is_empty() {
                return Err(USAGE.into());
            }
            let bytes = std::fs::read(file).map_err(|e| format!("{file}: {e}"))?;
            let (wd, ht, rgba) = bmp(&bytes, MOST_SIDE).map_err(|e| format!("{file}: {e}"))?;
            let picture = Paint {
                ids: vec![(path, index)],
                picture: Arc::new(Picture {
                    width: wd,
                    height: ht,
                    rgba,
                }),
            };
            let n = paint(&Holder::Console, &[picture])?;
            Ok(format!(
                "{path:08x}:{index} -> {file} ({wd}x{ht}): {n} texture(s) on screen repainted now, later loads painted too"
            ))
        }
        Some("clear") => {
            let (path, index) = target_id(w.next().ok_or(USAGE)?)?;
            let n = give_back(&[(path, index)], None)?;
            Ok(format!(
                "{path:08x}:{index}: override {} (the original comes back on screen)",
                if n > 0 { "removed" } else { "wasn't set" }
            ))
        }
        Some("name") => {
            // A texture's name or 0x hash: the game's hash and the runner id.
            let text = w.next().ok_or(USAGE)?;
            let hash = hash_of_text(text)?;
            Ok(match id_of_hash(hash) {
                Ok((path, index)) => format!("{text}: {hash:#018x} = {path:08x}:{index}"),
                Err(why) => format!("{text}: {hash:#018x}, {why}"),
            })
        }
        Some("held") => Ok(with_book(|b, _| {
            let (owed, unshown) = b.pending();
            format!(
                "{} texture(s) painted, {:.1} of {:.0} MB of pictures kept; waiting on the runner: {owed} clear(s), {unshown} earlier picture(s) to paint back (tried every second)",
                b.held_count(),
                b.kept_bytes() as f64 / (1 << 20) as f64,
                holders::MOST_BYTES as f64 / (1 << 20) as f64,
            )
        })),
        Some("pick") => match pick_word(w.next()).ok_or(PICK_HELP)? {
            PickWord::Start(min, max) => {
                let n = runner::pick_start(min, max)?;
                let sizes = if max == u32::MAX {
                    format!("{min}+")
                } else {
                    format!("{min}-{max}")
                };
                if n < 0 {
                    Err(format!(
                        "{} textures of {sizes} px on screen: too many to paint at once, narrow it, e.g. tex pick {min}-{}",
                        -n,
                        if max == u32::MAX {
                            min * 2 - 1
                        } else {
                            (min + max) / 2
                        }
                    ))
                } else if n == 0 {
                    Err(format!("no streamed texture of {sizes} px on screen"))
                } else {
                    pick_line(n)
                }
            }
            PickWord::Colour(c) => pick_line(runner::pick_answer(c)?),
            PickWord::Stop => {
                let n = runner::pick_stop()?;
                Ok(format!("pick ended, {n} texture(s) given back"))
            }
        },
        _ => Err(USAGE.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tex_held_answers() {
        // Needs no runner: it reads the book only.
        let held = command(["held"].into_iter()).unwrap();
        assert!(held.contains("texture(s) painted"), "{held}");
        assert!(held.contains("of 256 MB"), "{held}");
        assert!(held.contains("clear(s)"), "{held}");
    }

    #[test]
    fn files_offset_is_larp_games() {
        let build = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
        assert_eq!(larp_game::mips::mips(build).unwrap().globals.files, FILES);
    }

    #[test]
    fn name_hashes_are_the_games() {
        // The null texture every unbound slot names, and HexM's blank_mb.
        assert_eq!(name_hash("givemechecker"), 0x5d7a_3a87_cc19_967d);
        assert_eq!(name_hash("GiveMeChecker"), 0x5d7a_3a87_cc19_967d);
        assert_eq!(name_hash("blank_mb"), 0x5993_2052_cc65_cbee);
        // A backslash is read as `/`.
        assert_eq!(name_hash("a\\b"), name_hash("a/b"));
        // A model's name, 34 bytes: the key SixNG reads for its placements.
        assert_eq!(
            name_hash("lo_afm_04_sweettaylor_farm_sign_01"),
            0x3640_205d_2179_abae
        );
        // Texture and model names read with SixNG from the game's own data.
        assert_eq!(
            name_hash("vit_decades_90s_10s_set_1"),
            0x39a1_bf42_2390_2dc0
        );
        assert_eq!(
            name_hash("prop_am_bk04_lightbox_01a"),
            0x6f39_add0_ed29_6ca2
        );
        assert_eq!(name_hash("lo_pri01_prn_3"), 0x704f_0a49_dfd5_448a);
    }

    #[test]
    fn hash_to_id_table() {
        let t0 = Instant::now();
        let files = vec![(0xd007_8bc8, vec![1, 2, 3]), (0xe923_6582, vec![3, 4])];
        let k = table(&files, t0);
        assert_eq!(k.ids[&2], (0xd007_8bc8, 1));
        assert_eq!(k.ids[&4], (0xe923_6582, 1));
        // A hash in two files keeps the first file's id, both ways.
        assert_eq!(k.ids[&3], (0xd007_8bc8, 2));
        assert_eq!(k.hashes.get(&(0xe923_6582, 0)), None);
        assert_eq!(k.hashes[&(0xd007_8bc8, 0)], 1);
    }

    #[test]
    fn a_missing_name_is_read_again_later() {
        let t0 = Instant::now();
        let id = |h: u64| move |k: &Known| k.ids.get(&h).copied();
        let mut known = None;
        let first = || Ok(vec![(7, vec![10])]);
        assert_eq!(
            lookup(&mut known, true, t0, first, id(10)),
            Ok(Some((7, 0)))
        );
        // A file registered since: not read again within REREAD, nor by a
        // lookup that doesn't reread, then found.
        let later = || Ok(vec![(7, vec![10]), (8, vec![20])]);
        let soon = t0 + Duration::from_secs(1);
        assert_eq!(lookup(&mut known, true, soon, later, id(20)), Ok(None));
        let late = t0 + REREAD;
        assert_eq!(lookup(&mut known, false, late, later, id(20)), Ok(None));
        assert_eq!(
            lookup(&mut known, true, late, later, id(20)),
            Ok(Some((8, 0)))
        );
        // A failed first read is the error, and leaves nothing cached.
        let mut none = None;
        let fail = || Err::<Vec<(u32, Vec<u64>)>, _>("no title".to_string());
        assert!(lookup(&mut none, true, t0, fail, id(10)).is_err());
        assert!(none.is_none());
    }

    #[test]
    fn hashes_and_names() {
        assert_eq!(
            hash_of_text("0x59932052cc65cbee").unwrap(),
            0x5993_2052_cc65_cbee
        );
        assert_eq!(
            hash_of_text("0XB0E662FA42A9FB79").unwrap(),
            0xb0e6_62fa_42a9_fb79
        );
        assert_eq!(hash_of_text("Blank_MB").unwrap(), 0x5993_2052_cc65_cbee);
        assert!(hash_of_text("0x").is_err());
        assert!(hash_of_text("0x1234567890abcdef0").is_err());
        assert!(hash_of_text("two words").is_err());
        assert!(hash_of_text("").is_err());
    }

    #[test]
    fn pick_words_parse() {
        assert_eq!(pick_word(None), Some(PickWord::Start(128, u32::MAX)));
        assert_eq!(pick_word(Some("64")), Some(PickWord::Start(64, u32::MAX)));
        assert_eq!(pick_word(Some("128-255")), Some(PickWord::Start(128, 255)));
        assert_eq!(pick_word(Some("255-128")), None);
        assert_eq!(pick_word(Some("Magenta")), Some(PickWord::Colour(0)));
        assert_eq!(pick_word(Some("y")), Some(PickWord::Colour(3)));
        assert_eq!(pick_word(Some("none")), Some(PickWord::Colour(-1)));
        assert_eq!(pick_word(Some("stop")), Some(PickWord::Stop));
        assert_eq!(pick_word(Some("orange")), None);
    }

    #[test]
    fn ids_and_bmps_parse() {
        assert_eq!(parse_id("d0078bc8:12116"), Some((0xd007_8bc8, 12116)));
        assert_eq!(parse_id("d0078bc8"), None);
        let mut b = vec![0u8; 54];
        b[0..2].copy_from_slice(b"BM");
        b[10..14].copy_from_slice(&54u32.to_le_bytes());
        b[18..22].copy_from_slice(&2i32.to_le_bytes());
        b[22..26].copy_from_slice(&1i32.to_le_bytes());
        b[28..30].copy_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0]);
        assert_eq!(
            bmp(&b, MOST_SIDE).unwrap(),
            (2, 1, vec![0, 0, 255, 255, 255, 0, 0, 255])
        );
        // Too large for the caller, or more pixels than the file holds: refused
        // before anything is allocated for them.
        assert!(bmp(&b, 1).unwrap_err().contains("1 to 1 a side"));
        let mut huge = b.clone();
        huge[18..22].copy_from_slice(&8192i32.to_le_bytes());
        huge[22..26].copy_from_slice(&(-8192i32).to_le_bytes());
        assert_eq!(bmp(&huge, MOST_SIDE).unwrap_err(), "pixels cut short");
        let mut short = b.clone();
        short.truncate(short.len() - 3); // into the last pixel, past the row padding
        assert_eq!(bmp(&short, MOST_SIDE).unwrap_err(), "pixels cut short");
        let mut inside = b.clone();
        inside[10..14].copy_from_slice(&10u32.to_le_bytes());
        assert_eq!(bmp(&inside, MOST_SIDE).unwrap_err(), "pixels cut short");
    }
}
