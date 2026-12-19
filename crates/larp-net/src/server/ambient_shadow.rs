//! Shadow-mode spatial cell lease observer backed by [`crate::ambient_registry`].
//!
//! Tracks who *would* hold each 128 m map cell per zone and classifies every
//! accepted ambient birth (ped, parked car, street vehicle) and death without
//! rejecting, delaying or altering any network message.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use crate::ambient_registry::{Cell, Id, Kind, Registry};

/// Horizontal radius (m) around an eligible player within which unclaimed 128 m
/// cells are candidates for leasing (2 cell widths).
///
/// Covers a client's 200 m ambient scan radius (`world::local_population_owner`)
/// with margin and matches `PED_FAR` (280 m) toward cell corners, while staying
/// well inside the server's 400 m entity relevance radius (`RELEVANT`) so a
/// player does not hold leases beyond where their game can populate.
pub const CLAIM_RADIUS: f32 = 256.0;

/// Horizontal radius (m) beyond which a held cell is released (3 cell widths).
///
/// `CLAIM_RADIUS + 128 m` gives one full cell width of hysteresis (comparable
/// to the 100 m gap between `POPULATION_JOIN = 400 m` and
/// `POPULATION_LEAVE = 500 m`) so movement near a border does not churn leases,
/// while still releasing cells before they exit `RELEVANT` (400 m).
pub const RELEASE_RADIUS: f32 = 384.0;

/// Maximum cells one player may lease simultaneously.
///
/// A stationary player has 12-13 cells within `CLAIM_RADIUS` (256 m). Capping
/// at 16 fits the full claim footprint plus a small hysteresis buffer during
/// travel without letting a fast-moving player hoard a long trail of leases up
/// to `RELEASE_RADIUS`.
pub const MAX_CELLS_PER_PLAYER: usize = 16;

/// Continuous dwell time with a cell's centre inside `CLAIM_RADIUS` before a
/// player may claim that cell.
///
/// Because dwell is measured across the 512 m diameter of `CLAIM_RADIUS`
/// (256 m radius), a car driving at ~35 m/s stays within `CLAIM_RADIUS` of a
/// cell on its path for ~14-15 s and still claims cells ~150 m ahead, while
/// releasing them past `RELEASE_RADIUS` (384 m behind). That is desirable for
/// the shadow observer: blocking claims while driving would push every normal
/// driver's spawns into `births_unheld` and hide real coverage gaps, whereas an
/// occupied area is already protected by existing leases and travel
/// `lease_changes` accurately reflect cell turnover. The 3 s hold-off still
/// filters out brief edge grazes near the outer rim, teleports, zone switches,
/// and transient spawn blips.
pub const CLAIM_HOLDOFF: Duration = Duration::from_secs(3);

/// Lease lifetime refreshed on each 1 s `keep()` tick.
///
/// Tolerates transient scheduling jitter without churn while guaranteeing
/// automatic expiry if a peer stops refreshing without a clean release.
pub const LEASE_TTL: Duration = Duration::from_secs(10);

/// Maximum tracked ambient objects one player may have live under the server's
/// per-player limits: `MAX_PEDS_EACH` (96) + `MAX_PARKED_EACH` (96) +
/// `MAX_OBJECTS_EACH` (16, covering enrolled street cars) = 208.
pub(super) const MAX_AMBIENT_PER_PLAYER: usize =
    super::MAX_PEDS_EACH + super::MAX_PARKED_EACH + super::MAX_OBJECTS_EACH;

/// Upper bound on player slots used when sizing shadow registry caps so an
/// extreme `ServerOptions::max_players` cannot make shadow memory unbounded.
pub(super) const MAX_CAP_PLAYERS: usize = 256;

/// Global cap on active cell leases for a server with `max_players` slots.
///
/// Sized to `MAX_CELLS_PER_PLAYER` (16) per player, clamped to
/// `[1, MAX_CAP_PLAYERS]` players (1,024 for the default 64-player server, up
/// to 4,096 at 256 players).
pub(super) const fn lease_cap_for(max_players: usize) -> usize {
    let players = if max_players == 0 {
        1
    } else if max_players > MAX_CAP_PLAYERS {
        MAX_CAP_PLAYERS
    } else {
        max_players
    };
    players * MAX_CELLS_PER_PLAYER
}

/// Global cap on tracked ambient entities for a server with `max_players` slots.
///
/// Sized from the server's per-player limits (`MAX_PEDS_EACH` 96 +
/// `MAX_PARKED_EACH` 96 + `MAX_OBJECTS_EACH` 16 for enrolled street cars = 208
/// per player) times `max_players` (clamped to `[1, MAX_CAP_PLAYERS]`): 13,312
/// for the default 64-player server, up to 53,248 at 256 players. Kept separate
/// from the lease cap so entity tracking does not saturate on a busy server and
/// silently undercount deaths.
pub(super) const fn entity_cap_for(max_players: usize) -> usize {
    let players = if max_players == 0 {
        1
    } else if max_players > MAX_CAP_PLAYERS {
        MAX_CAP_PLAYERS
    } else {
        max_players
    };
    players * MAX_AMBIENT_PER_PLAYER
}

/// Cap on per-window cell creator entries so pathological churn stays bounded.
pub const MAX_WINDOW_CELLS: usize = 4096;

const CLAIM_HOLDOFF_MS: u64 = CLAIM_HOLDOFF.as_millis() as u64;
const LEASE_TTL_MS: u64 = LEASE_TTL.as_millis() as u64;

/// Snapshot of shadow-mode ambient lease and birth counters.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct AmbientShadowSnapshot {
    /// Currently held cells across all zones at snapshot time.
    pub(crate) cells_held: usize,
    /// Currently live ambient entities tracked in the shadow registry.
    pub(crate) entities: usize,
    /// Accepted ambient births in a cell held by the sharing player.
    pub(crate) births_holder: u64,
    /// Accepted ambient births in a cell held by a different player ("two creators").
    pub(crate) births_non_holder: u64,
    /// Accepted ambient births in a cell nobody currently holds.
    pub(crate) births_unheld: u64,
    /// Accepted ambient births that could not be tracked (e.g. entity cap reached),
    /// so their later deaths will not be counted.
    pub(crate) births_untracked: u64,
    /// Tracked ambient entity removals fed through the registry.
    pub(crate) deaths: u64,
    /// Lease transitions (claims, releases, expiries, disconnect/zone transfers).
    pub(crate) lease_changes: u64,
    /// Distinct cells in this 30 s window where >= 2 different players created ambient entities.
    pub(crate) multi_creator_cells: u64,
}

impl AmbientShadowSnapshot {
    pub(super) fn should_log(&self) -> bool {
        self.cells_held > 0
            || self.entities > 0
            || self.births_holder > 0
            || self.births_non_holder > 0
            || self.births_unheld > 0
            || self.births_untracked > 0
            || self.deaths > 0
            || self.lease_changes > 0
            || self.multi_creator_cells > 0
    }

    pub(super) fn format_line(&self, seconds: u64) -> String {
        format!(
            "ambient shadow: seconds={seconds} cells_held={} entities={} births_holder={} births_non_holder={} births_unheld={} births_untracked={} deaths={} lease_changes={} multi_creator_cells={}",
            self.cells_held,
            self.entities,
            self.births_holder,
            self.births_non_holder,
            self.births_unheld,
            self.births_untracked,
            self.deaths,
            self.lease_changes,
            self.multi_creator_cells,
        )
    }
}

#[derive(Default)]
struct ShadowWindow {
    births_holder: u64,
    births_non_holder: u64,
    births_unheld: u64,
    births_untracked: u64,
    deaths: u64,
    lease_changes: u64,
    multi_creator_cells: u64,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CellCreators {
    One(u32),
    Multiple,
}

/// Shadow observer owned by [`super::Hub`].
pub(super) struct AmbientShadow {
    started: Instant,
    registry: Registry,
    /// Live server `NetObject::id` -> shadow `ambient_registry::Id`.
    live_objects: HashMap<u32, Id>,
    /// Per-player dwell timestamps (`tick_ms`) for cells currently within `CLAIM_RADIUS`.
    pending: HashMap<u32, BTreeMap<Cell, u64>>,
    /// Per-30 s window creator attribution per cell for `multi_creator_cells`.
    window_creators: BTreeMap<Cell, CellCreators>,
    window: ShadowWindow,
}

impl AmbientShadow {
    pub(super) fn new(boot: u64, started: Instant, max_players: usize) -> Self {
        Self::with_caps(
            boot,
            started,
            lease_cap_for(max_players),
            entity_cap_for(max_players),
        )
    }

    fn with_caps(boot: u64, started: Instant, lease_cap: usize, entity_cap: usize) -> Self {
        Self {
            started,
            registry: Registry::new(boot, lease_cap, entity_cap),
            live_objects: HashMap::new(),
            pending: HashMap::new(),
            window_creators: BTreeMap::new(),
            window: ShadowWindow::default(),
        }
    }

    fn tick_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started).as_millis() as u64
    }

    pub(super) fn holds_any(&self, player: u32, now: Instant) -> bool {
        self.registry
            .held_count(u64::from(player), self.tick_ms(now))
            > 0
    }

    pub(super) fn has_pending(&self, player: u32) -> bool {
        self.pending.contains_key(&player)
    }

    #[cfg(test)]
    fn is_ready(&self, player: u32, cell: Cell, now_ms: u64) -> bool {
        self.pending
            .get(&player)
            .and_then(|cells| cells.get(&cell))
            .is_some_and(|&since| now_ms.saturating_sub(since) >= CLAIM_HOLDOFF_MS)
    }

    #[cfg(test)]
    pub(super) fn holder_at(&self, zone: u32, pos: [f32; 3], now: Instant) -> Option<u32> {
        let cell = Cell::at(zone, pos[0], pos[1])?;
        self.registry
            .holder(cell, self.tick_ms(now))
            .map(|lease| lease.session as u32)
    }

    #[cfg(test)]
    pub(super) fn is_ready_at(
        &self,
        player: u32,
        zone: u32,
        pos: [f32; 3],
        now: Instant,
    ) -> bool {
        let Some(cell) = Cell::at(zone, pos[0], pos[1]) else {
            return false;
        };
        self.is_ready(player, cell, self.tick_ms(now))
    }

    /// Periodic update (called every 1 s from `keep()`).
    ///
    /// `eligible` lists players currently allowed to be population sources as
    /// `(player_id, zone, pos)` in claim-priority order (longest connected
    /// first, then lowest player ID). Work is O(eligible players * nearby cells);
    /// it never scans objects.
    pub(super) fn tick(&mut self, eligible: &[(u32, u32, [f32; 3])], now: Instant) {
        let now_ms = self.tick_ms(now);
        let expired = self.registry.expire(now_ms);
        self.window.lease_changes = self
            .window
            .lease_changes
            .saturating_add(expired.len() as u64);

        let eligible_ids: BTreeSet<u32> = eligible.iter().map(|&(id, _, _)| id).collect();

        // Release cells and drop hold-off timers for peers that are no longer
        // eligible sources (dead, passenger, stale pose, quiet zone, etc.).
        for session in self.registry.active_sessions() {
            let pid = session as u32;
            if !eligible_ids.contains(&pid) {
                let released = self.registry.release_session(session, now_ms);
                self.window.lease_changes = self
                    .window
                    .lease_changes
                    .saturating_add(released.len() as u64);
            }
        }
        self.pending.retain(|id, _| eligible_ids.contains(id));

        // Release cells outside RELEASE_RADIUS (or in a previous zone) before
        // attempting claims so another dwelling peer can claim them this tick.
        let release_r2 = f64::from(RELEASE_RADIUS) * f64::from(RELEASE_RADIUS);
        for &(id, zone, pos) in eligible {
            let session = u64::from(id);
            for cell in self.registry.held_by(session, now_ms) {
                if cell.instance != zone
                    || !pos[0].is_finite()
                    || !pos[1].is_finite()
                    || cell.dist_sq_to(pos[0], pos[1]) > release_r2
                {
                    if self.registry.release_cell(cell, session, now_ms).is_some() {
                        self.window.lease_changes = self.window.lease_changes.saturating_add(1);
                    }
                } else {
                    // Still within hysteresis radius: refresh lease TTL without
                    // counting a lease change.
                    let _ = self.registry.claim(cell, session, now_ms, LEASE_TTL_MS);
                }
            }
        }

        // Update dwell timers and claim unclaimed cells whose hold-off elapsed.
        for &(id, zone, pos) in eligible {
            let near = Cell::within_radius(zone, pos[0], pos[1], CLAIM_RADIUS);
            let near_set: BTreeSet<Cell> = near.iter().copied().collect();
            let entry = self.pending.entry(id).or_default();
            entry.retain(|c, _| near_set.contains(c));
            for &cell in &near {
                entry.entry(cell).or_insert(now_ms);
            }
            let ready: BTreeSet<Cell> = entry
                .iter()
                .filter_map(|(&cell, &since)| {
                    (now_ms.saturating_sub(since) >= CLAIM_HOLDOFF_MS).then_some(cell)
                })
                .collect();
            let acquired = self.registry.claim_around(
                u64::from(id),
                zone,
                pos[0],
                pos[1],
                CLAIM_RADIUS,
                MAX_CELLS_PER_PLAYER,
                now_ms,
                LEASE_TTL_MS,
                |cell| ready.contains(&cell),
            );
            self.window.lease_changes = self
                .window
                .lease_changes
                .saturating_add(acquired.len() as u64);
        }
    }

    /// Releases all cells held by `leaving` (on disconnect, reconnect takeover,
    /// or zone change) and immediately hands any released cell to the highest-
    /// priority eligible candidate already dwelling in range past hold-off.
    pub(super) fn on_leave(
        &mut self,
        leaving: u32,
        candidates: &[(u32, u32, [f32; 3])],
        now: Instant,
    ) {
        let now_ms = self.tick_ms(now);
        self.pending.remove(&leaving);
        let expired = self.registry.expire(now_ms);
        self.window.lease_changes = self
            .window
            .lease_changes
            .saturating_add(expired.len() as u64);

        let leaving_session = u64::from(leaving);
        if self.registry.held_count(leaving_session, now_ms) == 0 {
            return;
        }
        let cands: Vec<(u64, u32, f32, f32)> = candidates
            .iter()
            .map(|&(id, zone, pos)| (u64::from(id), zone, pos[0], pos[1]))
            .collect();
        let pending = &self.pending;
        let (released, _acquired) = self.registry.transfer_on_disconnect(
            leaving_session,
            &cands,
            CLAIM_RADIUS,
            MAX_CELLS_PER_PLAYER,
            now_ms,
            LEASE_TTL_MS,
            |cand, cell| {
                pending
                    .get(&(cand as u32))
                    .and_then(|cells| cells.get(&cell))
                    .is_some_and(|&since| now_ms.saturating_sub(since) >= CLAIM_HOLDOFF_MS)
            },
        );
        // Each released cell experienced one holder transition (leaving -> cand or leaving -> None).
        self.window.lease_changes = self
            .window
            .lease_changes
            .saturating_add(released.len() as u64);
    }

    /// Releases all shadow leases and pending timers in `zone` (e.g. quiet zone).
    pub(super) fn release_zone(&mut self, zone: u32, now: Instant) {
        let now_ms = self.tick_ms(now);
        for session in self.registry.active_sessions() {
            for cell in self.registry.held_by(session, now_ms) {
                if cell.instance == zone
                    && self.registry.release_cell(cell, session, now_ms).is_some()
                {
                    self.window.lease_changes = self.window.lease_changes.saturating_add(1);
                }
            }
        }
        for cells in self.pending.values_mut() {
            cells.retain(|cell, _| cell.instance != zone);
        }
        self.pending.retain(|_, cells| !cells.is_empty());
    }

    /// Records an accepted ambient birth (ambient Share or street enrollment).
    /// Never rejects or alters server behaviour.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_birth(
        &mut self,
        oid: u32,
        player: u32,
        zone: u32,
        pos: [f32; 3],
        kind: Kind,
        model: u64,
        now: Instant,
    ) {
        let Some(cell) = Cell::at(zone, pos[0], pos[1]) else {
            return;
        };
        let now_ms = self.tick_ms(now);
        let session = u64::from(player);
        let model = model.max(1);
        let enrolled = match self.registry.holder(cell, now_ms) {
            Some(lease) if lease.session == session => {
                self.window.births_holder = self.window.births_holder.saturating_add(1);
                self.registry
                    .enroll(lease, now_ms, kind, u64::from(oid), model, None)
            }
            Some(_) => {
                self.window.births_non_holder = self.window.births_non_holder.saturating_add(1);
                self.registry.record_shadow_entity(cell, kind, model)
            }
            None => {
                self.window.births_unheld = self.window.births_unheld.saturating_add(1);
                self.registry.record_shadow_entity(cell, kind, model)
            }
        };
        match enrolled {
            Ok(reg_id) => {
                self.live_objects.insert(oid, reg_id);
            }
            Err(_) => {
                self.window.births_untracked = self.window.births_untracked.saturating_add(1);
            }
        }
        if let Some(entry) = self.window_creators.get_mut(&cell) {
            if let CellCreators::One(first) = *entry {
                if first != player {
                    *entry = CellCreators::Multiple;
                    self.window.multi_creator_cells =
                        self.window.multi_creator_cells.saturating_add(1);
                }
            }
        } else if self.window_creators.len() < MAX_WINDOW_CELLS {
            self.window_creators.insert(cell, CellCreators::One(player));
        }
    }

    /// Records removal of a tracked ambient object; no-op for non-ambient objects.
    pub(super) fn on_death(&mut self, oid: u32) {
        if let Some(reg_id) = self.live_objects.remove(&oid) {
            self.registry.remove_entity(reg_id);
            self.window.deaths = self.window.deaths.saturating_add(1);
        }
    }

    /// Non-destructive view of the current window and live gauges.
    pub(super) fn snapshot(&self, now: Instant) -> AmbientShadowSnapshot {
        let now_ms = self.tick_ms(now);
        AmbientShadowSnapshot {
            cells_held: self.registry.cells_held(now_ms),
            entities: self.registry.entity_count(),
            births_holder: self.window.births_holder,
            births_non_holder: self.window.births_non_holder,
            births_unheld: self.window.births_unheld,
            births_untracked: self.window.births_untracked,
            deaths: self.window.deaths,
            lease_changes: self.window.lease_changes,
            multi_creator_cells: self.window.multi_creator_cells,
        }
    }

    /// Rotates the 30 s observation window and returns the completed snapshot.
    pub(super) fn take_window(&mut self, now: Instant) -> AmbientShadowSnapshot {
        let now_ms = self.tick_ms(now);
        let expired = self.registry.expire(now_ms);
        self.window.lease_changes = self
            .window
            .lease_changes
            .saturating_add(expired.len() as u64);
        let snap = self.snapshot(now);
        self.window = ShadowWindow::default();
        self.window_creators.clear();
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f32, y: f32) -> [f32; 3] {
        [x, y, 0.0]
    }

    #[test]
    fn holdoff_blocks_brief_pass_and_claims_after_dwell() {
        let t0 = Instant::now();
        let mut s = AmbientShadow::new(1, t0, 64);
        let origin = Cell::at(0, 64.0, 64.0).unwrap();

        // Enter range at t=0, stay at t=1 s and t=2 s: still in hold-off.
        for sec in 0..=2 {
            s.tick(&[(1, 0, at(64.0, 64.0))], t0 + Duration::from_secs(sec));
            assert_eq!(s.snapshot(t0 + Duration::from_secs(sec)).cells_held, 0);
        }
        // Leave range before hold-off completes -> timer resets.
        s.tick(&[(1, 0, at(2000.0, 64.0))], t0 + Duration::from_millis(2500));
        assert_eq!(s.registry.holder(origin, 2500), None);
        assert!(!s.is_ready(1, origin, 3500));

        // Return and dwell the full CLAIM_HOLDOFF -> claims all 13 cells within 256 m.
        let t_return = t0 + Duration::from_secs(4);
        s.tick(&[(1, 0, at(64.0, 64.0))], t_return);
        assert_eq!(s.snapshot(t_return).cells_held, 0);
        s.tick(&[(1, 0, at(64.0, 64.0))], t_return + CLAIM_HOLDOFF);
        let snap = s.snapshot(t_return + CLAIM_HOLDOFF);
        assert_eq!(snap.cells_held, 13);
        assert_eq!(snap.lease_changes, 13);
        assert_eq!(
            s.registry
                .holder(origin, s.tick_ms(t_return + CLAIM_HOLDOFF))
                .map(|l| l.session),
            Some(1)
        );
    }

    #[test]
    fn per_player_cap_limits_held_cells_while_travelling() {
        let t0 = Instant::now();
        let mut s = AmbientShadow::new(1, t0, 64);

        // Claim 13 cells around (64, 64).
        s.tick(&[(1, 0, at(64.0, 64.0))], t0);
        s.tick(&[(1, 0, at(64.0, 64.0))], t0 + CLAIM_HOLDOFF);
        assert_eq!(s.snapshot(t0 + CLAIM_HOLDOFF).cells_held, 13);

        // Move 128 m east: all 13 old cells are still <= RELEASE_RADIUS (384 m),
        // while 5 new cells enter CLAIM_RADIUS (256 m). Cap is 16, so only 3 more
        // are claimed (nearest-first).
        let t1 = t0 + Duration::from_secs(4);
        s.tick(&[(1, 0, at(192.0, 64.0))], t1);
        s.tick(&[(1, 0, at(192.0, 64.0))], t1 + CLAIM_HOLDOFF);
        assert_eq!(
            s.snapshot(t1 + CLAIM_HOLDOFF).cells_held,
            MAX_CELLS_PER_PLAYER
        );
    }

    #[test]
    fn hysteresis_keeps_cells_until_release_radius_then_releases() {
        let t0 = Instant::now();
        let mut s = AmbientShadow::new(1, t0, 64);
        let origin = Cell::at(0, 64.0, 64.0).unwrap();

        s.tick(&[(1, 0, at(64.0, 64.0))], t0);
        s.tick(&[(1, 0, at(64.0, 64.0))], t0 + CLAIM_HOLDOFF);
        assert!(s.registry.holder(origin, s.tick_ms(t0 + CLAIM_HOLDOFF)).is_some());

        // Move 320 m east: past CLAIM_RADIUS (256 m), within RELEASE_RADIUS (384 m).
        // Origin cell must remain held and renewed past the original TTL.
        let t_mid = t0 + Duration::from_secs(6);
        s.tick(&[(1, 0, at(384.0, 64.0))], t_mid);
        let t_later = t0 + Duration::from_secs(12);
        s.tick(&[(1, 0, at(384.0, 64.0))], t_later);
        assert_eq!(
            s.registry.holder(origin, s.tick_ms(t_later)).map(|l| l.session),
            Some(1)
        );

        // Move to 385 m from origin's centre (64 + 385 = 449): past RELEASE_RADIUS -> released.
        let t_far = t0 + Duration::from_secs(13);
        s.tick(&[(1, 0, at(449.0, 64.0))], t_far);
        assert_eq!(s.registry.holder(origin, s.tick_ms(t_far)), None);
    }

    #[test]
    fn two_players_approaching_same_cell_only_one_claims_and_other_is_counted_as_non_holder() {
        let t0 = Instant::now();
        let mut s = AmbientShadow::new(1, t0, 64);
        let target = Cell::at(0, 64.0, 64.0).unwrap();

        // Player 1 enters range at t=0, player 2 enters at t=1 s.
        s.tick(&[(1, 0, at(64.0, 64.0))], t0);
        s.tick(
            &[(1, 0, at(64.0, 64.0)), (2, 0, at(94.0, 64.0))],
            t0 + Duration::from_secs(1),
        );
        // Birth during hold-off is counted as unheld.
        s.on_birth(1, 1, 0, at(64.0, 64.0), Kind::Ped, 10, t0 + Duration::from_secs(1));
        assert_eq!(s.snapshot(t0 + Duration::from_secs(1)).births_unheld, 1);

        // At t=3 s, player 1 claims the cell.
        let t3 = t0 + Duration::from_secs(3);
        s.tick(&[(1, 0, at(64.0, 64.0)), (2, 0, at(94.0, 64.0))], t3);
        assert_eq!(s.registry.holder(target, s.tick_ms(t3)).map(|l| l.session), Some(1));

        // At t=4 s, player 2 finishes hold-off but cannot steal player 1's cell.
        let t4 = t0 + Duration::from_secs(4);
        s.tick(&[(1, 0, at(64.0, 64.0)), (2, 0, at(94.0, 64.0))], t4);
        assert_eq!(s.registry.holder(target, s.tick_ms(t4)).map(|l| l.session), Some(1));

        // Holder birth vs non-holder birth in the same cell triggers multi_creator_cells.
        s.on_birth(2, 1, 0, at(64.0, 64.0), Kind::Ped, 10, t4);
        s.on_birth(3, 2, 0, at(94.0, 64.0), Kind::Car, 20, t4);
        s.on_birth(4, 2, 0, at(95.0, 64.0), Kind::Ped, 10, t4);
        let snap = s.snapshot(t4);
        assert_eq!(snap.births_holder, 1);
        assert_eq!(snap.births_non_holder, 2);
        assert_eq!(snap.births_unheld, 1);
        assert_eq!(snap.multi_creator_cells, 1);
        assert_eq!(snap.entities, 4);

        // Removals track deaths and free registry entries.
        s.on_death(1);
        s.on_death(2);
        s.on_death(3);
        s.on_death(999); // unknown/non-ambient object is a no-op
        let snap = s.snapshot(t4);
        assert_eq!(snap.deaths, 3);
        assert_eq!(snap.entities, 1);

        // Window rotation resets counters but preserves live gauges.
        let rotated = s.take_window(t4);
        assert_eq!(rotated.multi_creator_cells, 1);
        assert_eq!(rotated.births_non_holder, 2);
        let after = s.snapshot(t4);
        assert_eq!(after.cells_held, rotated.cells_held);
        assert_eq!(after.entities, 1);
        assert_eq!(after.births_holder, 0);
        assert_eq!(after.births_non_holder, 0);
        assert_eq!(after.multi_creator_cells, 0);
    }

    #[test]
    fn disconnect_transfers_cells_to_dwelling_peer_and_keeps_entities_alive() {
        let t0 = Instant::now();
        let mut s = AmbientShadow::new(1, t0, 64);
        let origin = Cell::at(0, 64.0, 64.0).unwrap();

        // Both players dwell in range past hold-off; player 1 wins the leases.
        let both = [(1, 0, at(64.0, 64.0)), (2, 0, at(94.0, 64.0))];
        s.tick(&both, t0);
        s.tick(&both, t0 + CLAIM_HOLDOFF);
        assert_eq!(
            s.registry.holder(origin, s.tick_ms(t0 + CLAIM_HOLDOFF)).map(|l| l.session),
            Some(1)
        );
        s.on_birth(10, 1, 0, at(64.0, 64.0), Kind::Car, 77, t0 + CLAIM_HOLDOFF);
        assert_eq!(s.snapshot(t0 + CLAIM_HOLDOFF).entities, 1);

        // Player 1 disconnects: player 2 takes over immediately; entity 10 stays alive.
        let t_leave = t0 + Duration::from_secs(4);
        s.on_leave(1, &[(2, 0, at(94.0, 64.0))], t_leave);
        assert_eq!(
            s.registry.holder(origin, s.tick_ms(t_leave)).map(|l| l.session),
            Some(2)
        );
        assert_eq!(s.snapshot(t_leave).entities, 1);

        // Player 2 disconnects with no one left: all cells released, entity still tracked until removed.
        let t_leave2 = t0 + Duration::from_secs(5);
        s.on_leave(2, &[], t_leave2);
        assert_eq!(s.snapshot(t_leave2).cells_held, 0);
        assert_eq!(s.snapshot(t_leave2).entities, 1);
        s.on_death(10);
        assert_eq!(s.snapshot(t_leave2).entities, 0);
    }

    #[test]
    fn zone_change_releases_old_zone_leases() {
        let t0 = Instant::now();
        let mut s = AmbientShadow::new(1, t0, 64);
        let z0 = Cell::at(0, 64.0, 64.0).unwrap();

        s.tick(&[(1, 0, at(64.0, 64.0))], t0);
        s.tick(&[(1, 0, at(64.0, 64.0))], t0 + CLAIM_HOLDOFF);
        assert_eq!(s.registry.holder(z0, s.tick_ms(t0 + CLAIM_HOLDOFF)).map(|l| l.session), Some(1));

        // Player moves to zone 7 (on_leave called by set_zone).
        let t_move = t0 + Duration::from_secs(4);
        s.on_leave(1, &[], t_move);
        assert_eq!(s.snapshot(t_move).cells_held, 0);

        // Now dwells in zone 7 and claims zone 7 cells; zone 0 remains unclaimed.
        s.tick(&[(1, 7, at(64.0, 64.0))], t_move);
        s.tick(&[(1, 7, at(64.0, 64.0))], t_move + CLAIM_HOLDOFF);
        let z7 = Cell::at(7, 64.0, 64.0).unwrap();
        let now_ms = s.tick_ms(t_move + CLAIM_HOLDOFF);
        assert_eq!(s.registry.holder(z0, now_ms), None);
        assert_eq!(s.registry.holder(z7, now_ms).map(|l| l.session), Some(1));
    }

    #[test]
    fn entity_cap_counts_untracked_births_without_blocking_leases() {
        assert_eq!(MAX_AMBIENT_PER_PLAYER, 208);
        assert_eq!(lease_cap_for(64), 64 * MAX_CELLS_PER_PLAYER);
        assert_eq!(entity_cap_for(64), 64 * MAX_AMBIENT_PER_PLAYER);
        assert_eq!(lease_cap_for(0), MAX_CELLS_PER_PLAYER);
        assert_eq!(entity_cap_for(0), MAX_AMBIENT_PER_PLAYER);
        assert_eq!(lease_cap_for(10_000), MAX_CAP_PLAYERS * MAX_CELLS_PER_PLAYER);
        assert_eq!(entity_cap_for(10_000), MAX_CAP_PLAYERS * MAX_AMBIENT_PER_PLAYER);

        let t0 = Instant::now();
        // Lease cap (16) is larger than entity cap (3) to verify they are independent.
        let mut s = AmbientShadow::with_caps(1, t0, 16, 3);
        let t_held = t0 + CLAIM_HOLDOFF;
        s.tick(&[(1, 0, at(64.0, 64.0))], t0);
        s.tick(&[(1, 0, at(64.0, 64.0))], t_held);
        assert_eq!(s.snapshot(t_held).cells_held, 13);

        // Fill entity_cap (3) across holder, non-holder and unheld cells.
        s.on_birth(1, 1, 0, at(64.0, 64.0), Kind::Ped, 10, t_held);
        s.on_birth(2, 2, 0, at(64.0, 64.0), Kind::Car, 20, t_held);
        s.on_birth(3, 1, 0, at(2000.0, 64.0), Kind::Ped, 10, t_held);
        assert_eq!(s.snapshot(t_held).entities, 3);
        assert_eq!(s.snapshot(t_held).births_untracked, 0);

        // Drive past entity_cap: births still classify, but overflow is counted as untracked.
        s.on_birth(4, 1, 0, at(64.0, 64.0), Kind::Ped, 10, t_held);
        s.on_birth(5, 2, 0, at(64.0, 64.0), Kind::Car, 20, t_held);
        s.on_birth(6, 1, 0, at(2000.0, 64.0), Kind::Ped, 10, t_held);
        let snap = s.snapshot(t_held);
        assert_eq!(snap.entities, 3);
        assert_eq!(snap.births_holder, 2);
        assert_eq!(snap.births_non_holder, 2);
        assert_eq!(snap.births_unheld, 2);
        assert_eq!(snap.births_untracked, 3);
        assert!(snap.format_line(30).contains("births_untracked=3"));

        // Deaths of untracked objects do not decrement entities or count as deaths;
        // freeing a tracked entity allows subsequent births to be tracked again.
        s.on_death(4);
        assert_eq!(s.snapshot(t_held).deaths, 0);
        assert_eq!(s.snapshot(t_held).entities, 3);
        s.on_death(1);
        assert_eq!(s.snapshot(t_held).deaths, 1);
        assert_eq!(s.snapshot(t_held).entities, 2);
        s.on_birth(7, 1, 0, at(64.0, 64.0), Kind::Ped, 10, t_held);
        assert_eq!(s.snapshot(t_held).entities, 3);
        assert_eq!(s.snapshot(t_held).births_untracked, 3);

        // Window rotation resets births_untracked.
        let rotated = s.take_window(t_held);
        assert_eq!(rotated.births_untracked, 3);
        assert_eq!(s.snapshot(t_held).births_untracked, 0);
    }
}
