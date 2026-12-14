// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), mp/src/sync/players/track.rs and crates/gottwoapples-game/src/ped.rs, by TideOPL, GPL-3.0-or-later.

//! Rising-edge take-off sync for jumps, climbs and vaults, mid-air XY follow,
//! standing-jump velocity fallback, and Euphoria ragdoll triggers.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use larp_mod_api::{Guid, Mod, Vector3, game};
use larp_net::{PlayerState, flags};

use crate::world;

/// Minimum upward vertical velocity (m/s) while [`flags::IN_AIR`] on foot that
/// proves a jump take-off even when `IS_PED_JUMPING` stays false (standing jumps).
pub const INFERRED_JUMP_MIN_VZ_MPS: f32 = 1.2;

/// Maximum buffered take-off events kept per remote player.
pub const TAKEOFF_HISTORY: usize = 8;
/// Window (ms) a captured take-off stays valid once playback reaches it.
pub const TAKEOFF_EXPIRE_MS: u32 = 500;

/// Frames to wait for `TASK_JUMP` / `TASK_CLIMB` to engage before falling back
/// to smooth XYZ tracking.
pub const AIR_ENGAGE_FRAMES: u64 = 12;
/// Maximum distance (m) from the take-off pose where triggering `TASK_JUMP` /
/// `TASK_CLIMB` is attempted; farther off falls back to smooth XYZ tracking.
pub const AIR_TRIGGER_MAX_DIST_M: f32 = 2.5;
/// Minimum position error (m) before aligning to take-off pose for `TASK_JUMP`.
pub const AIR_ALIGN_MIN_DIST_M: f32 = 0.25;
/// Safety timeout (ms) for active jump / climb air mode.
pub const AIR_TIMEOUT_MS: f64 = 1800.0;
/// Safety timeout (ms) for passive falls.
pub const AIR_FALL_TIMEOUT_MS: f64 = 4000.0;
/// Horizontal error threshold (m) above which gentle XY-only convergence runs in air.
pub const AIR_XY_CONVERGE_MIN_M: f32 = 0.8;
/// 3D error threshold (m) for smooth XYZ fallback tracking.
pub const AIR_FALLBACK_MIN_DIST_M: f32 = 0.15;
/// Minimum horizontal speed (m/s) to preserve running momentum across jump alignment.
pub const JUMP_MOMENTUM_MIN_XY_MPS: f32 = 0.35;
/// Downward velocity threshold (m/s) while airborne to enter passive fall mode.
pub const PASSIVE_FALL_MIN_VZ_MPS: f32 = -1.0;

/// Minimum interval (ms) between Euphoria ragdoll retriggers when the remote
/// stays ragdolled and the copy recovers early.
pub const RAGDOLL_RETRIGGER_MS: f64 = 1200.0;
pub const RAGDOLL_INITIAL_MIN_MS: i32 = 1500;
pub const RAGDOLL_INITIAL_MAX_MS: i32 = 4000;
pub const RAGDOLL_SUSTAIN_MIN_MS: i32 = 1000;
pub const RAGDOLL_SUSTAIN_MAX_MS: i32 = 2500;
pub const RAGDOLL_BUSY_INITIAL_MS: f64 = 3000.0;
pub const RAGDOLL_BUSY_EXTEND_MS: f64 = 100.0;

/// `GIVE_PED_NM_MESSAGE(CPed*, *const NmRagdollParams) -> u8` RVA on this build.
pub const RVA_GIVE_PED_NM_MESSAGE: usize = 0x04BE_4600;
/// First 16 entry bytes of `GIVE_PED_NM_MESSAGE` (`title+0x04BE4600`) on this
/// build, checked via `pool::matches_code` before transmuting/calling.
pub const GIVE_PED_NM_MESSAGE_BYTES: [u8; 16] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xB8,
];
/// `CTaskNMRelax` task hash.
pub const HASH_NM_RELAX_TASK: u32 = 0x1D38_1118;

/// 16-byte-aligned `0x90`-byte parameter block for `GIVE_PED_NM_MESSAGE`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NmRagdollParams(pub [u8; 0x90]);

impl NmRagdollParams {
    /// Builds a relaxed NM ragdoll message (`CTaskNMRelax`).
    pub fn relax(task_hash: u32, min_ms: i32, max_ms: i32) -> Self {
        let mut buf = [0u8; 0x90];
        buf[0..4].copy_from_slice(&task_hash.to_le_bytes());
        buf[4..8].copy_from_slice(&min_ms.to_le_bytes());
        buf[8..12].copy_from_slice(&max_ms.to_le_bytes());
        Self(buf)
    }
}

const _: () = assert!(core::mem::size_of::<NmRagdollParams>() == 0x90);
const _: () = assert!(core::mem::align_of::<NmRagdollParams>() == 16);

// ---------------------------------------------------------------------------
// Standing-jump fallback & rising-edge take-off detection
// ---------------------------------------------------------------------------

/// Returns `true` when an on-foot ped is airborne with strong upward velocity
/// (`vel_z > 1.2 m/s`) and is not climbing, vaulting, ragdolling, swimming or dead.
#[inline]
pub fn is_upward_air_jump(on_foot: bool, state_flags: u16, swimming: bool, vel_z: f32) -> bool {
    const EXCLUDED: u16 =
        flags::IN_VEHICLE | flags::CLIMBING | flags::VAULTING | flags::RAGDOLL | flags::DEAD;
    on_foot
        && !swimming
        && (state_flags & flags::IN_AIR != 0)
        && (state_flags & EXCLUDED == 0)
        && vel_z.is_finite()
        && vel_z > INFERRED_JUMP_MIN_VZ_MPS
}

/// Promotes [`flags::JUMPING`] on a local on-foot snapshot when `IS_PED_JUMPING`
/// stays false during a standing hop (`IN_AIR` + `velocity[2] > 1.2 m/s`).
pub fn apply_standing_jump_fallback(state: &mut PlayerState, swimming: bool) -> bool {
    let on_foot = state.vehicle == 0 && (state.flags & flags::IN_VEHICLE == 0);
    if (state.flags & flags::JUMPING == 0)
        && is_upward_air_jump(on_foot, state.flags, swimming, state.velocity[2])
    {
        state.flags |= flags::JUMPING | flags::IN_AIR;
        true
    } else {
        false
    }
}

/// Kind of discrete take-off event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TakeoffKind {
    Jump,
    Climb,
    Vault,
}

/// Timestamped one-shot take-off snapshot captured from a rising edge on raw
/// wire states, holding the sender's take-off position and heading.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TakeoffEvent {
    pub kind: TakeoffKind,
    pub pos: [f32; 3],
    pub heading_deg: f32,
    pub time_ms: u32,
}

#[inline]
fn on_foot(s: &PlayerState) -> bool {
    s.vehicle == 0 && (s.flags & flags::IN_VEHICLE == 0)
}

#[inline]
fn is_air_or_parkour(s: &PlayerState) -> bool {
    s.flags & (flags::JUMPING | flags::CLIMBING | flags::VAULTING | flags::IN_AIR) != 0
}

#[inline]
fn dist_3d(a: [f32; 3], b: [f32; 3]) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

#[inline]
fn vec3_len(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Detects a rising-edge Jump, Climb or Vault take-off between two consecutive
/// raw wire states.
pub fn detect_takeoff(prev: &PlayerState, next: &PlayerState) -> Option<TakeoffEvent> {
    if !on_foot(next) || (next.flags & (flags::RAGDOLL | flags::DEAD) != 0) {
        return None;
    }
    let prev_climb = prev.flags & (flags::CLIMBING | flags::VAULTING) != 0;
    let next_vault = next.flags & flags::VAULTING != 0;
    let next_climb = next.flags & flags::CLIMBING != 0;
    let prev_jump = prev.flags & flags::JUMPING != 0;
    let next_jump = next.flags & flags::JUMPING != 0;

    if next_vault && !prev_climb {
        return Some(TakeoffEvent {
            kind: TakeoffKind::Vault,
            pos: next.pos,
            heading_deg: next.heading,
            time_ms: next.time,
        });
    }
    if next_climb && !prev_climb {
        return Some(TakeoffEvent {
            kind: TakeoffKind::Climb,
            pos: next.pos,
            heading_deg: next.heading,
            time_ms: next.time,
        });
    }
    // Ignore `Climb/Vault -> Jumping` because RAGE shares `CTaskJump` across both.
    if next_jump && !prev_climb && !prev_jump {
        return Some(TakeoffEvent {
            kind: TakeoffKind::Jump,
            pos: next.pos,
            heading_deg: next.heading,
            time_ms: next.time,
        });
    }
    if next_climb || next_vault || next_jump {
        return None;
    }

    // Standing-jump fallback on the receiver side if a peer reports `IN_AIR` +
    // upward `velocity[2] > 1.2 m/s` without setting `flags::JUMPING`.
    let prev_fall = (prev.flags & flags::IN_AIR != 0)
        && !prev_jump
        && !prev_climb
        && prev.velocity[2].is_finite()
        && prev.velocity[2] < PASSIVE_FALL_MIN_VZ_MPS;
    let prev_upward = is_upward_air_jump(on_foot(prev), prev.flags, false, prev.velocity[2]);
    let next_upward = is_upward_air_jump(true, next.flags, false, next.velocity[2]);
    if next_upward && !prev_upward && !prev_jump && !prev_climb && !prev_fall {
        Some(TakeoffEvent {
            kind: TakeoffKind::Jump,
            pos: next.pos,
            heading_deg: next.heading,
            time_ms: next.time,
        })
    } else {
        None
    }
}

/// Returns `true` when `next` is a rising-edge on-foot jump, climb or vault
/// take-off relative to `prev`.
#[inline]
pub fn is_takeoff_rising_edge(prev: &PlayerState, next: &PlayerState) -> bool {
    detect_takeoff(prev, next).is_some()
}

// ---------------------------------------------------------------------------
// Sender throttle bypass for rising-edge take-offs
// ---------------------------------------------------------------------------

/// Decides when a local player state should go out, letting rising-edge Jump,
/// Climb and Vault transitions bypass the periodic send interval so short
/// pulses are transmitted immediately at their exact take-off pose.
#[derive(Clone, Copy, Debug)]
pub struct SenderThrottle {
    interval: Duration,
    last_at: Option<Instant>,
    last_state: Option<PlayerState>,
}

impl SenderThrottle {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_at: None,
            last_state: None,
        }
    }

    pub fn reset(&mut self) {
        self.last_at = None;
        self.last_state = None;
    }

    #[inline]
    pub fn last_state(&self) -> Option<&PlayerState> {
        self.last_state.as_ref()
    }

    /// Whether the periodic send interval has elapsed (or nothing was sent yet).
    #[inline]
    pub fn interval_due(&self, now: Instant) -> bool {
        self.last_at
            .is_none_or(|at| now.saturating_duration_since(at) >= self.interval)
    }

    /// Records a sent state. Regular ticks preserve average send cadence;
    /// throttle-bypassed take-off sends anchor from `now` so the next regular
    /// tick follows `interval` later.
    pub fn mark_sent(&mut self, now: Instant, state: PlayerState, bypassed: bool) {
        self.last_state = Some(state);
        self.last_at = Some(if bypassed {
            now
        } else {
            match self.last_at {
                Some(last) if now.saturating_duration_since(last) < self.interval * 2 => {
                    last + self.interval
                }
                _ => now,
            }
        });
    }
}

/// Pure probe builder from the local ped's movement/air native reads: builds
/// the minimal [`PlayerState`] that [`probe_local_takeoff_bypass`] compares
/// against `last_sent`, or returns `None` when the ped cannot start an on-foot
/// take-off (grounded, ragdolled, or swimming on the upward-velocity fallback).
pub fn build_local_takeoff_probe(
    jumping: bool,
    climbing: bool,
    vaulting: bool,
    in_air: bool,
    ragdoll: bool,
    velocity: [f32; 3],
    swimming: bool,
) -> Option<PlayerState> {
    if ragdoll || (!jumping && !climbing && !vaulting && !in_air) {
        return None;
    }
    let mut probe = PlayerState::default();
    if jumping {
        probe.flags |= flags::JUMPING | flags::IN_AIR;
    }
    if climbing {
        probe.flags |= flags::CLIMBING;
    }
    if vaulting {
        probe.flags |= flags::VAULTING;
    }
    if in_air {
        probe.flags |= flags::IN_AIR;
    }
    if !jumping && !climbing && !vaulting && in_air {
        if swimming {
            return None;
        }
        probe.velocity = velocity;
        if probe.velocity[2] > INFERRED_JUMP_MIN_VZ_MPS {
            apply_standing_jump_fallback(&mut probe, false);
        }
    }
    Some(probe)
}

/// Native reads used by [`probe_local_takeoff_bypass`], abstracted so the
/// shipped lazy bypass path can be unit-tested without the running game.
trait LocalTakeoffReads {
    fn has_player(&mut self) -> bool;
    fn in_any_vehicle(&mut self) -> Option<bool>;
    fn jumping(&mut self) -> bool;
    fn climbing(&mut self) -> bool;
    fn vaulting(&mut self) -> bool;
    fn in_air(&mut self) -> bool;
    fn ragdoll(&mut self) -> bool;
    fn velocity(&mut self) -> [f32; 3];
    fn swimming(&mut self) -> bool;
}

fn eval_local_takeoff_bypass(
    last_sent: Option<&PlayerState>,
    dead: bool,
    reads: &mut impl LocalTakeoffReads,
) -> bool {
    let Some(prev) = last_sent else { return false };
    if dead || !reads.has_player() || reads.in_any_vehicle() != Some(false) {
        return false;
    }
    let jumping = reads.jumping();
    let climbing = reads.climbing();
    let vaulting = reads.vaulting();
    let in_air = reads.in_air();
    if !jumping && !climbing && !vaulting && !in_air {
        return false;
    }
    if reads.ragdoll() {
        return false;
    }
    let (velocity, swimming) = if !jumping && !climbing && !vaulting && in_air {
        let vel = reads.velocity();
        let swim = vel[2] > INFERRED_JUMP_MIN_VZ_MPS && reads.swimming();
        (vel, swim)
    } else {
        ([0.0; 3], false)
    };
    build_local_takeoff_probe(jumping, climbing, vaulting, in_air, false, velocity, swimming)
        .is_some_and(|probe| is_takeoff_rising_edge(prev, &probe))
}

struct ModTakeoffReads<'a> {
    m: &'a Mod,
    player: Option<Guid>,
}

impl LocalTakeoffReads for ModTakeoffReads<'_> {
    fn has_player(&mut self) -> bool {
        self.player = game::player_ped(self.m);
        self.player.is_some()
    }
    fn in_any_vehicle(&mut self) -> Option<bool> {
        game::in_any_vehicle(self.m, self.player?)
    }
    fn jumping(&mut self) -> bool {
        self.player.is_some_and(|p| world::is_jumping(self.m, p))
    }
    fn climbing(&mut self) -> bool {
        self.player.is_some_and(|p| world::is_climbing(self.m, p))
    }
    fn vaulting(&mut self) -> bool {
        self.player.is_some_and(|p| world::is_vaulting(self.m, p))
    }
    fn in_air(&mut self) -> bool {
        self.player.is_some_and(|p| world::is_in_air(self.m, p))
    }
    fn ragdoll(&mut self) -> bool {
        self.player.is_some_and(|p| world::is_ragdoll(self.m, p))
    }
    fn velocity(&mut self) -> [f32; 3] {
        let v = self
            .player
            .map_or(Vector3::new(0.0, 0.0, 0.0), |p| world::velocity(self.m, p));
        [v.x, v.y, v.z]
    }
    fn swimming(&mut self) -> bool {
        self.player.is_some_and(|p| world::is_swimming(self.m, p))
    }
}

/// Lightweight per-tick probe of the local player ped between periodic 20 Hz
/// snapshots: returns `true` if a rising-edge Jump, Climb, Vault or standing
/// jump just started and should bypass `SEND_EVERY`.
pub fn probe_local_takeoff_bypass(m: &Mod, last_sent: Option<&PlayerState>, dead: bool) -> bool {
    let mut reads = ModTakeoffReads { m, player: None };
    eval_local_takeoff_bypass(last_sent, dead, &mut reads)
}

// ---------------------------------------------------------------------------
// Receiver take-off queue (raw packet granularity, synchronized to playback)
// ---------------------------------------------------------------------------

#[inline]
fn seq_newer(seq: u32, prev: u32) -> bool {
    let diff = seq.wrapping_sub(prev);
    diff != 0 && diff < u32::MAX / 2
}

/// Returns `true` if the displacement between `a` and `b` indicates a teleport
/// discontinuity whose queued take-offs should be cleared.
fn is_teleport_jump(a: &PlayerState, b: &PlayerState) -> bool {
    let dt_ms = b.time.wrapping_sub(a.time);
    let dt = if dt_ms < u32::MAX / 2 {
        (dt_ms as f32 / 1000.0).min(5.0)
    } else {
        0.0
    };
    let avg_speed = ((vec3_len(a.velocity) + vec3_len(b.velocity)) * 0.5).min(150.0);
    let limit = if is_air_or_parkour(a) || is_air_or_parkour(b) {
        (avg_speed * dt * 2.5 + 8.0).max(20.0)
    } else if !on_foot(a) || !on_foot(b) {
        (avg_speed * dt * 2.0 + 5.0).max(10.0)
    } else {
        (avg_speed * dt * 2.0 + 3.0).max((avg_speed * 0.3).max(4.5))
    };
    dist_3d(a.pos, b.pos) > limit
}

/// Bounded queue of rising-edge Jump/Climb/Vault take-offs captured at raw
/// packet granularity so 1-packet jumps and back-to-back parkour moves (e.g.
/// jump -> climb) are never skipped by interpolation.
#[derive(Clone, Debug, Default)]
pub struct TakeoffQueue {
    last_seq: Option<u32>,
    /// When the last ingested packet was received. The network view keeps only
    /// packets it accepted, in arrival order (a sequence restart after a quiet gap
    /// included), so anything it received later is new here too.
    last_at: Option<Instant>,
    last_state: Option<PlayerState>,
    queue: VecDeque<TakeoffEvent>,
}

impl TakeoffQueue {
    pub fn new() -> Self {
        Self {
            last_seq: None,
            last_at: None,
            last_state: None,
            queue: VecDeque::with_capacity(TAKEOFF_HISTORY),
        }
    }

    pub fn clear_pending(&mut self) {
        self.queue.clear();
    }

    /// Drops the take-offs playback has reached (sender time at or before
    /// `play_time_ms`) and keeps the ones still ahead of it. History is read
    /// ahead of playback and its sequence numbers are spent, so a later jump
    /// that already arrived would never come back if it were dropped here.
    pub fn drop_through(&mut self, play_time_ms: u32) {
        self.queue.retain(|ev| {
            let ahead = ev.time_ms.wrapping_sub(play_time_ms);
            ahead != 0 && ahead < u32::MAX / 2
        });
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Feeds one raw received `PlayerState` into the rising-edge detector.
    /// Duplicate or out-of-order sequence numbers are ignored.
    pub fn push_state(&mut self, state: PlayerState) -> Option<TakeoffEvent> {
        if let Some(prev_seq) = self.last_seq
            && !seq_newer(state.seq, prev_seq)
        {
            return None;
        }
        let detected = if let Some(prev) = self.last_state {
            if is_teleport_jump(&prev, &state) {
                self.queue.clear();
                None
            } else if let Some(ev) = detect_takeoff(&prev, &state) {
                if self.queue.len() == TAKEOFF_HISTORY {
                    self.queue.pop_front();
                }
                self.queue.push_back(ev);
                Some(ev)
            } else {
                None
            }
        } else {
            None
        };
        self.last_seq = Some(state.seq);
        self.last_state = Some(state);
        detected
    }

    /// Ingests the packets in `history` received after the last ingested one.
    /// Arrival order is the view's own accepted order, so a sequence restart the
    /// view took (its quiet-gap rule) is taken here as well; a packet received at
    /// the same instant still needs a newer sequence number.
    pub fn ingest_history(&mut self, history: &VecDeque<(PlayerState, Instant)>) {
        for (state, at) in history {
            match self.last_at {
                Some(last) if *at < last => continue,
                Some(last) if *at == last => {
                    self.push_state(*state);
                }
                _ => {
                    // Received later: accepted by the view, so new, even when
                    // its sequence number restarted.
                    self.last_seq = None;
                    self.push_state(*state);
                }
            }
            self.last_at = Some(*at);
        }
    }

    /// Prunes expired take-offs and returns the latest ready take-off whose
    /// sender timestamp has been reached by `play_time_ms` (within
    /// [`TAKEOFF_EXPIRE_MS`]). Ready events are consumed once so they never
    /// double-fire.
    pub fn take_ready(&mut self, play_time_ms: u32) -> Option<TakeoffEvent> {
        // Prune events that playback has already passed by more than TAKEOFF_EXPIRE_MS.
        while let Some(front) = self.queue.front() {
            let past = play_time_ms.wrapping_sub(front.time_ms);
            if past < u32::MAX / 2 && past > TAKEOFF_EXPIRE_MS {
                self.queue.pop_front();
            } else {
                break;
            }
        }
        // Consume all ready events up to `play_time_ms`, returning the newest
        // ready one (FIFO on steady playback; latest parkour move after a hitch).
        let mut ready = None;
        while let Some(front) = self.queue.front() {
            let past = play_time_ms.wrapping_sub(front.time_ms);
            if past <= TAKEOFF_EXPIRE_MS {
                ready = self.queue.pop_front();
            } else {
                break;
            }
        }
        ready
    }
}

// ---------------------------------------------------------------------------
// Mid-air XY-only follow & XYZ fallback convergence
// ---------------------------------------------------------------------------

#[inline]
fn sanitize_dt(dt: f32) -> f32 {
    if dt.is_finite() && dt > 0.0 {
        dt.clamp(0.001, 0.25)
    } else {
        1.0 / 60.0
    }
}

/// Computes the next XY-only position during an active jump/climb/vault/fall
/// when horizontal error exceeds [`AIR_XY_CONVERGE_MIN_M`]. Never modifies Z so
/// the engine's task/physics arc is preserved.
pub fn air_xy_follow(here: [f32; 3], target_pos: [f32; 3], dt: f32) -> Option<[f32; 3]> {
    if !here.iter().all(|v| v.is_finite()) || !target_pos.iter().all(|v| v.is_finite()) {
        return None;
    }
    let dx = target_pos[0] - here[0];
    let dy = target_pos[1] - here[1];
    let off_xy = dx.hypot(dy);
    if off_xy <= AIR_XY_CONVERGE_MIN_M {
        return None;
    }
    let dt_scale = (sanitize_dt(dt) * 60.0).clamp(0.25, 2.0);
    let alpha = (0.15 * dt_scale).clamp(0.05, 0.30);
    Some([here[0] + dx * alpha, here[1] + dy * alpha, here[2]])
}

/// Computes smooth XYZ tracking when `TASK_JUMP` / `TASK_CLIMB` did not engage
/// within [`AIR_ENGAGE_FRAMES`] or could not be triggered.
pub fn air_fallback_xyz(here: [f32; 3], target_pos: [f32; 3], dt: f32) -> Option<[f32; 3]> {
    if !here.iter().all(|v| v.is_finite()) || !target_pos.iter().all(|v| v.is_finite()) {
        return None;
    }
    let err = [
        target_pos[0] - here[0],
        target_pos[1] - here[1],
        target_pos[2] - here[2],
    ];
    let dist = vec3_len(err);
    if dist <= AIR_FALLBACK_MIN_DIST_M {
        return None;
    }
    let dt_scale = (sanitize_dt(dt) * 60.0).clamp(0.25, 2.0);
    let alpha = (0.25 * dt_scale).clamp(0.08, 0.45);
    Some([
        here[0] + err[0] * alpha,
        here[1] + err[1] * alpha,
        here[2] + err[2] * alpha,
    ])
}

// ---------------------------------------------------------------------------
// Jump / climb / vault / fall receiver state machine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AirInput {
    pub frame: u64,
    pub now_ms: f64,
    pub enabled: bool,
    pub on_foot: bool,
    pub blocked: bool,
    pub takeoff: Option<TakeoffEvent>,
    pub remote_flags: u16,
    pub remote_vel_z: f32,
    pub here: [f32; 3],
    pub copy_jumping: bool,
    pub copy_climbing_or_vaulting: bool,
    pub copy_falling: bool,
    pub copy_in_air: bool,
    pub can_task_jump: bool,
    pub can_task_climb: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AirAction {
    None,
    TriggerJump {
        align_pos: [f32; 3],
        align_heading_deg: f32,
    },
    TriggerClimb {
        align_pos: [f32; 3],
        align_heading_deg: f32,
        kind: TakeoffKind,
    },
    TrackXyOnly,
    FallbackXyz,
    Landed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AirPlan {
    pub action: AirAction,
    pub entered_fallback: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum AirMode {
    #[default]
    Grounded,
    Jump {
        started_frame: u64,
        started_ms: f64,
        engaged: bool,
        fallback: bool,
    },
    Climb {
        started_frame: u64,
        started_ms: f64,
        kind: TakeoffKind,
        engaged: bool,
        fallback: bool,
    },
    Fall {
        started_frame: u64,
        started_ms: f64,
        engaged: bool,
        fallback: bool,
    },
}

/// Per-puppet receiver state machine driving `TASK_JUMP` / `TASK_CLIMB` with
/// take-off alignment, engagement monitoring, 12-frame fallback, and clean landing.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AirTracker {
    mode: AirMode,
}

impl AirTracker {
    pub fn reset(&mut self) {
        self.mode = AirMode::Grounded;
    }

    /// Switches an active jump or climb to the positional fallback (no task), e.g.
    /// when the copy could not be moved to the take-off spot. Returns whether it did.
    pub fn force_fallback(&mut self) -> bool {
        match &mut self.mode {
            AirMode::Jump { fallback, .. }
            | AirMode::Climb { fallback, .. }
            | AirMode::Fall { fallback, .. } => {
                *fallback = true;
                true
            }
            AirMode::Grounded => false,
        }
    }

    #[inline]
    pub const fn is_active(&self) -> bool {
        !matches!(self.mode, AirMode::Grounded)
    }

    /// Short status label for `Puppet::doing`.
    pub const fn doing_label(&self) -> &'static str {
        match self.mode {
            AirMode::Grounded => "grounded",
            AirMode::Jump { .. } => "jumping",
            AirMode::Climb {
                kind: TakeoffKind::Vault,
                ..
            } => "vaulting",
            AirMode::Climb { .. } => "climbing",
            AirMode::Fall { .. } => "falling",
        }
    }

    pub fn step(&mut self, i: &AirInput) -> AirPlan {
        if !i.enabled || !i.on_foot || i.blocked {
            self.mode = AirMode::Grounded;
            return AirPlan {
                action: AirAction::None,
                entered_fallback: false,
            };
        }

        // 1. Climb / vault takes priority over plain jump (can interrupt Jump/Fall,
        //    never re-triggers while an active Climb/Vault is already running).
        if let Some(ev) = i.takeoff
            && matches!(ev.kind, TakeoffKind::Climb | TakeoffKind::Vault)
            && !matches!(self.mode, AirMode::Climb { .. })
        {
            let dist = dist_3d(i.here, ev.pos);
            let finite = ev.pos.iter().all(|v| v.is_finite()) && ev.heading_deg.is_finite();
            if i.can_task_climb && finite && dist <= AIR_TRIGGER_MAX_DIST_M {
                self.mode = AirMode::Climb {
                    started_frame: i.frame,
                    started_ms: i.now_ms,
                    kind: ev.kind,
                    engaged: false,
                    fallback: false,
                };
                return AirPlan {
                    action: AirAction::TriggerClimb {
                        align_pos: ev.pos,
                        align_heading_deg: ev.heading_deg,
                        kind: ev.kind,
                    },
                    entered_fallback: false,
                };
            }
            self.mode = AirMode::Climb {
                started_frame: i.frame,
                started_ms: i.now_ms,
                kind: ev.kind,
                engaged: false,
                fallback: true,
            };
            return AirPlan {
                action: AirAction::FallbackXyz,
                entered_fallback: true,
            };
        }

        // 2. Jump trigger at take-off pos/heading (once per jump; never mid-jump or mid-climb).
        if let Some(ev) = i.takeoff
            && ev.kind == TakeoffKind::Jump
            && matches!(self.mode, AirMode::Grounded | AirMode::Fall { .. })
        {
            let dist = dist_3d(i.here, ev.pos);
            let finite = ev.pos.iter().all(|v| v.is_finite()) && ev.heading_deg.is_finite();
            if !i.can_task_jump {
                self.mode = AirMode::Jump {
                    started_frame: i.frame,
                    started_ms: i.now_ms,
                    engaged: false,
                    fallback: true,
                };
                return AirPlan {
                    action: AirAction::FallbackXyz,
                    entered_fallback: true,
                };
            }
            if finite && dist > AIR_TRIGGER_MAX_DIST_M {
                self.mode = AirMode::Jump {
                    started_frame: i.frame,
                    started_ms: i.now_ms,
                    engaged: false,
                    fallback: true,
                };
                return AirPlan {
                    action: AirAction::FallbackXyz,
                    entered_fallback: false,
                };
            }
            if finite && !i.copy_jumping && !i.copy_in_air {
                self.mode = AirMode::Jump {
                    started_frame: i.frame,
                    started_ms: i.now_ms,
                    engaged: false,
                    fallback: false,
                };
                return AirPlan {
                    action: AirAction::TriggerJump {
                        align_pos: ev.pos,
                        align_heading_deg: ev.heading_deg,
                    },
                    entered_fallback: false,
                };
            }
        }

        // 3. Passive fall (stepped off a ledge/roof without jumping or climbing).
        let remote_passive_fall = (i.remote_flags & flags::IN_AIR != 0)
            && (i.remote_flags & (flags::JUMPING | flags::CLIMBING | flags::VAULTING) == 0)
            && i.remote_vel_z.is_finite()
            && i.remote_vel_z < PASSIVE_FALL_MIN_VZ_MPS;
        if matches!(self.mode, AirMode::Grounded) && remote_passive_fall {
            self.mode = AirMode::Fall {
                started_frame: i.frame,
                started_ms: i.now_ms,
                engaged: i.copy_falling || i.copy_in_air,
                fallback: false,
            };
        }

        // 4. Monitor active air mode.
        match self.mode {
            AirMode::Grounded => AirPlan {
                action: AirAction::None,
                entered_fallback: false,
            },
            AirMode::Jump {
                started_frame,
                started_ms,
                mut engaged,
                mut fallback,
            } => {
                let copy_air = i.copy_jumping || i.copy_in_air;
                let remote_air = i.remote_flags & (flags::JUMPING | flags::IN_AIR) != 0;
                if copy_air {
                    engaged = true;
                }
                let elapsed_f = i.frame.saturating_sub(started_frame);
                let elapsed_ms = i.now_ms - started_ms;
                if elapsed_ms >= AIR_TIMEOUT_MS
                    || (engaged && !copy_air && !remote_air)
                    || (fallback && !remote_air)
                    || (!engaged && !fallback && elapsed_f >= AIR_ENGAGE_FRAMES && !remote_air)
                {
                    self.mode = AirMode::Grounded;
                    return AirPlan {
                        action: AirAction::Landed,
                        entered_fallback: false,
                    };
                }
                let mut entered_fallback = false;
                if !engaged && !fallback && elapsed_f >= AIR_ENGAGE_FRAMES && remote_air {
                    fallback = true;
                    entered_fallback = true;
                }
                self.mode = AirMode::Jump {
                    started_frame,
                    started_ms,
                    engaged,
                    fallback,
                };
                AirPlan {
                    action: if fallback {
                        AirAction::FallbackXyz
                    } else {
                        AirAction::TrackXyOnly
                    },
                    entered_fallback,
                }
            }
            AirMode::Climb {
                started_frame,
                started_ms,
                kind,
                mut engaged,
                mut fallback,
            } => {
                let copy_climb = i.copy_climbing_or_vaulting || i.copy_in_air;
                let remote_climb =
                    i.remote_flags & (flags::CLIMBING | flags::VAULTING | flags::IN_AIR) != 0;
                if copy_climb {
                    engaged = true;
                }
                let elapsed_f = i.frame.saturating_sub(started_frame);
                let elapsed_ms = i.now_ms - started_ms;
                if elapsed_ms >= AIR_TIMEOUT_MS
                    || (engaged && !copy_climb && !remote_climb)
                    || (fallback && !remote_climb)
                    || (!engaged && !fallback && elapsed_f >= AIR_ENGAGE_FRAMES && !remote_climb)
                {
                    self.mode = AirMode::Grounded;
                    return AirPlan {
                        action: AirAction::Landed,
                        entered_fallback: false,
                    };
                }
                let mut entered_fallback = false;
                if !engaged && !fallback && elapsed_f >= AIR_ENGAGE_FRAMES && remote_climb {
                    fallback = true;
                    entered_fallback = true;
                }
                self.mode = AirMode::Climb {
                    started_frame,
                    started_ms,
                    kind,
                    engaged,
                    fallback,
                };
                AirPlan {
                    action: if fallback {
                        AirAction::FallbackXyz
                    } else {
                        AirAction::TrackXyOnly
                    },
                    entered_fallback,
                }
            }
            AirMode::Fall {
                started_frame,
                started_ms,
                mut engaged,
                mut fallback,
            } => {
                let copy_fall = i.copy_falling || i.copy_in_air;
                let remote_fall = i.remote_flags & flags::IN_AIR != 0;
                if copy_fall {
                    engaged = true;
                }
                let elapsed_f = i.frame.saturating_sub(started_frame);
                let elapsed_ms = i.now_ms - started_ms;
                if elapsed_ms >= AIR_FALL_TIMEOUT_MS || (!remote_fall && !copy_fall) {
                    self.mode = AirMode::Grounded;
                    return AirPlan {
                        action: AirAction::Landed,
                        entered_fallback: false,
                    };
                }
                let mut entered_fallback = false;
                if !engaged && !fallback && elapsed_f >= AIR_ENGAGE_FRAMES && remote_fall {
                    fallback = true;
                    entered_fallback = true;
                }
                self.mode = AirMode::Fall {
                    started_frame,
                    started_ms,
                    engaged,
                    fallback,
                };
                AirPlan {
                    action: if fallback {
                        AirAction::FallbackXyz
                    } else {
                        AirAction::TrackXyOnly
                    },
                    entered_fallback,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Euphoria ragdoll edge & sustained retrigger state machine
// ---------------------------------------------------------------------------

/// Returns `true` if the copy should be knocked back into ragdoll while the
/// remote player is still ragdolling and the copy recovered too early.
#[inline]
pub fn should_retrigger_ragdoll(
    sender_ragdoll: bool,
    copy_ragdoll: Option<bool>,
    since_trigger_ms: Option<f64>,
) -> bool {
    sender_ragdoll
        && copy_ragdoll == Some(false)
        && since_trigger_ms.is_none_or(|t| t >= RAGDOLL_RETRIGGER_MS)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RagdollPlan {
    /// `Some((min_ms, max_ms))` when `GIVE_PED_NM_MESSAGE` should be invoked.
    pub trigger: Option<(i32, i32)>,
    /// `true` while ragdoll owns the copy and normal locomotion should hold.
    pub busy: bool,
    /// `true` on the rising edge when the copy was just knocked into ragdoll.
    pub fell_now: bool,
    /// `true` on the falling edge when the remote left ragdoll.
    pub ended: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RagdollTracker {
    remote_was_ragdoll: bool,
    last_trigger_ms: Option<f64>,
    busy_until_ms: f64,
}

impl RagdollTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn step(
        &mut self,
        remote_ragdoll: bool,
        copy_ragdoll: Option<bool>,
        can_trigger: bool,
        now_ms: f64,
    ) -> RagdollPlan {
        if remote_ragdoll && !self.remote_was_ragdoll {
            self.remote_was_ragdoll = true;
            self.busy_until_ms = now_ms + RAGDOLL_BUSY_INITIAL_MS;
            let trigger = if can_trigger && copy_ragdoll != Some(true) {
                self.last_trigger_ms = Some(now_ms);
                Some((RAGDOLL_INITIAL_MIN_MS, RAGDOLL_INITIAL_MAX_MS))
            } else {
                self.last_trigger_ms = None;
                None
            };
            return RagdollPlan {
                trigger,
                busy: true,
                fell_now: true,
                ended: false,
            };
        }
        if !remote_ragdoll && self.remote_was_ragdoll {
            self.remote_was_ragdoll = false;
            self.last_trigger_ms = None;
            self.busy_until_ms = 0.0;
            return RagdollPlan {
                trigger: None,
                busy: false,
                fell_now: false,
                ended: true,
            };
        }
        if remote_ragdoll {
            let since = self.last_trigger_ms.map(|t| now_ms - t);
            let trigger = if can_trigger && should_retrigger_ragdoll(true, copy_ragdoll, since) {
                self.last_trigger_ms = Some(now_ms);
                Some((RAGDOLL_SUSTAIN_MIN_MS, RAGDOLL_SUSTAIN_MAX_MS))
            } else {
                None
            };
            self.busy_until_ms = self.busy_until_ms.max(now_ms) + RAGDOLL_BUSY_EXTEND_MS;
            return RagdollPlan {
                trigger,
                busy: true,
                fell_now: false,
                ended: false,
            };
        }
        RagdollPlan {
            trigger: None,
            busy: now_ms < self.busy_until_ms,
            fell_now: false,
            ended: false,
        }
    }
}

// ---------------------------------------------------------------------------
// Per-puppet state bundle & game-thread execution helper
// ---------------------------------------------------------------------------

/// Per-puppet take-off queue, air tracker and Euphoria ragdoll state.
#[derive(Debug)]
pub struct PuppetAirState {
    pub queue: TakeoffQueue,
    pub tracker: AirTracker,
    pub ragdoll: RagdollTracker,
    frame: u64,
    started_at: Instant,
    last_tick: Option<Instant>,
}

impl Default for PuppetAirState {
    fn default() -> Self {
        Self::new()
    }
}

impl PuppetAirState {
    pub fn new() -> Self {
        Self {
            queue: TakeoffQueue::new(),
            tracker: AirTracker::default(),
            ragdoll: RagdollTracker::default(),
            frame: 0,
            started_at: Instant::now(),
            last_tick: None,
        }
    }

    /// The peer's session was replaced (same id joined again): its sequence
    /// numbers start over, so forget everything, the last seen sequence included.
    pub fn session_replaced(&mut self) {
        *self = Self::new();
    }

    /// Ingests unseen raw packets from `view.history` into the take-off queue.
    pub fn ingest_history(&mut self, history: &VecDeque<(PlayerState, Instant)>) {
        self.queue.ingest_history(history);
    }

    /// Resets active air/ragdoll mode (e.g. on vehicle entry, death or ped respawn)
    /// while preserving `queue`'s last ingested sequence number. Only take-offs
    /// playback has reached (`play_time_ms`) are dropped; later ones stay queued.
    pub fn reset_active(&mut self, play_time_ms: u32) {
        self.tracker.reset();
        self.ragdoll.reset();
        self.queue.drop_through(play_time_ms);
        self.last_tick = None;
    }

    #[inline]
    pub const fn is_active(&self) -> bool {
        self.tracker.is_active()
    }
}

/// Result of [`drive_air_and_ragdoll`] for `steer_on_foot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AirDriveOutcome {
    /// Ragdoll or active air/climb mode handled this tick; skip normal steering.
    Hold(&'static str),
    /// Normal on-foot steering (or snap/floor repair) should run.
    Continue,
}

/// Drives Euphoria ragdoll, queued Jump/Climb/Vault take-offs (with take-off
/// alignment), and mid-air XY-only follow for a puppet on foot.
#[allow(clippy::too_many_arguments)]
/// The positional fallback for an active climb, jump or fall: XYZ convergence
/// toward the sender, or back to normal movement when too far off.
#[allow(clippy::too_many_arguments)]
fn follow_by_position(
    m: &Mod,
    air: &mut PuppetAirState,
    ped: Guid,
    here: [f32; 3],
    target: [f32; 3],
    dt: f32,
    error: f32,
    air_snap: f32,
    tasked: &mut Option<(Instant, f32, f32)>,
) -> AirDriveOutcome {
    if error > air_snap {
        air.tracker.reset();
        return AirDriveOutcome::Continue;
    }
    if let Some(next_p) = air_fallback_xyz(here, target, dt) {
        let _ = world::set_coords_no_offset(
            m,
            ped,
            Vector3::new(next_p[0], next_p[1], next_p[2]),
        );
    }
    *tasked = None;
    AirDriveOutcome::Hold(air.tracker.doing_label())
}

/// A climb or jump task starts only from the take-off spot: when the copy had
/// to be moved there, the move must have succeeded.
pub fn takeoff_may_start(needed_align: bool, moved: Option<()>) -> bool {
    !needed_align || moved.is_some()
}

pub fn drive_air_and_ragdoll(
    m: &Mod,
    air: &mut PuppetAirState,
    ped: Guid,
    at: Vector3,
    s: &PlayerState,
    snap: f32,
    reacting: bool,
    swinging: bool,
    owner_bones: bool,
    steerable_age: bool,
    aiming: &mut Option<(Instant, Vector3, f32)>,
    tasked: &mut Option<(Instant, f32, f32)>,
    jumps: &mut u32,
) -> AirDriveOutcome {
    let now = Instant::now();
    air.frame = air.frame.wrapping_add(1);
    let now_ms = now.saturating_duration_since(air.started_at).as_secs_f64() * 1000.0;
    let dt = air.last_tick.replace(now).map_or(1.0 / 60.0, |prev| {
        now.saturating_duration_since(prev).as_secs_f32()
    });

    let here = [at.x, at.y, at.z];
    let error = dist_3d(here, s.pos);
    let down = s.flags & flags::RAGDOLL != 0;

    // 1. Euphoria ragdoll (rising edge + sustained retrigger if copy stands up early).
    //    Like `TASK_JUMP` / `TASK_CLIMB`, wait until the ped is past `FRESH` (`steerable_age`)
    //    before firing NM messages; while fresh, keep the "ragdolled" hold and let the
    //    retrigger fire once the ped becomes steerable.
    let copy_ragdoll = if down && !owner_bones && steerable_age {
        Some(world::is_ragdoll(m, ped))
    } else {
        None
    };
    let rag_plan = air.ragdoll.step(down, copy_ragdoll, steerable_age && !owner_bones, now_ms);
    if let Some((min_ms, max_ms)) = rag_plan.trigger {
        let _ = world::trigger_nm_ragdoll(m, ped, min_ms, max_ms);
    }
    if rag_plan.fell_now {
        air.tracker.reset();
        air.queue.drop_through(s.time);
        *aiming = None;
        *tasked = None;
    } else if rag_plan.ended {
        *tasked = None;
    }
    if (reacting || down || rag_plan.busy)
        && error <= snap * if down || rag_plan.busy { 2.0 } else { 1.0 }
    {
        *tasked = None;
        return AirDriveOutcome::Hold(if down || rag_plan.busy {
            "ragdolled"
        } else {
            "reacting"
        });
    }
    if swinging && error <= snap {
        *tasked = None;
        return AirDriveOutcome::Hold("swinging");
    }

    // 2. Queued Jump / Climb / Vault take-off and mid-air tracking.
    let takeoff = air.queue.take_ready(s.time);
    let air_snap = snap.max(10.0);
    let remote_air_interest = (s.flags & flags::IN_AIR != 0)
        && (s.flags & (flags::JUMPING | flags::CLIMBING | flags::VAULTING) == 0)
        && s.velocity[2].is_finite()
        && s.velocity[2] < PASSIVE_FALL_MIN_VZ_MPS;
    let need_air_read = air.tracker.is_active() || takeoff.is_some() || remote_air_interest;
    let (copy_jumping, copy_climbing, copy_falling, copy_in_air) = if need_air_read {
        (
            world::is_jumping(m, ped),
            world::is_climbing(m, ped) || world::is_vaulting(m, ped),
            world::is_falling(m, ped),
            world::is_in_air(m, ped),
        )
    } else {
        (false, false, false, false)
    };
    let can_task = takeoff.is_some() && steerable_age && world::can_take_task(m, ped);

    let plan = air.tracker.step(&AirInput {
        frame: air.frame,
        now_ms,
        enabled: true,
        on_foot: true,
        blocked: rag_plan.busy || reacting,
        takeoff: if rag_plan.fell_now { None } else { takeoff },
        remote_flags: s.flags,
        remote_vel_z: s.velocity[2],
        here,
        copy_jumping,
        copy_climbing_or_vaulting: copy_climbing,
        copy_falling,
        copy_in_air,
        can_task_jump: can_task,
        can_task_climb: can_task,
    });

    match plan.action {
        AirAction::TriggerClimb {
            align_pos,
            align_heading_deg,
            ..
        } => {
            let moved = world::set_coords_heading_no_offset(
                m,
                ped,
                Vector3::new(align_pos[0], align_pos[1], align_pos[2]),
                align_heading_deg,
            );
            if !takeoff_may_start(true, moved) {
                // Not at the take-off spot: no task; the copy keeps following the
                // climb or jump by position instead.
                *aiming = None;
                if !air.tracker.force_fallback() {
                    *tasked = None;
                    return AirDriveOutcome::Continue;
                }
                return follow_by_position(m, air, ped, here, s.pos, dt, error, air_snap, tasked);
            }
            if world::climb(m, ped) {
                *jumps += 1;
            }
            *aiming = None;
            *tasked = None;
            AirDriveOutcome::Hold(air.tracker.doing_label())
        }
        AirAction::TriggerJump {
            align_pos,
            align_heading_deg,
        } => {
            let needs_align = dist_3d(here, align_pos) > AIR_ALIGN_MIN_DIST_M;
            let moved = if needs_align {
                world::set_coords_heading_no_offset(
                    m,
                    ped,
                    Vector3::new(align_pos[0], align_pos[1], align_pos[2]),
                    align_heading_deg,
                )
            } else {
                Some(())
            };
            if !takeoff_may_start(needs_align, moved) {
                // Not at the take-off spot: no task; the copy keeps following the
                // climb or jump by position instead.
                *aiming = None;
                if !air.tracker.force_fallback() {
                    *tasked = None;
                    return AirDriveOutcome::Continue;
                }
                return follow_by_position(m, air, ped, here, s.pos, dt, error, air_snap, tasked);
            }
            if needs_align {
                if s.velocity[0].hypot(s.velocity[1]) >= JUMP_MOMENTUM_MIN_XY_MPS {
                    let _ = world::set_velocity(
                        m,
                        ped,
                        Vector3::new(s.velocity[0], s.velocity[1], 0.0),
                    );
                }
            }
            if world::jump(m, ped) {
                *jumps += 1;
            }
            *aiming = None;
            *tasked = None;
            AirDriveOutcome::Hold(air.tracker.doing_label())
        }
        AirAction::TrackXyOnly => {
            if error > air_snap {
                air.tracker.reset();
                return AirDriveOutcome::Continue;
            }
            if let Some(next_p) = air_xy_follow(here, s.pos, dt) {
                let _ = world::set_coords_no_offset(
                    m,
                    ped,
                    Vector3::new(next_p[0], next_p[1], next_p[2]),
                );
            }
            *tasked = None;
            AirDriveOutcome::Hold(air.tracker.doing_label())
        }
        AirAction::FallbackXyz => {
            follow_by_position(m, air, ped, here, s.pos, dt, error, air_snap, tasked)
        }
        AirAction::Landed => {
            *tasked = None;
            AirDriveOutcome::Continue
        }
        AirAction::None => AirDriveOutcome::Continue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn foot(
        seq: u32,
        time: u32,
        pos: [f32; 3],
        heading: f32,
        vel: [f32; 3],
        f: u16,
    ) -> PlayerState {
        PlayerState {
            seq,
            time,
            pos,
            heading,
            velocity: vel,
            flags: f,
            ..PlayerState::default()
        }
    }

    #[test]
    fn standing_jump_fallback_detects_in_air_upward_velocity_only_on_foot() {
        assert!(!is_upward_air_jump(true, flags::IN_AIR, false, 1.2));
        assert!(is_upward_air_jump(true, flags::IN_AIR, false, 1.21));
        assert!(!is_upward_air_jump(true, flags::IN_AIR, false, f32::NAN));
        assert!(!is_upward_air_jump(true, 0, false, 3.0));
        assert!(!is_upward_air_jump(false, flags::IN_AIR, false, 3.0));
        assert!(!is_upward_air_jump(true, flags::IN_AIR, true, 3.0));
        for bad in [
            flags::CLIMBING,
            flags::VAULTING,
            flags::RAGDOLL,
            flags::DEAD,
            flags::IN_VEHICLE,
        ] {
            assert!(!is_upward_air_jump(true, flags::IN_AIR | bad, false, 3.0));
        }

        let mut s = foot(1, 100, [0.0; 3], 45.0, [0.0, 0.0, 2.4], flags::IN_AIR);
        assert!(apply_standing_jump_fallback(&mut s, false));
        assert_ne!(s.flags & flags::JUMPING, 0);
        assert!(!apply_standing_jump_fallback(&mut s, false));
    }

    #[test]
    fn ragdoll_recovery_and_a_jump_in_one_batch_keep_the_later_jump() {
        // One batch: an old jump, the fall/recovery, then a new jump that playback
        // has not reached yet. History is read ahead, so all of it is queued now.
        let mut history = VecDeque::new();
        let now = Instant::now();
        for st in [
            foot(1, 100, [0.0; 3], 0.0, [0.0; 3], flags::WALKING),
            foot(2, 150, [0.5, 0.0, 0.1], 0.0, [1.0, 0.0, 3.0], flags::JUMPING | flags::IN_AIR),
            foot(3, 200, [1.0, 0.0, 0.0], 0.0, [0.0; 3], flags::WALKING),
            foot(4, 300, [2.0, 0.0, 0.1], 90.0, [1.0, 0.0, 3.0], flags::JUMPING | flags::IN_AIR),
        ] {
            history.push_back((st, now));
        }
        let mut air = PuppetAirState::new();
        air.ingest_history(&history);
        assert_eq!(air.queue.len(), 2);

        // The copy falls (or is reset) while playback is at 160 ms: the jump at
        // 150 ms is spent, the one at 300 ms is kept.
        air.reset_active(160);
        assert_eq!(air.queue.len(), 1);
        // Its sequence numbers are used, so ingesting again adds nothing back.
        air.ingest_history(&history);
        assert_eq!(air.queue.len(), 1);
        let ev = air.queue.take_ready(300).expect("later jump still plays");
        assert_eq!(ev.time_ms, 300);
        assert_eq!(ev.kind, TakeoffKind::Jump);
    }

    #[test]
    fn drop_through_keeps_only_events_ahead_of_playback_across_wrap() {
        let mut q = TakeoffQueue::new();
        let mk = |t: u32| TakeoffEvent { kind: TakeoffKind::Jump, pos: [0.0; 3], heading_deg: 0.0, time_ms: t };
        for t in [u32::MAX - 10, u32::MAX, 5, 20] {
            q.queue.push_back(mk(t));
        }
        q.drop_through(5);
        assert_eq!(q.queue.iter().map(|e| e.time_ms).collect::<Vec<_>>(), vec![20]);
    }

    #[test]
    fn a_restart_the_view_accepted_after_late_old_motion_still_jumps() {
        let t0 = Instant::now();
        let mut air = PuppetAirState::new();
        air.session_replaced();
        // After Joined a late frame from the old session (sequence 900) arrives
        // first, and the view takes it.
        let mut history: VecDeque<(PlayerState, Instant)> =
            [(foot(900, 9_000, [0.0; 3], 0.0, [0.0; 3], flags::WALKING), t0)].into_iter().collect();
        air.ingest_history(&history);
        assert!(air.queue.is_empty());
        // The new session's frames are refused by the view until its quiet-gap
        // rule restarts the order a second later; then they land in history.
        let gap = Duration::from_millis(1_100);
        history.push_back((foot(1, 100, [0.0; 3], 0.0, [0.0; 3], flags::WALKING), t0 + gap));
        history.push_back((
            foot(2, 150, [0.3, 0.0, 0.1], 0.0, [1.0, 0.0, 3.0], flags::JUMPING | flags::IN_AIR),
            t0 + gap + Duration::from_millis(50),
        ));
        air.ingest_history(&history);
        assert_eq!(air.queue.take_ready(150).map(|e| e.kind), Some(TakeoffKind::Jump));
        // Reading the same history again adds nothing.
        air.ingest_history(&history);
        assert!(air.queue.is_empty());
    }

    #[test]
    fn a_same_id_reload_starts_take_offs_over() {
        let now = Instant::now();
        let batch = |seqs: [u32; 2], t: u32| -> VecDeque<(PlayerState, Instant)> {
            [
                (foot(seqs[0], t, [0.0; 3], 0.0, [0.0; 3], flags::WALKING), now),
                (foot(seqs[1], t + 50, [0.3, 0.0, 0.1], 0.0, [1.0, 0.0, 3.0], flags::JUMPING | flags::IN_AIR), now),
            ]
            .into_iter()
            .collect()
        };
        let mut air = PuppetAirState::new();
        air.ingest_history(&batch([900, 901], 10_000));
        assert_eq!(air.queue.take_ready(10_050).map(|e| e.time_ms), Some(10_050));

        // The player reloads and joins again under the same id: sequence numbers
        // start over. Without a reset the new jump would be refused as old.
        let reload = batch([1, 2], 100);
        let mut stale = PuppetAirState::new();
        stale.ingest_history(&batch([900, 901], 10_000));
        stale.ingest_history(&reload);
        assert_eq!(stale.queue.len(), 1, "the old watermark refuses the new session's jump");

        air.session_replaced();
        air.ingest_history(&reload);
        assert_eq!(air.queue.take_ready(150).map(|e| e.kind), Some(TakeoffKind::Jump));
    }

    #[test]
    fn failed_alignment_starts_no_task_but_still_follows_the_jump() {
        let jump_ev = TakeoffEvent {
            kind: TakeoffKind::Jump,
            pos: [1.0, 0.0, 0.0],
            heading_deg: 0.0,
            time_ms: 100,
        };
        let input = |frame: u64, takeoff: Option<TakeoffEvent>| AirInput {
            frame,
            now_ms: 100.0 + frame as f64 * 16.0,
            enabled: true,
            on_foot: true,
            blocked: false,
            takeoff,
            remote_flags: flags::JUMPING | flags::IN_AIR,
            remote_vel_z: 3.0,
            here: [0.5, 0.0, 0.0],
            copy_jumping: false,
            copy_climbing_or_vaulting: false,
            copy_falling: false,
            copy_in_air: false,
            can_task_jump: true,
            can_task_climb: true,
        };
        let mut tr = AirTracker::default();
        assert!(!tr.force_fallback(), "nothing to fall back from while grounded");
        let p = tr.step(&input(1, Some(jump_ev)));
        assert!(matches!(p.action, AirAction::TriggerJump { .. }));
        // The move to the take-off spot failed: no task, but the jump stays tracked
        // and is followed by position on the next frames.
        assert!(!takeoff_may_start(true, None));
        assert!(tr.force_fallback());
        assert!(tr.is_active());
        let p = tr.step(&input(2, None));
        assert_eq!(p.action, AirAction::FallbackXyz);
        assert!(air_fallback_xyz([0.5, 0.0, 0.0], [1.0, 0.0, 0.5], 1.0 / 60.0).is_some());
    }

    #[test]
    fn a_take_off_task_starts_only_from_the_take_off_spot() {
        assert!(takeoff_may_start(false, None));
        assert!(takeoff_may_start(true, Some(())));
        assert!(!takeoff_may_start(true, None));
    }

    #[test]
    fn edge_detection_handles_jump_climb_vault_and_rage_shared_task_quirk() {
        let ground = foot(1, 100, [1.0, 2.0, 3.0], 90.0, [0.0; 3], flags::WALKING);
        let jump = foot(
            2,
            150,
            [1.5, 2.0, 3.1],
            95.0,
            [1.0, 0.0, 3.5],
            flags::JUMPING | flags::IN_AIR,
        );
        let jump2 = foot(
            3,
            200,
            [2.0, 2.0, 3.5],
            95.0,
            [1.0, 0.0, 1.0],
            flags::JUMPING | flags::IN_AIR,
        );
        let climb = foot(
            4,
            250,
            [2.2, 2.0, 3.6],
            180.0,
            [0.0, 0.0, 1.5],
            flags::CLIMBING,
        );
        let vault = foot(
            5,
            300,
            [3.0, 2.0, 3.2],
            270.0,
            [2.0, 0.0, 1.0],
            flags::VAULTING,
        );

        // Rising edge jump captures take-off pose & heading; sustained jump does not re-fire.
        let ev = detect_takeoff(&ground, &jump).unwrap();
        assert_eq!(
            ev,
            TakeoffEvent {
                kind: TakeoffKind::Jump,
                pos: [1.5, 2.0, 3.1],
                heading_deg: 95.0,
                time_ms: 150
            }
        );
        assert_eq!(detect_takeoff(&jump, &jump2), None);

        // Jump -> Climb fires Climb (parkour ledge grab).
        let ev_climb = detect_takeoff(&jump2, &climb).unwrap();
        assert_eq!(ev_climb.kind, TakeoffKind::Climb);
        assert_eq!(ev_climb.pos, [2.2, 2.0, 3.6]);
        assert_eq!(ev_climb.heading_deg, 180.0);

        // Climb -> Jump does NOT fire a spurious Jump (CTaskJump shared across both).
        assert_eq!(detect_takeoff(&climb, &jump), None);
        // Vault -> Jump likewise suppressed.
        assert_eq!(detect_takeoff(&vault, &jump), None);

        // Ground -> Vault fires Vault.
        let ev_vault = detect_takeoff(&ground, &vault).unwrap();
        assert_eq!(ev_vault.kind, TakeoffKind::Vault);

        // Receiver-side standing-jump fallback (IN_AIR + vz > 1.2 without JUMPING bit).
        let hop = foot(
            6,
            350,
            [4.0, 5.0, 6.0],
            12.0,
            [0.0, 0.0, 1.8],
            flags::IN_AIR,
        );
        let hop_ev = detect_takeoff(&ground, &hop).unwrap();
        assert_eq!(hop_ev.kind, TakeoffKind::Jump);
        // Sustained upward air does not double-fire.
        let hop2 = foot(
            7,
            400,
            [4.0, 5.0, 6.2],
            12.0,
            [0.0, 0.0, 1.5],
            flags::IN_AIR,
        );
        assert_eq!(detect_takeoff(&hop, &hop2), None);

        // Ragdoll / dead / in-vehicle never emit take-offs.
        let rag_jump = foot(
            8,
            450,
            [0.0; 3],
            0.0,
            [0.0, 0.0, 3.0],
            flags::JUMPING | flags::RAGDOLL,
        );
        assert_eq!(detect_takeoff(&ground, &rag_jump), None);
        let dead_climb = foot(
            9,
            450,
            [0.0; 3],
            0.0,
            [0.0; 3],
            flags::CLIMBING | flags::DEAD,
        );
        assert_eq!(detect_takeoff(&ground, &dead_climb), None);
        let veh_jump = PlayerState {
            vehicle: 42,
            flags: flags::IN_VEHICLE | flags::JUMPING,
            ..ground
        };
        assert_eq!(detect_takeoff(&ground, &veh_jump), None);
    }

    #[derive(Default)]
    struct FakeReads {
        has_player: bool,
        in_any_vehicle: Option<bool>,
        jumping: bool,
        climbing: bool,
        vaulting: bool,
        in_air: bool,
        ragdoll: bool,
        velocity: [f32; 3],
        swimming: bool,
        asked_ragdoll: bool,
        asked_velocity: bool,
        asked_swimming: bool,
    }

    impl FakeReads {
        fn on_foot() -> Self {
            Self {
                has_player: true,
                in_any_vehicle: Some(false),
                ..Self::default()
            }
        }
    }

    impl LocalTakeoffReads for FakeReads {
        fn has_player(&mut self) -> bool {
            self.has_player
        }
        fn in_any_vehicle(&mut self) -> Option<bool> {
            self.in_any_vehicle
        }
        fn jumping(&mut self) -> bool {
            self.jumping
        }
        fn climbing(&mut self) -> bool {
            self.climbing
        }
        fn vaulting(&mut self) -> bool {
            self.vaulting
        }
        fn in_air(&mut self) -> bool {
            self.in_air
        }
        fn ragdoll(&mut self) -> bool {
            self.asked_ragdoll = true;
            self.ragdoll
        }
        fn velocity(&mut self) -> [f32; 3] {
            self.asked_velocity = true;
            self.velocity
        }
        fn swimming(&mut self) -> bool {
            self.asked_swimming = true;
            self.swimming
        }
    }

    #[test]
    fn local_takeoff_probe_constructs_flags_for_detect_takeoff() {
        let ground = foot(1, 100, [0.0; 3], 0.0, [1.0, 0.0, 0.0], flags::WALKING);
        let climbing = foot(2, 150, [0.0; 3], 0.0, [0.0; 3], flags::CLIMBING);
        let vaulting = foot(3, 150, [0.0; 3], 0.0, [0.0; 3], flags::VAULTING);

        // Grounded or ragdolled peds produce no probe.
        assert_eq!(
            build_local_takeoff_probe(false, false, false, false, false, [0.0; 3], false),
            None
        );
        assert_eq!(
            build_local_takeoff_probe(true, false, false, true, true, [0.0, 0.0, 3.0], false),
            None
        );

        // Jump probe sets JUMPING | IN_AIR and fires Jump from ground, suppressed from Climb/Vault.
        let p_jump =
            build_local_takeoff_probe(true, false, false, false, false, [0.0; 3], false).unwrap();
        assert_eq!(p_jump.flags, flags::JUMPING | flags::IN_AIR);
        assert_eq!(detect_takeoff(&ground, &p_jump).unwrap().kind, TakeoffKind::Jump);
        assert_eq!(detect_takeoff(&climbing, &p_jump), None);
        assert_eq!(detect_takeoff(&vaulting, &p_jump), None);

        // Climb & Vault probes fire Climb / Vault respectively.
        let p_climb =
            build_local_takeoff_probe(false, true, false, false, false, [0.0; 3], false).unwrap();
        assert_eq!(p_climb.flags, flags::CLIMBING);
        assert_eq!(detect_takeoff(&p_jump, &p_climb).unwrap().kind, TakeoffKind::Climb);

        let p_vault =
            build_local_takeoff_probe(false, false, true, false, false, [0.0; 3], false).unwrap();
        assert_eq!(p_vault.flags, flags::VAULTING);
        assert_eq!(detect_takeoff(&ground, &p_vault).unwrap().kind, TakeoffKind::Vault);

        // Standing-jump velocity fallback promotes JUMPING | IN_AIR unless swimming.
        let p_hop =
            build_local_takeoff_probe(false, false, false, true, false, [0.0, 0.0, 2.0], false)
                .unwrap();
        assert_eq!(p_hop.flags, flags::JUMPING | flags::IN_AIR);
        assert_eq!(detect_takeoff(&ground, &p_hop).unwrap().kind, TakeoffKind::Jump);

        assert_eq!(
            build_local_takeoff_probe(false, false, false, true, false, [0.0, 0.0, 2.0], true),
            None
        );

        // Passive fall / below-threshold upward air does not fire a take-off.
        let p_fall =
            build_local_takeoff_probe(false, false, false, true, false, [0.0, 0.0, -2.0], false)
                .unwrap();
        assert_eq!(p_fall.flags, flags::IN_AIR);
        assert_eq!(detect_takeoff(&ground, &p_fall), None);
    }

    #[test]
    fn probe_local_takeoff_bypass_drives_sender_throttle_and_short_circuits() {
        let mut gate = SenderThrottle::new(Duration::from_millis(50));
        let t0 = Instant::now();
        let walk1 = foot(1, 100, [0.0; 3], 0.0, [1.0, 0.0, 0.0], flags::WALKING);

        // Before the first send, the interval is due and the bypass probe stays false.
        assert!(gate.interval_due(t0));
        let mut initial_reads = FakeReads {
            jumping: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut initial_reads
        ));
        gate.mark_sent(t0, walk1, false);

        // Grounded tick 10 ms later: throttled and skips ragdoll/velocity/swimming reads.
        let t10 = t0 + Duration::from_millis(10);
        assert!(!gate.interval_due(t10));
        let mut grounded = FakeReads::on_foot();
        assert!(!eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut grounded
        ));
        assert!(!grounded.asked_ragdoll && !grounded.asked_velocity && !grounded.asked_swimming);

        // Dead, missing player, in-vehicle, or unknown-vehicle never bypass.
        let mut dead_jump = FakeReads {
            jumping: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(gate.last_state(), true, &mut dead_jump));
        let mut no_ped = FakeReads {
            has_player: false,
            jumping: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(gate.last_state(), false, &mut no_ped));
        for veh in [Some(true), None] {
            let mut in_car = FakeReads {
                in_any_vehicle: veh,
                jumping: true,
                ..FakeReads::on_foot()
            };
            assert!(!eval_local_takeoff_bypass(gate.last_state(), false, &mut in_car));
            assert!(!in_car.asked_ragdoll && !in_car.asked_velocity);
        }

        // Ragdolled ped never bypasses even if jumping/in_air read true.
        let mut rag = FakeReads {
            jumping: true,
            in_air: true,
            ragdoll: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(gate.last_state(), false, &mut rag));
        assert!(rag.asked_ragdoll && !rag.asked_velocity && !rag.asked_swimming);

        // Jump rising edge 10 ms later bypasses the 50 ms throttle without reading velocity.
        let mut jump_reads = FakeReads {
            jumping: true,
            in_air: true,
            ..FakeReads::on_foot()
        };
        assert!(eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut jump_reads
        ));
        assert!(!jump_reads.asked_velocity && !jump_reads.asked_swimming);
        let jump_sent = foot(
            2,
            110,
            [0.1, 0.0, 0.0],
            30.0,
            [1.0, 0.0, 3.0],
            flags::JUMPING | flags::IN_AIR,
        );
        gate.mark_sent(t10, jump_sent, true);

        // Sustained jump 10 ms later is throttled again.
        let t20 = t0 + Duration::from_millis(20);
        assert!(!gate.interval_due(t20));
        let mut jump_still = FakeReads {
            jumping: true,
            in_air: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut jump_still
        ));

        // Climb rising edge from jump bypasses immediately; Climb -> Jump is then suppressed.
        let t25 = t0 + Duration::from_millis(25);
        let mut climb_reads = FakeReads {
            climbing: true,
            ..FakeReads::on_foot()
        };
        assert!(eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut climb_reads
        ));
        let climb_sent = foot(
            3,
            125,
            [0.3, 0.0, 0.5],
            30.0,
            [0.0, 0.0, 1.5],
            flags::CLIMBING,
        );
        gate.mark_sent(t25, climb_sent, true);

        let mut climb_to_jump = FakeReads {
            jumping: true,
            in_air: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut climb_to_jump
        ));

        // Bypass anchored `last_at` at t25, so 49 ms later is not due and 50 ms later is due.
        assert!(!gate.interval_due(t25 + Duration::from_millis(49)));
        assert!(gate.interval_due(t25 + Duration::from_millis(50)));
        gate.mark_sent(t25 + Duration::from_millis(50), walk1, false);

        // Standing-jump fallback path: low vz skips swimming check; swimming suppresses; dry hop bypasses.
        let mut slow_air = FakeReads {
            in_air: true,
            velocity: [0.0, 0.0, 0.8],
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut slow_air
        ));
        assert!(slow_air.asked_velocity && !slow_air.asked_swimming);

        let mut swim_air = FakeReads {
            in_air: true,
            velocity: [0.0, 0.0, 2.0],
            swimming: true,
            ..FakeReads::on_foot()
        };
        assert!(!eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut swim_air
        ));
        assert!(swim_air.asked_velocity && swim_air.asked_swimming);

        let mut standing_hop = FakeReads {
            in_air: true,
            velocity: [0.0, 0.0, 2.0],
            swimming: false,
            ..FakeReads::on_foot()
        };
        assert!(eval_local_takeoff_bypass(
            gate.last_state(),
            false,
            &mut standing_hop
        ));
        assert!(standing_hop.asked_velocity && standing_hop.asked_swimming);
    }

    #[test]
    fn takeoff_queue_preserves_one_packet_pulses_parkour_order_bounds_and_expiry() {
        let mut q = TakeoffQueue::new();
        let s0 = foot(1, 1000, [0.0, 0.0, 0.0], 0.0, [0.0; 3], flags::WALKING);
        let s1 = foot(
            2,
            1050,
            [0.5, 0.0, 0.0],
            45.0,
            [1.0, 0.0, 3.0],
            flags::JUMPING | flags::IN_AIR,
        );
        let s2 = foot(
            3,
            1100,
            [1.0, 0.0, 0.2],
            45.0,
            [1.0, 0.0, 0.0],
            flags::WALKING,
        );
        let s3 = foot(
            4,
            1200,
            [1.5, 0.0, 0.2],
            90.0,
            [0.0, 0.0, 1.5],
            flags::CLIMBING,
        );

        assert!(q.push_state(s0).is_none());
        assert_eq!(q.push_state(s1).unwrap().kind, TakeoffKind::Jump);
        // Duplicate seq ignored.
        assert!(q.push_state(s1).is_none());
        assert!(q.push_state(s2).is_none());
        assert_eq!(q.push_state(s3).unwrap().kind, TakeoffKind::Climb);
        assert_eq!(q.len(), 2);

        // Before playback reaches 1050, nothing pops.
        assert_eq!(q.take_ready(1020), None);
        // Playback jumps straight to 1100 (past the 1-packet jump at 1050): jump is STILL delivered!
        let ev1 = q.take_ready(1100).unwrap();
        assert_eq!(ev1.kind, TakeoffKind::Jump);
        assert_eq!(ev1.pos, [0.5, 0.0, 0.0]);
        assert_eq!(ev1.heading_deg, 45.0);
        // Never double-fires on the next frame at the same playback time.
        assert_eq!(q.take_ready(1100), None);

        // Climb stays queued until playback reaches 1200.
        assert_eq!(q.take_ready(1180), None);
        let ev2 = q.take_ready(1200).unwrap();
        assert_eq!(ev2.kind, TakeoffKind::Climb);
        assert!(q.is_empty());

        // Expired event (> 500 ms past) is pruned without firing.
        let s4 = foot(5, 1300, [1.6, 0.0, 0.2], 0.0, [0.0; 3], flags::WALKING);
        let s5 = foot(6, 1350, [1.7, 0.0, 0.2], 0.0, [0.0; 3], flags::VAULTING);
        q.push_state(s4);
        q.push_state(s5);
        assert_eq!(q.take_ready(1350 + TAKEOFF_EXPIRE_MS + 1), None);
        assert!(q.is_empty());

        // Teleport discontinuity clears stale queued take-offs.
        let s6 = foot(7, 2000, [1.8, 0.0, 0.2], 0.0, [0.0; 3], flags::WALKING);
        let s7 = foot(
            8,
            2050,
            [2.0, 0.0, 0.2],
            0.0,
            [0.0, 0.0, 3.0],
            flags::JUMPING,
        );
        let tp = foot(9, 2100, [500.0, 500.0, 10.0], 0.0, [0.0; 3], flags::WALKING);
        q.push_state(s6);
        q.push_state(s7);
        assert_eq!(q.len(), 1);
        q.push_state(tp);
        assert!(q.is_empty());

        // Capacity stays bounded at TAKEOFF_HISTORY.
        let mut seq = 100u32;
        let mut t = 3000u32;
        for _ in 0..20 {
            q.push_state(foot(
                seq,
                t,
                [500.0, 500.0, 10.0],
                0.0,
                [0.0; 3],
                flags::WALKING,
            ));
            seq += 1;
            t += 20;
            q.push_state(foot(
                seq,
                t,
                [500.1, 500.0, 10.0],
                0.0,
                [0.0, 0.0, 3.0],
                flags::JUMPING,
            ));
            seq += 1;
            t += 20;
        }
        assert_eq!(q.len(), TAKEOFF_HISTORY);
    }

    #[test]
    fn air_tracker_aligns_monitors_falls_back_and_lands_cleanly() {
        let mut tr = AirTracker::default();
        let jump_ev = TakeoffEvent {
            kind: TakeoffKind::Jump,
            pos: [10.5, 20.0, 5.0],
            heading_deg: 120.0,
            time_ms: 1000,
        };
        let p = tr.step(&AirInput {
            frame: 1,
            now_ms: 1000.0,
            enabled: true,
            on_foot: true,
            blocked: false,
            takeoff: Some(jump_ev),
            remote_flags: flags::JUMPING | flags::IN_AIR,
            remote_vel_z: 3.0,
            here: [10.0, 20.0, 5.0],
            copy_jumping: false,
            copy_climbing_or_vaulting: false,
            copy_falling: false,
            copy_in_air: false,
            can_task_jump: true,
            can_task_climb: true,
        });
        assert_eq!(
            p.action,
            AirAction::TriggerJump {
                align_pos: [10.5, 20.0, 5.0],
                align_heading_deg: 120.0
            }
        );

        // Next frame: copy engages jump -> TrackXyOnly.
        let p = tr.step(&AirInput {
            frame: 2,
            now_ms: 1016.0,
            enabled: true,
            on_foot: true,
            blocked: false,
            takeoff: None,
            remote_flags: flags::JUMPING | flags::IN_AIR,
            remote_vel_z: 2.0,
            here: [10.5, 20.0, 5.4],
            copy_jumping: true,
            copy_climbing_or_vaulting: false,
            copy_falling: false,
            copy_in_air: true,
            can_task_jump: false,
            can_task_climb: false,
        });
        assert_eq!(p.action, AirAction::TrackXyOnly);

        // Climb interrupts active Jump when within trigger radius.
        let climb_ev = TakeoffEvent {
            kind: TakeoffKind::Climb,
            pos: [11.0, 20.0, 5.8],
            heading_deg: 90.0,
            time_ms: 1050,
        };
        let p = tr.step(&AirInput {
            frame: 3,
            now_ms: 1050.0,
            enabled: true,
            on_foot: true,
            blocked: false,
            takeoff: Some(climb_ev),
            remote_flags: flags::CLIMBING,
            remote_vel_z: 1.0,
            here: [10.8, 20.0, 5.6],
            copy_jumping: true,
            copy_climbing_or_vaulting: false,
            copy_falling: false,
            copy_in_air: true,
            can_task_jump: true,
            can_task_climb: true,
        });
        assert_eq!(
            p.action,
            AirAction::TriggerClimb {
                align_pos: [11.0, 20.0, 5.8],
                align_heading_deg: 90.0,
                kind: TakeoffKind::Climb,
            }
        );

        // If climb never engages after AIR_ENGAGE_FRAMES while remote still climbing -> FallbackXyz.
        let p = tr.step(&AirInput {
            frame: 3 + AIR_ENGAGE_FRAMES,
            now_ms: 1250.0,
            enabled: true,
            on_foot: true,
            blocked: false,
            takeoff: None,
            remote_flags: flags::CLIMBING,
            remote_vel_z: 0.5,
            here: [11.0, 20.0, 5.8],
            copy_jumping: false,
            copy_climbing_or_vaulting: false,
            copy_falling: false,
            copy_in_air: false,
            can_task_jump: false,
            can_task_climb: false,
        });
        assert_eq!(p.action, AirAction::FallbackXyz);
        assert!(p.entered_fallback);

        // Once remote lands, transitions cleanly to Landed.
        let p = tr.step(&AirInput {
            frame: 4 + AIR_ENGAGE_FRAMES,
            now_ms: 1270.0,
            enabled: true,
            on_foot: true,
            blocked: false,
            takeoff: None,
            remote_flags: flags::WALKING,
            remote_vel_z: 0.0,
            here: [11.0, 20.0, 6.5],
            copy_jumping: false,
            copy_climbing_or_vaulting: false,
            copy_falling: false,
            copy_in_air: false,
            can_task_jump: false,
            can_task_climb: false,
        });
        assert_eq!(p.action, AirAction::Landed);
        assert!(!tr.is_active());
    }

    #[test]
    fn mid_air_xy_follow_never_modifies_z_and_respects_deadband() {
        assert_eq!(
            air_xy_follow([0.0, 0.0, 10.0], [0.5, 0.5, 14.0], 1.0 / 60.0),
            None
        );
        let next = air_xy_follow([0.0, 0.0, 10.0], [2.0, 0.0, 14.0], 1.0 / 60.0).unwrap();
        assert!((next[0] - 0.3).abs() < 1e-4);
        assert!((next[1] - 0.0).abs() < 1e-4);
        assert_eq!(next[2], 10.0, "XY follow must never fight the jump's Z arc");

        let fb = air_fallback_xyz([0.0, 0.0, 10.0], [2.0, 0.0, 14.0], 1.0 / 60.0).unwrap();
        assert!(fb[0] > 0.0 && fb[2] > 10.0);
    }

    #[test]
    fn existing_fall_or_owner_bones_prevent_second_onset() {
        let mut r = RagdollTracker::default();
        assert_eq!(r.step(true, Some(true), true, 1.).trigger, None);
        let mut r = RagdollTracker::default();
        assert_eq!(r.step(true, None, false, 1.).trigger, None);
        assert_eq!(r.step(true, Some(false), false, 2000.).trigger, None);
    }

    #[test]
    fn ragdoll_tracker_triggers_on_edge_and_retriggers_on_early_recovery() {
        let mut r = RagdollTracker::default();
        let p0 = r.step(false, None, true, 100.0);
        assert_eq!(
            p0,
            RagdollPlan {
                trigger: None,
                busy: false,
                fell_now: false,
                ended: false
            }
        );

        // Rising edge fires initial Euphoria relax message (1500..4000 ms).
        let p1 = r.step(true, None, true, 200.0);
        assert_eq!(
            p1.trigger,
            Some((RAGDOLL_INITIAL_MIN_MS, RAGDOLL_INITIAL_MAX_MS))
        );
        assert!(p1.fell_now && p1.busy);

        // Copy still ragdolled: no retrigger.
        let p2 = r.step(true, Some(true), true, 1500.0);
        assert_eq!(p2.trigger, None);
        assert!(p2.busy);

        // Copy recovered too early, before RAGDOLL_RETRIGGER_MS: suppressed.
        let p3 = r.step(true, Some(false), true, 1000.0);
        assert_eq!(p3.trigger, None);

        // Copy recovered after RAGDOLL_RETRIGGER_MS while remote still down: retrigger.
        let p4 = r.step(true, Some(false), true, 1500.0);
        assert_eq!(
            p4.trigger,
            Some((RAGDOLL_SUSTAIN_MIN_MS, RAGDOLL_SUSTAIN_MAX_MS))
        );

        // Falling edge clears busy immediately.
        let p5 = r.step(false, None, true, 1600.0);
        assert!(p5.ended && !p5.busy);

        // Fresh ped (respawned while sender is still ragdolled): holds "ragdolled" without
        // firing NM until steerable, then lets the retrigger fire immediately once steerable.
        let mut fresh = RagdollTracker::default();
        let f0 = fresh.step(true, None, false, 0.0);
        assert_eq!(f0.trigger, None);
        assert!(f0.fell_now && f0.busy);

        let f1 = fresh.step(true, None, false, 500.0);
        assert_eq!(f1.trigger, None);
        assert!(f1.busy);

        let f2 = fresh.step(true, Some(false), true, 1000.0);
        assert_eq!(
            f2.trigger,
            Some((RAGDOLL_SUSTAIN_MIN_MS, RAGDOLL_SUSTAIN_MAX_MS))
        );
        assert!(f2.busy);

        // Does not retrigger again before RAGDOLL_RETRIGGER_MS.
        let f3 = fresh.step(true, Some(false), true, 1500.0);
        assert_eq!(f3.trigger, None);

        // If sender recovers before the fresh ped becomes steerable, never fires NM.
        let mut short_fresh = RagdollTracker::default();
        assert_eq!(short_fresh.step(true, None, false, 0.0).trigger, None);
        let sf_end = short_fresh.step(false, None, false, 400.0);
        assert!(sf_end.ended && !sf_end.busy && sf_end.trigger.is_none());

        // NmRagdollParams byte layout check.
        let params = NmRagdollParams::relax(HASH_NM_RELAX_TASK, 1500, 4000);
        assert_eq!(&params.0[0..4], &HASH_NM_RELAX_TASK.to_le_bytes());
        assert_eq!(&params.0[4..8], &1500i32.to_le_bytes());
        assert_eq!(&params.0[8..12], &4000i32.to_le_bytes());
        assert!(params.0[12..].iter().all(|&b| b == 0));
    }
}
