//! Frame-local in-game nameplates. No host ABI changes or desktop overlay.
use larp_mod_api::{Args, Mod, Vector3, game, natives as n, script};
use larp_net::View;
use std::sync::Mutex;
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

/// Other players' names are hidden (the settings): `no-nameplates.txt`.
const OFF_FILE: &str = "no-nameplates.txt";
static OFF: AtomicBool = AtomicBool::new(false);

/// How far away other players' names show, in metres (the settings):
/// `nameplate-range.txt`. Chosen in steps of `RANGE_STEP` within `RANGES`.
const RANGE_FILE: &str = "nameplate-range.txt";
pub const RANGES: RangeInclusive<u32> = 10..=500;
pub const RANGE_STEP: u32 = 10;
pub const DEFAULT_RANGE: u32 = 120;
static RANGE: AtomicU32 = AtomicU32::new(DEFAULT_RANGE);

/// Reads whether names are shown, and how far; once, at load.
pub fn load(m: &Mod) {
    let dir = m.data_dir();
    OFF.store(dir.join(OFF_FILE).exists(), Ordering::Relaxed);
    let kept = std::fs::read_to_string(dir.join(RANGE_FILE)).ok();
    RANGE.store(read_range(kept.as_deref()), Ordering::Relaxed);
}

/// The range kept in the file, kept within `RANGES`; the default if none.
fn read_range(kept: Option<&str>) -> u32 {
    kept.and_then(|s| s.trim().parse::<u32>().ok())
        .map_or(DEFAULT_RANGE, |r| r.clamp(*RANGES.start(), *RANGES.end()))
}

/// How far away other players' names show, in metres.
pub fn range() -> u32 {
    RANGE.load(Ordering::Relaxed)
}

/// Sets how far away other players' names show, and keeps the choice.
pub fn set_range(m: &Mod, metres: u32) -> Result<String, String> {
    let metres = metres.clamp(*RANGES.start(), *RANGES.end());
    let dir = m.data_dir();
    std::fs::create_dir_all(&dir)
        .and_then(|()| std::fs::write(dir.join(RANGE_FILE), format!("{metres}\n")))
        .map_err(|e| format!("couldn't save that: {e}"))?;
    RANGE.store(metres, Ordering::Relaxed);
    Ok(format!("Other players' names show up to {metres} m away."))
}

/// Whether other players' names are drawn.
pub fn shown() -> bool {
    !OFF.load(Ordering::Relaxed)
}

/// Shows or hides other players' names, and keeps the choice.
pub fn set_shown(m: &Mod, on: bool) -> Result<String, String> {
    keep(&m.data_dir(), on).map_err(|e| format!("couldn't save that: {e}"))?;
    OFF.store(!on, Ordering::Relaxed);
    Ok(if on {
        "Other players' names are shown."
    } else {
        "Other players' names are hidden."
    }
    .into())
}

fn keep(dir: &std::path::Path, on: bool) -> std::io::Result<()> {
    let file = dir.join(OFF_FILE);
    if on {
        match std::fs::remove_file(file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    } else {
        std::fs::create_dir_all(dir)?;
        std::fs::write(
            file,
            "Other players' names turned off in SixM's settings.\n",
        )
    }
}

const MAX_TAGS: usize = 4;
const MAX_CANDIDATES: usize = 8;
const MAX_NAME_CHARS: usize = 16;
const MAX_DRAW_RECTS: usize = 320;
// This is the title-verified tag, not the GTA V/FiveM head tag (31086).
const HEAD_BONE: i32 = 21030;

fn remote(local: Option<u32>, id: u32, loopback: bool) -> bool {
    local.is_some_and(|me| me != id) && id != 0 && !loopback
}
fn projected(x: f32, y: f32) -> bool {
    (0.04..=0.96).contains(&x) && (0.08..=0.96).contains(&y)
}

// Small bitmap font for nameplates. Each number is one 3-bit row.
fn glyph(c: u8) -> [u8; 5] {
    match c {
        b'P' => [6, 5, 6, 4, 4],
        b'l' => [4, 4, 4, 4, 3],
        b'a' => [0, 6, 1, 7, 7],
        b'y' => [0, 5, 7, 1, 6],
        b'e' => [0, 2, 7, 4, 3],
        b'r' => [0, 0, 6, 5, 4],
        b'[' => [6, 4, 4, 4, 6],
        b']' => [3, 1, 1, 1, 3],
        b'0' => [7, 5, 5, 5, 7],
        b'1' => [2, 6, 2, 2, 7],
        b'2' => [7, 1, 7, 4, 7],
        b'3' => [7, 1, 3, 1, 7],
        b'4' => [5, 5, 7, 1, 1],
        b'5' => [7, 4, 7, 1, 7],
        b'6' => [7, 4, 7, 5, 7],
        b'7' => [7, 1, 1, 1, 1],
        b'8' => [7, 5, 7, 5, 7],
        b'9' => [7, 5, 7, 1, 7],
        b'A' => [2, 5, 7, 5, 5],
        b'B' => [6, 5, 6, 5, 6],
        b'C' => [3, 4, 4, 4, 3],
        b'D' => [6, 5, 5, 5, 6],
        b'E' => [7, 4, 6, 4, 7],
        b'F' => [7, 4, 6, 4, 4],
        b'G' => [3, 4, 5, 5, 3],
        b'H' => [5, 5, 7, 5, 5],
        b'I' => [7, 2, 2, 2, 7],
        b'J' => [1, 1, 1, 5, 2],
        b'K' => [5, 5, 6, 5, 5],
        b'L' => [4, 4, 4, 4, 7],
        b'M' => [5, 7, 7, 5, 5],
        b'N' => [5, 7, 7, 7, 5],
        b'O' => [2, 5, 5, 5, 2],
        b'Q' => [2, 5, 5, 3, 1],
        b'R' => [6, 5, 6, 5, 5],
        b'S' => [3, 4, 2, 1, 6],
        b'T' => [7, 2, 2, 2, 2],
        b'U' => [5, 5, 5, 5, 7],
        b'V' => [5, 5, 5, 5, 2],
        b'W' => [5, 5, 7, 7, 5],
        b'X' => [5, 5, 2, 5, 5],
        b'Y' => [5, 5, 2, 2, 2],
        b'Z' => [7, 1, 2, 4, 7],
        b'b' => [4, 4, 6, 5, 6],
        b'c' => [0, 0, 3, 4, 3],
        b'd' => [1, 1, 3, 5, 3],
        b'f' => [3, 2, 7, 2, 2],
        b'g' => [0, 3, 5, 3, 6],
        b'h' => [4, 4, 6, 5, 5],
        b'i' => [2, 0, 2, 2, 2],
        b'j' => [1, 0, 1, 5, 2],
        b'k' => [4, 4, 5, 6, 5],
        b'm' => [0, 0, 7, 7, 5],
        b'n' => [0, 0, 6, 5, 5],
        b'o' => [0, 0, 2, 5, 2],
        b'p' => [0, 0, 6, 5, 6],
        b'q' => [0, 0, 3, 5, 3],
        b's' => [0, 0, 3, 2, 6],
        b't' => [2, 7, 2, 2, 1],
        b'u' => [0, 0, 5, 5, 3],
        b'v' => [0, 0, 5, 5, 2],
        b'w' => [0, 0, 5, 7, 7],
        b'x' => [0, 0, 5, 2, 5],
        b'z' => [0, 0, 7, 2, 7],
        b'-' => [0, 0, 7, 0, 0],
        b'_' => [0, 0, 0, 0, 7],
        b'.' => [0, 0, 0, 0, 2],
        b'?' => [6, 1, 2, 0, 2],
        b' ' => [0, 0, 0, 0, 0],
        _ => [6, 1, 2, 0, 2],
    }
}

// Merge adjacent pixels into a single horizontal or vertical stroke.
fn strokes(mut rows: [u8; 5], mut rect: impl FnMut(usize, usize, usize, usize)) {
    for y in 0..5 {
        for x in 0..3 {
            let bit = 4 >> x;
            if rows[y] & bit == 0 {
                continue;
            }
            let w = (x..3).take_while(|c| rows[y] & (4 >> c) != 0).count();
            let h = (y..5).take_while(|r| rows[*r] & bit != 0).count();
            let (w, h) = if w >= h { (w, 1) } else { (1, h) };
            for row in &mut rows[y..y + h] {
                for c in x..x + w {
                    *row &= !(4 >> c);
                }
            }
            rect(x, y, w, h);
        }
    }
}

fn plate_name(name: &str) -> String {
    let mut label: String = name
        .trim()
        .chars()
        .take(MAX_NAME_CHARS)
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | ' ' | '_' | '-' | '.' => c,
            _ if c.is_whitespace() => ' ',
            _ => '?',
        })
        .collect();
    while label.ends_with(' ') {
        label.pop();
    }
    if label.is_empty() {
        label.push_str("Player");
    }
    label
}

/// The name as egui shows it: any letters, no control characters.
fn shown_name(name: &str) -> String {
    let label: String = name
        .trim()
        .chars()
        // Nor the marks that turn text around or hide in it.
        .filter(|c| !c.is_control() && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
        .take(MAX_NAME_CHARS)
        .collect();
    match label.trim_end() {
        "" => "Player".to_owned(),
        trimmed => trimmed.to_owned(),
    }
}

#[derive(Clone, Copy)]
enum Ink {
    Shadow,
    Card,
    Badge,
    Accent,
    Text,
    Id,
}
type Bounds = [f32; 4];

/// Scale gently with distance and fade before the `range` cutoff (metres).
fn style(distance: f32, range: f32) -> (f32, f32) {
    let scale = 1.0 - 0.28 * ((distance - 4.0) / (range - 4.0)).clamp(0.0, 1.0);
    let t = ((range - distance) / 7.0).clamp(0.0, 1.0);
    (scale, t * t * (3.0 - 2.0 * t))
}

/// Prefer the title's known head tag, but don't project an unknown bone's
/// origin, an invalid result, or a coordinate far outside the local ped.
fn anchor(at: Vector3, head: Option<Vector3>) -> Vector3 {
    if let Some(h) = head
        && (h.x - at.x).abs() <= 1.25
        && (h.y - at.y).abs() <= 1.25
        && (0.25..=2.6).contains(&(h.z - at.z))
    {
        return Vector3::new(h.x, h.y, h.z + 0.22);
    }
    Vector3::new(at.x, at.y, at.z + 1.12)
}

fn rect_count(name: &str, badge: &str) -> usize {
    static COUNTS: std::sync::OnceLock<[u8; 256]> = std::sync::OnceLock::new();
    let counts = COUNTS.get_or_init(|| std::array::from_fn(|byte| {
        let mut count = 0u8;
        // Each stroke consumes at least one of fifteen pixels.
        strokes(glyph(byte as u8), |_, _, _, _| count += 1);
        count
    }));
    4 + name.bytes().chain(badge.bytes()).map(|b| usize::from(counts[b as usize])).sum::<usize>()
}

struct Plate {
    x: f32,
    y: f32,
    dx: f32,
    dy: f32,
    badge: f32,
    width: f32,
}
impl Plate {
    fn new(name: &str, id: &str, x: f32, y: f32, aspect: f32, scale: f32) -> Self {
        let dy = 0.00295 * scale;
        let dx = dy / aspect;
        let badge = (id.len() * 4 + 3) as f32;
        let width = (name.len() * 4 + 6) as f32 + badge;
        let half = width * dx / 2.0;
        Self {
            x: x.clamp(0.012 + half, 0.988 - half),
            y,
            dx,
            dy,
            badge,
            width,
        }
    }
    fn bounds(&self) -> Bounds {
        let half = self.width * self.dx / 2.0;
        [
            self.x - half,
            self.y - 12.0 * self.dy,
            self.x + half,
            self.y - 1.0 * self.dy,
        ]
    }
    fn draw(&self, name: &str, id: &str, mut rect: impl FnMut(f32, f32, f32, f32, Ink)) {
        let Self {
            x,
            y,
            dx,
            dy,
            badge,
            width,
        } = *self;
        let left = x - width * dx / 2.0;
        let top = y - 11.0 * dy;
        rect(x, top + 5.5 * dy, width * dx, 9.0 * dy, Ink::Shadow);
        rect(x, top + 4.5 * dy, width * dx, 9.0 * dy, Ink::Card);
        rect(
            left + (width - badge / 2.0) * dx,
            top + 4.5 * dy,
            badge * dx,
            9.0 * dy,
            Ink::Badge,
        );
        rect(left + 0.5 * dx, top + 4.5 * dy, dx, 9.0 * dy, Ink::Accent);
        for (text, start, ink) in [(name, 4.0, Ink::Text), (id, width - badge + 2.0, Ink::Id)] {
            for (i, c) in text.bytes().enumerate() {
                strokes(glyph(c), |col, row, w, h| {
                    let xx = left + (start + (i * 4 + col) as f32) * dx;
                    let yy = top + (2 + row) as f32 * dy;
                    rect(
                        xx + w as f32 * dx / 2.0,
                        yy + h as f32 * dy / 2.0,
                        w as f32 * dx,
                        h as f32 * dy,
                        ink,
                    );
                });
            }
        }
    }
}

fn overlaps(a: Bounds, b: Bounds) -> bool {
    a[0] < b[2] + 0.004 && a[2] + 0.004 > b[0] && a[1] < b[3] + 0.004 && a[3] + 0.004 > b[1]
}

fn color(ink: Ink, opacity: f32) -> [i32; 4] {
    let [r, g, b, a] = match ink {
        Ink::Shadow => [5, 6, 11, 155],
        Ink::Card => [23, 21, 32, 232],
        Ink::Badge => [50, 41, 56, 254],
        Ink::Accent => [235, 144, 154, 247],
        Ink::Text => [255, 246, 236, 255],
        Ink::Id => [255, 205, 188, 255],
    };
    [r, g, b, (a as f32 * opacity).round() as i32]
}

/// The game's frame the tags were last drawn in.
static DRAWN: Mutex<Option<u32>> = Mutex::new(None);

/// Whether this frame has no tags yet. The scripts run 60 times a second
/// whatever the frame rate, and what every run draws lands in the frame being
/// made: below 60 fps a frame got each tag twice, from two moments, and a
/// moving player's showed double. An unreadable count always draws.
fn new_frame(drawn: &mut Option<u32>, frame: Option<u32>) -> bool {
    let new = frame.is_none() || *drawn != frame;
    *drawn = frame;
    new
}

fn nearest<T>(rows: &mut Vec<T>, order: impl Fn(&T, &T) -> std::cmp::Ordering) {
    // No two candidates share an id; distance then id is a total order.
    if rows.len() > MAX_CANDIDATES {
        rows.select_nth_unstable_by(MAX_CANDIDATES, &order);
        rows.truncate(MAX_CANDIDATES);
    }
    rows.sort_unstable_by(order);
}

pub(crate) fn draw(m: &Mod, view: &View) {
    if !shown() || crate::map_visibility::open() { return; }
    let frame = m.call(n::GET_FRAME_COUNT, &Args::new()).map(|r| r.uint());
    if !new_frame(&mut DRAWN.lock().unwrap_or_else(|e| e.into_inner()), frame) {
        return;
    }
    let Some(me) = game::player_ped(m) else {
        return;
    };
    let Some(here) = game::coords(m, me) else {
        return;
    };
    if view.id.is_none() || !crate::world::screen_faded_in(m) {
        return;
    }
    let now = Instant::now();
    let range = range() as f32;
    let mut nearby: Vec<_> = crate::puppets::plate_guids()
        .into_iter()
        .filter_map(|(id, guid)| {
            let peer = view.players.get(&id)?;
            if guid == me || !remote(view.id, id, id == 99 && peer.key == "00000000") {
                return None;
            }
            let (state, at) = view.states.get(&id)?;
            let [x, y, z] = state.pos;
            let distance = here.distance(Vector3::new(x, y, z));
            (distance <= range && now.saturating_duration_since(*at) <= Duration::from_secs(2))
                .then_some((distance, id, guid, &peer.name))
        })
        .collect();
    nearest(&mut nearby, |a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let mut tags = Vec::with_capacity(MAX_CANDIDATES);
    // Bound the native budget, including when all nearby players are off screen.
    for (distance, id, guid, name) in nearby.into_iter().take(MAX_CANDIDATES) {
        if !m
            .call(n::IS_ENTITY_ON_SCREEN, &Args::new().guid(guid))
            .is_some_and(|r| r.bool())
            || !m
                .call(n::IS_ENTITY_OCCLUDED, &Args::new().guid(guid))
                .is_some_and(|r| !r.bool())
        {
            continue;
        }
        let Some(at) = game::coords(m, guid) else {
            continue;
        };
        if script::entity::is_entity_visible(m, guid) == Some(false) {
            continue;
        }
        let head = anchor(
            at,
            script::ped::get_ped_bone_coords(m, guid, HEAD_BONE, Vector3::new(0.0, 0.0, 0.0)),
        );
        let (mut x, mut y) = (f32::NAN, f32::NAN);
        let visible = m
            .call(
                n::GET_SCREEN_COORD_FROM_WORLD_COORD,
                &Args::new().vector(head).ptr(&mut x).ptr(&mut y),
            )
            .is_some_and(|r| r.bool());
        if visible && projected(x, y) {
            tags.push((distance, id, x, y, name));
        }
    }
    // Drawn with egui in the browser's look where it draws.
    let plates = tags
        .iter()
        .filter_map(|&(distance, id, x, y, name)| {
            let (scale, opacity) = style(distance, range);
            (opacity > 0.03).then(|| crate::ui::plates::Plate {
                x,
                y,
                name: shown_name(name),
                id,
                scale,
                opacity,
            })
        })
        .take(MAX_TAGS)
        .collect();
    if crate::ui::show_plates(m, plates) || tags.is_empty() {
        return;
    }
    let aspect = m
        .call(n::GET_ASPECT_RATIO, &Args::new())
        .map(|r| r.float())
        .filter(|a| (1.0..=5.0).contains(a))
        .unwrap_or(16.0 / 9.0);
    let mut rects_left = MAX_DRAW_RECTS;
    let mut placed = Vec::with_capacity(MAX_TAGS);
    for (distance, id, x, y, name) in tags {
        let label = plate_name(name);
        let badge = format!("{id:02}");
        let (scale, opacity) = style(distance, range);
        if opacity <= 0.03 {
            continue;
        }
        let plate = Plate::new(&label, &badge, x, y, aspect, scale);
        let bounds = plate.bounds();
        let needed = rect_count(&label, &badge);
        if needed > rects_left || placed.iter().any(|&p| overlaps(bounds, p)) {
            continue;
        }
        rects_left -= needed;
        let mut available = true;
        crate::low_fps::span("plate_fallback", || plate.draw(&label, &badge, |x, y, w, h, ink| {
            if available {
                let [r, g, b, a] = color(ink, opacity);
                available =
                    script::draw::draw_rect_rt(m, -1, x, y, w, h, 0.0, r, g, b, a).is_some();
            }
        }));
        if !available {
            break;
        }
        placed.push(bounds);
        if placed.len() == MAX_TAGS {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hiding_names_is_kept_in_a_file() {
        let dir = std::env::temp_dir().join(format!("sixm-nameplates-{}", std::process::id()));
        keep(&dir, false).unwrap();
        assert!(dir.join(OFF_FILE).exists());
        keep(&dir, true).unwrap();
        assert!(!dir.join(OFF_FILE).exists());
        // Shown twice over is no error.
        keep(&dir, true).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_range_defaults_to_120_m_and_is_kept_within_bounds() {
        assert_eq!(DEFAULT_RANGE, 120);
        assert!(RANGES.contains(&DEFAULT_RANGE));
        assert_eq!(DEFAULT_RANGE % RANGE_STEP, 0, "the default is on a slider step");
        assert_eq!(read_range(None), DEFAULT_RANGE);
        assert_eq!(read_range(Some("not a number")), DEFAULT_RANGE);
        assert_eq!(read_range(Some(" 90\n")), 90);
        assert_eq!(read_range(Some("1")), *RANGES.start());
        assert_eq!(read_range(Some("100000")), *RANGES.end());
        assert_eq!(*RANGES.start() % RANGE_STEP + *RANGES.end() % RANGE_STEP, 0);
    }

    #[test]
    fn only_connected_remote_players() {
        assert!(remote(Some(2), 3, false));
        assert!(!remote(Some(2), 2, false));
        assert!(!remote(Some(2), 99, true));
        assert!(!remote(None, 3, false));
        assert!(!remote(Some(2), 0, false));
    }
    #[test]
    fn selection_keeps_the_same_ties_and_order() {
        for n in 0..=40 {
            let mut rows: Vec<_> = (0..n).rev().map(|id| (id % 3, id)).collect();
            let mut expected = rows.clone();
            expected.sort_unstable();
            expected.truncate(MAX_CANDIDATES);
            nearest(&mut rows, Ord::cmp);
            assert_eq!(rows, expected);
        }
    }
    #[test]
    fn cached_budget_matches_draw_strokes() {
        for b in 0u8..=127 {
            let mut expected = 4;
            strokes(glyph(b), |_, _, _, _| expected += 1);
            assert_eq!(rect_count(std::str::from_utf8(&[b]).unwrap(), ""), expected);
        }
    }
    #[test]
    fn one_frame_gets_its_tags_once() {
        let mut drawn = None;
        let frames = [7, 7, 8, 9, 9, 9, 10].map(Some);
        let drew = frames.map(|f| new_frame(&mut drawn, f));
        assert_eq!(drew, [true, false, true, true, false, false, true]);
        assert!(new_frame(&mut drawn, None) && new_frame(&mut drawn, None));
        assert!(new_frame(&mut drawn, Some(10)));
    }
    #[test]
    fn projection_rejects_edges_and_invalid_returns() {
        assert!(projected(0.5, 0.5));
        assert!(!projected(f32::NAN, 0.5));
        assert!(!projected(0.5, f32::INFINITY));
        assert!(!projected(1.1, 0.5));
        assert!(!projected(0.5, 0.02));
    }
    #[test]
    fn strokes_reproduce_every_supported_glyph_without_overlap() {
        for c in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz[]0123456789_-.?" {
            let mut actual = [0; 5];
            let bitmap = glyph(*c);
            assert_ne!(bitmap, [0; 5]);
            strokes(bitmap, |x, y, w, h| {
                for row in &mut actual[y..y + h] {
                    for col in x..x + w {
                        let bit = 4 >> col;
                        assert_eq!(*row & bit, 0);
                        *row |= bit;
                    }
                }
            });
            assert_eq!(actual, bitmap);
        }
    }
    #[test]
    fn names_keep_case_and_safe_fallbacks() {
        assert_eq!(plate_name("troid"), "troid");
        assert_eq!(plate_name("  Bobby_Boi-2.  "), "Bobby_Boi-2.");
        assert_eq!(plate_name("  "), "Player");
        assert_eq!(plate_name("a\u{202e}b"), "a?b");
        assert_eq!(plate_name("abcdefghijklmnopq"), "abcdefghijklmnop");
    }
    #[test]
    fn egui_names_keep_letters_and_drop_hidden_marks() {
        assert_eq!(shown_name("  Zoë Ñ  "), "Zoë Ñ");
        assert_eq!(shown_name("a\u{202e}b\tc"), "abc");
        assert_eq!(shown_name(" \u{200b} "), "Player");
        assert_eq!(shown_name("abcdefghijklmnopq"), "abcdefghijklmnop");
    }
    #[test]
    fn name_and_badge_fit_with_a_bounded_draw_budget() {
        let widest = plate_name("m".repeat(MAX_NAME_CHARS).as_str());
        let id = u32::MAX.to_string();
        assert!(rect_count(&widest, &id) <= MAX_DRAW_RECTS);
        assert!(4 * rect_count("troid", "02") <= MAX_DRAW_RECTS);
        for (x, y) in [(0.04, 0.08), (0.5, 0.5), (0.96, 0.96)] {
            let mut drawn = 0;
            Plate::new(&widest, &id, x, y, 1.0, 1.0).draw(&widest, &id, |cx, cy, w, h, _| {
                drawn += 1;
                assert!(cx - w / 2.0 > 0.0 && cx + w / 2.0 < 1.0);
                assert!(cy - h / 2.0 > 0.0 && cy + h / 2.0 < y);
            });
            assert_eq!(drawn, rect_count(&widest, &id));
        }
    }

    #[test]
    fn falling_back_on_invalid_native_head_positions() {
        let at = Vector3::new(10.0, -4.0, 12.0);
        let head = Vector3::new(10.2, -4.2, 12.9);
        let good = anchor(at, Some(head));
        assert_eq!(good.x, head.x);
        assert_eq!(good.z, head.z + 0.22);
        for bad in [
            None,
            Some(at),
            Some(Vector3::new(f32::NAN, at.y, at.z + 1.0)),
            Some(Vector3::new(at.x + 2.0, at.y, at.z + 1.0)),
        ] {
            let p = anchor(at, bad);
            assert_eq!([p.x, p.y, p.z], [at.x, at.y, at.z + 1.12]);
        }
    }

    #[test]
    fn farther_plates_shrink_fade_and_cannot_cover_nearer_plates() {
        let range = DEFAULT_RANGE as f32;
        let (near_scale, near_alpha) = style(3.0, range);
        let (far_scale, far_alpha) = style(range - 2.0, range);
        assert!(near_scale > far_scale && near_alpha > far_alpha);
        for range in [*RANGES.start(), DEFAULT_RANGE, *RANGES.end()].map(|r| r as f32) {
            assert_eq!(style(range, range).1, 0.0);
            assert!(style(range - 8.0, range).1 > 0.9, "fully shown until near the cutoff");
        }
        let a = Plate::new("Troid", "02", 0.50, 0.50, 16.0 / 9.0, near_scale).bounds();
        let b = Plate::new("Bobby", "17", 0.51, 0.51, 16.0 / 9.0, far_scale).bounds();
        let c = Plate::new("Bobby", "17", 0.61, 0.61, 16.0 / 9.0, far_scale).bounds();
        assert!(overlaps(a, b));
        assert!(!overlaps(a, c));
    }
}
