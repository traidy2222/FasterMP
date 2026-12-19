//! How smoothly each other player is shown here, in numbers, sent to the
//! server every few seconds (`sixm:stats`; the `stats` resource logs it and
//! `tools/sixm-stats.py` sums it up). Numbers only: no names, no positions.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use larp_net::PlayerState;

const EVERY: Duration = Duration::from_secs(10);

/// One player's puppet over the last window.
#[derive(Debug, Default)]
pub struct Window {
    since: Option<Instant>,
    /// Our frames: how many, the longest (s), and the last one's time.
    frames: u32,
    frame_max: f32,
    last_frame: Option<Instant>,
    /// Their states: the newest counted, how many came, how many were lost,
    /// the longest wait between two (s).
    newest: Option<(u32, Instant)>,
    got: u32,
    lost: u32,
    wait_max: f32,
    /// Frames shown past the newest state (guessed).
    late: u32,
    /// Their vehicle here: frames steered, metres off (sum, most), times put
    /// in place, and the change in its velocity a frame (flat, up).
    drove: u32,
    off_sum: f32,
    off_max: f32,
    snaps: u32,
    flat: f32,
    up: f32,
}

static OUT: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// One thing that happened (a car put in place, freed), as numbers: at most a
/// few a window. `ev=` lines go with the rest to the server's log.
/// The runner this game runs on, as one word for the join line: what the FasterMP
/// launcher said, else the program's own name. Nothing else about the PC.
pub fn runner() -> &'static str {
    const KNOWN: &[&str] = &["larp", "vodka", "minixs", "darner", "jaxe", "revictory", "victory"];
    let said = std::env::var("SIXM_RUNNER").ok();
    let name = said.or_else(|| {
        std::env::current_exe().ok()?.file_stem()?.to_str().map(str::to_ascii_lowercase)
    });
    match name.as_deref() {
        Some("foxhound") => "victory",
        Some(n) => KNOWN.iter().find(|k| **k == n).copied().unwrap_or("other"),
        None => "other",
    }
}

const EVENT_KEY_EVERY: Duration = Duration::from_secs(1);
const EVENT_STALE: Duration = Duration::from_secs(30);
const EVENT_MAX_KEYS: usize = 256;
pub(crate) const EVENT_LINE_MAX: usize = 390;

/// Rate-limit key for an `ev=` line: `(ev=..., car=...)` when a car id is
/// present so different cars do not hide each other's events; otherwise `ev=...`.
fn event_key(line: &str) -> String {
    let mut parts = line.split(' ');
    let kind = parts.next().unwrap_or("");
    if let Some(car) = parts.find(|p| p.starts_with("car=")) {
        format!("{kind} {car}")
    } else {
        kind.to_owned()
    }
}

/// Trims `line` to at most `max_len` bytes on a space boundary when possible.
pub(crate) fn cap_event_line(mut line: String, max_len: usize) -> String {
    if line.len() <= max_len {
        return line;
    }
    let mut end = max_len;
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    let cut = line[..end].rfind(' ').unwrap_or(end);
    line.truncate(cut);
    line
}

/// Whether `key` is a global (non-`car=`) key, which must never be evicted by `car=` churn.
fn is_global_key(key: &str) -> bool {
    !key.contains(" car=")
}

#[derive(Default)]
struct EventLimiter {
    entries: Vec<(String, Instant, u32)>,
}

impl EventLimiter {
    fn allow(&mut self, line: String, now: Instant) -> Option<String> {
        let key = event_key(&line);
        let global = is_global_key(&key);
        if self.entries.len() >= EVENT_MAX_KEYS {
            self.entries.retain(|(k, at, _)| {
                is_global_key(k) || now.saturating_duration_since(*at) < EVENT_STALE
            });
        }
        let mut out = line;
        match self.entries.iter_mut().find(|(k, _, _)| *k == key) {
            Some((_, at, skipped)) if now.saturating_duration_since(*at) < EVENT_KEY_EVERY => {
                *skipped = skipped.saturating_add(1);
                return None;
            }
            Some((_, at, skipped)) => {
                if *skipped > 0 {
                    out = format!("{out} skipped={skipped}");
                }
                (*at, *skipped) = (now, 0);
            }
            None => {
                if self.entries.len() >= EVENT_MAX_KEYS {
                    // Never let `car=` keys evict global keys.
                    let victim = self.entries.iter().enumerate()
                        .filter(|(_, (k, _, _))| !is_global_key(k))
                        .min_by_key(|(_, (_, at, _))| *at)
                        .map(|(i, _)| i)
                        .or_else(|| {
                            global.then(|| {
                                self.entries.iter().enumerate()
                                    .min_by_key(|(_, (_, at, _))| *at)
                                    .map(|(i, _)| i)
                            }).flatten()
                        });
                    let idx = victim?;
                    self.entries[idx] = (key, now, 0);
                } else {
                    self.entries.push((key, now, 0));
                }
            }
        }
        Some(cap_event_line(out, EVENT_LINE_MAX))
    }
}

#[cfg(test)]
pub(crate) fn is_safe_event_line(line: &str) -> bool {
    line.len() < 400
        && line.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'=' | b'.' | b' ' | b'-'))
}

pub fn event(line: String) {
    // At most one line a second per (event kind, car): a single stuck car is
    // throttled while distinct cars remain visible in the log.
    static LIMITER: Mutex<EventLimiter> = Mutex::new(EventLimiter { entries: Vec::new() });
    let Some(line) = LIMITER.lock().unwrap_or_else(PoisonError::into_inner).allow(line, Instant::now()) else {
        return;
    };
    crate::recorder::note(format!("E {line}"));
    let mut out = OUT.lock().unwrap_or_else(PoisonError::into_inner);
    if out.len() < 48 {
        out.push(line);
    }
}

/// Queues a line for the server without ever waiting: it is dropped when the
/// queue is in use or full. For what is said when the game is already slow.
pub fn offer(line: String) {
    if let Ok(mut out) = OUT.try_lock() && out.len() < 48 {
        out.push(line);
    }
}

/// The reports waiting to be sent.
pub fn take() -> Vec<String> {
    std::mem::take(&mut OUT.lock().unwrap_or_else(PoisonError::into_inner))
}

impl Window {
    /// A frame in which player `id` was shown, `behind` the newest state
    /// allowed before it is guessing.
    pub fn frame(&mut self, id: u32, history: &VecDeque<(PlayerState, Instant)>, now: Instant, behind: Duration, rtt: Option<Duration>) {
        self.since.get_or_insert(now);
        if let Some(last) = self.last_frame.replace(now) {
            self.frame_max = self.frame_max.max(now.saturating_duration_since(last).as_secs_f32());
        }
        self.frames += 1;
        for (s, at) in history {
            match self.newest {
                Some((seq, _)) if s.seq <= seq => continue,
                Some((seq, when)) => {
                    self.lost += (s.seq - seq - 1).min(100);
                    self.wait_max = self.wait_max.max(at.saturating_duration_since(when).as_secs_f32());
                }
                None => {}
            }
            self.newest = Some((s.seq, *at));
            self.got += 1;
        }
        if history.back().is_some_and(|(_, at)| now.saturating_duration_since(*at) > behind) {
            self.late += 1;
        }
        if self.since.is_some_and(|at| now.saturating_duration_since(at) >= EVERY) {
            let per = |sum: f32| if self.drove > 0 { sum / self.drove as f32 } else { 0.0 };
            let line = format!(
                "peer={id} frames={} frame_max_ms={:.0} got={} lost={} wait_max_ms={:.0} late={} rtt_ms={:.0} drove={} off_m={:.2} off_max_m={:.2} snaps={} shake_flat={:.3} shake_up={:.3}",
                self.frames,
                self.frame_max * 1000.0,
                self.got,
                self.lost,
                self.wait_max * 1000.0,
                self.late,
                rtt.map_or(0.0, |r| r.as_secs_f32() * 1000.0),
                self.drove,
                per(self.off_sum),
                self.off_max,
                self.snaps,
                per(self.flat),
                per(self.up),
            );
            let mut out = OUT.lock().unwrap_or_else(PoisonError::into_inner);
            if out.len() < 64 {
                out.push(line);
            }
            *self = Window { since: Some(now), newest: self.newest, last_frame: self.last_frame, ..Window::default() };
        }
    }

    /// A frame its vehicle was steered.
    pub fn drove(&mut self, off: f32, flat: f32, up: f32) {
        self.drove += 1;
        self.off_sum += off;
        self.off_max = self.off_max.max(off);
        self.flat += flat;
        self.up += up;
    }

    pub fn snapped(&mut self) {
        self.snaps += 1;
    }
}

#[test]
fn runner_is_one_known_word() {
    assert!(["larp", "vodka", "minixs", "darner", "jaxe", "revictory", "victory", "other"].contains(&runner()));
}

#[test]
fn an_offer_never_waits() {
    let busy = OUT.lock().unwrap_or_else(PoisonError::into_inner);
    let start = Instant::now();
    offer("ev=offer_test_busy".into());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(!busy.iter().any(|l| l == "ev=offer_test_busy"));
}

#[test]
fn event_limiter_keys_per_car_and_bounds_lines() {
    let t = Instant::now();
    let ms = |n| t + Duration::from_millis(n);
    let mut lim = EventLimiter::default();
    // Distinct cars under the same event kind both log within the same second.
    let a = lim.allow("ev=vehicle_carry car=10 away_m=90".into(), t);
    let b = lim.allow("ev=vehicle_carry car=11 away_m=95".into(), ms(100));
    assert_eq!(a.as_deref(), Some("ev=vehicle_carry car=10 away_m=90"));
    assert_eq!(b.as_deref(), Some("ev=vehicle_carry car=11 away_m=95"));
    // Same (kind, car) within 1 s is skipped and counted on next emission.
    assert!(lim.allow("ev=vehicle_carry car=10 away_m=92".into(), ms(500)).is_none());
    assert!(lim.allow("ev=vehicle_carry car=10 away_m=93".into(), ms(800)).is_none());
    let c = lim.allow("ev=vehicle_carry car=10 away_m=94".into(), ms(1000)).unwrap();
    assert!(c.ends_with(" skipped=2") && is_safe_event_line(&c), "{c}");
    // Events without car= still rate-limit globally by kind.
    assert!(lim.allow("ev=carry_stats cap_full=1".into(), t).is_some());
    assert!(lim.allow("ev=carry_stats cap_full=2".into(), ms(500)).is_none());
    // Oversized lines are capped cleanly below 400 characters.
    let long = format!("ev=big {}", (0..80).map(|i| format!("k{i}=1")).collect::<Vec<_>>().join(" "));
    let capped = lim.allow(long, t).unwrap();
    assert!(capped.len() <= EVENT_LINE_MAX && capped.len() < 400);
}

#[test]
fn event_limiter_stays_bounded_with_many_keys() {
    let t = Instant::now();
    let ms = |n| t + Duration::from_millis(n);
    let mut lim = EventLimiter::default();
    // Seed a global key before flooding with car= keys.
    assert!(lim.allow("ev=carry_stats cap_full=1".into(), t).is_some());
    assert!(lim.allow("ev=carry_stats cap_full=2".into(), ms(100)).is_none());
    for i in 0..(EVENT_MAX_KEYS + 40) {
        assert!(lim.allow(format!("ev=vehicle_carry car={i}"), ms(200 + i as u64)).is_some());
    }
    assert!(lim.entries.len() <= EVENT_MAX_KEYS);
    // Global key must remain protected and keep its skipped count.
    let g = lim.allow("ev=carry_stats cap_full=3".into(), ms(1500)).unwrap();
    assert!(g.ends_with(" skipped=1"), "{g}");
}
