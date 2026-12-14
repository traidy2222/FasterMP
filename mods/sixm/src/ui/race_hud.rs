//! The race's numbers in the look of the game's own race HUD: PROGRESS and
//! its share in a slanted box, the place among the racers in a chequered
//! box edged in the racer's colour, and the race's clock under them, all
//! against the right edge. Before the start (the lobby), an info box at the
//! top right in the look VISE's UI kit took from the game (github.com/
//! letilav0/VISE, MIT: `mods/sixm/VISE-LICENSE`): the race, who is in, and
//! a meter filling to the start.
//!
//! The type is Bahnschrift, Windows' own DIN face, at its boldest and most
//! condensed (its `wght` and `wdth` axes), read from the system's fonts
//! folder; nothing is shipped. Without it, egui's own face.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use sixm_egui::egui::{self, Align2, Color32, FontFamily, FontId, Pos2, Rect, Shape, Stroke, pos2, vec2};

/// The family the race's type is under, once it is loaded.
const FAMILY: &str = "sixm-race";
static LOADED: AtomicBool = AtomicBool::new(false);

/// The racer's colour: the bar at the place box's edge.
pub const PINK: Color32 = Color32::from_rgb(232, 92, 146);
const WHITE: Color32 = Color32::from_rgb(242, 242, 238);
const BOX: Color32 = Color32::from_rgba_premultiplied(30, 30, 36, 220);
const CHECK_DARK: Color32 = Color32::from_rgba_premultiplied(24, 24, 28, 225);
const CHECK_LIGHT: Color32 = Color32::from_rgba_premultiplied(44, 44, 50, 225);

/// What the HUD shows.
#[derive(Clone, Debug, PartialEq)]
pub struct RaceHud {
    /// How far along the track, 0 to 1.
    pub progress: f32,
    /// The racer's place, and how many race.
    pub place: u32,
    pub racers: u32,
    /// The race's clock, and whether it runs on from when it was given.
    pub ms: u64,
    pub running: bool,
    pub at: Instant,
    /// The lobby: `racers` in, and `ms` until the start (counting down while
    /// `running`; none known when neither) of `total_ms` it stays open.
    pub lobby: bool,
    pub title: String,
    pub total_ms: u64,
}

impl RaceHud {
    /// The clock now.
    fn clock_ms(&self, now: Instant) -> u64 {
        let gone = now.saturating_duration_since(self.at).as_millis() as u64;
        match (self.running, self.lobby) {
            (false, _) => self.ms,
            (true, false) => self.ms.saturating_add(gone),
            (true, true) => self.ms.saturating_sub(gone),
        }
    }

    /// Whether there is a time to show: always in the race; in the lobby,
    /// only once the start's is known.
    fn timed(&self) -> bool {
        !self.lobby || self.running || self.ms > 0
    }
}

/// `01:14.480`; past an hour, `1:01:14.480`.
pub fn clock(ms: u64) -> String {
    let (h, m, s, ms) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000);
    if h > 0 { format!("{h}:{m:02}:{s:02}.{ms:03}") } else { format!("{m:02}:{s:02}.{ms:03}") }
}

/// Loads the race's type into `context`, from the system's fonts folder.
/// Before the context's first pass: a family is there from its next.
pub fn load_font(context: &egui::Context) -> Result<(), String> {
    let windows = std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into());
    let path = std::path::Path::new(&windows).join("Fonts").join("bahnschrift.ttf");
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut data = egui::FontData::from_owned(bytes);
    data.tweak.coords = egui::epaint::text::VariationCoords::new([(b"wght", 700.0), (b"wdth", 75.0)]);
    context.add_font(egui::epaint::text::FontInsert::new(
        FAMILY,
        data,
        vec![egui::epaint::text::InsertFontFamily {
            family: FontFamily::Name(FAMILY.into()),
            priority: egui::epaint::text::FontPriority::Highest,
        }],
    ));
    LOADED.store(true, Ordering::Relaxed);
    Ok(())
}

fn font(size: f32) -> FontId {
    if LOADED.load(Ordering::Relaxed) {
        FontId::new(size, FontFamily::Name(FAMILY.into()))
    } else {
        FontId::proportional(size)
    }
}

/// Text with a soft shadow, placed by `align` at `at`; the rectangle it took.
fn text(painter: &egui::Painter, at: Pos2, align: Align2, s: &str, font: &FontId, colour: Color32) -> Rect {
    let shadow = (font.size * 0.04).max(1.0);
    painter.text(at + vec2(shadow, shadow), align, s, font.clone(), Color32::from_black_alpha(150));
    painter.text(at, align, s, font.clone(), colour)
}

/// A capital's height as a share of the font size (Bahnschrift's, and near
/// enough egui's own face's).
const CAP: f32 = 0.7;

/// How far to move text placed by a centred `Align2` so its capitals and
/// digits, rather than its whole line (with room under the baseline for
/// descenders), sit on the centre.
fn cap_shift(painter: &egui::Painter, s: &str, font: &FontId) -> f32 {
    let galley = painter.layout_no_wrap(s.to_owned(), font.clone(), WHITE);
    let Some(baseline) = galley.rows.first().and_then(|r| r.row.glyphs.first().map(|g| r.pos.y + g.pos.y)) else {
        return 0.0;
    };
    galley.size().y / 2.0 - baseline + CAP * font.size / 2.0
}

/// Text centred on `at` by its capitals' height (aligned left, right or
/// centred across by `align`).
fn centred(painter: &egui::Painter, at: Pos2, align: Align2, s: &str, font: &FontId, colour: Color32) -> Rect {
    text(painter, at + vec2(0.0, cap_shift(painter, s, font)), align, s, font, colour)
}

/// The HUD's rectangles for a screen `screen` points in size: the label's
/// box, the place box and the clock's line, laid out from the bottom right.
struct Layout {
    unit: f32,
    progress: Rect,
    place: Rect,
    clock: Rect,
}

/// The clock's type size, and the height its line takes, in units.
const CLOCK_SIZE: f32 = 76.0;
const CLOCK_LINE: f32 = 92.0;

fn layout(screen: Rect) -> Layout {
    // Sized to the screen's height, as the game's own HUD is.
    let unit = (screen.height() / 1080.0).max(0.5);
    let right = screen.right() - (screen.width() * 0.03).max(16.0);
    let bottom = screen.top() + screen.height() * 0.9;
    // The clock's line is as tall as its type lays out (76 points' worth),
    // so its digits never reach up into the place box.
    let clock = Rect::from_min_max(pos2(right - 300.0 * unit, bottom - CLOCK_LINE * unit), pos2(right, bottom));
    let place = Rect::from_min_max(
        pos2(right - 136.0 * unit, clock.top() - 8.0 * unit - 64.0 * unit),
        pos2(right, clock.top() - 8.0 * unit),
    );
    let progress = Rect::from_min_max(
        pos2(right - 104.0 * unit, place.top() - 18.0 * unit - 36.0 * unit),
        pos2(right, place.top() - 18.0 * unit),
    );
    Layout { unit, progress, place, clock }
}

/// A box with its left edge leaning right at the top, as the game's are.
fn slanted(painter: &egui::Painter, r: Rect, lean: f32, fill: Color32) {
    let points = vec![
        pos2(r.left() + lean, r.top()),
        r.right_top(),
        r.right_bottom(),
        r.left_bottom(),
    ];
    painter.add(Shape::convex_polygon(points, fill, Stroke::NONE));
}

/// A chequered box: squares of `cell` in two dark greys.
fn chequered(painter: &egui::Painter, r: Rect, cell: f32) {
    let painter = painter.with_clip_rect(r);
    let (columns, rows) = ((r.width() / cell).ceil() as i32, (r.height() / cell).ceil() as i32);
    for row in 0..rows {
        for column in 0..columns {
            let at = pos2(r.left() + column as f32 * cell, r.top() + row as f32 * cell);
            let colour = if (row + column) % 2 == 0 { CHECK_DARK } else { CHECK_LIGHT };
            painter.rect_filled(Rect::from_min_size(at, vec2(cell, cell)), 0.0, colour);
        }
    }
}

/// Draws `hud` at the bottom right of the screen.
pub fn paint(ui: &egui::Ui, hud: &RaceHud) {
    let painter = ui.painter();
    let l = layout(ui.max_rect());
    let u = l.unit;

    if hud.lobby {
        return lobby_panel(painter, ui.max_rect(), hud);
    }

    // PROGRESS, and its share in a slanted box.
    slanted(painter, l.progress, 9.0 * u, BOX);
    let share = format!("{:.0}%", (hud.progress.clamp(0.0, 1.0) * 100.0).floor());
    centred(painter, l.progress.center() + vec2(4.0 * u, 0.0), Align2::CENTER_CENTER, &share, &font(30.0 * u), WHITE);
    centred(
        painter,
        pos2(l.progress.left() - 14.0 * u, l.progress.center().y),
        Align2::RIGHT_CENTER,
        "PROGRESS",
        &font(40.0 * u),
        WHITE,
    );

    // The place, in a chequered box edged in the racer's colour.
    chequered(painter, l.place, 22.0 * u);
    let edge = Rect::from_min_max(pos2(l.place.right() - 5.0 * u, l.place.top()), l.place.right_bottom());
    painter.rect_filled(edge, 0.0, PINK);
    let place = format!("{} / {}", hud.place.max(1), hud.racers.max(hud.place).max(1));
    centred(painter, l.place.center() - vec2(2.5 * u, 0.0), Align2::CENTER_CENTER, &place, &font(56.0 * u), WHITE);

    clock_line(painter, &l, hud);
}

/// The lobby box's look, in units of a 1080-line screen (VISE's `Look.hud`).
const PANEL_BOX: Color32 = Color32::from_rgba_premultiplied(27, 27, 37, 217);
const PANEL_PINK: Color32 = Color32::from_rgb(253, 138, 180);
const PANEL_TRACK: Color32 = Color32::from_rgba_premultiplied(56, 56, 56, 56);
const PANEL_W: f32 = 520.0;
const PANEL_PAD: f32 = 30.0;
const PANEL_MARGIN: f32 = 56.0;
/// Under the game's money, at the top right.
const PANEL_BELOW: f32 = 64.0;
const TITLE_CAP: f32 = 30.0;
const LINE_CAP: f32 = 19.0;
const LINE_STEP: f32 = 40.0;
const BAR_H: f32 = 8.0;

/// The lobby box's lines, and its meter (how far to the start, and the time
/// left) once the start's time is known.
fn lobby_lines(hud: &RaceHud, now: Instant) -> (Vec<String>, Option<(f32, String)>) {
    let lines = vec![format!("Racers: {}", hud.racers.max(1)), "Waiting for racers to join".to_owned()];
    if !hud.timed() {
        return (lines, None);
    }
    let left = hud.clock_ms(now);
    let total = hud.total_ms.max(left).max(1);
    let secs = left.div_ceil(1000);
    (lines, Some((1.0 - left as f32 / total as f32, format!("{}:{:02}", secs / 60, secs % 60))))
}

/// The box's rectangle: at the top right, under the money.
fn panel_rect(screen: Rect, lines: usize, meter: bool) -> (Rect, f32) {
    let u = (screen.height() / 1080.0).max(0.5);
    let top_pad = (PANEL_PAD * 0.73).round();
    let body_y = top_pad + TITLE_CAP + (PANEL_PAD * 0.53).round();
    let n = lines as f32;
    let h = if meter {
        (body_y - 4.0) + LINE_STEP * n + LINE_CAP + 14.0 + BAR_H + 24.0
    } else {
        (body_y - 2.0) + LINE_STEP * n
    };
    let right = screen.right() - PANEL_MARGIN * u;
    let top = screen.top() + (PANEL_MARGIN + PANEL_BELOW) * u;
    (Rect::from_min_max(pos2(right - PANEL_W * u, top), pos2(right, top + h * u)), u)
}

/// Text whose capitals' top is at `cap_top`, placed across by `align`
/// (its left or right edge at `x`).
fn from_cap_top(painter: &egui::Painter, x: f32, cap_top: f32, align: Align2, s: &str, font: &FontId, colour: Color32) {
    let galley = painter.layout_no_wrap(s.to_owned(), font.clone(), colour);
    let baseline = galley.rows.first().and_then(|r| r.row.glyphs.first().map(|g| r.pos.y + g.pos.y)).unwrap_or(galley.size().y * 0.8);
    let top = cap_top + CAP * font.size - baseline;
    text(painter, pos2(x, top), align, s, font, colour);
}

/// The lobby: the race in a box at the top right, who is in, and a meter
/// filling to the start.
fn lobby_panel(painter: &egui::Painter, screen: Rect, hud: &RaceHud) {
    let (lines, meter) = lobby_lines(hud, Instant::now());
    let (r, u) = panel_rect(screen, lines.len(), meter.is_some());
    let pad = PANEL_PAD * u;
    let top_pad = (PANEL_PAD * 0.73).round() * u;
    let body_y = top_pad + (TITLE_CAP + (PANEL_PAD * 0.53).round()) * u;
    painter.rect_filled(r, 0.0, PANEL_BOX);
    painter.rect_filled(Rect::from_min_size(r.min, vec2(6.0 * u, r.height())), 0.0, PANEL_PINK);
    let title = font(TITLE_CAP / CAP * u);
    let small = font(LINE_CAP / CAP * u);
    from_cap_top(painter, r.left() + pad, r.top() + top_pad, Align2::LEFT_TOP, &hud.title.to_uppercase(), &title, WHITE);
    for (i, line) in lines.iter().enumerate() {
        from_cap_top(painter, r.left() + pad, r.top() + body_y + i as f32 * LINE_STEP * u, Align2::LEFT_TOP, line, &small, WHITE);
    }
    if let Some((fraction, left)) = meter {
        let y = r.top() + body_y - 4.0 * u + LINE_STEP * u * lines.len() as f32;
        from_cap_top(painter, r.left() + pad, y, Align2::LEFT_TOP, "Starts in", &small, WHITE);
        from_cap_top(painter, r.right() - pad, y, Align2::RIGHT_TOP, &left, &small, WHITE);
        let bar = Rect::from_min_size(pos2(r.left() + pad, y + (LINE_CAP + 14.0) * u), vec2(r.width() - pad * 2.0, BAR_H * u));
        painter.rect_filled(bar, 0.0, PANEL_TRACK);
        let fill = fraction.clamp(0.0, 1.0);
        if fill > 0.0 {
            painter.rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * fill, bar.height())), 0.0, PANEL_PINK);
        }
    }
}

/// The clock, its laid-out top just under the place box.
fn clock_line(painter: &egui::Painter, l: &Layout, hud: &RaceHud) {
    let u = l.unit;
    let reading = clock(hud.clock_ms(Instant::now()));
    let size = painter.layout_no_wrap(reading.clone(), font(CLOCK_SIZE * u), WHITE).size();
    let top = (l.clock.bottom() - size.y).max(l.place.bottom() + 2.0 * u);
    text(painter, pos2(l.clock.right(), top), Align2::RIGHT_TOP, &reading, &font(CLOCK_SIZE * u), WHITE);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_reads_as_the_games() {
        assert_eq!(clock(74_480), "01:14.480");
        assert_eq!(clock(0), "00:00.000");
        assert_eq!(clock(3_661_005), "1:01:01.005");
    }

    #[test]
    fn a_running_clock_goes_on_from_when_it_was_given() {
        let at = Instant::now();
        let mut hud = RaceHud { progress: 0.5, place: 1, racers: 2, ms: 1000, running: true, at, lobby: false, title: String::new(), total_ms: 0 };
        assert_eq!(hud.clock_ms(at + std::time::Duration::from_millis(250)), 1250);
        hud.running = false;
        assert_eq!(hud.clock_ms(at + std::time::Duration::from_millis(250)), 1000);
    }

    #[test]
    fn the_lobby_counts_down_to_the_start_and_says_who_is_in() {
        let at = Instant::now();
        let hud = RaceHud {
            progress: 0.0, place: 1, racers: 3, ms: 40_000, running: true, at, lobby: true,
            title: "airport".to_owned(), total_ms: 60_000,
        };
        assert_eq!(hud.clock_ms(at + std::time::Duration::from_millis(1500)), 38_500);
        assert_eq!(hud.clock_ms(at + std::time::Duration::from_secs(90)), 0);
        let (lines, meter) = lobby_lines(&hud, at + std::time::Duration::from_millis(500));
        assert_eq!(lines, ["Racers: 3", "Waiting for racers to join"]);
        let (fill, left) = meter.unwrap();
        assert_eq!(left, "0:40");
        assert!((fill - (1.0 - 39.5 / 60.0)).abs() < 0.001, "{fill}");
        // No time from the server: no meter.
        assert!(lobby_lines(&RaceHud { ms: 0, running: false, ..hud.clone() }, at).1.is_none());
    }

    #[test]
    fn the_lobby_box_sits_at_the_top_right_under_the_money() {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1080.0));
        let (r, _) = panel_rect(screen, 2, true);
        assert_eq!((r.left(), r.top(), r.right()), (1920.0 - 56.0 - 520.0, 120.0, 1920.0 - 56.0));
        assert!(r.bottom() < 400.0);
        assert!(panel_rect(screen, 2, false).0.height() < r.height());
    }

    #[test]
    fn the_hud_keeps_to_the_bottom_right_and_does_not_overlap() {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1920.0, 1080.0));
        let l = layout(screen);
        for r in [l.progress, l.place, l.clock] {
            assert!(screen.contains_rect(r), "{r:?}");
            assert!(r.left() > screen.width() * 0.5);
        }
        assert!(l.progress.bottom() <= l.place.top());
        assert!(l.place.bottom() <= l.clock.top());
    }
}
