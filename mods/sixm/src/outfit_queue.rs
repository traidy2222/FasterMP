// Portions ported from GotTwoApples (https://github.com/TideOPL/GotTwoApples), mp/src/sync/players/looks.rs and crates/gottwoapples-game/src/ped/looks.rs, by TideOPL, GPL-3.0-or-later.
//! Bounded, non-blocking per-ped MetaPed item apply queue.
//!
//! The game's MetaPed apply core rejects requests when `>= 24` are pending on
//! one ped or `>= 256` globally. [`MetaPedItemQueue`] paces `PUT_ON` calls
//! strictly below those limits (`20` per ped, `128` globally), commits at most
//! one item per tick, enforces a `4`-tick cooldown between consecutive commits
//! on the same ped, and re-verifies puppet identity and model at commit time so
//! recycled GUIDs are never dressed with stale items.
//!
//! An entry has a [`Source`]. Looks from the network are `Network` entries and
//! never dress the local player. `Script` entries are made only by
//! [`MetaPedItemQueue::enqueue_own`], for a script on this game dressing its
//! own player, with their own commit-time check (the player's ped, same model,
//! alive, no model change under way). `Placed` entries are made only by
//! [`MetaPedItemQueue::enqueue_placed`], for a person a script placed
//! (`peds.place`), checked at commit time to still be one. All share the
//! pacing and the caps.

use std::collections::{HashMap, VecDeque};

use larp_mod_api::Guid;

/// Maximum equipped removable clothing items captured/applied per ped.
pub(crate) const MAX_LOOKS_ITEMS: usize = 48;

/// Strict per-ped cap on queued MetaPed item requests (engine limit is 24).
pub(crate) const MAX_PENDING_PER_PED: usize = 20;

/// Strict global cap on queued MetaPed item requests across all puppets (engine limit is 256).
pub(crate) const MAX_PENDING_GLOBAL: usize = 128;

/// Minimum tick gap between consecutive `PUT_ON` commits on the same ped.
pub(crate) const APPLY_COOLDOWN_TICKS: u64 = 4;

/// How long a committed `PUT_ON` may take to show on the ped (the item streams
/// in after the call). Until then it still counts as in flight.
pub(crate) const LANDING_TICKS: u64 = 90;

/// Who asked for a queued item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    /// A look received from another player: never for the local player.
    Network,
    /// A script on this game, dressing its own player.
    Script,
    /// A script on this game, dressing a person it placed (`peds.place`).
    Placed,
}

/// Result of calling [`MetaPedItemQueue::enqueue`].

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EnqueueResult {
    Queued,
    Duplicate,
    PedLimitReached,
    GlobalLimitReached,
    Invalid,
}

/// Outcome of one dequeued item in [`MetaPedItemQueue::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApplyOutcome {
    Applied,
    Rejected,
    PedGone,
    LocalPlayerBlocked,
    IdentityMismatch,
    /// A script's item for the local player, who is dead.
    NotAlive,
    /// A script's item for the local player, whose model is being changed.
    ModelChanging,
}

/// Completed item step returned by [`MetaPedItemQueue::step`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ApplyStep {
    pub(crate) ped: Guid,
    pub(crate) item: u32,
    pub(crate) outcome: ApplyOutcome,
}

/// Game-thread operations abstracted so [`MetaPedItemQueue`] is unit-tested
/// headlessly without a live game.
pub(crate) trait MetaPedOps {
    /// Returns `true` if `ped` is the local player's ped (must never be dressed here).
    fn is_local_player(&mut self, ped: Guid) -> bool;
    /// Returns `true` if `ped` is still an active (non-retired) puppet bound to `expected_model`.
    fn is_active_puppet(&mut self, ped: Guid, expected_model: u64) -> bool;
    /// Whether `ped` is one of the people scripts on this game placed.
    fn is_placed(&mut self, ped: Guid) -> bool;
    /// Returns `true` if `ped` still exists in the world.
    fn is_ped_live(&mut self, ped: Guid) -> bool;
    /// Returns `true` if `ped` is dead or dying.
    fn is_dead(&mut self, ped: Guid) -> bool;
    /// Returns `true` while the local player's model is being changed.
    fn model_changing(&mut self) -> bool;
    /// Returns the live model hash currently reported for `ped`.
    fn ped_model(&mut self, ped: Guid) -> Option<u64>;
    /// Submits `(item, keyed)` onto `ped` via the title's `PUT_ON` path.
    fn put_on(&mut self, ped: Guid, item: u32, keyed: Option<(u32, u32)>) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct QueuedItem {
    source: Source,
    ped: Guid,
    model: u64,
    item: u32,
    keyed: Option<(u32, u32)>,
}

/// Non-blocking per-ped MetaPed clothing apply queue.
#[derive(Debug)]
pub(crate) struct MetaPedItemQueue {
    entries: VecDeque<QueuedItem>,
    ped_cooldown_until: HashMap<Guid, u64>,
    rejected_by_ped: HashMap<Guid, usize>,
    /// Committed `(ped, item, tick)` that may not show on the ped yet.
    landing: VecDeque<(Guid, u32, u64)>,
    max_per_ped: usize,
    max_global: usize,
    cooldown_ticks: u64,
}

impl Default for MetaPedItemQueue {
    fn default() -> Self {
        Self::new(
            MAX_PENDING_PER_PED,
            MAX_PENDING_GLOBAL,
            APPLY_COOLDOWN_TICKS,
        )
    }
}

impl MetaPedItemQueue {
    /// Creates a queue with explicit caps clamped strictly below engine limits (`< 24` / `< 256`).
    pub(crate) fn new(max_per_ped: usize, max_global: usize, cooldown_ticks: u64) -> Self {
        Self {
            entries: VecDeque::new(),
            ped_cooldown_until: HashMap::new(),
            rejected_by_ped: HashMap::new(),
            landing: VecDeque::new(),
            max_per_ped: max_per_ped.clamp(1, 23),
            max_global: max_global.clamp(1, 255),
            cooldown_ticks,
        }
    }

    /// Configured per-ped pending limit (guaranteed `< 24`).
    #[cfg(test)]
    #[inline]
    pub(crate) const fn max_per_ped(&self) -> usize {
        self.max_per_ped
    }

    /// Configured global pending limit (guaranteed `< 256`).
    #[cfg(test)]
    #[inline]
    pub(crate) const fn max_global(&self) -> usize {
        self.max_global
    }

    /// Configured minimum ticks between commits on the same ped.
    #[cfg(test)]
    #[inline]
    pub(crate) const fn cooldown_ticks(&self) -> u64 {
        self.cooldown_ticks
    }

    /// Total queued items across all peds.
    #[inline]
    pub(crate) fn total_pending(&self) -> usize {
        self.entries.len()
    }

    /// Pending items currently targeting `ped`.
    pub(crate) fn pending_for_ped(&self, ped: Guid) -> usize {
        self.entries.iter().filter(|e| e.ped == ped).count()
    }

    /// Returns `true` if `ped` has any queued items waiting.
    #[cfg(test)]
    #[inline]
    pub(crate) fn has_pending_for(&self, ped: Guid) -> bool {
        self.entries.iter().any(|e| e.ped == ped)
    }

    /// Returns `true` when there is no queued work.
    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Enqueues a look received from the network, enforcing deduplication and
    /// per-ped/global caps. Never dresses the local player.
    pub(crate) fn enqueue(
        &mut self,
        ped: Guid,
        model: u64,
        item: u32,
        keyed: Option<(u32, u32)>,
    ) -> EnqueueResult {
        self.enqueue_from(Source::Network, ped, model, item, keyed)
    }

    /// Enqueues an item for a script on this game dressing its own player. The
    /// only caller is the script API's own-outfit path (`outfit_own.rs`); a
    /// look from the network goes through [`Self::enqueue`] and cannot make
    /// this kind. Same caps and pacing as every other entry.
    pub(crate) fn enqueue_own(
        &mut self,
        ped: Guid,
        model: u64,
        item: u32,
        keyed: Option<(u32, u32)>,
    ) -> EnqueueResult {
        self.enqueue_from(Source::Script, ped, model, item, keyed)
    }

    /// Queues `item` for a person a script placed: never the local player,
    /// and only while it is still one of the placed people.
    pub(crate) fn enqueue_placed(
        &mut self,
        ped: Guid,
        model: u64,
        item: u32,
        keyed: Option<(u32, u32)>,
    ) -> EnqueueResult {
        self.enqueue_from(Source::Placed, ped, model, item, keyed)
    }

    fn enqueue_from(
        &mut self,
        source: Source,
        ped: Guid,
        model: u64,
        item: u32,
        keyed: Option<(u32, u32)>,
    ) -> EnqueueResult {
        if ped == Guid::NONE || model == 0 || item == 0 {
            return EnqueueResult::Invalid;
        }
        if self.entries.iter().any(|e| {
            e.source == source
                && e.ped == ped
                && e.model == model
                && e.item == item
                && e.keyed == keyed
        }) {
            return EnqueueResult::Duplicate;
        }
        if self.pending_for_ped(ped) >= self.max_per_ped {
            return EnqueueResult::PedLimitReached;
        }
        if self.total_pending() >= self.max_global {
            return EnqueueResult::GlobalLimitReached;
        }
        self.entries.push_back(QueuedItem {
            source,
            ped,
            model,
            item,
            keyed,
        });
        EnqueueResult::Queued
    }

    /// Drains and returns the count of asynchronous `PUT_ON` rejections observed for `ped`.
    pub(crate) fn take_rejected(&mut self, ped: Guid) -> usize {
        self.rejected_by_ped.remove(&ped).unwrap_or(0)
    }

    /// Cancels all pending items, cooldown, and rejection counters for `ped`
    /// (called on retire, forget, recycled GUID, or model swap).
    pub(crate) fn cancel_ped(&mut self, ped: Guid) {
        self.entries.retain(|e| e.ped != ped);
        self.ped_cooldown_until.remove(&ped);
        self.rejected_by_ped.remove(&ped);
        self.landing.retain(|&(p, _, _)| p != ped);
    }

    /// Drops the items queued for `ped` that its new look no longer wants
    /// (`wanted(item, keyed)` is false), and returns how many were dropped.
    /// The ped's cooldown is kept, so a look change never resets the pacing.
    pub(crate) fn reconcile_ped(
        &mut self,
        ped: Guid,
        mut wanted: impl FnMut(u32, Option<(u32, u32)>) -> bool,
    ) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|e| e.ped != ped || wanted(e.item, e.keyed));
        before - self.entries.len()
    }

    /// Whether `item` may still appear on `ped` without another request: it is
    /// queued, or it was committed less than [`LANDING_TICKS`] before `tick`.
    pub(crate) fn in_flight(&self, ped: Guid, item: u32, tick: u64) -> bool {
        self.entries.iter().any(|e| e.ped == ped && e.item == item)
            || self
                .landing
                .iter()
                .any(|&(p, i, at)| p == ped && i == item && tick < at.saturating_add(LANDING_TICKS))
    }

    /// Clears all queued state (disconnect / session reset).
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.ped_cooldown_until.clear();
        self.rejected_by_ped.clear();
        self.landing.clear();
    }

    /// Advances the queue by at most one non-blocking apply step on `tick`.
    pub(crate) fn step(&mut self, tick: u64, ops: &mut impl MetaPedOps) -> Option<ApplyStep> {
        // Prune expired cooldown entries that no longer have queued work.
        self.ped_cooldown_until
            .retain(|&ped, &mut until| tick < until || self.entries.iter().any(|e| e.ped == ped));
        while self
            .landing
            .front()
            .is_some_and(|&(_, _, at)| tick >= at.saturating_add(LANDING_TICKS))
        {
            self.landing.pop_front();
        }

        let ready_idx = self.entries.iter().position(|e| {
            let until = self.ped_cooldown_until.get(&e.ped).copied().unwrap_or(0);
            tick >= until
        })?;
        let item = self.entries.remove(ready_idx)?;

        let step = |outcome| {
            Some(ApplyStep {
                ped: item.ped,
                item: item.item,
                outcome,
            })
        };
        let local = ops.is_local_player(item.ped);
        match item.source {
            Source::Network if local => {
                // Only the network's own entries go: a script's items for the
                // same ped are not the network's to cancel.
                self.entries
                    .retain(|e| e.ped != item.ped || e.source == Source::Script);
                self.rejected_by_ped.remove(&item.ped);
                return step(ApplyOutcome::LocalPlayerBlocked);
            }
            Source::Network => {}
            Source::Placed => {
                if local || !ops.is_placed(item.ped) {
                    self.cancel_ped(item.ped);
                    return step(ApplyOutcome::IdentityMismatch);
                }
            }
            Source::Script => {
                // Still the player's ped, the same model, alive, and no model
                // change under way: otherwise what is left is dropped.
                let outcome = if !local || ops.ped_model(item.ped) != Some(item.model) {
                    Some(ApplyOutcome::IdentityMismatch)
                } else if ops.model_changing() {
                    Some(ApplyOutcome::ModelChanging)
                } else if !ops.is_ped_live(item.ped) {
                    Some(ApplyOutcome::PedGone)
                } else if ops.is_dead(item.ped) {
                    Some(ApplyOutcome::NotAlive)
                } else {
                    None
                };
                if let Some(outcome) = outcome {
                    self.cancel_ped(item.ped);
                    return step(outcome);
                }
            }
        }
        if item.source == Source::Network && !ops.is_active_puppet(item.ped, item.model) {
            self.cancel_ped(item.ped);
            return Some(ApplyStep {
                ped: item.ped,
                item: item.item,
                outcome: ApplyOutcome::IdentityMismatch,
            });
        }
        if !ops.is_ped_live(item.ped) {
            self.cancel_ped(item.ped);
            return Some(ApplyStep {
                ped: item.ped,
                item: item.item,
                outcome: ApplyOutcome::PedGone,
            });
        }
        if ops.ped_model(item.ped) != Some(item.model) {
            self.cancel_ped(item.ped);
            return Some(ApplyStep {
                ped: item.ped,
                item: item.item,
                outcome: ApplyOutcome::IdentityMismatch,
            });
        }
        if ops.put_on(item.ped, item.item, item.keyed) {
            self.ped_cooldown_until
                .insert(item.ped, tick.saturating_add(self.cooldown_ticks));
            // At most one commit per tick, so this stays under LANDING_TICKS long.
            self.landing.push_back((item.ped, item.item, tick));
            Some(ApplyStep {
                ped: item.ped,
                item: item.item,
                outcome: ApplyOutcome::Applied,
            })
        } else {
            let count = self.rejected_by_ped.entry(item.ped).or_insert(0);
            *count = count.saturating_add(1);
            Some(ApplyStep {
                ped: item.ped,
                item: item.item,
                outcome: ApplyOutcome::Rejected,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL_A: u64 = 0x6b13_b6b4_3f95_9856;
    const MODEL_B: u64 = 0xfbf1_dae4_1545_b75d;

    fn guid(n: u64) -> Guid {
        Guid { low: 1, high: n }
    }

    struct FakeOps {
        local: Guid,
        puppets: HashMap<Guid, u64>,
        live_models: HashMap<Guid, Option<u64>>,
        refuse: Vec<u32>,
        applied: Vec<(Guid, u32, Option<(u32, u32)>)>,
        dead: Vec<Guid>,
        changing: bool,
        placed: Vec<Guid>,
    }

    impl FakeOps {
        fn new(live: &[(Guid, u64)]) -> Self {
            let mut puppets = HashMap::new();
            let mut live_models = HashMap::new();
            for &(ped, model) in live {
                puppets.insert(ped, model);
                live_models.insert(ped, Some(model));
            }
            Self {
                local: guid(999),
                puppets,
                live_models,
                refuse: Vec::new(),
                applied: Vec::new(),
                dead: Vec::new(),
                changing: false,
                placed: Vec::new(),
            }
        }
    }

    impl MetaPedOps for FakeOps {
        fn is_local_player(&mut self, ped: Guid) -> bool {
            ped == self.local
        }
        fn is_active_puppet(&mut self, ped: Guid, expected_model: u64) -> bool {
            self.puppets.get(&ped) == Some(&expected_model)
        }
        fn is_placed(&mut self, ped: Guid) -> bool {
            self.placed.contains(&ped)
        }
        fn is_ped_live(&mut self, ped: Guid) -> bool {
            self.live_models.contains_key(&ped)
        }
        fn is_dead(&mut self, ped: Guid) -> bool {
            self.dead.contains(&ped)
        }
        fn model_changing(&mut self) -> bool {
            self.changing
        }
        fn ped_model(&mut self, ped: Guid) -> Option<u64> {
            self.live_models.get(&ped).copied().flatten()
        }
        fn put_on(&mut self, ped: Guid, item: u32, keyed: Option<(u32, u32)>) -> bool {
            if self.refuse.contains(&item) {
                return false;
            }
            self.applied.push((ped, item, keyed));
            true
        }
    }

    #[test]
    fn caps_are_clamped_strictly_below_engine_limits() {
        let default_q = MetaPedItemQueue::default();
        assert_eq!(MAX_LOOKS_ITEMS, 48);
        assert_eq!(default_q.max_per_ped(), 20);
        assert_eq!(default_q.max_global(), 128);
        assert_eq!(default_q.cooldown_ticks(), 4);
        assert!(default_q.max_per_ped() < 24);
        assert!(default_q.max_global() < 256);

        let clamped = MetaPedItemQueue::new(100, 1000, 4);
        assert_eq!(clamped.max_per_ped(), 23);
        assert_eq!(clamped.max_global(), 255);

        let floor = MetaPedItemQueue::new(0, 0, 0);
        assert_eq!(floor.max_per_ped(), 1);
        assert_eq!(floor.max_global(), 1);
    }

    #[test]
    fn enforces_per_ped_and_global_limits_and_deduplicates() {
        let mut q = MetaPedItemQueue::default();
        let ped_a = guid(1);
        let ped_b = guid(2);

        assert_eq!(
            q.enqueue(Guid::NONE, MODEL_A, 1, None),
            EnqueueResult::Invalid
        );
        assert_eq!(q.enqueue(ped_a, 0, 1, None), EnqueueResult::Invalid);
        assert_eq!(q.enqueue(ped_a, MODEL_A, 0, None), EnqueueResult::Invalid);
        assert_eq!(q.enqueue(ped_a, MODEL_A, 100, None), EnqueueResult::Queued);
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 100, None),
            EnqueueResult::Duplicate
        );
        // Same item with a different explicit variant is distinct.
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 100, Some((1, 0x55))),
            EnqueueResult::Queued
        );

        // Fill ped_a to 20 (already has 2).
        for i in 2..MAX_PENDING_PER_PED {
            assert_eq!(
                q.enqueue(ped_a, MODEL_A, 100 + i as u32, None),
                EnqueueResult::Queued
            );
        }
        assert_eq!(q.pending_for_ped(ped_a), MAX_PENDING_PER_PED);
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 999, None),
            EnqueueResult::PedLimitReached
        );
        // Another ped can still enqueue independently.
        assert_eq!(q.enqueue(ped_b, MODEL_B, 500, None), EnqueueResult::Queued);

        // Global cap of 128 across 7 peds (6 * 20 + 8 = 128).
        let mut global = MetaPedItemQueue::default();
        for p in 1..=6u64 {
            for i in 1..=MAX_PENDING_PER_PED as u32 {
                assert_eq!(
                    global.enqueue(guid(p), MODEL_A, i, None),
                    EnqueueResult::Queued
                );
            }
        }
        for i in 1..=8u32 {
            assert_eq!(
                global.enqueue(guid(7), MODEL_A, i, None),
                EnqueueResult::Queued
            );
        }
        assert_eq!(global.total_pending(), MAX_PENDING_GLOBAL);
        assert_eq!(
            global.enqueue(guid(7), MODEL_A, 9, None),
            EnqueueResult::GlobalLimitReached
        );
        assert_eq!(
            global.enqueue(guid(8), MODEL_A, 1, None),
            EnqueueResult::GlobalLimitReached
        );
    }

    #[test]
    fn paces_commits_with_four_tick_cooldown_and_interleaves_other_peds() {
        let ped_a = guid(10);
        let ped_b = guid(20);
        let mut ops = FakeOps::new(&[(ped_a, MODEL_A), (ped_b, MODEL_B)]);
        let mut q = MetaPedItemQueue::default();

        assert_eq!(q.enqueue(ped_a, MODEL_A, 0x11, None), EnqueueResult::Queued);
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 0x12, Some((0, 0x99))),
            EnqueueResult::Queued
        );
        assert_eq!(q.enqueue(ped_b, MODEL_B, 0x21, None), EnqueueResult::Queued);

        // Tick 1: ped_a commits 0x11, enters 4-tick cooldown until tick 5.
        assert_eq!(
            q.step(1, &mut ops),
            Some(ApplyStep {
                ped: ped_a,
                item: 0x11,
                outcome: ApplyOutcome::Applied
            })
        );
        // Tick 2: ped_a is on cooldown, so ped_b interleaves immediately.
        assert_eq!(
            q.step(2, &mut ops),
            Some(ApplyStep {
                ped: ped_b,
                item: 0x21,
                outcome: ApplyOutcome::Applied
            })
        );
        // Ticks 3 and 4: ped_a is still on cooldown.
        assert_eq!(q.step(3, &mut ops), None);
        assert_eq!(q.step(4, &mut ops), None);
        // Tick 5: cooldown elapsed -> ped_a commits 0x12.
        assert_eq!(
            q.step(5, &mut ops),
            Some(ApplyStep {
                ped: ped_a,
                item: 0x12,
                outcome: ApplyOutcome::Applied
            })
        );
        assert!(q.is_empty());
        assert_eq!(
            ops.applied,
            vec![
                (ped_a, 0x11, None),
                (ped_b, 0x21, None),
                (ped_a, 0x12, Some((0, 0x99)))
            ]
        );
    }

    #[test]
    fn blocks_local_player_cancels_gone_ped_and_tracks_rejections() {
        let ped_a = guid(30);
        let gone = guid(40);
        let mut ops = FakeOps::new(&[(ped_a, MODEL_A)]);
        ops.puppets.insert(gone, MODEL_A);
        ops.puppets.insert(ops.local, MODEL_A);
        ops.live_models.insert(ops.local, Some(MODEL_A));
        ops.refuse.push(0xdead);
        let mut q = MetaPedItemQueue::default();

        // Local player is blocked and drained without calling put_on.
        assert_eq!(
            q.enqueue(ops.local, MODEL_A, 1, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.enqueue(ops.local, MODEL_A, 2, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.step(1, &mut ops),
            Some(ApplyStep {
                ped: ops.local,
                item: 1,
                outcome: ApplyOutcome::LocalPlayerBlocked
            })
        );
        assert!(!q.has_pending_for(ops.local));
        assert!(ops.applied.is_empty());

        // Gone ped returns PedGone and clears its remaining queued entries.
        assert_eq!(q.enqueue(gone, MODEL_A, 10, None), EnqueueResult::Queued);
        assert_eq!(q.enqueue(gone, MODEL_A, 11, None), EnqueueResult::Queued);
        assert_eq!(
            q.step(2, &mut ops),
            Some(ApplyStep {
                ped: gone,
                item: 10,
                outcome: ApplyOutcome::PedGone
            })
        );
        assert!(!q.has_pending_for(gone));

        // Rejected item increments per-ped counter and does not impose a cooldown.
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 0xdead, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 0xbeef, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.step(3, &mut ops),
            Some(ApplyStep {
                ped: ped_a,
                item: 0xdead,
                outcome: ApplyOutcome::Rejected
            })
        );
        assert_eq!(q.take_rejected(ped_a), 1);
        assert_eq!(q.take_rejected(ped_a), 0);
        assert_eq!(
            q.step(4, &mut ops),
            Some(ApplyStep {
                ped: ped_a,
                item: 0xbeef,
                outcome: ApplyOutcome::Applied
            })
        );

        // cancel_ped clears pending work, cooldown, and accumulated rejection counts.
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 0xdead, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.step(8, &mut ops),
            Some(ApplyStep {
                ped: ped_a,
                item: 0xdead,
                outcome: ApplyOutcome::Rejected
            })
        );
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 0xfeed, None),
            EnqueueResult::Queued
        );
        q.cancel_ped(ped_a);
        assert!(q.is_empty());
        assert_eq!(q.take_rejected(ped_a), 0);
        assert_eq!(
            q.enqueue(ped_a, MODEL_A, 0xfeed, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.step(9, &mut ops),
            Some(ApplyStep {
                ped: ped_a,
                item: 0xfeed,
                outcome: ApplyOutcome::Applied
            })
        );
    }

    #[test]
    fn a_placed_person_is_dressed_while_it_is_one_and_never_the_player() {
        let person = guid(60);
        let mut ops = FakeOps::new(&[(person, MODEL_A)]);
        // A placed person is no other player's copy.
        ops.puppets.clear();
        ops.placed.push(person);
        let mut q = MetaPedItemQueue::default();
        assert_eq!(q.enqueue_placed(person, MODEL_A, 0x100, None), EnqueueResult::Queued);
        assert_eq!(
            q.step(1, &mut ops),
            Some(ApplyStep { ped: person, item: 0x100, outcome: ApplyOutcome::Applied })
        );
        assert_eq!(ops.applied, vec![(person, 0x100, None)]);
        // Taken away, or its id given to another ped: what is left is dropped.
        assert_eq!(q.enqueue_placed(person, MODEL_A, 0x101, None), EnqueueResult::Queued);
        ops.placed.clear();
        assert_eq!(
            q.step(10, &mut ops),
            Some(ApplyStep { ped: person, item: 0x101, outcome: ApplyOutcome::IdentityMismatch })
        );
        assert!(!q.has_pending_for(person));
        // Never the local player, even if it were listed.
        let me = ops.local;
        ops.live_models.insert(me, Some(MODEL_A));
        ops.placed.push(me);
        assert_eq!(q.enqueue_placed(me, MODEL_A, 0x102, None), EnqueueResult::Queued);
        assert_eq!(
            q.step(20, &mut ops),
            Some(ApplyStep { ped: me, item: 0x102, outcome: ApplyOutcome::IdentityMismatch })
        );
        assert_eq!(ops.applied.len(), 1);
    }

    #[test]
    fn cancels_recycled_or_non_puppet_guid_before_put_on() {
        let recycled_model = guid(50);
        let dropped_puppet = guid(51);
        let unreadable_model = guid(52);
        let mut ops = FakeOps::new(&[
            (recycled_model, MODEL_A),
            (dropped_puppet, MODEL_A),
            (unreadable_model, MODEL_A),
        ]);
        let mut q = MetaPedItemQueue::default();

        // Enqueue two items per ped under MODEL_A.
        for &ped in &[recycled_model, dropped_puppet, unreadable_model] {
            assert_eq!(
                q.enqueue(ped, MODEL_A, 0x100, Some((0, 0x55))),
                EnqueueResult::Queued
            );
            assert_eq!(q.enqueue(ped, MODEL_A, 0x101, None), EnqueueResult::Queued);
        }

        // Before commit: GUID 50 is recycled to MODEL_B, GUID 51 stops being a puppet,
        // and GUID 52's model becomes unreadable.
        ops.live_models.insert(recycled_model, Some(MODEL_B));
        ops.puppets.remove(&dropped_puppet);
        ops.live_models.insert(unreadable_model, None);

        assert_eq!(
            q.step(1, &mut ops),
            Some(ApplyStep {
                ped: recycled_model,
                item: 0x100,
                outcome: ApplyOutcome::IdentityMismatch
            })
        );
        assert!(!q.has_pending_for(recycled_model));

        assert_eq!(
            q.step(2, &mut ops),
            Some(ApplyStep {
                ped: dropped_puppet,
                item: 0x100,
                outcome: ApplyOutcome::IdentityMismatch
            })
        );
        assert!(!q.has_pending_for(dropped_puppet));

        assert_eq!(
            q.step(3, &mut ops),
            Some(ApplyStep {
                ped: unreadable_model,
                item: 0x100,
                outcome: ApplyOutcome::IdentityMismatch
            })
        );
        assert!(!q.has_pending_for(unreadable_model));
        assert!(q.is_empty());
        assert!(ops.applied.is_empty());
    }

    #[test]
    fn forty_eight_item_wardrobe_drains_across_bounded_batches() {
        let ped = guid(77);
        let mut ops = FakeOps::new(&[(ped, MODEL_A)]);
        let mut q = MetaPedItemQueue::default();
        let wardrobe: Vec<u32> = (1..=MAX_LOOKS_ITEMS as u32).collect();

        let mut next_idx = 0usize;
        let mut tick = 1u64;
        while next_idx < wardrobe.len() || !q.is_empty() {
            while next_idx < wardrobe.len() {
                match q.enqueue(ped, MODEL_A, wardrobe[next_idx], None) {
                    EnqueueResult::Queued => next_idx += 1,
                    EnqueueResult::PedLimitReached => break,
                    other => panic!("unexpected enqueue result: {other:?}"),
                }
            }
            assert!(q.pending_for_ped(ped) <= MAX_PENDING_PER_PED);
            q.step(tick, &mut ops);
            tick += 1;
        }
        assert_eq!(ops.applied.len(), MAX_LOOKS_ITEMS);
        let applied_ids: Vec<u32> = ops.applied.iter().map(|(_, id, _)| *id).collect();
        assert_eq!(applied_ids, wardrobe);
    }

    /// The player's ped for the script tests: local, and live in `MODEL_A`.
    fn player_ops() -> (Guid, FakeOps) {
        let mut ops = FakeOps::new(&[]);
        let me = ops.local;
        ops.live_models.insert(me, Some(MODEL_A));
        (me, ops)
    }

    fn step_of(q: &mut MetaPedItemQueue, tick: u64, ops: &mut FakeOps) -> Option<ApplyOutcome> {
        q.step(tick, ops).map(|s| s.outcome)
    }

    #[test]
    fn a_look_from_the_network_never_dresses_the_local_player() {
        let (me, mut ops) = player_ops();
        // Even when the ped looks like an active puppet of the right model.
        ops.puppets.insert(me, MODEL_A);
        let mut q = MetaPedItemQueue::default();
        assert_eq!(q.enqueue(me, MODEL_A, 0x31, None), EnqueueResult::Queued);
        assert_eq!(q.enqueue(me, MODEL_A, 0x32, None), EnqueueResult::Queued);
        assert_eq!(
            step_of(&mut q, 1, &mut ops),
            Some(ApplyOutcome::LocalPlayerBlocked)
        );
        assert!(q.is_empty());
        assert!(ops.applied.is_empty());
    }

    #[test]
    fn a_blocked_network_look_leaves_the_scripts_items_for_the_same_ped() {
        let (me, mut ops) = player_ops();
        let mut q = MetaPedItemQueue::default();
        assert_eq!(q.enqueue(me, MODEL_A, 0x31, None), EnqueueResult::Queued);
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x41, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            step_of(&mut q, 1, &mut ops),
            Some(ApplyOutcome::LocalPlayerBlocked)
        );
        assert_eq!(q.pending_for_ped(me), 1);
        assert_eq!(step_of(&mut q, 2, &mut ops), Some(ApplyOutcome::Applied));
        assert_eq!(ops.applied, vec![(me, 0x41, None)]);
    }

    #[test]
    fn a_scripts_item_dresses_only_the_local_player_in_the_model_it_was_made_for() {
        let (me, mut ops) = player_ops();
        let other = guid(5);
        ops.puppets.insert(other, MODEL_A);
        ops.live_models.insert(other, Some(MODEL_A));
        let mut q = MetaPedItemQueue::default();

        // The player's ped: dressed, with the variant key it was asked with.
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x41, Some((1, 0x55))),
            EnqueueResult::Queued
        );
        assert_eq!(step_of(&mut q, 1, &mut ops), Some(ApplyOutcome::Applied));
        assert_eq!(ops.applied, vec![(me, 0x41, Some((1, 0x55)))]);

        // Someone else's ped is never dressed by a script entry, even an
        // active puppet of that model.
        assert_eq!(
            q.enqueue_own(other, MODEL_A, 0x42, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            step_of(&mut q, 2, &mut ops),
            Some(ApplyOutcome::IdentityMismatch)
        );
        assert!(q.is_empty());

        // The model changed since the item was asked for: dropped, with the
        // rest of the player's items.
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x43, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x44, None),
            EnqueueResult::Queued
        );
        ops.live_models.insert(me, Some(MODEL_B));
        assert_eq!(
            step_of(&mut q, 9, &mut ops),
            Some(ApplyOutcome::IdentityMismatch)
        );
        assert!(!q.has_pending_for(me));
        assert_eq!(ops.applied.len(), 1);
    }

    #[test]
    fn a_scripts_items_are_dropped_on_death_a_model_change_and_a_missing_ped() {
        let (me, mut ops) = player_ops();
        let mut q = MetaPedItemQueue::default();
        let both = |q: &mut MetaPedItemQueue| {
            assert_eq!(
                q.enqueue_own(me, MODEL_A, 0x41, None),
                EnqueueResult::Queued
            );
            assert_eq!(
                q.enqueue_own(me, MODEL_A, 0x42, None),
                EnqueueResult::Queued
            );
        };

        both(&mut q);
        ops.dead.push(me);
        assert_eq!(step_of(&mut q, 1, &mut ops), Some(ApplyOutcome::NotAlive));
        assert!(!q.has_pending_for(me));
        ops.dead.clear();

        both(&mut q);
        ops.changing = true;
        assert_eq!(
            step_of(&mut q, 10, &mut ops),
            Some(ApplyOutcome::ModelChanging)
        );
        assert!(!q.has_pending_for(me));
        ops.changing = false;

        both(&mut q);
        ops.live_models.remove(&me);
        assert_eq!(
            step_of(&mut q, 20, &mut ops),
            Some(ApplyOutcome::IdentityMismatch)
        );
        assert!(!q.has_pending_for(me));
        ops.live_models.insert(me, Some(MODEL_A));

        // Nothing was put on by any of those, and a fresh request works.
        assert!(ops.applied.is_empty());
        both(&mut q);
        assert_eq!(step_of(&mut q, 30, &mut ops), Some(ApplyOutcome::Applied));
    }

    #[test]
    fn a_scripts_items_share_the_pacing_and_the_caps_of_every_other_ped() {
        let (me, mut ops) = player_ops();
        let mut q = MetaPedItemQueue::default();

        // Pacing: one commit per tick, four ticks apart on the same ped.
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x41, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x42, None),
            EnqueueResult::Queued
        );
        assert_eq!(step_of(&mut q, 1, &mut ops), Some(ApplyOutcome::Applied));
        for tick in 2..5 {
            assert_eq!(step_of(&mut q, tick, &mut ops), None);
        }
        assert_eq!(step_of(&mut q, 5, &mut ops), Some(ApplyOutcome::Applied));

        // The same item asked twice is one entry.
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x51, None),
            EnqueueResult::Queued
        );
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x51, None),
            EnqueueResult::Duplicate
        );
        q.cancel_ped(me);

        // The per-ped cap counts the script's items.
        for i in 0..MAX_PENDING_PER_PED as u32 {
            assert_eq!(
                q.enqueue_own(me, MODEL_A, 0x100 + i, None),
                EnqueueResult::Queued
            );
        }
        assert_eq!(
            q.enqueue_own(me, MODEL_A, 0x200, None),
            EnqueueResult::PedLimitReached
        );

        // The global cap counts them with everyone else's.
        let mut global = MetaPedItemQueue::default();
        for p in 1..=6u64 {
            for i in 1..=MAX_PENDING_PER_PED as u32 {
                assert_eq!(
                    global.enqueue(guid(p), MODEL_A, i, None),
                    EnqueueResult::Queued
                );
            }
        }
        for i in 1..=8u32 {
            assert_eq!(
                global.enqueue_own(me, MODEL_A, i, None),
                EnqueueResult::Queued
            );
        }
        assert_eq!(global.total_pending(), MAX_PENDING_GLOBAL);
        assert_eq!(
            global.enqueue_own(me, MODEL_A, 9, None),
            EnqueueResult::GlobalLimitReached
        );
    }
}
