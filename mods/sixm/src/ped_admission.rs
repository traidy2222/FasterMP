//! Limits bursts of game-thread CREATE_PED calls. No extra game natives.
//! Only counters leave the meter. Two local observations distinguish unrelated failures.
use super::{Vector3, ped_spawn_sites_overlap};
const PROBE: Duration = Duration::from_secs(5);
use std::sync::Mutex;
use std::time::{Duration, Instant};
const SPACING: Duration = Duration::from_millis(200);
const EVERY: Duration = Duration::from_secs(10);
#[derive(Default, Copy, Clone)]
struct Counts {
    begin: u32,
    ok: u32,
    no_result: u32,
    timeout: u32,
    deferred_ticks: u32,
    npc_proof: [u32; 6],
}
#[derive(Default)]
struct Meter {
    bound: Option<Instant>,
    watch: Watch,
    last: Option<Instant>,
    since: Option<Instant>,
    n: Counts,
}
impl Meter {
    fn admit(&mut self, now: Instant) -> bool {
        self.since.get_or_insert(now);
        if self
            .last
            .is_some_and(|t| now.saturating_duration_since(t) < SPACING)
        {
            self.n.deferred_ticks = self.n.deferred_ticks.saturating_add(1);
            return false;
        }
        self.last = Some(now);
        self.n.begin = self.n.begin.saturating_add(1);
        true
    }
    fn due(&mut self, now: Instant) -> Option<Counts> {
        let since = self.since?;
        if now.saturating_duration_since(since) < EVERY {
            return None;
        }
        self.since = None;
        let n = std::mem::take(&mut self.n);
        (n.begin != 0 || n.timeout != 0 || n.ok != 0 || n.no_result != 0 || n.deferred_ticks != 0 || n.npc_proof.iter().any(|&n| n != 0))
            .then_some(n)
    }
}
static M: Mutex<Meter> = Mutex::new(Meter {
    bound: None,
    watch: Watch::empty(),
    last: None,
    since: None,
    n: Counts {
        begin: 0,
        ok: 0,
        no_result: 0,
        timeout: 0,
        deferred_ticks: 0,
        npc_proof: [0; 6],
    },
});
#[derive(Default)]
struct Watch {
    first: Option<(u64, Vector3)>,
    second_since: Option<Instant>,
    last: Option<Instant>,
    probe: Option<Instant>,
    sample: Option<Sample>,
    stalled: bool,
    progress: bool,
    priority: Option<Instant>,
}
impl Watch {
    const fn empty() -> Self {
        Self { first: None, second_since: None, last: None, probe: None,
               sample: None, stalled: false, progress: false, priority: None }
    }
    fn accepted(&mut self, now: Instant, model: u64, at: Vector3) {
        let (old, site) = *self.first.get_or_insert((model, at));
        if old != model || !ped_spawn_sites_overlap(site, at) {
            self.second_since.get_or_insert(now);
        }
        self.last = Some(now);
    }
    fn matched(&mut self) {
        // Forget the whole sample rather than charge an outstanding submit
        // for a failure predating observed progress.
        self.progress |= self.stalled;
        self.stalled = false;
        self.first = None;
        self.second_since = None; self.sample = None;
        self.last = None;
        self.probe = None;
    }
    fn waiting(&self, now: Instant) -> bool {
        self.second_since.is_some_and(|t| now.saturating_duration_since(t) >= EVERY)
    }
    fn transition(&mut self, now: Instant) -> Option<&'static str> {
        if self.progress {
            self.progress = false;
            self.stalled = false;
            return Some("bound");
        }
        // An NPC-only episode cannot require a successful NPC spawn to reopen.
        // No active proof left is not evidence the engine recovered.
        if self.last.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(35)) {
            self.last = None;
            self.first = None;
            self.second_since = None; self.sample = None;
            self.probe = None;
            return std::mem::take(&mut self.stalled).then_some("idle");
        }
        if !self.stalled && self.waiting(now) {
            self.stalled = true;
            return Some("begin");
        }
        None
    }
    fn turn(&mut self, player: bool, now: Instant) -> bool {
        if player {
            self.priority = Some(now);
            return true;
        }
        if self.stalled || self.waiting(now) {
            return self.probe.is_none_or(|t| now.saturating_duration_since(t) >= PROBE);
        }
        !self.priority.is_some_and(|t| now.saturating_duration_since(t) < SPACING * 2)
    }
}
fn room(player: bool, free: Option<u32>) -> bool {
    free.is_none_or(|slots| slots > u32::from(!player))
}
pub(crate) fn admit() -> bool { try_for(true) }
pub(crate) fn admit_copy() -> bool { try_for(false) }
fn try_for(player: bool) -> bool {
    let Ok(mut m) = M.try_lock() else { return false };
    let now = Instant::now();
    if !m.watch.turn(player, now) || !m.admit(now) { return false; }
    // Keep the spacing even on a full sample, not a memory read per waiting NPC.
    if !room(player, crate::pool::request_room()) {
        m.n.begin -= 1;
        m.n.deferred_ticks = m.n.deferred_ticks.saturating_add(1);
        return false;
    }
    true
}
pub(crate) fn stalled() -> Option<bool> {
    let m = M.try_lock().ok()?;
    Some(m.watch.stalled || m.watch.waiting(Instant::now()))
}
pub(crate) fn progressing() -> bool {
    M.try_lock().is_ok_and(|m| !m.watch.stalled && !m.watch.waiting(Instant::now())
        && m.bound.is_some_and(|t| t.elapsed() < EVERY))
}
pub(crate) fn matched() {
    if let Ok(mut m) = M.try_lock() { m.bound = Some(Instant::now()); m.watch.matched(); }
}
// A single diagnostic on the existing begin event. Never consulted by admission.
#[derive(Default, Copy, Clone)]
pub(super) struct Sample {
    pub(super) pool: bool,
    pub(super) missing: u32,
    pub(super) count: u32,
    pub(super) partial: bool,
    nearest: Option<(f32, Option<bool>, Option<Duration>)>,
}
impl Sample {
    pub(super) fn see(&mut self, distance: Option<f32>, same: Option<bool>, age: Option<Duration>) {
        self.count += 1;
        let Some(d) = distance.filter(|d| d.is_finite()) else { self.missing += 1; return };
        if self.nearest.is_none_or(|(old, ..)| d < old) {
            self.nearest = Some((d, same, age));
        }
    }
    fn fields(self) -> String {
        let mut out = format!(" pool_ok={} new={} gap={}", u8::from(self.pool), self.count, self.missing);
        if self.partial { out += " partial=1"; }
        if let Some((d, same, age)) = self.nearest {
            let ms = age.map_or_else(|| "na".to_string(), |t| t.as_millis().to_string());
            let kind = match same { Some(true) => "1", Some(false) => "0", None => "na" };
            out += &format!(" cm={} same={kind} seen_ms={ms}", (d * 100.).round() as u32);
        }
        out
    }
}
pub(super) fn sample_due(now: Instant) -> bool {
    M.try_lock().is_ok_and(|m| !m.watch.stalled && m.watch.sample.is_none()
        && m.watch.second_since.is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(8)))
}
pub(super) fn record(sample: Sample) {
    if let Ok(mut m) = M.try_lock() {
        if !m.watch.stalled && m.watch.second_since.is_some() {
            m.watch.sample.get_or_insert(sample);
        }
    }
}

pub(crate) fn stall_report(allowed: impl FnOnce() -> bool) -> Option<String> {
    let (phase, sample) = {
        let mut m = M.try_lock().ok()?;
        let phase = m.watch.transition(Instant::now())?;
        (phase, m.watch.sample.take())
    };
    allowed().then(|| {
        let mut pools = crate::crashfix::people_free();
        if phase == "begin" {
            pools += &sample.map_or_else(|| " pool_ok=na".to_owned(), Sample::fields);
        }
        stall_line(phase, &pools, &crate::pool::people_snapshot())
    })
}
fn stall_line(phase:&str, pools:&str, snapshot:&str) -> String {
    let status = if phase == "begin" { "begin".to_string() } else { format!("end reason={phase}") };
    let line = format!("ev=people_stall phase={status} {pools} {snapshot}");
    if line.len() < 400 { return line; }
    line.split_once(" free=").map_or(line.clone(), |(prefix,_)| format!("{prefix} free=na"))
}
pub(crate) fn returned(ok: bool, model: u64, at: Vector3, copy: bool) {
    if let Ok(mut m) = M.try_lock() {
        m.since.get_or_insert_with(Instant::now);
        let now = Instant::now();
        if copy && (m.watch.stalled || m.watch.waiting(now)) { m.watch.probe = Some(now); }
        if ok { m.watch.accepted(now, model, at); }
        let n = if ok { &mut m.n.ok } else { &mut m.n.no_result };
        *n = n.saturating_add(1);
    }
}
pub(crate) fn timeout() {
    if let Ok(mut m) = M.try_lock() {
        m.since.get_or_insert_with(Instant::now);
        m.n.timeout = m.n.timeout.saturating_add(1);
    }
}
pub(crate) fn npc_evidence(reason: usize) {
    if let Ok(mut m) = M.try_lock() {
        m.since.get_or_insert_with(Instant::now);
        if let Some(n) = m.n.npc_proof.get_mut(reason) { *n = n.saturating_add(1); }
    }
}
pub(crate) fn reset() {
    if let Ok(mut m) = M.lock() {
        *m = Meter::default();
    }
}
pub(crate) fn report(allowed: impl FnOnce() -> bool) -> Option<String> {
    let n = M.try_lock().ok()?.due(Instant::now())?;
    // Discard the window if reporting is off. Check immediately before send, never on each ped.
    allowed().then(|| {
        format!(
            "ev=pedspawn begin={} native_ok={} native_no={} discover_timeout={} deferred_ticks={} pool_unavailable={} no_match={} non_script={} unreadable={} matched={} ambiguous={}",
            n.begin, n.ok, n.no_result, n.timeout, n.deferred_ticks,
            n.npc_proof[0], n.npc_proof[1], n.npc_proof[2], n.npc_proof[3], n.npc_proof[4], n.npc_proof[5]
        )
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sample_nearest_is_not_necessarily_the_requested_model() {
        let mut s = Sample { pool: true, ..Default::default() };
        s.see(Some(5.), Some(true), None);
        assert!(s.fields().ends_with("seen_ms=na"));
        s.see(Some(1.25), Some(false), Some(Duration::from_millis(90)));
        s.see(Some(f32::NAN), None, None);
        assert_eq!(s.fields(), " pool_ok=1 new=3 gap=1 cm=125 same=0 seen_ms=90");
        assert_eq!(Sample::default().fields(), " pool_ok=0 new=0 gap=0");
        let mut w = Watch::empty();
        w.sample = Some(s);
        w.matched();
        assert!(w.sample.is_none());
    }
    #[test]
    fn stats_resource_accepts_a_long_sample() {
        let line = stall_line("begin", "movement_free=na drawable_free=0", &format!("q=1_2 free={}", "ffff".repeat(100)));
        assert!(line.len() < 400 && line.ends_with("free=na"));
        assert!(line.bytes().all(|c| c.is_ascii_alphanumeric() || b"_=. -".contains(&c)));
    }
    #[test]
    fn one_site_never_stalls_and_disjoint_sites_do() {
        let t = Instant::now();
        let mut w = Watch::default();
        let at = Vector3::default();
        for i in 0..=600 {
            let now = t + Duration::from_secs(i);
            if i % 30 == 0 { w.accepted(now,1,at); }
            assert_eq!(w.transition(now),None);
            assert!(w.turn(false,now));
        }
        let later = t + Duration::from_secs(601);
        w.accepted(later,1,Vector3::new(20.,0.,0.));
        assert_eq!(w.transition(later+EVERY-SPACING),None);
        assert_eq!(w.transition(later+EVERY),Some("begin"));
    }
    #[test]
    fn only_ready_players_take_last_slot() {
        let t = Instant::now();
        let mut w = Watch::default();
        assert!(!room(true, Some(0)) && !room(false, Some(0)));
        assert!(room(true, Some(1)) && !room(false, Some(1)));
        assert!(room(false, Some(2)) && room(false, None));
        assert!(w.turn(true,t));
        assert!(!w.turn(false,t+SPACING));
        assert!(w.turn(false,t+SPACING*2));
    }
    #[test]
    fn failed_probes_are_paced_and_a_bind_reopens_immediately() {
        let t = Instant::now();
        let mut w = Watch::default();
        w.accepted(t,1,Vector3::default());
        w.accepted(t+SPACING,2,Vector3::default());
        let start = t+SPACING+EVERY;
        assert_eq!(w.transition(start),Some("begin"));
        for i in 0..120 {
            let now = start + PROBE*i;
            assert!(w.turn(false,now));
            w.probe = Some(now);
            w.accepted(now,2,Vector3::default());
            assert!(!w.turn(false,now+PROBE-SPACING));
            assert_eq!(w.transition(now),None);
        }
        w.matched();
        assert!(w.turn(false,start+PROBE*119+SPACING));
        assert_eq!(w.transition(start+PROBE*120),Some("bound"));
    }
    #[test]
    fn abandoned_batch_expires_without_claiming_success() {
        let t = Instant::now();
        let mut w = Watch::default();
        w.accepted(t,1,Vector3::default());
        w.accepted(t,2,Vector3::default());
        w.transition(t+EVERY);
        assert_eq!(w.transition(t+EVERY*4), Some("idle"));
        assert!(w.turn(false,t+EVERY*4));
    }
    #[test]
    fn burst_is_bounded_slots_stay_eligible() {
        let t = Instant::now();
        let mut m = Meter::default();
        assert!(m.admit(t));
        for _ in 0..50 {
            assert!(!m.admit(t));
        }
        assert!(!m.admit(t + SPACING - Duration::from_millis(1)));
        assert!(m.admit(t + SPACING));
        assert_eq!(m.n.begin, 2);
    }
    #[test]
    fn sends_one_window_not_per_entity() {
        let t = Instant::now();
        let mut m = Meter::default();
        assert!(m.admit(t));
        assert!(m.due(t).is_none());
        assert_eq!(m.due(t + EVERY).unwrap().begin, 1);
        assert!(m.due(t + EVERY + EVERY).is_none());
    }
}
