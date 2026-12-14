//! The server's weather cycle: one weather for everyone, changing now and
//! then, as FiveM servers' weather scripts do. Without it each game ran its
//! own weather and players stood in sun and rain side by side.
//!
//! Each change has a timed server segment. Legacy receivers take the new weather at once.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_net::World;
use larp_net::server::Handle;

/// The weathers this game takes (each set live and read back as changed,
/// 2026-12-12) and the ones each may turn to. `hurricane` works too but is
/// left to admins (`weather hurricane`).
const STEPS: &[(&str, &[&str])] = &[
    ("sunny", &["sunny", "clear", "clear"]),
    ("clear", &["clear", "sunny", "clouds"]),
    ("clouds", &["clouds", "clear", "overcast", "sunny"]),
    ("overcast", &["overcast", "clouds", "drizzle", "fog"]),
    ("fog", &["fog", "overcast", "clouds"]),
    ("drizzle", &["drizzle", "overcast", "rain", "clouds"]),
    ("rain", &["rain", "drizzle", "thunder", "overcast"]),
    ("thunder", &["thunder", "rain", "rain"]),
];
/// Where a cycle starts: fair weather.
const START: &[&str] = &["sunny", "clear", "clear", "clouds"];
/// How long one weather holds, real minutes.
const HOLD_MIN: u64 = 8;
const HOLD_MAX: u64 = 20;

/// Whether the cycle runs (`weather cycle`); a weather named by hand stops it.
static ON: AtomicBool = AtomicBool::new(false);
/// The weather now and when it changes next.
static NOW: Mutex<Option<(&'static str, Instant)>> = Mutex::new(None);

/// Two endpoint selectors cannot express a third weather interrupting a live blend.
static PENDING: Mutex<Option<u32>> = Mutex::new(None);

/// Held while a weather is decided and set: the server's beat, its window and
/// scripts all do both, and an older decision must not land on a newer one.
static DECIDING: Mutex<()> = Mutex::new(());

fn deciding() -> std::sync::MutexGuard<'static, ()> {
    DECIDING.lock().unwrap_or_else(|e| e.into_inner())
}

fn request_into(w: &mut larp_net::World, to: u32, instant: bool, pending: &mut Option<u32>) -> bool {
    if !instant && to != 0 && w.weather_segment.is_some_and(|s| s.duration_ms > 0 && s.fraction() < 1.0) {
        *pending = (w.weather != to).then_some(to);
        return pending.is_some();
    }
    *pending = None;
    // There already, and no change running: nothing to tell anyone.
    if w.weather != to || w.weather_segment.is_none_or(|s| s.fraction() < 1.0) {
        change(w, to, instant);
    }
    false
}

fn request(w: &mut larp_net::World, to: u32, instant: bool) -> bool {
    request_into(w, to, instant, &mut PENDING.lock().unwrap_or_else(|e| e.into_inner()))
}

fn pending(w: &larp_net::World) -> Option<u32> {
    if w.weather_segment.is_some_and(|s| s.fraction() < 1.0) { return None; }
    PENDING.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// The world snapshot advances the monotonic anchor independently of game time.
pub fn change(w: &mut larp_net::World, to: u32, instant: bool) {
    static EPOCH: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let old = w.weather_segment;
    let from = old.map_or(w.weather, |s| s.dominant());
    let start_ms = old.map_or(0, |s| s.sample_ms);
    let cut = instant || from == 0 || to == 0 || from == to;
    w.weather_segment = Some(larp_net::proto::WeatherSegment {
        epoch: *EPOCH.get_or_init(random), revision: old.map_or(1, |s| s.revision.saturating_add(1)),
        from: if cut { to } else { from }, to, start_ms, duration_ms: if cut { 0 } else { 30_000 }, sample_ms: start_ms,
    });
    w.weather = to; // Legacy readers ignore the extra JSON member.
}

fn random() -> u64 {
    // Enough for picking weathers: the clock's nanoseconds, mixed.
    let mut x = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

fn pick<'a>(from: &[&'a str], r: u64) -> &'a str {
    from[(r % from.len() as u64) as usize]
}

fn hold(r: u64) -> Duration {
    Duration::from_secs(60 * (HOLD_MIN + r % (HOLD_MAX - HOLD_MIN + 1)))
}

/// The next weather after `now`.
fn next(now: &str, r: u64) -> &'static str {
    let to = STEPS.iter().find(|(w, _)| *w == now).map_or(START, |(_, to)| *to);
    let name = pick(to, r);
    STEPS.iter().map(|(w, _)| *w).find(|w| *w == name).unwrap_or("clear")
}

/// Starts the cycle: the weather to set now (its name).
pub fn start() -> &'static str {
    ON.store(true, Ordering::Relaxed);
    let r = random();
    let first = pick(START, r);
    *NOW.lock().unwrap_or_else(|e| e.into_inner()) = Some((first, Instant::now() + hold(r >> 8)));
    first
}

fn stop() {
    ON.store(false, Ordering::Relaxed);
}

/// Sets one weather for good. `true`: it waits for the running change to end.
pub fn set(server: &Handle, to: u32, instant: bool) -> (World, bool) {
    let _one = deciding();
    stop();
    let mut queued = false;
    let w = server.set_world(|w| queued = request(w, to, instant));
    (w, queued)
}

/// Starts the cycle (again). `true`: its first weather waits for the running
/// change to end.
pub fn cycle(server: &Handle) -> (World, bool) {
    let _one = deciding();
    begin_cycle(server, false)
}

/// With [`DECIDING`] held.
fn begin_cycle(server: &Handle, instant: bool) -> (World, bool) {
    let to = crate::joaat(start());
    let mut queued = false;
    let w = server.set_world(|w| queued = request(w, to, instant));
    (w, queued)
}

/// Called often: sets a weather that waited, and the cycle's next when it is
/// time (its name).
pub fn beat(server: &Handle) -> Option<(&'static str, World)> {
    let _one = deciding();
    server.set_world(|w| if let Some(to) = pending(w) { change(w, to, false) });
    let name = due()?;
    Some((name, server.set_world(|w| { request(w, crate::joaat(name), false); })))
}

/// The weather to change to, when it is time.
fn due() -> Option<&'static str> {
    if !ON.load(Ordering::Relaxed) {
        return None;
    }
    let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    let (current, until) = (*now)?;
    if Instant::now() < until {
        return None;
    }
    let r = random();
    let to = next(current, r);
    *now = Some((to, Instant::now() + hold(r >> 8)));
    (to != current).then_some(to)
}

/// Whether the weather changes by itself.
pub fn cycling() -> bool {
    ON.load(Ordering::Relaxed)
}

/// The weathers scripts and admins may name: the cycle's and `hurricane`.
pub fn names() -> impl Iterator<Item = &'static str> {
    STEPS.iter().map(|(w, _)| *w).chain(["hurricane"])
}

/// The name of a weather's hash, `none` for each game's own.
pub fn name_of(hash: u32) -> Option<&'static str> {
    if hash == 0 { Some("none") } else { names().find(|n| crate::joaat(n) == hash) }
}

/// A weather by name, `none` or `cycle`, for scripts. `Ok(true)`: it waits for
/// the running change to end. A name the game doesn't have is refused, since
/// its hash would quietly do nothing.
pub fn choose(server: &Handle, name: &str, instant: bool) -> Result<bool, String> {
    let name = name.trim().to_ascii_lowercase();
    let to = match name.as_str() {
        "cycle" => {
            let _one = deciding();
            return Ok(!cycling() && begin_cycle(server, instant).1);
        }
        "none" => return Ok(set(server, 0, instant).1),
        n => names().find(|w| *w == n).ok_or_else(|| format!("no weather `{n}`: {} none cycle", names().collect::<Vec<_>>().join(" ")))?,
    };
    Ok(set(server, crate::joaat(to), instant).1)
}

/// `weather` with nothing after it: what the cycle is doing.
pub fn report() -> String {
    match *NOW.lock().unwrap_or_else(|e| e.into_inner()) {
        Some((w, until)) if ON.load(Ordering::Relaxed) => {
            format!("weather cycle: {w} for {} more min", until.saturating_duration_since(Instant::now()).as_secs() / 60)
        }
        _ => "weather cycle off".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_stay_among_known_weathers() {
        for (w, to) in STEPS {
            for t in *to {
                assert!(STEPS.iter().any(|(x, _)| x == t), "{w} -> {t}");
            }
            for r in 0..20 {
                assert!(STEPS.iter().any(|(x, _)| *x == next(w, r)));
            }
        }
        assert!(START.iter().all(|s| STEPS.iter().any(|(x, _)| x == s)));
        // No jump from sun straight to a storm.
        for r in 0..50 {
            assert_ne!(next("sunny", r), "thunder");
            assert_ne!(next("clear", r), "rain");
        }
    }

    #[test]
    fn a_weather_holds_minutes() {
        for r in 0..100 {
            let h = hold(r).as_secs();
            assert!((HOLD_MIN * 60..=HOLD_MAX * 60).contains(&h));
        }
    }

    #[test]
    fn tab_offers_the_weathers_this_server_knows() {
        // The stock world resource's /weather lists them for the chat's Tab.
        let (_, source) = crate::config::bundled_files()
            .iter()
            .find(|(p, _)| *p == "world/server.luau")
            .expect("the world resource");
        let vm = sixm_script::Vm::new("world", sixm_script::Limits::SERVER, |_| {}).unwrap();
        vm.load("server.luau", source).unwrap();
        let words = vm.command_info("weather").unwrap().complete;
        let mut known: Vec<&str> = names().chain(["cycle", "none"]).collect();
        let mut listed: Vec<&str> = words[0].iter().map(String::as_str).collect();
        known.sort_unstable();
        listed.sort_unstable();
        assert_eq!(listed, known);
        assert_eq!(words[1], ["now"]);
    }
}

#[cfg(test)]
mod segment_tests {
    use super::*;
    #[test]
    fn no_third_type_jump_during_transition() {
        let mut w=larp_net::World::default();
        let mut pending=None;
        assert!(!request_into(&mut w,1,false,&mut pending));
        let there=w;
        assert!(!request_into(&mut w,1,false,&mut pending));
        assert_eq!(w,there,"asked for again: nothing to send");
        assert!(!request_into(&mut w,2,false,&mut pending));
        w=w.advanced(Duration::from_secs(10));
        let before=w;
        assert!(request_into(&mut w,3,false,&mut pending));
        assert_eq!((w,pending),(before,Some(3)));
        assert!(!request_into(&mut w,4,true,&mut pending));
        assert_eq!(pending,None);
        assert_eq!(w.weather_segment.unwrap().duration_ms,0);
    }
    #[test]
    fn cut_blend_interrupt_release_and_reacquire() {
        let mut w=larp_net::World::default();
        change(&mut w,1,false);
        let first=w.weather_segment.unwrap();
        assert_eq!((first.from,first.to,first.fraction()),(1,1,1.0));
        change(&mut w,2,false);
        w=w.advanced(Duration::from_secs(20));
        change(&mut w,3,false);
        let swapped=w.weather_segment.unwrap();
        assert_eq!((swapped.from,swapped.to,swapped.revision),(2,3,3));
        assert_eq!(swapped.epoch,first.epoch);
        change(&mut w,1,true);
        assert_eq!(w.weather_segment.unwrap().duration_ms,0);
        change(&mut w,0,false);
        assert_eq!(w.weather,0);
        change(&mut w,4,false);
        assert_eq!(w.weather_segment.unwrap().from,4);
    }
}
