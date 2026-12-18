//! Diagnostic regional spawn-refusal engine for live single-game safety
//! verification (step 4 prerequisite).
//!
//! Off by default; never refuses anything unless explicitly enabled with
//! `spawnrefuse <class> <radius_m> [x y z]`.
//!
//! Hot-path contract (called from the game's 8-thread worker pool inside
//! `spawn_probe` hook callbacks):
//! - **Wait-free & lock-free:** atomics only, zero mutexes, zero allocations,
//!   zero game calls, zero logging.
//! - **Fail-open:** unreadable fields/position, position `(0, 0, 0)`, unknown
//!   class, concurrent config update, partial hook installation, or wrong game
//!   build always return `Allow`.
//! - **Hard never-refuse list:** enforced unconditionally in code regardless of
//!   command arguments.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};
use std::time::Duration;

use crate::spawn_probe::Site;

/// Maximum accepted refusal circle radius (metres).
pub(crate) const MAX_RADIUS_M: f32 = 20_000.0;
/// Periodic status log cadence while refusal is active.
pub(crate) const PERIODIC_LOG_EVERY: Duration = Duration::from_secs(5);
/// Burst-window width used to detect per-frame retry storms.
pub(crate) const BURST_WINDOW_MS: u64 = 50;
/// Bounded wait for in-flight `decide()` calls to drain during disarm/re-arm.
pub(crate) const DISARM_DRAIN_WAIT: Duration = Duration::from_millis(50);
/// Watchdog sustain duration in wall-clock seconds above the rate limit.
pub(crate) const WATCHDOG_SUSTAIN_SECS: u32 = 3;
/// Watchdog rate limit (refusals/s) for leaf-creator classes (`cargen`,
/// `streamed`, `pavement`, `traffic_leaf`). Baseline leaf rates across all
/// classes are <10/s avg; retry storms pin at 150-3,000/s.
pub(crate) const LEAF_WATCHDOG_LIMIT_PER_SEC: f64 = 200.0;
/// Watchdog rate limit (refusals/s) for the upstream moving-traffic predicate
/// (`title+0x54187A0`), which the game's producer scans once per frame per
/// virtual vehicle slot (~10-50 slots * 20-60 fps = 200-3,000/s is normal and
/// performs zero leaf creation calls).
pub(crate) const PREDICATE_WATCHDOG_LIMIT_PER_SEC: f64 = 10_000.0;

/// Usage text returned on invalid `spawnrefuse` invocations.
pub(crate) const USAGE: &str =
    "usage: spawnrefuse <cargen|streamed|pavement|traffic|traffic_leaf> <radius_m> [x y z] | spawnrefuse off | spawnrefuse report";

/// Spawn classes selectable one at a time, ordered from lowest to highest risk.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub(crate) enum RefuseClass {
    /// Car-generator parked vehicles: `veh_create` + `batch_veh` `(pop=5, src=0x0A)`, non-zero pos.
    CarGen = 0,
    /// Streamed parked vehicles: `veh_create` `(pop=5, src=0x0C)`.
    Streamed = 1,
    /// Pavement / scenario pedestrians: `ped_create` `(pop=3, src=0x10)`.
    Pavement = 2,
    /// Ambient moving traffic refused cleanly at upstream predicate `title+0x54187A0`
    /// (`[rcx+0xC98] != 0`, unrealized virtual vehicles only, returns `AL=0`).
    Traffic = 3,
    /// KNOWN-BAD A/B comparison variant: ambient moving traffic refused at leaf
    /// `veh_create` + `batch_veh` `(pop=5, src=0x0E)` (burns per-frame dispatch quota).
    TrafficLeaf = 4,
}

impl RefuseClass {
    pub(crate) const COUNT: usize = 5;
    pub(crate) const ALL: [Self; Self::COUNT] = [
        Self::CarGen,
        Self::Streamed,
        Self::Pavement,
        Self::Traffic,
        Self::TrafficLeaf,
    ];

    pub(crate) const fn from_encoded(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::CarGen),
            2 => Some(Self::Streamed),
            3 => Some(Self::Pavement),
            4 => Some(Self::Traffic),
            5 => Some(Self::TrafficLeaf),
            _ => None,
        }
    }

    pub(crate) const fn encode(self) -> u32 {
        (self as u32) + 1
    }

    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "cargen" => Some(Self::CarGen),
            "streamed" => Some(Self::Streamed),
            "pavement" => Some(Self::Pavement),
            "traffic" => Some(Self::Traffic),
            "traffic_leaf" => Some(Self::TrafficLeaf),
            _ => None,
        }
    }

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::CarGen => "cargen",
            Self::Streamed => "streamed",
            Self::Pavement => "pavement",
            Self::Traffic => "traffic",
            Self::TrafficLeaf => "traffic_leaf",
        }
    }

    pub(crate) const fn is_known_bad(self) -> bool {
        matches!(self, Self::TrafficLeaf)
    }

    pub(crate) const fn watchdog_limit_per_sec(self) -> f64 {
        match self {
            Self::Traffic => PREDICATE_WATCHDOG_LIMIT_PER_SEC,
            Self::CarGen | Self::Streamed | Self::Pavement | Self::TrafficLeaf => {
                LEAF_WATCHDOG_LIMIT_PER_SEC
            }
        }
    }
}

/// Parsed `spawnrefuse` console command.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ParsedCommand {
    Report,
    Off,
    Enable {
        class: RefuseClass,
        radius_m: f32,
        center: Option<[f32; 3]>,
    },
}

fn parse_finite_f32(tok: &str, label: &str) -> Result<f32, String> {
    let v: f32 = tok
        .parse()
        .map_err(|_| format!("invalid {label} '{tok}'; {USAGE}"))?;
    if !v.is_finite() {
        return Err(format!("{label} must be finite; {USAGE}"));
    }
    Ok(v)
}

/// Parses `spawnrefuse` arguments without touching global state or game natives.
pub(crate) fn parse_command(args: &[&str]) -> Result<ParsedCommand, String> {
    match args {
        [] | ["report"] => Ok(ParsedCommand::Report),
        ["off"] => Ok(ParsedCommand::Off),
        [class_tok, radius_tok] => {
            let class = RefuseClass::parse(class_tok)
                .ok_or_else(|| format!("unknown class '{class_tok}'; {USAGE}"))?;
            let radius_m = parse_finite_f32(radius_tok, "radius_m")?;
            if radius_m <= 0.0 || radius_m > MAX_RADIUS_M {
                return Err(format!(
                    "radius_m must be in (0, {MAX_RADIUS_M}]; {USAGE}"
                ));
            }
            Ok(ParsedCommand::Enable {
                class,
                radius_m,
                center: None,
            })
        }
        [class_tok, radius_tok, x_tok, y_tok, z_tok] => {
            let class = RefuseClass::parse(class_tok)
                .ok_or_else(|| format!("unknown class '{class_tok}'; {USAGE}"))?;
            let radius_m = parse_finite_f32(radius_tok, "radius_m")?;
            if radius_m <= 0.0 || radius_m > MAX_RADIUS_M {
                return Err(format!(
                    "radius_m must be in (0, {MAX_RADIUS_M}]; {USAGE}"
                ));
            }
            let x = parse_finite_f32(x_tok, "x")?;
            let y = parse_finite_f32(y_tok, "y")?;
            let z = parse_finite_f32(z_tok, "z")?;
            Ok(ParsedCommand::Enable {
                class,
                radius_m,
                center: Some([x, y, z]),
            })
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// Inputs extracted defensively from a hooked spawn site on a worker thread.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SpawnCandidate {
    pub site: Site,
    pub pop_type: Option<u32>,
    pub source_tag: Option<u8>,
    pub pos: Option<[f32; 3]>,
    /// For `Site::TrafficPred`: `Some(true)` if `[rcx + 0xC98] != 0` (unrealized),
    /// `Some(false)` if already realized (`== 0`), `None` if unreadable.
    pub traffic_unrealized: Option<bool>,
}

/// Active regional refusal configuration.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ActiveConfig {
    pub class: RefuseClass,
    pub center: [f32; 3],
    pub radius_m: f32,
    pub radius_sq: f32,
}

impl ActiveConfig {
    pub(crate) fn new(class: RefuseClass, center: [f32; 3], radius_m: f32) -> Self {
        Self {
            class,
            center,
            radius_m,
            radius_sq: radius_m * radius_m,
        }
    }
}

/// Reason a candidate was allowed instead of refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AllowReason {
    NotReady,
    FailOpen,
    RealizedTraffic,
    HardNeverRefuse,
    AllowedInside(RefuseClass),
    AllowedOutside(RefuseClass),
}

/// Result of evaluating one candidate against the active refusal policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EvalOutcome {
    Refuse(RefuseClass),
    Allow(AllowReason),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum CandidateKind {
    FailOpen,
    RealizedTraffic,
    HardNeverRefuse,
    Refusable(RefuseClass, [f32; 3]),
}

/// Hard "never refuse" barrier enforced unconditionally in code, independent of
/// which class the user selected.
///
/// Covers every unsafe caller and protected entity class verified against
/// `game_scarlett_master.exe` 1.0.2.1:
/// - Non-refusable sites (`car_gen`, `traffic_occ`, `ambient_ped`, `ped_req_wrap`,
///   `ped_desc`, `batch_ped`).
/// - Script and FasterMP mod spawns (`pop == 7`).
/// - Player init / respawn (`pop == 0`, including `(0, 0x21)`).
/// - Trains and elevated rail (`pop == 4` or `src == 0x16`).
/// - Non-ambient population types (`pop != 3 && pop != 5`).
/// - Roadside parked cars `(5, 0x0B)` — caller `title+0x311BCE1` does not check
///   `-1` and permanently wedges global state `0x8001FD4 = 3`.
/// - Ambient scenario peds `(5, 0x1D)` — caller `title+0x3B3B096` does not check
///   `-1` and stalls the scenario for 40 s.
/// - Aircraft (`src == 0x1F`), boats (`src == 0x03`), police dispatch
///   (`src == 0x1B`), occupants of allowed vehicles (`src == 0x09/0x08/0x03/0x06`),
///   regional vehicles (`src == 0x08`), birds/high-Z (`src == 0x1A`), and
///   ambient ground/mounted peds (`src == 0x07`).
pub(crate) const fn is_hard_never_refuse(site: Site, pop_type: u32, source_tag: u8) -> bool {
    if !matches!(site, Site::VehCreate | Site::BatchVeh | Site::PedCreate) {
        return true;
    }
    if pop_type == 7 || pop_type == 0 || pop_type == 4 {
        return true;
    }
    if pop_type != 3 && pop_type != 5 {
        return true;
    }
    matches!(
        source_tag,
        0x03 // boats & boat occupants
        | 0x06 // mission vehicle occupants / script
        | 0x07 // ambient ground & mounted pairs (uncommitted-batch caveat on leaf)
        | 0x08 // regional vehicles & occupants
        | 0x09 // traffic occupants
        | 0x0B // roadside parked cars (WEDGE: title+0x311BCE1 sets state 3 forever)
        | 0x16 // trains / elevated rail / transit
        | 0x1A // birds / high-Z peds
        | 0x1B // police dispatch
        | 0x1D // ambient scenario peds (40 s stall at title+0x3B3B096)
        | 0x1F // aircraft
        | 0x21 // player respawn
    )
}

fn is_valid_nonzero_pos(pos: [f32; 3]) -> bool {
    pos.iter().all(|v| v.is_finite()) && !(pos[0] == 0.0 && pos[1] == 0.0 && pos[2] == 0.0)
}

fn classify_candidate(cand: &SpawnCandidate) -> CandidateKind {
    // Handle `TrafficPred` (`title+0x54187A0`) first: already-realized vehicles
    // (`[rcx + 0xC98] == 0`) are never refused so live traffic cannot vanish mid-road.
    if cand.site == Site::TrafficPred {
        match cand.traffic_unrealized {
            Some(false) => return CandidateKind::RealizedTraffic,
            None => return CandidateKind::FailOpen,
            Some(true) => {}
        }
        let Some(pos) = cand.pos else {
            return CandidateKind::FailOpen;
        };
        if !is_valid_nonzero_pos(pos) {
            return CandidateKind::FailOpen;
        }
        return CandidateKind::Refusable(RefuseClass::Traffic, pos);
    }

    // Non-refusable wrapper/gate/batch_ped sites are unconditionally allowed.
    if !matches!(cand.site, Site::VehCreate | Site::BatchVeh | Site::PedCreate) {
        return CandidateKind::HardNeverRefuse;
    }

    // Fail open on unreadable class fields or unreadable/zero position (this also
    // guarantees all `batch_veh` `(0, 0, 0)` trailer/attachment calls pass through).
    let (Some(pop), Some(src)) = (cand.pop_type, cand.source_tag) else {
        return CandidateKind::FailOpen;
    };
    if is_hard_never_refuse(cand.site, pop, src) {
        return CandidateKind::HardNeverRefuse;
    }
    let Some(pos) = cand.pos else {
        return CandidateKind::FailOpen;
    };
    if !is_valid_nonzero_pos(pos) {
        return CandidateKind::FailOpen;
    }

    // Strict positive allowlist for the four refusable leaf patterns.
    match (cand.site, pop, src) {
        (Site::VehCreate | Site::BatchVeh, 5, 0x0A) => {
            CandidateKind::Refusable(RefuseClass::CarGen, pos)
        }
        (Site::VehCreate, 5, 0x0C) => CandidateKind::Refusable(RefuseClass::Streamed, pos),
        (Site::PedCreate, 3, 0x10) => CandidateKind::Refusable(RefuseClass::Pavement, pos),
        (Site::VehCreate | Site::BatchVeh, 5, 0x0E) => {
            CandidateKind::Refusable(RefuseClass::TrafficLeaf, pos)
        }
        _ => CandidateKind::FailOpen,
    }
}

/// Checks whether `pos` lies inside the 2D horizontal circle `(center.x, center.y, radius_sq)`.
/// Fails open (`false`) on non-finite coordinates or overflow.
pub(crate) fn is_inside_circle(pos: [f32; 3], center: [f32; 3], radius_sq: f32) -> bool {
    if !radius_sq.is_finite() || radius_sq <= 0.0 {
        return false;
    }
    let dx = (pos[0] as f64) - (center[0] as f64);
    let dy = (pos[1] as f64) - (center[1] as f64);
    let dist_sq = dx * dx + dy * dy;
    dist_sq.is_finite() && dist_sq <= (radius_sq as f64)
}

/// Pure refusal decision function (unit-tested directly across class x region x
/// never-refuse x fail-open combinations).
pub(crate) fn evaluate_decision(
    cfg: &ActiveConfig,
    all_sites_hooked: bool,
    build_supported: bool,
    cand: &SpawnCandidate,
) -> EvalOutcome {
    if !all_sites_hooked || !build_supported {
        return EvalOutcome::Allow(AllowReason::NotReady);
    }
    match classify_candidate(cand) {
        CandidateKind::FailOpen => EvalOutcome::Allow(AllowReason::FailOpen),
        CandidateKind::RealizedTraffic => EvalOutcome::Allow(AllowReason::RealizedTraffic),
        CandidateKind::HardNeverRefuse => EvalOutcome::Allow(AllowReason::HardNeverRefuse),
        CandidateKind::Refusable(class, pos) => {
            let inside = is_inside_circle(pos, cfg.center, cfg.radius_sq);
            if class == cfg.class && inside {
                EvalOutcome::Refuse(class)
            } else if inside {
                EvalOutcome::Allow(AllowReason::AllowedInside(class))
            } else {
                EvalOutcome::Allow(AllowReason::AllowedOutside(class))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Wait-free lock-free global engine (atomics only on the worker hot path)
// ---------------------------------------------------------------------------

struct ClassAtomics {
    refused: AtomicU64,
    allowed_inside: AtomicU64,
    allowed_outside: AtomicU64,
    /// Packed `(window_id: u32 << 32) | (count: u32)` for 50 ms burst tracking.
    win_packed: AtomicU64,
    max_per_50ms: AtomicU64,
}

impl ClassAtomics {
    const fn new() -> Self {
        Self {
            refused: AtomicU64::new(0),
            allowed_inside: AtomicU64::new(0),
            allowed_outside: AtomicU64::new(0),
            win_packed: AtomicU64::new(0),
            max_per_50ms: AtomicU64::new(0),
        }
    }

    fn reset(&self) {
        self.refused.store(0, Ordering::Relaxed);
        self.allowed_inside.store(0, Ordering::Relaxed);
        self.allowed_outside.store(0, Ordering::Relaxed);
        self.win_packed.store(0, Ordering::Relaxed);
        self.max_per_50ms.store(0, Ordering::Relaxed);
    }

    fn record_refusal(&self, now_ms: u64) {
        self.refused.fetch_add(1, Ordering::Relaxed);
        let win_id = (now_ms / BURST_WINDOW_MS) as u32;
        let mut prev = self.win_packed.load(Ordering::Relaxed);
        // Bounded CAS loop (wait-free on the hot path; at worst drops a burst sample).
        for _ in 0..8 {
            let cur_win = (prev >> 32) as u32;
            let cur_cnt = prev as u32;
            let (next_win, next_cnt) = if cur_cnt == 0 || win_id.wrapping_sub(cur_win) < 0x8000_0000 && win_id != cur_win {
                (win_id, 1u32)
            } else {
                (cur_win, cur_cnt.saturating_add(1))
            };
            let next = ((next_win as u64) << 32) | (next_cnt as u64);
            match self.win_packed.compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.max_per_50ms
                        .fetch_max(next_cnt as u64, Ordering::Relaxed);
                    break;
                }
                Err(actual) => prev = actual,
            }
        }
    }

    fn snapshot(&self) -> ClassStats {
        ClassStats {
            refused: self.refused.load(Ordering::Relaxed),
            allowed_inside: self.allowed_inside.load(Ordering::Relaxed),
            allowed_outside: self.allowed_outside.load(Ordering::Relaxed),
            max_per_50ms: self.max_per_50ms.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClassStats {
    pub refused: u64,
    pub allowed_inside: u64,
    pub allowed_outside: u64,
    pub max_per_50ms: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct EngineSnapshot {
    pub classes: [ClassStats; RefuseClass::COUNT],
    pub never_refuse_allowed: u64,
    pub realized_traffic_allowed: u64,
    pub fail_open_allowed: u64,
}

/// Lock-free, wait-free refusal engine shared between game worker threads
/// (readers) and the mod's command/tick thread (writer, serialized under
/// `spawn_probe`'s `STATE` mutex).
pub(crate) struct RefuseEngine {
    /// Fast-path gate: `0` = off, `1..=5` = `RefuseClass::encode`.
    active_class: AtomicU32,
    /// Number of worker threads currently inside a decision (and any caller-side
    /// counter update guarded by `DecisionGuard`). Drained on disarm/re-arm.
    in_flight: AtomicU64,
    /// Fail-open seqlock counter: odd while writer updates config fields.
    seq: AtomicU64,
    all_sites_hooked: AtomicBool,
    build_supported: AtomicBool,
    cfg_class: AtomicU32,
    center_x_bits: AtomicU32,
    center_y_bits: AtomicU32,
    center_z_bits: AtomicU32,
    radius_m_bits: AtomicU32,
    radius_sq_bits: AtomicU32,
    classes: [ClassAtomics; RefuseClass::COUNT],
    never_refuse_allowed: AtomicU64,
    realized_traffic_allowed: AtomicU64,
    fail_open_allowed: AtomicU64,
}

/// RAII scope guard holding `RefuseEngine::in_flight` across configuration
/// evaluation and any associated per-site counter increment.
pub(crate) struct DecisionGuard<'a> {
    engine: &'a RefuseEngine,
}

impl DecisionGuard<'_> {
    /// Evaluates one candidate while holding the in-flight drain guard.
    #[inline]
    pub(crate) fn decide(&self, cand: &SpawnCandidate, now_ms: u64) -> bool {
        self.engine.decide_inner(cand, now_ms)
    }
}

impl Drop for DecisionGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.engine.in_flight.fetch_sub(1, Ordering::Release);
    }
}

impl RefuseEngine {
    pub(crate) const fn new() -> Self {
        Self {
            active_class: AtomicU32::new(0),
            in_flight: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            all_sites_hooked: AtomicBool::new(false),
            build_supported: AtomicBool::new(false),
            cfg_class: AtomicU32::new(0),
            center_x_bits: AtomicU32::new(0),
            center_y_bits: AtomicU32::new(0),
            center_z_bits: AtomicU32::new(0),
            radius_m_bits: AtomicU32::new(0),
            radius_sq_bits: AtomicU32::new(0),
            classes: [
                ClassAtomics::new(),
                ClassAtomics::new(),
                ClassAtomics::new(),
                ClassAtomics::new(),
                ClassAtomics::new(),
            ],
            never_refuse_allowed: AtomicU64::new(0),
            realized_traffic_allowed: AtomicU64::new(0),
            fail_open_allowed: AtomicU64::new(0),
        }
    }

    /// Cheap single atomic load for the hot path and `tick()`.
    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        self.active_class.load(Ordering::Acquire) != 0
    }

    /// Current number of in-flight decisions.
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> u64 {
        self.in_flight.load(Ordering::Acquire)
    }

    /// Enters a drained decision scope if refusal is currently active.
    /// Uses a Dekker `SeqCst` handshake with `disarm_with_timeout`:
    /// zero `lock xadd` when refusal is off.
    #[inline]
    pub(crate) fn enter_if_active(&self) -> Option<DecisionGuard<'_>> {
        if self.active_class.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = DecisionGuard { engine: self };
        if self.active_class.load(Ordering::SeqCst) == 0 {
            return None;
        }
        Some(guard)
    }

    /// Enters a drained decision scope only if `class` is currently active.
    /// Zero `lock xadd` when off or when any other class is selected.
    #[inline]
    pub(crate) fn enter_if_class(&self, class: RefuseClass) -> Option<DecisionGuard<'_>> {
        let want = class.encode();
        if self.active_class.load(Ordering::Acquire) != want {
            return None;
        }
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        let guard = DecisionGuard { engine: self };
        if self.active_class.load(Ordering::SeqCst) != want {
            return None;
        }
        Some(guard)
    }

    pub(crate) fn set_readiness(&self, all_sites_hooked: bool, build_supported: bool) {
        self.all_sites_hooked
            .store(all_sites_hooked, Ordering::Release);
        self.build_supported
            .store(build_supported, Ordering::Release);
    }

    fn wait_in_flight(&self, limit: Duration) -> u64 {
        let mut cur = self.in_flight.load(Ordering::SeqCst);
        if cur == 0 || limit.is_zero() {
            return cur;
        }
        let start = std::time::Instant::now();
        let mut spins = 0u32;
        while cur != 0 {
            if start.elapsed() >= limit {
                break;
            }
            if spins < 64 {
                std::hint::spin_loop();
                spins += 1;
            } else if spins < 128 {
                std::thread::yield_now();
                spins += 1;
            } else {
                std::thread::sleep(Duration::from_millis(1));
            }
            cur = self.in_flight.load(Ordering::SeqCst);
        }
        cur
    }

    /// Publishes a new active refusal configuration tear-free. Drains any
    /// in-flight decisions from a previous session before resetting counters.
    /// Caller must serialize writers under `spawn_probe`'s `STATE` mutex.
    pub(crate) fn arm(&self, cfg: ActiveConfig, all_sites_hooked: bool, build_supported: bool) {
        if self.active_class.load(Ordering::Acquire) != 0 {
            let _ = self.disarm_with_timeout(DISARM_DRAIN_WAIT);
        } else {
            let _ = self.wait_in_flight(DISARM_DRAIN_WAIT);
        }
        self.reset_counters();
        self.seq.fetch_add(1, Ordering::Release); // odd: writer active
        fence(Ordering::Release);
        self.all_sites_hooked
            .store(all_sites_hooked, Ordering::Relaxed);
        self.build_supported
            .store(build_supported, Ordering::Relaxed);
        self.cfg_class.store(cfg.class.encode(), Ordering::Relaxed);
        self.center_x_bits
            .store(cfg.center[0].to_bits(), Ordering::Relaxed);
        self.center_y_bits
            .store(cfg.center[1].to_bits(), Ordering::Relaxed);
        self.center_z_bits
            .store(cfg.center[2].to_bits(), Ordering::Relaxed);
        self.radius_m_bits
            .store(cfg.radius_m.to_bits(), Ordering::Relaxed);
        self.radius_sq_bits
            .store(cfg.radius_sq.to_bits(), Ordering::Relaxed);
        fence(Ordering::Release);
        self.seq.fetch_add(1, Ordering::Release); // even: stable
        self.active_class
            .store(cfg.class.encode(), Ordering::SeqCst);
    }

    /// Immediately stops all new refusals and waits (bounded by
    /// `DISARM_DRAIN_WAIT`) for in-flight decisions to drain. Returns the
    /// number of decisions still in flight (0 on clean drain). Counters are
    /// preserved so `spawnrefuse report` can still read final numbers.
    pub(crate) fn disarm(&self) -> u64 {
        self.disarm_with_timeout(DISARM_DRAIN_WAIT)
    }

    /// Like [`disarm`](Self::disarm), with an explicit bounded drain timeout.
    pub(crate) fn disarm_with_timeout(&self, limit: Duration) -> u64 {
        self.active_class.store(0, Ordering::SeqCst);
        self.seq.fetch_add(1, Ordering::Release);
        fence(Ordering::Release);
        self.cfg_class.store(0, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        self.seq.fetch_add(1, Ordering::Release);
        self.wait_in_flight(limit)
    }

    pub(crate) fn reset_counters(&self) {
        for c in &self.classes {
            c.reset();
        }
        self.never_refuse_allowed.store(0, Ordering::Relaxed);
        self.realized_traffic_allowed.store(0, Ordering::Relaxed);
        self.fail_open_allowed.store(0, Ordering::Relaxed);
    }

    /// Reads the active configuration without ever spinning or blocking.
    /// Returns `None` if off, mid-update, or invalid (fail open).
    fn load_config_wait_free(&self) -> Option<(ActiveConfig, bool, bool)> {
        if self.active_class.load(Ordering::Acquire) == 0 {
            return None;
        }
        let s1 = self.seq.load(Ordering::Acquire);
        if (s1 & 1) != 0 {
            return None;
        }
        let class = RefuseClass::from_encoded(self.cfg_class.load(Ordering::Relaxed))?;
        let all_hooked = self.all_sites_hooked.load(Ordering::Relaxed);
        let build_ok = self.build_supported.load(Ordering::Relaxed);
        let cx = f32::from_bits(self.center_x_bits.load(Ordering::Relaxed));
        let cy = f32::from_bits(self.center_y_bits.load(Ordering::Relaxed));
        let cz = f32::from_bits(self.center_z_bits.load(Ordering::Relaxed));
        let r = f32::from_bits(self.radius_m_bits.load(Ordering::Relaxed));
        let r_sq = f32::from_bits(self.radius_sq_bits.load(Ordering::Relaxed));
        fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Acquire);
        if s1 != s2 {
            return None;
        }
        Some((
            ActiveConfig {
                class,
                center: [cx, cy, cz],
                radius_m: r,
                radius_sq: r_sq,
            },
            all_hooked,
            build_ok,
        ))
    }

    /// Hot-path decision invoked on arbitrary game worker threads.
    /// Returns `true` to REFUSE this spawn, `false` to ALLOW.
    pub(crate) fn decide(&self, cand: &SpawnCandidate, now_ms: u64) -> bool {
        let Some(guard) = self.enter_if_active() else {
            return false;
        };
        guard.decide(cand, now_ms)
    }

    fn decide_inner(&self, cand: &SpawnCandidate, now_ms: u64) -> bool {
        let Some((cfg, all_hooked, build_ok)) = self.load_config_wait_free() else {
            self.fail_open_allowed.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        match evaluate_decision(&cfg, all_hooked, build_ok, cand) {
            EvalOutcome::Refuse(class) => {
                self.classes[class as usize].record_refusal(now_ms);
                true
            }
            EvalOutcome::Allow(AllowReason::AllowedInside(class)) => {
                self.classes[class as usize]
                    .allowed_inside
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
            EvalOutcome::Allow(AllowReason::AllowedOutside(class)) => {
                self.classes[class as usize]
                    .allowed_outside
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
            EvalOutcome::Allow(AllowReason::HardNeverRefuse) => {
                self.never_refuse_allowed.fetch_add(1, Ordering::Relaxed);
                false
            }
            EvalOutcome::Allow(AllowReason::RealizedTraffic) => {
                self.realized_traffic_allowed
                    .fetch_add(1, Ordering::Relaxed);
                false
            }
            EvalOutcome::Allow(AllowReason::FailOpen | AllowReason::NotReady) => {
                self.fail_open_allowed.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub(crate) fn snapshot(&self) -> EngineSnapshot {
        EngineSnapshot {
            classes: std::array::from_fn(|i| self.classes[i].snapshot()),
            never_refuse_allowed: self.never_refuse_allowed.load(Ordering::Relaxed),
            realized_traffic_allowed: self.realized_traffic_allowed.load(Ordering::Relaxed),
            fail_open_allowed: self.fail_open_allowed.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn selected_refused(&self, class: RefuseClass) -> u64 {
        self.classes[class as usize].refused.load(Ordering::Relaxed)
    }
}

/// Process-wide refusal engine read by `spawn_probe` hook callbacks.
pub(crate) static ENGINE: RefuseEngine = RefuseEngine::new();

// ---------------------------------------------------------------------------
// Watchdog: trips automatically on sustained refusal-rate storms
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WatchdogTrip {
    pub rate_per_sec: f64,
    pub limit_per_sec: f64,
    pub sustain_secs: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct Watchdog {
    limit_per_sec: f64,
    sustain_secs: u32,
    last_sample_ms: u64,
    last_refused: u64,
    /// Start timestamp of the current uninterrupted above-threshold streak.
    hot_since_ms: Option<u64>,
    last_rate_per_sec: f64,
}

impl Watchdog {
    pub(crate) fn new(limit_per_sec: f64, sustain_secs: u32, start_ms: u64) -> Self {
        Self {
            limit_per_sec,
            sustain_secs: sustain_secs.max(1),
            last_sample_ms: start_ms,
            last_refused: 0,
            hot_since_ms: None,
            last_rate_per_sec: 0.0,
        }
    }

    pub(crate) fn last_rate_per_sec(&self) -> f64 {
        self.last_rate_per_sec
    }

    /// Evaluates the watchdog at `now_ms`. Samples once every >=1,000 ms;
    /// returns `Some(WatchdogTrip)` if the rate stays strictly above
    /// `limit_per_sec` for at least `sustain_secs` of wall time (regardless of
    /// frame rate / tick cadence).
    pub(crate) fn sample(&mut self, now_ms: u64, total_refused: u64) -> Option<WatchdogTrip> {
        let dt_ms = now_ms.saturating_sub(self.last_sample_ms);
        if dt_ms < 1000 {
            return None;
        }
        let prev_sample_ms = self.last_sample_ms;
        let delta = total_refused.saturating_sub(self.last_refused);
        let rate = (delta as f64) * 1000.0 / (dt_ms as f64);
        self.last_sample_ms = now_ms;
        self.last_refused = total_refused;
        self.last_rate_per_sec = rate;

        if rate > self.limit_per_sec {
            let since = *self.hot_since_ms.get_or_insert(prev_sample_ms);
            let sustain_ms = u64::from(self.sustain_secs).saturating_mul(1000);
            if now_ms.saturating_sub(since) >= sustain_ms {
                return Some(WatchdogTrip {
                    rate_per_sec: rate,
                    limit_per_sec: self.limit_per_sec,
                    sustain_secs: self.sustain_secs,
                });
            }
        } else {
            self.hot_since_ms = None;
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Formatting for periodic `ev=spawn_refuse` log lines and `spawnrefuse report`
// ---------------------------------------------------------------------------

/// Formats the single-line `ev=spawn_refuse ...` log event emitted every 5 s
/// while refusal is active (and on start / stop / watchdog trip).
pub(crate) fn format_event_line(
    state_label: &str,
    reason: Option<&str>,
    cfg: &ActiveConfig,
    elapsed_ms: u64,
    recent_rate: f64,
    snap: &EngineSnapshot,
    site_hits: &[u64; Site::COUNT],
) -> String {
    let sel = snap.classes[cfg.class as usize];
    let elapsed_s = (elapsed_ms as f64) / 1000.0;
    let avg_rate = if elapsed_s > 0.0 {
        (sel.refused as f64) / elapsed_s
    } else {
        0.0
    };
    let mut out = String::with_capacity(384);
    let _ = write!(
        out,
        "ev=spawn_refuse state={state_label} class={}",
        cfg.class.name()
    );
    if cfg.class.is_known_bad() {
        out.push_str(" known_bad=1");
    }
    if let Some(r) = reason {
        let _ = write!(out, " reason={r}");
    }
    let _ = write!(
        out,
        " center={:.1},{:.1},{:.1} r={:.1}m elapsed={:.1}s rate={:.1}/s avg_rate={:.1}/s max50ms={} sel_refused={} sel_allow_in={} sel_allow_out={} never_ref={} realized_skip={} fail_open={} classes=[",
        cfg.center[0],
        cfg.center[1],
        cfg.center[2],
        cfg.radius_m,
        elapsed_s,
        recent_rate,
        avg_rate,
        sel.max_per_50ms,
        sel.refused,
        sel.allowed_inside,
        sel.allowed_outside,
        snap.never_refuse_allowed,
        snap.realized_traffic_allowed,
        snap.fail_open_allowed,
    );
    for (i, c) in RefuseClass::ALL.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let st = snap.classes[*c as usize];
        let _ = write!(
            out,
            "{}:ref={}/in={}/out={}/m50={}",
            c.name(),
            st.refused,
            st.allowed_inside,
            st.allowed_outside,
            st.max_per_50ms
        );
    }
    out.push_str("] sites=[");
    for idx in 0..Site::COUNT {
        if idx > 0 {
            out.push(' ');
        }
        if let Some(site) = Site::from_u8(idx as u8) {
            let _ = write!(out, "{}={}", site.name(), site_hits[idx]);
        }
    }
    out.push(']');
    out
}

/// Formats the multi-line console/log report for `spawnrefuse report`.
pub(crate) fn format_report(
    on: bool,
    cfg: Option<&ActiveConfig>,
    off_reason: Option<&str>,
    hooked_count: usize,
    elapsed_ms: u64,
    recent_rate: f64,
    snap: &EngineSnapshot,
    site_hits: &[u64; Site::COUNT],
    site_synth_refused: &[u64; Site::COUNT],
) -> String {
    let Some(cfg) = cfg else {
        return format!(
            "spawnrefuse off (never armed this session; hooked={hooked_count}/{})",
            Site::COUNT
        );
    };
    let state_label = if on { "on" } else { "off" };
    let sel = snap.classes[cfg.class as usize];
    let elapsed_s = (elapsed_ms as f64) / 1000.0;
    let avg_rate = if elapsed_s > 0.0 {
        (sel.refused as f64) / elapsed_s
    } else {
        0.0
    };
    let mut out = String::new();
    let bad_tag = if cfg.class.is_known_bad() {
        " [KNOWN-BAD A/B]"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "spawnrefuse {state_label}: class={}{bad_tag} center=({:.2}, {:.2}, {:.2}) radius={:.1}m (2D) elapsed={:.1}s hooked={hooked_count}/{}",
        cfg.class.name(),
        cfg.center[0],
        cfg.center[1],
        cfg.center[2],
        cfg.radius_m,
        elapsed_s,
        Site::COUNT,
    );
    if let Some(reason) = off_reason {
        let _ = writeln!(out, "  stopped_reason: {reason}");
    }
    let _ = writeln!(
        out,
        "  selected: refused={} allow_in={} allow_out={} rate={:.1}/s avg={:.1}/s max_50ms={} watchdog={:.0}/s ({}s)",
        sel.refused,
        sel.allowed_inside,
        sel.allowed_outside,
        recent_rate,
        avg_rate,
        sel.max_per_50ms,
        cfg.class.watchdog_limit_per_sec(),
        WATCHDOG_SUSTAIN_SECS,
    );
    let _ = writeln!(
        out,
        "  guards: never_refuse_allowed={} realized_traffic_allowed={} fail_open_allowed={}",
        snap.never_refuse_allowed, snap.realized_traffic_allowed, snap.fail_open_allowed
    );
    out.push_str("  classes:\n");
    for c in RefuseClass::ALL {
        let st = snap.classes[c as usize];
        let star = if c == cfg.class { "*" } else { "" };
        let bad = if c.is_known_bad() {
            " [known-bad A/B]"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "    {}{star}{bad}: ref={} allow_in={} allow_out={} max_50ms={}",
            c.name(),
            st.refused,
            st.allowed_inside,
            st.allowed_outside,
            st.max_per_50ms,
        );
    }
    out.push_str("  sites:");
    for idx in 0..Site::COUNT {
        if let Some(site) = Site::from_u8(idx as u8) {
            let _ = write!(
                out,
                " {}={}(synth={})",
                site.name(),
                site_hits[idx],
                site_synth_refused[idx]
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf_cand(site: Site, pop: u32, src: u8, pos: [f32; 3]) -> SpawnCandidate {
        SpawnCandidate {
            site,
            pop_type: Some(pop),
            source_tag: Some(src),
            pos: Some(pos),
            traffic_unrealized: None,
        }
    }

    fn traffic_pred_cand(unrealized: Option<bool>, pos: Option<[f32; 3]>) -> SpawnCandidate {
        SpawnCandidate {
            site: Site::TrafficPred,
            pop_type: Some(5),
            source_tag: Some(0x0E),
            pos,
            traffic_unrealized: unrealized,
        }
    }

    #[test]
    fn command_parsing_covers_all_forms_and_rejections() {
        assert_eq!(parse_command(&[]), Ok(ParsedCommand::Report));
        assert_eq!(parse_command(&["report"]), Ok(ParsedCommand::Report));
        assert_eq!(parse_command(&["off"]), Ok(ParsedCommand::Off));

        for (name, expected) in [
            ("cargen", RefuseClass::CarGen),
            ("streamed", RefuseClass::Streamed),
            ("pavement", RefuseClass::Pavement),
            ("traffic", RefuseClass::Traffic),
            ("traffic_leaf", RefuseClass::TrafficLeaf),
            ("CARGEN", RefuseClass::CarGen),
        ] {
            assert_eq!(
                parse_command(&[name, "350"]),
                Ok(ParsedCommand::Enable {
                    class: expected,
                    radius_m: 350.0,
                    center: None,
                })
            );
        }

        assert_eq!(
            parse_command(&["traffic", "250.5", "10.0", "-20.5", "5.25"]),
            Ok(ParsedCommand::Enable {
                class: RefuseClass::Traffic,
                radius_m: 250.5,
                center: Some([10.0, -20.5, 5.25]),
            })
        );

        assert!(RefuseClass::TrafficLeaf.is_known_bad());
        assert!(!RefuseClass::Traffic.is_known_bad());

        // Reject invalid classes, non-positive/huge/NaN radii, partial coords, extra args.
        assert!(parse_command(&["roadside", "350"]).is_err());
        assert!(parse_command(&["scenario", "350"]).is_err());
        assert!(parse_command(&["cargen"]).is_err());
        assert!(parse_command(&["cargen", "0"]).is_err());
        assert!(parse_command(&["cargen", "-50"]).is_err());
        assert!(parse_command(&["cargen", "NaN"]).is_err());
        assert!(parse_command(&["cargen", "inf"]).is_err());
        assert!(parse_command(&["cargen", "99999"]).is_err());
        assert!(parse_command(&["cargen", "350", "1", "2"]).is_err());
        assert!(parse_command(&["cargen", "350", "1", "NaN", "3"]).is_err());
        assert!(parse_command(&["cargen", "350", "1", "2", "3", "4"]).is_err());
        assert!(parse_command(&["off", "extra"]).is_err());
    }

    #[test]
    fn decision_class_and_region_matrix() {
        let center = [100.0, 200.0, 10.0];
        let inside_2d_diff_z = [150.0, 200.0, 500.0]; // 50 m horizontal -> inside 100 m circle
        let on_boundary = [200.0, 200.0, 10.0]; // exact 100 m -> inside
        let outside = [201.0, 200.0, 10.0]; // 101 m -> outside

        let cases: &[(RefuseClass, SpawnCandidate, SpawnCandidate)] = &[
            (
                RefuseClass::CarGen,
                leaf_cand(Site::VehCreate, 5, 0x0A, inside_2d_diff_z),
                leaf_cand(Site::VehCreate, 5, 0x0A, outside),
            ),
            (
                RefuseClass::CarGen,
                leaf_cand(Site::BatchVeh, 5, 0x0A, on_boundary),
                leaf_cand(Site::BatchVeh, 5, 0x0A, outside),
            ),
            (
                RefuseClass::Streamed,
                leaf_cand(Site::VehCreate, 5, 0x0C, inside_2d_diff_z),
                leaf_cand(Site::VehCreate, 5, 0x0C, outside),
            ),
            (
                RefuseClass::Pavement,
                leaf_cand(Site::PedCreate, 3, 0x10, inside_2d_diff_z),
                leaf_cand(Site::PedCreate, 3, 0x10, outside),
            ),
            (
                RefuseClass::Traffic,
                traffic_pred_cand(Some(true), Some(inside_2d_diff_z)),
                traffic_pred_cand(Some(true), Some(outside)),
            ),
            (
                RefuseClass::TrafficLeaf,
                leaf_cand(Site::VehCreate, 5, 0x0E, inside_2d_diff_z),
                leaf_cand(Site::BatchVeh, 5, 0x0E, outside),
            ),
        ];

        for &(selected, in_cand, out_cand) in cases {
            let cfg = ActiveConfig::new(selected, center, 100.0);
            assert_eq!(
                evaluate_decision(&cfg, true, true, &in_cand),
                EvalOutcome::Refuse(selected),
                "selected={selected:?} must refuse inside"
            );
            assert_eq!(
                evaluate_decision(&cfg, true, true, &out_cand),
                EvalOutcome::Allow(AllowReason::AllowedOutside(selected)),
                "selected={selected:?} must allow outside"
            );

            // Every OTHER class inside the same circle must still be ALLOWED.
            for &(other_class, other_in, _) in cases {
                if other_class != selected {
                    assert_eq!(
                        evaluate_decision(&cfg, true, true, &other_in),
                        EvalOutcome::Allow(AllowReason::AllowedInside(other_class)),
                        "other class {other_class:?} must be allowed while {selected:?} is active"
                    );
                }
            }
        }
    }

    #[test]
    fn hard_never_refuse_list_is_enforced_for_every_selected_class() {
        let center = [100.0, 200.0, 10.0];
        let pos = [100.0, 200.0, 10.0]; // dead center of refusal circle

        let forbidden = [
            // Roadside parked cars (5, 0x0B) - state-3 wedge at title+0x311BCE1
            ("roadside parked", leaf_cand(Site::VehCreate, 5, 0x0B, pos)),
            // Ambient scenario peds (5, 0x1D) - 40 s stall at title+0x3B3B096
            ("scenario ped", leaf_cand(Site::PedCreate, 5, 0x1D, pos)),
            // Script / mod spawns (7, *)
            ("script veh", leaf_cand(Site::VehCreate, 7, 0x06, pos)),
            ("script ped", leaf_cand(Site::PedCreate, 7, 0x06, pos)),
            ("script batch_veh", leaf_cand(Site::BatchVeh, 7, 0x0A, pos)),
            // Player respawn (0, 0x21)
            ("player respawn", leaf_cand(Site::PedCreate, 0, 0x21, pos)),
            // Trains / elevated rail (4, 0x16) and (5, 0x16)
            ("train batch_veh", leaf_cand(Site::BatchVeh, 4, 0x16, pos)),
            ("train batch_ped", leaf_cand(Site::BatchPed, 5, 0x16, pos)),
            ("train veh_create", leaf_cand(Site::VehCreate, 4, 0x16, pos)),
            // Aircraft (5, 0x1F)
            ("aircraft", leaf_cand(Site::VehCreate, 5, 0x1F, pos)),
            // Boats (5, 0x03)
            ("boats", leaf_cand(Site::VehCreate, 5, 0x03, pos)),
            // Police dispatch (5, 0x1B)
            ("police batch_veh", leaf_cand(Site::BatchVeh, 5, 0x1B, pos)),
            ("police batch_ped", leaf_cand(Site::BatchPed, 5, 0x1B, pos)),
            // Occupants of allowed vehicles (5, 0x09/0x08/0x03/0x06)
            ("occupant 0x09", leaf_cand(Site::PedCreate, 5, 0x09, pos)),
            ("occupant 0x08", leaf_cand(Site::PedCreate, 5, 0x08, pos)),
            ("occupant 0x03", leaf_cand(Site::PedCreate, 5, 0x03, pos)),
            ("occupant 0x06", leaf_cand(Site::PedCreate, 5, 0x06, pos)),
            // Regional vehicles (5, 0x08), birds (5, 0x1A), ground/mounted (5, 0x07)
            ("regional veh", leaf_cand(Site::VehCreate, 5, 0x08, pos)),
            ("birds", leaf_cand(Site::PedCreate, 5, 0x1A, pos)),
            ("ambient ground ped", leaf_cand(Site::PedCreate, 5, 0x07, pos)),
            ("mounted batch_veh", leaf_cand(Site::BatchVeh, 5, 0x07, pos)),
            // Non-refusable outer/gate sites even if pop/src look refusable
            ("car_gen gate", leaf_cand(Site::CarGen, 5, 0x0A, pos)),
            ("traffic_occ", leaf_cand(Site::TrafficOcc, 5, 0x09, pos)),
            ("ped_req_wrap", leaf_cand(Site::PedReqWrap, 3, 0x10, pos)),
            ("ambient_ped", leaf_cand(Site::AmbientPed, 5, 0x07, pos)),
            ("ped_desc", leaf_cand(Site::PedDesc, 5, 0x1A, pos)),
        ];

        for selected in RefuseClass::ALL {
            let cfg = ActiveConfig::new(selected, center, 5000.0);
            for (label, cand) in forbidden {
                assert_eq!(
                    evaluate_decision(&cfg, true, true, &cand),
                    EvalOutcome::Allow(AllowReason::HardNeverRefuse),
                    "never-refuse item '{label}' was NOT blocked for selected={selected:?}"
                );
            }
            // Already-realized vehicle at TrafficPred (`[rcx+0xC98] == 0`) must NEVER be refused.
            let realized = traffic_pred_cand(Some(false), Some(pos));
            assert_eq!(
                evaluate_decision(&cfg, true, true, &realized),
                EvalOutcome::Allow(AllowReason::RealizedTraffic),
                "already-realized traffic must never be refused for selected={selected:?}"
            );
            // BatchVeh with pos=(0,0,0) (trailers/attachments) must NEVER be refused even when center is origin.
            let origin_cfg = ActiveConfig::new(selected, [0.0, 0.0, 0.0], 5000.0);
            for src in [0x0A, 0x0E] {
                let trailer = leaf_cand(Site::BatchVeh, 5, src, [0.0, 0.0, 0.0]);
                assert_eq!(
                    evaluate_decision(&origin_cfg, true, true, &trailer),
                    EvalOutcome::Allow(AllowReason::FailOpen),
                    "batch_veh pos=(0,0,0) src={src:#x} must fail open for selected={selected:?}"
                );
            }
        }
    }

    #[test]
    fn fail_open_cases_always_allow() {
        let origin = [0.0, 0.0, 0.0];
        let cfg_cargen = ActiveConfig::new(RefuseClass::CarGen, origin, 500.0);
        let cfg_traffic = ActiveConfig::new(RefuseClass::Traffic, origin, 500.0);

        // 1. Unreadable position
        let no_pos = SpawnCandidate {
            site: Site::VehCreate,
            pop_type: Some(5),
            source_tag: Some(0x0A),
            pos: None,
            traffic_unrealized: None,
        };
        assert_eq!(
            evaluate_decision(&cfg_cargen, true, true, &no_pos),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );

        // 2. Non-finite position
        let nan_pos = leaf_cand(Site::VehCreate, 5, 0x0A, [f32::NAN, 0.0, 0.0]);
        assert_eq!(
            evaluate_decision(&cfg_cargen, true, true, &nan_pos),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );

        // 3. Position (0, 0, 0) even when circle is centered on origin
        let zero_pos = leaf_cand(Site::VehCreate, 5, 0x0A, [0.0, 0.0, 0.0]);
        assert_eq!(
            evaluate_decision(&cfg_cargen, true, true, &zero_pos),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );
        let zero_traffic = traffic_pred_cand(Some(true), Some([0.0, 0.0, 0.0]));
        assert_eq!(
            evaluate_decision(&cfg_traffic, true, true, &zero_traffic),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );

        // 4. Unreadable pop/src or unknown src
        let unknown_src = leaf_cand(Site::VehCreate, 5, 0x77, [10.0, 10.0, 1.0]);
        assert_eq!(
            evaluate_decision(&cfg_cargen, true, true, &unknown_src),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );
        let missing_src = SpawnCandidate {
            site: Site::VehCreate,
            pop_type: Some(5),
            source_tag: None,
            pos: Some([10.0, 10.0, 1.0]),
            traffic_unrealized: None,
        };
        assert_eq!(
            evaluate_decision(&cfg_cargen, true, true, &missing_src),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );
        // Unreadable traffic_unrealized flag at TrafficPred
        let unreadable_flag = traffic_pred_cand(None, Some([10.0, 10.0, 1.0]));
        assert_eq!(
            evaluate_decision(&cfg_traffic, true, true, &unreadable_flag),
            EvalOutcome::Allow(AllowReason::FailOpen)
        );

        // 5. Probe not fully hooked or wrong game build -> fail open
        let valid_in = leaf_cand(Site::VehCreate, 5, 0x0A, [10.0, 10.0, 1.0]);
        assert_eq!(
            evaluate_decision(&cfg_cargen, false, true, &valid_in),
            EvalOutcome::Allow(AllowReason::NotReady)
        );
        assert_eq!(
            evaluate_decision(&cfg_cargen, true, false, &valid_in),
            EvalOutcome::Allow(AllowReason::NotReady)
        );
    }

    #[test]
    fn engine_lock_free_counters_and_50ms_burst_window() {
        let eng = RefuseEngine::new();
        let cfg = ActiveConfig::new(RefuseClass::CarGen, [100.0, 100.0, 0.0], 200.0);

        // Default OFF -> always allow.
        let hit_in = leaf_cand(Site::VehCreate, 5, 0x0A, [120.0, 100.0, 5.0]);
        assert!(!eng.decide(&hit_in, 1000));

        // Arm and drive a 50 ms burst of 4 refusals in window [1000..1050), then 2 in [1050..1100).
        eng.arm(cfg, true, true);
        assert!(eng.decide(&hit_in, 1000));
        assert!(eng.decide(&hit_in, 1010));
        assert!(eng.decide(&hit_in, 1020));
        assert!(eng.decide(&hit_in, 1049));
        assert!(eng.decide(&hit_in, 1050));
        assert!(eng.decide(&hit_in, 1099));

        // Outside cargen -> allowed_outside; inside pavement -> allowed_inside; roadside -> never_refuse.
        assert!(!eng.decide(&leaf_cand(Site::VehCreate, 5, 0x0A, [500.0, 100.0, 5.0]), 1100));
        assert!(!eng.decide(&leaf_cand(Site::PedCreate, 3, 0x10, [110.0, 100.0, 5.0]), 1100));
        assert!(!eng.decide(&leaf_cand(Site::VehCreate, 5, 0x0B, [110.0, 100.0, 5.0]), 1100));
        assert!(!eng.decide(&traffic_pred_cand(Some(false), Some([110.0, 100.0, 5.0])), 1100));

        let snap = eng.snapshot();
        assert_eq!(snap.classes[RefuseClass::CarGen as usize].refused, 6);
        assert_eq!(snap.classes[RefuseClass::CarGen as usize].allowed_inside, 0);
        assert_eq!(snap.classes[RefuseClass::CarGen as usize].allowed_outside, 1);
        assert_eq!(snap.classes[RefuseClass::CarGen as usize].max_per_50ms, 4);
        assert_eq!(snap.classes[RefuseClass::Pavement as usize].allowed_inside, 1);
        assert_eq!(snap.never_refuse_allowed, 1);
        assert_eq!(snap.realized_traffic_allowed, 1);

        // Disarm -> allows again, counters preserved for final report.
        eng.disarm();
        assert!(!eng.decide(&hit_in, 1200));
        assert_eq!(eng.snapshot().classes[RefuseClass::CarGen as usize].refused, 6);
    }

    #[test]
    fn watchdog_trips_only_on_sustained_rate_exceeding_threshold() {
        let mut wd = Watchdog::new(200.0, 3, 1000);

        // Under 1000 ms elapsed -> no sample yet.
        assert!(wd.sample(1500, 500).is_none());

        // 2 consecutive hot seconds (>200/s), then 1 cool second -> streak resets!
        assert!(wd.sample(2000, 250).is_none()); // 250/s -> streak 1
        assert!(wd.sample(3000, 500).is_none()); // 250/s -> streak 2
        assert!(wd.sample(4000, 650).is_none()); // 150/s -> streak 0!

        // Now 3 consecutive hot seconds -> trips on the 3rd!
        assert!(wd.sample(5000, 900).is_none()); // 250/s -> streak 1
        assert!(wd.sample(6000, 1150).is_none()); // 250/s -> streak 2
        let trip = wd.sample(7000, 1450).expect("must trip on 3rd hot second");
        assert!((trip.rate_per_sec - 300.0).abs() < 1e-6);
        assert_eq!(trip.limit_per_sec, 200.0);
        assert_eq!(trip.sustain_secs, 3);

        // Boundary check: exact 200.0/s does NOT trip (requires strictly > limit).
        let mut exact = Watchdog::new(200.0, 3, 0);
        assert!(exact.sample(1000, 200).is_none());
        assert!(exact.sample(2000, 400).is_none());
        assert!(exact.sample(3000, 600).is_none());
    }

    #[test]
    fn watchdog_trips_on_wall_time_at_low_frame_rates() {
        // 1.5 s per tick: two hot ticks cover 3.0 s of wall time and must trip
        //    on the 2nd sample rather than waiting for a 3rd tick (4.5 s).
        let mut slow = Watchdog::new(200.0, 3, 1000);
        assert!(slow.sample(2500, 375).is_none()); // dt=1500ms, rate=250/s, hot=1.5s
        let trip = slow
            .sample(4000, 750)
            .expect("must trip at 3.0s elapsed even with only 2 ticks");
        assert!((trip.rate_per_sec - 250.0).abs() < 1e-6);

        // Single 3.5 s stall above threshold trips immediately on that tick.
        let mut stall = Watchdog::new(200.0, 3, 1000);
        let trip = stall
            .sample(4500, 1050)
            .expect("must trip on single 3.5s hot interval");
        assert!((trip.rate_per_sec - 300.0).abs() < 1e-6);

        // Cool interval resets wall-time streak even at low tick cadence.
        let mut dip = Watchdog::new(200.0, 3, 0);
        assert!(dip.sample(2000, 500).is_none()); // 250/s, hot=2s
        assert!(dip.sample(4000, 700).is_none()); // 100/s -> reset
        assert!(dip.sample(6000, 1200).is_none()); // 250/s, hot=2s
        assert!(dip.sample(8000, 1700).is_some()); // 250/s, hot=4s >= 3s
    }

    #[test]
    fn disarm_drains_in_flight_decisions_and_timeout_is_bounded() {
        use std::sync::{Arc, mpsc};

        // 1. Deterministic forced race: disarm waits until an in-flight decision
        //    finishes, and the snapshot taken right after disarm includes it.
        let eng = Arc::new(RefuseEngine::new());
        let cfg = ActiveConfig::new(RefuseClass::CarGen, [0.0, 0.0, 0.0], 100.0);
        let cand = leaf_cand(Site::VehCreate, 5, 0x0A, [10.0, 0.0, 0.0]);
        eng.arm(cfg, true, true);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let site_synth = Arc::new(AtomicU64::new(0));
        let eng_r = Arc::clone(&eng);
        let synth_r = Arc::clone(&site_synth);
        let reader = std::thread::spawn(move || {
            let guard = eng_r.enter_if_active().expect("engine must be active");
            assert!(guard.decide(&cand, 1000));
            // Simulate delay between `decide()` returning true and bumping `SITE_SYNTH_REFUSED`.
            entered_tx.send(()).unwrap();
            release_rx.recv().unwrap();
            synth_r.fetch_add(1, Ordering::SeqCst);
            drop(guard);
        });

        entered_rx.recv().unwrap();
        let eng_w = Arc::clone(&eng);
        let synth_w = Arc::clone(&site_synth);
        let writer = std::thread::spawn(move || {
            let rem = eng_w.disarm_with_timeout(Duration::from_secs(10));
            // Whatever the scheduling, disarm must not return before the
            // in-flight reader finished its counter update.
            (rem, synth_w.load(Ordering::SeqCst))
        });

        // Release the reader only once the writer has published "off", so the
        // writer is (or will be) waiting on the in-flight count.
        while eng.is_active() {
            std::thread::yield_now();
        }
        release_tx.send(()).unwrap();
        let (rem, synth_seen_by_writer) = writer.join().unwrap();
        reader.join().unwrap();
        assert_eq!(rem, 0);
        assert_eq!(synth_seen_by_writer, 1, "disarm returned before the in-flight decision drained");
        assert_eq!(eng.snapshot().classes[RefuseClass::CarGen as usize].refused, 1);
        assert_eq!(site_synth.load(Ordering::Relaxed), 1);

        // 2. Bounded timeout: stalled decision does not hang disarm forever.
        eng.arm(cfg, true, true);
        let guard = eng.enter_if_active().expect("engine must be active");
        let t0 = std::time::Instant::now();
        let rem = eng.disarm_with_timeout(Duration::from_millis(15));
        let elapsed = t0.elapsed();
        assert_eq!(rem, 1);
        assert!(elapsed < Duration::from_millis(250), "elapsed={elapsed:?}");
        drop(guard);
        assert_eq!(eng.in_flight(), 0);
    }

    #[test]
    fn arm_disarm_stress_no_late_counter_bumps_after_disarm() {
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let eng = Arc::new(RefuseEngine::new());
        let stop = Arc::new(AtomicBool::new(false));
        let cargen_in = leaf_cand(Site::VehCreate, 5, 0x0A, [10.0, 0.0, 0.0]);
        let pav_in = leaf_cand(Site::PedCreate, 3, 0x10, [10.0, 0.0, 0.0]);
        let cfg_cargen = ActiveConfig::new(RefuseClass::CarGen, [0.0, 0.0, 0.0], 100.0);
        let cfg_pav = ActiveConfig::new(RefuseClass::Pavement, [0.0, 0.0, 0.0], 100.0);

        let mut handles = Vec::new();
        for t in 0..8 {
            let eng = Arc::clone(&eng);
            let stop = Arc::clone(&stop);
            let cand = if t % 2 == 0 { cargen_in } else { pav_in };
            handles.push(std::thread::spawn(move || {
                let mut now = 1000u64;
                while !stop.load(Ordering::Relaxed) {
                    let _ = eng.decide(&cand, now);
                    now = now.wrapping_add(1);
                }
            }));
        }

        for i in 0..60 {
            let cfg = if i % 2 == 0 { cfg_cargen } else { cfg_pav };
            eng.arm(cfg, true, true);
            std::thread::sleep(Duration::from_micros(500));
            // Generous bound: CI runners may preempt a worker inside its guard.
            let rem = eng.disarm_with_timeout(Duration::from_secs(10));
            assert_eq!(rem, 0, "cycle {i}: disarm must drain all workers");
            let s1 = eng.snapshot();
            // Readers are still spinning hard calling `decide`; counters must stay frozen.
            std::thread::sleep(Duration::from_micros(500));
            let s2 = eng.snapshot();
            assert_eq!(s1, s2, "cycle {i}: counter changed after disarm returned 0");
        }

        stop.store(true, Ordering::Relaxed);
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(eng.in_flight(), 0);
    }

    #[test]
    fn seqlock_odd_sequence_fails_open_and_formatting_includes_required_metrics() {
        let eng = RefuseEngine::new();
        let cfg = ActiveConfig::new(RefuseClass::TrafficLeaf, [10.0, 20.0, 3.0], 250.0);
        eng.arm(cfg, true, true);

        // Simulate concurrent writer mid-update (odd seq) -> wait-free fail open!
        eng.seq.fetch_add(1, Ordering::SeqCst);
        let cand = leaf_cand(Site::VehCreate, 5, 0x0E, [15.0, 20.0, 3.0]);
        assert!(!eng.decide(&cand, 1000));
        assert_eq!(eng.snapshot().fail_open_allowed, 1);

        // Finish simulated write (even seq) -> refuses normally.
        eng.seq.fetch_add(1, Ordering::SeqCst);
        assert!(eng.decide(&cand, 1000));
        assert!(eng.decide(&cand, 1010));

        let snap = eng.snapshot();
        let mut site_hits = [0u64; Site::COUNT];
        let mut site_synth = [0u64; Site::COUNT];
        site_hits[Site::VehCreate as usize] = 12;
        site_synth[Site::VehCreate as usize] = 2;

        let ev = format_event_line("on", None, &cfg, 5000, 2.0, &snap, &site_hits);
        assert!(ev.starts_with("ev=spawn_refuse state=on class=traffic_leaf known_bad=1 "), "{ev}");
        assert!(ev.contains("sel_refused=2 sel_allow_in=0 sel_allow_out=0"), "{ev}");
        assert!(ev.contains("max50ms=2"), "{ev}");
        assert!(ev.contains("fail_open=1"), "{ev}");
        assert!(ev.contains("veh_create=12"), "{ev}");

        let rep = format_report(
            true,
            Some(&cfg),
            None,
            Site::COUNT,
            5000,
            2.0,
            &snap,
            &site_hits,
            &site_synth,
        );
        assert!(rep.contains("spawnrefuse on: class=traffic_leaf [KNOWN-BAD A/B]"), "{rep}");
        assert!(rep.contains("refused=2 allow_in=0 allow_out=0"), "{rep}");
        assert!(rep.contains("max_50ms=2"), "{rep}");
        assert!(rep.contains("veh_create=12(synth=2)"), "{rep}");
    }
}
