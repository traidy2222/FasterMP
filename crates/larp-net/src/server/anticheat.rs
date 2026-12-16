//! Server-side god mode detection.
//!
//! Compares PvP impacts relayed to each player against the health and death
//! states that player reports back. Runs purely on the server so external mod
//! menus (invincibility/damage-proof toggles, auto-heal loops) and memory
//! editors are caught without trusting the client.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::proto::{PlayerState, ServerMsg, flags};

/// Reason shown to the kicked player.
pub const KICK_REASON: &str = "god mode detected";

/// Public chat announcement broadcast when anticheat kicks `name` for god mode.
pub fn announcement(name: &str) -> ServerMsg {
    let safe: String = name
        .chars()
        .filter(|c| !c.is_control() && !matches!(*c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        .take(32)
        .collect();
    let who = if safe.trim().is_empty() { "player" } else { safe.trim() };
    ServerMsg::Event {
        name: "chat:add".into(),
        args: vec![serde_json::json!({
            "kind": "server",
            "text": format!("{who} was kicked by anticheat for god mode"),
        })],
    }
}

/// Ignore impacts right after joining while the player's ped finishes loading.
const JOIN_GRACE: Duration = Duration::from_secs(2);
/// Ignore impacts right after respawning (in-flight hits from before death).
const RESPAWN_GRACE: Duration = Duration::from_secs(3);
/// Minimum and maximum time given for a relayed impact to show up in a state.
const SETTLE_MIN: Duration = Duration::from_millis(600);
const SETTLE_MAX: Duration = Duration::from_secs(3);
/// Extra margin on top of `2 * rtt` for frame time and datagram cadence.
const SETTLE_MARGIN: Duration = Duration::from_millis(450);
/// A gap longer than this between states looks like a client freeze/stall:
/// push pending impacts' settlement deadlines back instead of faulting lag.
const STALL_GAP: Duration = Duration::from_secs(2);
/// Rolling window for settled PvP hits and observed health changes.
const WINDOW: Duration = Duration::from_secs(15);
/// Tolerance before the earliest settled hit when counting observed HP loss.
const LOSS_LEAD: Duration = Duration::from_millis(500);

/// Ignore tiny scratches that natural regeneration or rounding can hide.
const MIN_HIT_DAMAGE: i32 = 5;
/// Cap how much one hit can count toward the window so one freak hit cannot
/// trip the detector on its own.
const MAX_SINGLE_HIT_CREDIT: i32 = 100;

/// Invincibility / frozen-HP thresholds.
/// GTA VI bullets commonly hit for 10-17 HP, so 3+ hits totaling >=40 dmg over
/// >=600 ms kicks within ~1-2 seconds without tripping on single-frame bursts.
const INVINCIBLE_MIN_HITS: usize = 3;
const INVINCIBLE_MIN_SPAN: Duration = Duration::from_millis(600);
const INVINCIBLE_MIN_DAMAGE: i32 = 40;

/// Combat auto-heal / heal-spam thresholds.
const AUTO_HEAL_MIN_HITS: usize = 4;
const AUTO_HEAL_MIN_SPAN: Duration = Duration::from_millis(1200);
const AUTO_HEAL_MIN_DAMAGE: i32 = 160;
const AUTO_HEAL_MIN_GAIN: i32 = 100;
const AUTO_HEAL_MIN_HEALTH: i16 = 100;

/// Normal GTA VI ped health is capped around 200; values past this indicate
/// memory-edited max health.
const MAX_LEGIT_HEALTH: i16 = 1000;
const ABNORMAL_HEALTH_SAMPLES: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detection {
    Invincible { hits: usize, damage: i32, lost: i32 },
    AutoHeal { hits: usize, damage: i32, healed: i32 },
    AbnormalHealth { health: i16 },
}

impl Detection {
    pub fn detail(self) -> String {
        match self {
            Self::Invincible { hits, damage, lost } => {
                format!("god mode (absorbed {damage} dmg across {hits} hits, lost {lost} hp)")
            }
            Self::AutoHeal { hits, damage, healed } => {
                format!("auto-heal (absorbed {damage} dmg across {hits} hits, healed {healed} hp in combat)")
            }
            Self::AbnormalHealth { health } => {
                format!("abnormal health ({health} hp)")
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PendingHit {
    at: Instant,
    settle_at: Instant,
    damage: i32,
}

#[derive(Clone, Copy)]
struct SettledHit {
    at: Instant,
    damage: i32,
}

#[derive(Clone, Copy)]
struct HealthChange {
    at: Instant,
    amount: i32,
}

/// Per-peer god mode detector.
pub struct GodModeGuard {
    grace_until: Instant,
    dead: bool,
    kicked: bool,
    last_health: Option<i16>,
    last_state_at: Option<Instant>,
    high_health_streak: u8,
    pending: VecDeque<PendingHit>,
    settled: VecDeque<SettledHit>,
    losses: VecDeque<HealthChange>,
    gains: VecDeque<HealthChange>,
}

impl GodModeGuard {
    pub fn new(now: Instant) -> Self {
        Self {
            grace_until: now + JOIN_GRACE,
            dead: false,
            kicked: false,
            last_health: None,
            last_state_at: None,
            high_health_streak: 0,
            pending: VecDeque::new(),
            settled: VecDeque::new(),
            losses: VecDeque::new(),
            gains: VecDeque::new(),
        }
    }

    /// Clears combat tracking (used on death, respawn, or toggling anticheat).
    pub fn reset(&mut self) {
        self.high_health_streak = 0;
        self.pending.clear();
        self.settled.clear();
        self.losses.clear();
        self.gains.clear();
    }

    pub fn mark_kicked(&mut self) -> bool {
        let was = self.kicked;
        self.kicked = true;
        !was
    }

    pub fn on_died(&mut self) {
        self.dead = true;
        self.last_health = Some(0);
        self.reset();
    }

    pub fn on_respawned(&mut self, now: Instant) {
        self.dead = false;
        self.grace_until = self.grace_until.max(now + RESPAWN_GRACE);
        self.last_health = None;
        self.reset();
    }

    /// Records a PvP impact relayed to this player.
    pub fn on_impact(&mut self, now: Instant, damage: i32, rtt: Duration) {
        if self.kicked || self.dead || now < self.grace_until || damage < MIN_HIT_DAMAGE {
            return;
        }
        // Wait until we have at least one living state baseline before judging.
        if !self.last_health.is_some_and(|h| h > 0) {
            return;
        }
        let delay = settle_delay(rtt);
        self.pending.push_back(PendingHit {
            at: now,
            settle_at: now + delay,
            damage: damage.min(MAX_SINGLE_HIT_CREDIT),
        });
        while self.pending.len() > 64 {
            self.pending.pop_front();
        }
    }

    /// Processes a freshly received `PlayerState` from this player.
    pub fn on_state(&mut self, now: Instant, state: &PlayerState, rtt: Duration) -> Option<Detection> {
        if self.kicked {
            return None;
        }
        let dead_now = state.flags & flags::DEAD != 0 || state.health <= 0;
        let prev_state_at = self.last_state_at.replace(now);
        if dead_now {
            self.on_died();
            return None;
        }
        if self.dead {
            // Transitioned from dead back to alive via state update.
            self.on_respawned(now);
            self.last_health = Some(state.health);
            return None;
        }

        // Abnormal health cap check (memory-edited max health).
        if state.health > MAX_LEGIT_HEALTH {
            self.high_health_streak = self.high_health_streak.saturating_add(1);
            if self.high_health_streak >= ABNORMAL_HEALTH_SAMPLES {
                return Some(Detection::AbnormalHealth { health: state.health });
            }
        } else {
            self.high_health_streak = 0;
        }

        // If the client stalled/froze for a while, give pending impacts a fresh
        // window to land once it resumes sending states.
        if let Some(prev_at) = prev_state_at
            && now.saturating_duration_since(prev_at) > STALL_GAP
        {
            let defer_to = now + settle_delay(rtt);
            for hit in &mut self.pending {
                if hit.settle_at < defer_to {
                    hit.settle_at = defer_to;
                }
            }
        }

        // Track health deltas only outside grace so spawn/respawn fills don't
        // look like combat heals.
        if let Some(prev_hp) = self.last_health
            && now >= self.grace_until
        {
            if state.health < prev_hp {
                self.losses.push_back(HealthChange { at: now, amount: i32::from(prev_hp - state.health) });
            } else if state.health > prev_hp {
                self.gains.push_back(HealthChange { at: now, amount: i32::from(state.health - prev_hp) });
            }
        }
        self.last_health = Some(state.health);

        // Settle impacts whose deadline has passed now that we have a fresh
        // post-deadline state from this client.
        while let Some(&front) = self.pending.front() {
            if now >= front.settle_at {
                self.pending.pop_front();
                self.settled.push_back(SettledHit { at: front.at, damage: front.damage });
            } else {
                break;
            }
        }

        self.prune(now);
        self.evaluate(state.health)
    }

    fn prune(&mut self, now: Instant) {
        let cutoff = now.checked_sub(WINDOW);
        let expired = |at: Instant| cutoff.is_some_and(|c| at < c);
        while self.settled.front().is_some_and(|h| expired(h.at)) {
            self.settled.pop_front();
        }
        while self.losses.front().is_some_and(|c| expired(c.at)) {
            self.losses.pop_front();
        }
        while self.gains.front().is_some_and(|c| expired(c.at)) {
            self.gains.pop_front();
        }
    }

    fn evaluate(&self, current_health: i16) -> Option<Detection> {
        let (first, last) = (self.settled.front()?, self.settled.back()?);
        let hits = self.settled.len();
        let span = last.at.saturating_duration_since(first.at);
        let damage: i32 = self.settled.iter().map(|h| h.damage).sum();

        let loss_since = first.at.checked_sub(LOSS_LEAD).unwrap_or(first.at);
        let lost: i32 = self.losses.iter().filter(|c| c.at >= loss_since).map(|c| c.amount).sum();

        if hits >= INVINCIBLE_MIN_HITS
            && span >= INVINCIBLE_MIN_SPAN
            && damage >= INVINCIBLE_MIN_DAMAGE
            && lost.saturating_mul(4) < damage
        {
            return Some(Detection::Invincible { hits, damage, lost });
        }

        let healed: i32 = self.gains.iter().filter(|c| c.at >= first.at).map(|c| c.amount).sum();
        if hits >= AUTO_HEAL_MIN_HITS
            && span >= AUTO_HEAL_MIN_SPAN
            && damage >= AUTO_HEAL_MIN_DAMAGE
            && healed >= AUTO_HEAL_MIN_GAIN
            && current_health >= AUTO_HEAL_MIN_HEALTH
        {
            return Some(Detection::AutoHeal { hits, damage, healed });
        }

        None
    }
}

fn settle_delay(rtt: Duration) -> Duration {
    (rtt.saturating_mul(2) + SETTLE_MARGIN).clamp(SETTLE_MIN, SETTLE_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alive(health: i16) -> PlayerState {
        PlayerState { health, ..PlayerState::default() }
    }

    fn dead_state() -> PlayerState {
        PlayerState { health: 0, flags: flags::DEAD, ..PlayerState::default() }
    }

    #[test]
    fn catches_god_mode_absorbing_pvp_hits() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        // Past join grace with a healthy baseline.
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt), None);

        // 3 rifle hits of 15 damage across 1 second while player streams states; health never moves.
        g.on_impact(t, 15, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(500), &alive(200), rtt), None);
        g.on_impact(t + Duration::from_millis(500), 15, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(1), &alive(200), rtt), None);
        g.on_impact(t + Duration::from_secs(1), 15, rtt);

        // Before the 3rd hit settles: not flagged yet.
        assert_eq!(g.on_state(t + Duration::from_millis(1300), &alive(200), rtt), None);
        // Once settled with fresh states (~600ms after 3rd hit): detected.
        assert_eq!(
            g.on_state(t + Duration::from_millis(1650), &alive(200), rtt),
            Some(Detection::Invincible { hits: 3, damage: 45, lost: 0 })
        );
    }

    #[test]
    fn allows_legit_damage_and_death() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(80);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt), None);

        // Legit player loses HP on each hit and dies on the 4th.
        g.on_impact(t, 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(200), &alive(150), rtt), None);
        g.on_impact(t + Duration::from_secs(1), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(1200), &alive(100), rtt), None);
        g.on_impact(t + Duration::from_secs(2), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(2200), &alive(50), rtt), None);
        assert_eq!(g.on_state(t + Duration::from_secs(4), &alive(50), rtt), None);

        g.on_impact(t + Duration::from_secs(4), 50, rtt);
        assert_eq!(g.on_state(t + Duration::from_millis(4200), &dead_state(), rtt), None);
    }

    #[test]
    fn catches_combat_auto_heal_loop() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt), None);

        // Player takes 50 damage four times over 1.8s, dropping to 150 then healing back to 200 each time.
        for i in 0..4u64 {
            let at = t + Duration::from_millis(i * 600);
            g.on_impact(at, 50, rtt);
            assert_eq!(g.on_state(at + Duration::from_millis(100), &alive(150), rtt), None);
            assert_eq!(g.on_state(at + Duration::from_millis(250), &alive(200), rtt), None);
        }

        assert_eq!(
            g.on_state(t + Duration::from_millis(2500), &alive(200), rtt),
            Some(Detection::AutoHeal { hits: 4, damage: 200, healed: 200 })
        );
    }

    #[test]
    fn catches_abnormal_health_cap() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(40);
        let mut g = GodModeGuard::new(t0);
        assert_eq!(g.on_state(t0 + Duration::from_millis(100), &alive(5000), rtt), None);
        assert_eq!(g.on_state(t0 + Duration::from_millis(200), &alive(5000), rtt), None);
        assert_eq!(
            g.on_state(t0 + Duration::from_millis(300), &alive(5000), rtt),
            Some(Detection::AbnormalHealth { health: 5000 })
        );
    }

    #[test]
    fn stalled_client_does_not_false_positive() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt), None);

        // Client freezes for 4 seconds while taking 3 hits.
        g.on_impact(t + Duration::from_millis(100), 60, rtt);
        g.on_impact(t + Duration::from_millis(1100), 60, rtt);
        g.on_impact(t + Duration::from_millis(2100), 60, rtt);

        // First stale packet after unfreeze must defer settlement, not kick.
        assert_eq!(g.on_state(t + Duration::from_secs(4), &alive(200), rtt), None);
        // Next tick applies the queued damage cleanly.
        assert_eq!(g.on_state(t + Duration::from_millis(4100), &alive(20), rtt), None);
        assert_eq!(g.on_state(t + Duration::from_secs(6), &alive(20), rtt), None);
    }

    #[test]
    fn ignores_join_grace_respawn_grace_and_single_bursts() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(50);
        let mut g = GodModeGuard::new(t0);
        // During join grace: ignored.
        assert_eq!(g.on_state(t0 + Duration::from_millis(100), &alive(200), rtt), None);
        g.on_impact(t0 + Duration::from_millis(200), 80, rtt);
        g.on_impact(t0 + Duration::from_millis(900), 80, rtt);
        g.on_impact(t0 + Duration::from_millis(1800), 80, rtt);
        assert_eq!(g.on_state(t0 + Duration::from_secs(5), &alive(200), rtt), None);

        // Single-tick burst (span < 1.5s): ignored even past grace.
        let t = t0 + Duration::from_secs(6);
        g.on_impact(t, 80, rtt);
        g.on_impact(t + Duration::from_millis(100), 80, rtt);
        g.on_impact(t + Duration::from_millis(200), 80, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(3), &alive(200), rtt), None);

        // After death + respawn grace: ignored.
        g.on_died();
        g.on_respawned(t + Duration::from_secs(4));
        assert_eq!(g.on_state(t + Duration::from_millis(4100), &alive(200), rtt), None);
        g.on_impact(t + Duration::from_millis(4500), 80, rtt);
        g.on_impact(t + Duration::from_millis(5500), 80, rtt);
        g.on_impact(t + Duration::from_millis(6500), 80, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(10), &alive(200), rtt), None);
    }

    #[test]
    fn respects_high_rtt_settlement() {
        let t0 = Instant::now();
        let rtt = Duration::from_millis(800); // settle_delay = 2050ms
        let mut g = GodModeGuard::new(t0);
        let t = t0 + Duration::from_secs(3);
        assert_eq!(g.on_state(t, &alive(200), rtt), None);

        g.on_impact(t, 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(1), &alive(200), rtt), None);
        g.on_impact(t + Duration::from_secs(1), 20, rtt);
        assert_eq!(g.on_state(t + Duration::from_secs(2), &alive(200), rtt), None);
        g.on_impact(t + Duration::from_secs(2), 20, rtt);

        // At t+3.5s (1.5s after 3rd hit), high-RTT client hasn't settled yet.
        assert_eq!(g.on_state(t + Duration::from_millis(3500), &alive(200), rtt), None);
        // Client reports the HP drop at t+3.9s (within 2050ms settle window).
        assert_eq!(g.on_state(t + Duration::from_millis(3900), &alive(140), rtt), None);
        assert_eq!(g.on_state(t + Duration::from_secs(5), &alive(140), rtt), None);
    }
}
