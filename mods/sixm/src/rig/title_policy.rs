//! Basic: apply only the stronger pre-transfer contribution on first success.
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Channels {
    pub buttons: u32,
    pub lx: f32,
    pub lt: f32,
    pub rt: f32,
}

impl Channels {
    fn valid(self) -> bool {
        (-1.0..=1.0).contains(&self.lx)
            && (0.0..=1.0).contains(&self.lt)
            && (0.0..=1.0).contains(&self.rt)
    }
}

#[derive(Clone, Copy)]
pub struct Threshold {
    pub configured: Option<f32>,
    pub fallback: Option<f32>,
}

impl Threshold {
    fn resolve(self) -> Option<f32> {
        let configured = self.configured.filter(|x| x.is_finite())?;
        let active = if configured < 0.0 {
            self.fallback?
        } else {
            configured
        };
        (0.0..=0.5).contains(&active).then_some(active)
    }
}

#[derive(Clone, Copy)]
pub struct Zone(pub Threshold, pub Threshold);

impl Zone {
    pub fn valid(&self) -> bool {
        self.inverse(0.0).is_some()
    }
    fn inverse(self, value: f32) -> Option<f32> {
        let lower = self.0.resolve()?;
        let upper = self.1.resolve()?;
        let span = 1.0 - lower - upper;
        if span <= 0.0 {
            return None;
        }
        Some(if value == 0.0 {
            0.0
        } else {
            (lower + span * value.abs()).copysign(value)
        })
    }
}

fn contribute(stock: Channels, rig: Channels, zones: [Zone; 3]) -> Option<Channels> {
    if !stock.valid() || !rig.valid() {
        return None;
    }
    let lx = zones[0].inverse(rig.lx)?;
    Some(Channels {
        buttons: stock.buttons | rig.buttons,
        lx: if lx.abs() > stock.lx.abs() {
            lx
        } else {
            stock.lx
        },
        lt: stock.lt.max(zones[1].inverse(rig.lt)?),
        rt: stock.rt.max(zones[2].inverse(rig.rt)?),
    })
}

#[derive(Default)]
struct Entry {
    key: AtomicUsize,
    last: AtomicU64,
}
#[derive(Default)]
pub struct Recent {
    entries: [Entry; 4],
    in_use: AtomicUsize,
    resetting: AtomicBool,
    ambiguous: AtomicU64,
}
impl Recent {
    // All entrants count before looking at any entry. While resetting, new
    // arrivals take stock without touching entries. Never wait for a reader.
    fn only(&self, id: usize, now: u64) -> bool {
        self.in_use.fetch_add(1, SeqCst);
        let ok = self.record(id, now);
        self.in_use.fetch_sub(1, SeqCst);
        ok
    }
    fn record(&self, id: usize, now: u64) -> bool {
        if id == 0 || now == 0 || self.resetting.load(SeqCst) {
            self.ambiguous.fetch_max(now, SeqCst);
            return false;
        }
        for entry in &self.entries {
            let key = match entry.key.compare_exchange(0, id, SeqCst, SeqCst) {
                Ok(_) => id,
                Err(key) => key,
            };
            if key != id {
                continue;
            }
            if entry.last.fetch_max(now, SeqCst) > now {
                return false;
            }
            let clear = self.entries.iter().all(|other| {
                let at = other.last.load(SeqCst);
                other.key.load(SeqCst) == id
                    || at == 0
                    || now.checked_sub(at).is_some_and(|d| d >= 1000)
            });
            return clear && !self.blocked(now);
        }
        // Fifth distinct key. Forget all addresses only with no other reader;
        // preserve a full second of stock output across the reset.
        self.ambiguous.fetch_max(now, SeqCst);
        if self
            .resetting
            .compare_exchange(false, true, SeqCst, SeqCst)
            .is_ok()
        {
            if self.in_use.load(SeqCst) == 1 {
                for entry in &self.entries {
                    entry.key.store(0, SeqCst);
                    entry.last.store(0, SeqCst);
                }
            }
            self.resetting.store(false, SeqCst);
        }
        false
    }
    pub fn multiple(&self, now: u64) -> bool {
        self.blocked(now)
            || self
                .entries
                .iter()
                .filter(|e| {
                    let t = e.last.load(SeqCst);
                    t != 0 && now.saturating_sub(t) < 1000
                })
                .count()
                > 1
    }
    fn blocked(&self, now: u64) -> bool {
        let t = self.ambiguous.load(SeqCst);
        t != 0 && now.saturating_sub(t) < 1000
    }
}
#[derive(Default)]
pub struct Slot {
    // One authority publisher; monotonic ms, zero means no valid lease.
    seq: AtomicU64,
    epoch: AtomicU64,
    oldest: AtomicU64,
    // Timestamp and digital level move together, even during an axes write.
    digital: AtomicU64,
    axes: [AtomicU64; 3],
}

#[derive(Clone, Copy)]
pub struct Snapshot {
    pub epoch: u64,
    pub oldest: u64,
    pub rig: Channels,
}

impl Slot {
    pub fn publish(&self, s: Snapshot) -> bool {
        if s.epoch == 0 || s.oldest == 0 || !s.rig.valid() {
            return false;
        }
        let version = self.seq.load(SeqCst);
        if version % 2 != 0
            || version >= u64::MAX - 1
            || self
                .seq
                .compare_exchange(version, version + 1, SeqCst, SeqCst)
                .is_err()
        {
            return false;
        }
        let last = self.epoch.load(SeqCst);
        if last > s.epoch || (last == s.epoch && self.oldest.load(SeqCst) > s.oldest) {
            self.seq.store(version + 2, SeqCst);
            return false;
        }
        if last != s.epoch {
            // Epochs only increase. Clear before changing identity so neither
            // side of the transition can see buttons from the other session.
            self.digital.store(0, SeqCst);
        }
        self.epoch.store(s.epoch, SeqCst);
        self.oldest.store(s.oldest, SeqCst);
        for (out, x) in self.axes.iter().zip([s.rig.lx, s.rig.lt, s.rig.rt]) {
            out.store(u64::from(x.to_bits()), SeqCst);
        }
        // Low 14 bits fit GameInput v0. No timestamp wrap or age extension.
        let digital = if s.oldest <= u64::MAX >> 14 {
            (s.oldest << 14) | u64::from(s.rig.buttons & 0x3ffc)
        } else {
            0
        };
        self.digital.store(digital, SeqCst);
        self.seq.store(version + 2, SeqCst);
        true
    }

    pub fn digital(&self, epoch: u64, now: u64) -> Option<(u64, u32)> {
        if epoch == 0 || self.epoch.load(SeqCst) != epoch {
            return None;
        }
        let word = self.digital.load(SeqCst);
        let at = word >> 14;
        (self.epoch.load(SeqCst) == epoch && at != 0 && now.checked_sub(at)? < 200)
            .then_some((at, (word & 0x3ffc) as u32))
    }

    // Cache is per consumer. Revoke by invalidating the independent live epoch,
    // never by merely publishing a new sample or recycling a prior epoch.
    fn get(&self, cache: &mut Option<Snapshot>, epoch: u64, now: u64) -> Option<Channels> {
        let start = self.seq.load(SeqCst);
        if start % 2 == 0 {
            let axis = |i: usize| f32::from_bits(self.axes[i].load(SeqCst) as u32);
            let sample = Snapshot {
                epoch: self.epoch.load(SeqCst),
                oldest: self.oldest.load(SeqCst),
                rig: Channels {
                    buttons: 0,
                    lx: axis(0),
                    lt: axis(1),
                    rt: axis(2),
                },
            };
            if start == self.seq.load(SeqCst) {
                *cache = Some(sample);
            }
        }
        // The analog fallback can be older than the latest release. Never
        // reuse a button from it, or drop a hold just because seq is odd.
        let (at, buttons) = self.digital(epoch, now).unwrap_or_default();
        if let Some(sample) = *cache
            && epoch != 0
            && sample.epoch == epoch
            && sample.oldest != 0
            && now.checked_sub(sample.oldest).is_some_and(|d| d < 200)
            && sample.rig.valid()
        {
            return Some(Channels {
                buttons,
                ..sample.rig
            });
        }
        if buttons == 0 {
            return None;
        }
        // Cold consumer during publication: stock axes and a fresh digital
        // level. Cache only neutral axes for the callback's final age check.
        let rig = Channels {
            buttons: 0,
            lx: 0.,
            lt: 0.,
            rt: 0.,
        };
        *cache = Some(Snapshot {
            epoch,
            oldest: at,
            rig,
        });
        Some(Channels { buttons, ..rig })
    }
}

pub struct Input<'a> {
    pub recent: &'a Recent,
    pub slot: &'a Slot,
    pub live: &'a AtomicU64,
}

impl Input<'_> {
    /// Call with the current successful stock value or None on failure. Milliseconds start at 1.
    pub fn read(
        &self,
        first: bool,
        cache: &mut Option<Snapshot>,
        receiver: usize,
        now: u64,
        stock: Option<Channels>,
        zones: [Zone; 3],
    ) -> Option<Channels> {
        let original = stock?;

        if !self.recent.only(receiver, now) || !first {
            return stock;
        }
        let epoch = self.live.load(SeqCst);
        let Some(rig) = self.slot.get(cache, epoch, now) else {
            return stock;
        };
        let mixed = contribute(original, rig, zones);
        if self.live.load(SeqCst) != epoch {
            return stock;
        }
        mixed.or(stock)
    }
}

/// Treat identity, profile and loss evidence separately from focus reopen tokens.
/// Caller must reset certification on uncertain continuity, device change or new launch.
#[derive(Default)]
pub struct Certification {
    pedal: [u8; 2],
    epoch: u64,
    after: u64,
    ready: bool,
    paused: bool,
    retired: u64,
    /// Both pedals went down and came back once with this setup. After that a
    /// new car, a reopened device or a hitch only asks for both released.
    proven: bool,
}

impl Certification {
    /// The full exercise was done once with this setup.
    pub fn proven(&self) -> bool {
        self.proven
    }
    /// Where the pedals start after a reset: the whole exercise until it has
    /// been done once, then only a release.
    fn start(&self) -> [u8; 2] {
        if self.proven { [2; 2] } else { [0; 2] }
    }
    pub fn ready(&self) -> bool {
        self.ready
    }

    /// Invalidate the live epoch before soft stop; preserve prior exercise only
    /// when identity, layout and uninterrupted physical presence are proven.
    pub fn stop(&mut self, now: u64, continuity: bool) {
        if !continuity {
            self.pedal = self.start();
        }
        self.ready = false;
        self.retired = self.retired.max(self.epoch);
        self.epoch = 0;
        self.paused = true;
        self.after = self.after.max(now);
    }
    /// Call at the *end* of a stop. Nothing observed during it can re-arm.
    /// Resume requires a newer epoch and a strictly later physical sample.
    pub fn resume(&mut self, now: u64) {
        if self.paused && now >= self.after {
            self.after = now;
            self.paused = false;
        }
    }
    /// Inputs are the existing profile's normalized output and each pedal's
    /// (pre-curve normalized travel, absolute raw displacement). Brake then gas.
    pub fn sample(
        &mut self,
        epoch: u64,
        at: u64,
        now: u64,
        rig: Channels,
        travel: [(f32, f32); 2],
    ) -> bool {
        if self.paused || epoch <= self.retired || epoch < self.epoch {
            return false;
        }
        if !rig.valid()
            || !travel
                .iter()
                .all(|(f, d)| f.is_finite() && (0.0..=1.0).contains(d))
            || epoch == 0
            || at == 0
            || !now.checked_sub(at).is_some_and(|d| d < 200)
        {
            self.stop(now, false);
            return false;
        }
        if at <= self.after {
            return false;
        }
        // A hitch: before the first exercise it starts again; after it the
        // fresh sample is as good as any.
        if self.epoch != 0 && at - self.after >= 200 && !self.proven {
            self.ready = false;
            self.pedal = [0; 2];
        }
        if self.epoch != epoch {
            self.ready = false;
            if self.epoch != 0 {
                self.pedal = self.start();
            }
            self.epoch = epoch;
        }
        self.after = at;
        let mut both = true;
        for (i, (level, (pre, raw))) in [rig.lt, rig.rt].into_iter().zip(travel).enumerate() {
            let rest = raw <= super::RELEASED && level <= super::RELEASED_LEVEL;
            both &= rest;
            match self.pedal[i] {
                0 if rest => self.pedal[i] = 1,
                1 if pre >= 0.2 && raw >= 0.04 => self.pedal[i] = 2,
                2 if rest => self.pedal[i] = 3,
                _ => {}
            }
        }
        self.ready |= both && self.pedal == [3; 2];
        self.proven |= self.ready;
        self.ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pedal_exercise_jitter_soft_stop_and_swap() {
        let mut cert = Certification::default();
        let rest = [(0.0, 0.0); 2];
        let travel = [(0.9, 0.5); 2];
        let bent = Channels { lx: 0.7, ..REST };
        assert!(!cert.sample(1, 1, 1, REST, rest));
        assert!(!cert.sample(1, 2, 2, PEDAL, [(0.2, 0.002); 2]));
        assert!(!cert.sample(1, 3, 3, REST, rest));
        assert!(!cert.sample(1, 4, 4, PEDAL, travel));
        assert!(cert.sample(1, 5, 5, bent, rest));
        cert.stop(6, true);
        cert.resume(6);
        assert!(!cert.sample(2, 6, 7, bent, rest));
        assert!(!cert.sample(2, 7, 7, PEDAL, travel));
        assert!(cert.sample(2, 8, 8, bent, rest));
        // A reopened device after the first exercise: released is enough.
        cert.stop(9, false);
        cert.resume(9);
        assert!(cert.sample(3, 10, 10, bent, rest));
    }
    fn armed() -> Certification {
        let mut cert = Certification::default();
        assert!(!cert.sample(1, 1, 1, REST, [(0., 0.); 2]));
        assert!(!cert.sample(1, 2, 2, PEDAL, [(0.9, 0.5); 2]));
        assert!(cert.sample(1, 5, 5, REST, [(0., 0.); 2]));
        cert
    }

    #[test]
    fn a_gap_before_the_first_exercise_starts_it_again() {
        for now in [205, 300] {
            let mut c = Certification::default();
            assert!(!c.sample(1, 1, 1, REST, [(0., 0.); 2]));
            assert!(!c.sample(1, 2, 2, PEDAL, [(0.9, 0.5); 2]));
            assert!(!c.sample(1, now, now, REST, [(0., 0.); 2]));
        }
    }

    #[test]
    fn after_the_first_exercise_a_hitch_keeps_driving() {
        for now in [205, 300] {
            let mut c = armed();
            assert!(c.sample(1, now, now, PEDAL, [(0.9, 0.5); 2]));
        }
    }

    #[test]
    fn after_the_first_exercise_a_new_car_or_device_only_needs_a_release() {
        let rest = [(0., 0.); 2];
        let mut c = armed();
        // A new car (new epoch) with the gas still down: not yet.
        assert!(!c.sample(2, 10, 10, PEDAL, [(0.9, 0.5); 2]));
        assert!(c.sample(2, 11, 11, REST, rest));
        // A reopened device: the same.
        c.stop(12, false);
        c.resume(12);
        assert!(!c.sample(3, 13, 13, PEDAL, [(0.9, 0.5); 2]));
        assert!(c.sample(3, 14, 14, REST, rest));
    }

    #[test]
    fn a_load_cell_brake_resting_a_little_down_counts_as_released() {
        let mut c = Certification::default();
        let resting = [(0.04, 0.04); 2];
        assert!(!c.sample(1, 1, 1, REST, resting));
        assert!(!c.sample(1, 2, 2, PEDAL, [(0.9, 0.5); 2]));
        assert!(c.sample(1, 3, 3, REST, resting));
        // A foot pressing harder than that is not released.
        let mut c = Certification::default();
        assert!(!c.sample(1, 1, 1, REST, [(0.08, 0.08); 2]));
    }

    #[test]
    fn stop_requires_a_new_sample_after_resume() {
        let mut c = armed();
        c.stop(6, true);
        let rest = [(0., 0.); 2];
        assert!(!c.sample(2, 7, 49, REST, rest));
        c.resume(50);
        assert!(!c.sample(2, 7, 50, REST, rest));
        assert!(!c.sample(2, 50, 50, REST, rest));
        assert!(!c.sample(1, 51, 51, REST, rest));
        assert!(!c.sample(2, 52, 52, PEDAL, [(0.9, 0.5); 2]));
        assert!(c.sample(2, 53, 53, REST, rest));
    }

    #[test]
    fn replacing_receivers_does_not_reuse_history() {
        let r = Recent::default();
        assert!(r.only(81, 1));
        assert!(!r.only(82, 2));
        assert!(!r.only(83, 3));
        assert!(!r.only(84, 4));
        assert!(!r.only(85, 5));
        assert!(!r.only(85, 1004));
        assert!(r.only(85, 1005));
    }
    const REST: Channels = Channels {
        buttons: 0,
        lx: 0.0,
        lt: 0.0,
        rt: 0.0,
    };
    const PEDAL: Channels = Channels {
        buttons: 0,
        lx: -0.5,
        lt: 0.0,
        rt: 1.0,
    };
    const ZERO: Threshold = Threshold {
        configured: Some(0.0),
        fallback: None,
    };
    const ZONES: [Zone; 3] = [Zone(ZERO, ZERO); 3];

    #[test]
    fn successful_first_only_and_stock_after_ambiguity() {
        let recent = Recent::default();
        let slot = Slot::default();
        let live = AtomicU64::new(5);
        let input = Input {
            recent: &recent,
            slot: &slot,
            live: &live,
        };

        let mut cache = None;
        let both = Channels { lt: 0.7, ..PEDAL };
        assert!(slot.publish(Snapshot {
            oldest: 1,
            epoch: 5,
            rig: both
        }));
        assert_eq!(input.read(true, &mut cache, 75, 1, None, ZONES), None);
        assert_eq!(
            input.read(true, &mut cache, 75, 1, Some(REST), ZONES),
            Some(both)
        );
        assert_eq!(
            input.read(false, &mut cache, 75, 2, Some(REST), ZONES),
            Some(REST)
        );
        let mut read = |id, at| input.read(true, &mut cache, id, at, Some(REST), ZONES);
        assert_eq!(read(81, 3), Some(REST));
        assert!(slot.publish(Snapshot {
            oldest: 1000,
            epoch: 5,
            rig: both
        }));
        assert_eq!(read(75, 1002), Some(REST));
        assert_eq!(read(75, 1003), Some(both));
        assert_eq!(read(75, 1200), Some(REST));
        assert!(slot.publish(Snapshot {
            oldest: 1201,
            epoch: 5,
            rig: both
        }));
        assert_eq!(read(75, 1201), Some(both));
        live.store(0, SeqCst);
        assert_eq!(read(75, 1202), Some(REST));
    }

    #[test]
    fn digital_merge_uses_fresh_stock_through_takeover_stop_and_release() {
        let recent = Recent::default();
        let slot = Slot::default();
        let live = AtomicU64::new(5);
        let input = Input {
            recent: &recent,
            slot: &slot,
            live: &live,
        };
        let mut cache = None;
        let mut read = |first, now, buttons| {
            let stock = Channels {
                buttons,
                lx: -1.,
                ..REST
            };
            input
                .read(first, &mut cache, 7, now, Some(stock), ZONES)
                .unwrap()
        };
        let publish = |oldest, buttons| {
            slot.publish(Snapshot {
                oldest,
                epoch: 5,
                rig: Channels {
                    buttons,
                    lx: 0.3,
                    ..REST
                },
            })
        };
        assert!(publish(1, 0x0404));
        let mixed = read(true, 1, 0x8000_0004);
        assert_eq!(mixed.buttons, 0x8000_0404);
        assert_eq!(mixed.lx, -1.);
        assert_eq!(read(false, 2, 8).buttons, 8);
        assert_eq!(read(true, 200, 0).buttons, 0x0404);
        assert_eq!(read(true, 201, 8).buttons, 8);
        assert!(publish(202, 0));
        assert_eq!(read(true, 202, 4).buttons, 4);
        assert!(publish(203, 0x0400));
        assert_eq!(read(true, 203, 0).buttons, 0x0400);
        live.store(6, SeqCst);
        assert_eq!(read(true, 204, 0).buttons, 0);
    }

    #[test]
    fn busy_axes_never_replay_released_or_unplugged_buttons() {
        let slot = Slot::default();
        let mut a = None;
        let mut b = None;
        let publish = |epoch, oldest, buttons| {
            assert!(slot.publish(Snapshot {
                epoch,
                oldest,
                rig: Channels { buttons, ..PEDAL },
            }));
        };
        let held = Channels {
            buttons: 4,
            ..PEDAL
        };
        publish(5, 10, 4);
        assert_eq!(slot.get(&mut a, 5, 10), Some(held));
        assert_eq!(a.unwrap().rig.buttons, 0);
        publish(5, 11, 0); // released or disconnected
        assert_eq!(slot.get(&mut b, 5, 11), Some(PEDAL));
        slot.seq.store(5, SeqCst);
        assert_eq!(slot.get(&mut a, 5, 12), Some(PEDAL));
        slot.seq.store(6, SeqCst);
        publish(5, 13, 4);
        slot.seq.store(9, SeqCst);
        for cache in [&mut a, &mut b] {
            assert_eq!(slot.get(cache, 5, 14), Some(held));
        }
        let cold = Channels { buttons: 4, ..REST };
        assert_eq!(slot.get(&mut None, 5, 14), Some(cold));
        assert_eq!(slot.get(&mut a, 5, 212), Some(cold));
        assert_eq!(slot.get(&mut a, 5, 213), None);
        assert_eq!(slot.get(&mut b, 6, 14), None);
        slot.seq.store(10, SeqCst);
        publish(6, 15, 8);
        slot.seq.store(13, SeqCst);
        assert_eq!(slot.get(&mut b, 5, 15), Some(PEDAL));
        assert_eq!(slot.get(&mut b, 6, 15).unwrap().buttons, 8);
        assert_eq!(slot.digital(5, 15), None);
    }

    #[test]
    fn overlapping_publish_never_extends_age_or_epoch() {
        let slot = Slot::default();
        let mut cache = None;
        assert!(slot.publish(Snapshot {
            oldest: 10,
            epoch: 5,
            rig: PEDAL
        }));
        assert_eq!(slot.get(&mut cache, 5, 10), Some(PEDAL));
        slot.seq.store(3, SeqCst);
        slot.axes[0].store(0, SeqCst);
        assert_eq!(slot.get(&mut cache, 5, 209), Some(PEDAL));
        assert_eq!(slot.get(&mut cache, 5, 210), None);
        assert_eq!(slot.get(&mut cache, 6, 110), None);
        assert_eq!(slot.get(&mut None, 5, 110), None);
    }

    #[test]
    fn distinct_callers_share_recent_but_not_pass_or_cache() {
        let recent = Recent::default();
        std::thread::scope(|scope| {
            for id in [4, 32] {
                let r = &recent;

                scope.spawn(move || {
                    r.only(id, 5);
                });
            }
        });
        assert!(!recent.only(32, 1004));
        assert!(recent.only(32, 1005));
        assert!(!recent.only(4, 2));
        assert!(!recent.only(77, 1006));
        assert!(!recent.only(99, 2000));
        assert!(!recent.only(77, 2999));
        assert!(!recent.only(4, 3000));
    }

    #[test]
    fn delayed_writer_cannot_replace_new_session() {
        let slot = Slot::default();
        assert!(slot.publish(Snapshot {
            epoch: 7,
            oldest: 80,
            rig: REST
        }));
        assert!(!slot.publish(Snapshot {
            epoch: 6,
            oldest: 100,
            rig: PEDAL
        }));
        assert!(!slot.publish(Snapshot {
            epoch: 7,
            oldest: 79,
            rig: PEDAL
        }));
        assert_eq!(slot.get(&mut None, 7, 110), Some(REST));
    }

    #[test]
    fn fallback_sign_zero_ties_and_invalid_thresholds() {
        let lower = Threshold {
            configured: Some(-1.0),
            fallback: Some(0.25),
        };
        let z = Zone(lower, ZERO);
        assert_eq!(z.inverse(-0.5), Some(-0.625));
        assert_eq!(z.inverse(0.0), Some(0.0));
        let stock = Channels {
            buttons: 0,
            lx: 0.625,
            lt: 0.4,
            rt: 0.1,
        };
        assert_eq!(
            contribute(stock, PEDAL, [z; 3]),
            Some(Channels { rt: 1.0, ..stock })
        );
        for bad in [
            None,
            Some(f32::NAN),
            Some(f32::INFINITY),
            Some(0.51),
            Some(-0.1),
        ] {
            assert_eq!(
                Zone(
                    Threshold {
                        fallback: bad,
                        ..lower
                    },
                    ZERO
                )
                .inverse(0.0),
                None
            );
        }
        let half = Threshold {
            configured: Some(0.5),
            ..ZERO
        };
        assert_eq!(Zone(half, half).inverse(0.5), None);
        assert_eq!(
            Zone(
                Threshold {
                    configured: None,
                    ..lower
                },
                ZERO
            )
            .inverse(0.5),
            None
        );
    }
}
