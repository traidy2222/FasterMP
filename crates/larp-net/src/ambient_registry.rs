//! Candidate ambient authority registry. Used by the live server in shadow mode
//! (observation only; never enforces or alters gameplay).
//! One reliable, ordered producer stream per lease. Birth serials increase per
//! kind; a native handle or a model hash is NOT a birth serial. All times are
//! server monotonic ticks. Limits apply globally per registry (server boot).
use std::collections::{BTreeMap, BTreeSet};

/// Width and height of one square spatial cell in metres.
pub const CELL_SIZE: f64 = 128.0;

#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
pub struct Cell {
    pub instance: u32,
    pub x: i32,
    pub y: i32,
}
impl Cell {
    pub fn at(instance: u32, x: f32, y: f32) -> Option<Self> {
        fn index(p: f32) -> Option<i32> {
            let q = (f64::from(p) / CELL_SIZE).floor();
            (q >= i32::MIN as f64 && q <= i32::MAX as f64).then_some(q as i32)
        }
        Some(Self {
            instance,
            x: index(x)?,
            y: index(y)?,
        })
    }

    /// World-space centre `(x, y)` of this cell in metres.
    pub fn center(self) -> (f64, f64) {
        (
            (f64::from(self.x) + 0.5) * CELL_SIZE,
            (f64::from(self.y) + 0.5) * CELL_SIZE,
        )
    }

    /// Squared horizontal distance in metres² from `(x, y)` to this cell's centre.
    pub fn dist_sq_to(self, x: f32, y: f32) -> f64 {
        let (cx, cy) = self.center();
        let dx = cx - f64::from(x);
        let dy = cy - f64::from(y);
        dx * dx + dy * dy
    }

    /// All cells in `instance` whose centres lie within `radius` metres of `(x, y)`,
    /// ordered nearest-first (ties broken by `Cell` order).
    pub fn within_radius(instance: u32, x: f32, y: f32, radius: f32) -> Vec<Self> {
        if !x.is_finite() || !y.is_finite() || !radius.is_finite() || radius < 0.0 {
            return Vec::new();
        }
        let Some(origin) = Self::at(instance, x, y) else {
            return Vec::new();
        };
        let r = f64::from(radius);
        let r2 = r * r;
        // Clamp span so an extreme radius cannot blow up iteration.
        let span = ((r / CELL_SIZE).ceil() as i32).clamp(0, 16);
        let mut cells = Vec::new();
        for dx in -span..=span {
            let Some(cx) = origin.x.checked_add(dx) else {
                continue;
            };
            for dy in -span..=span {
                let Some(cy) = origin.y.checked_add(dy) else {
                    continue;
                };
                let cell = Self {
                    instance,
                    x: cx,
                    y: cy,
                };
                let d2 = cell.dist_sq_to(x, y);
                if d2 <= r2 {
                    cells.push((d2, cell));
                }
            }
        }
        cells.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        cells.into_iter().map(|(_, c)| c).collect()
    }
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct Lease {
    pub boot: u64,
    pub cell: Cell,
    pub session: u64,
    pub generation: u64,
}
#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
pub enum Kind {
    Car,
    Ped,
}
#[derive(Debug, Clone, Copy, Ord, PartialOrd, Eq, PartialEq)]
pub struct Id(pub u64, pub u64);
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Error {
    Busy,
    Stale,
    Limit,
    Invalid,
}
type R<T> = Result<T, Error>;
struct Holder {
    lease: Lease,
    until: u64,
    high: [u64; 2],
    receipts: BTreeMap<(Kind, u64), Id>,
}
#[derive(Clone, Copy)]
struct Entity {
    cell: Cell,
    kind: Kind,
    model: u64,
    partner: Option<Id>,
    /// `(lease_generation, birth)` when enrolled under a lease, for O(log n) cleanup.
    receipt: Option<(u64, u64)>,
}
pub struct Registry {
    boot: u64,
    next: u64,
    lease_cap: usize,
    entity_cap: usize,
    holders: BTreeMap<Cell, Holder>,
    /// Reverse index from session to currently tracked cells for O(held) release.
    session_cells: BTreeMap<u64, BTreeSet<Cell>>,
    /// Conservative lower bound on the earliest `until` in `holders`.
    next_expiry: u64,
    entities: BTreeMap<Id, Entity>,
}
impl Registry {
    pub fn new(boot: u64, lease_cap: usize, entity_cap: usize) -> Self {
        Self {
            boot,
            next: 0,
            lease_cap,
            entity_cap,
            holders: BTreeMap::new(),
            session_cells: BTreeMap::new(),
            next_expiry: u64::MAX,
            entities: BTreeMap::new(),
        }
    }
    fn serial(&mut self) -> R<u64> {
        self.next = self.next.checked_add(1).ok_or(Error::Limit)?;
        Ok(self.next)
    }
    fn insert_holder(&mut self, cell: Cell, holder: Holder) {
        let session = holder.lease.session;
        let until = holder.until;
        if let Some(old) = self.holders.insert(cell, holder) {
            if let Some(set) = self.session_cells.get_mut(&old.lease.session) {
                set.remove(&cell);
                if set.is_empty() {
                    self.session_cells.remove(&old.lease.session);
                }
            }
        }
        self.session_cells.entry(session).or_default().insert(cell);
        self.next_expiry = self.next_expiry.min(until);
    }
    fn remove_holder(&mut self, cell: Cell) -> Option<Holder> {
        let old = self.holders.remove(&cell)?;
        if let Some(set) = self.session_cells.get_mut(&old.lease.session) {
            set.remove(&cell);
            if set.is_empty() {
                self.session_cells.remove(&old.lease.session);
            }
        }
        Some(old)
    }
    /// Removes and returns all leases expired at `now`. Leaves entities intact.
    pub fn expire(&mut self, now: u64) -> Vec<Lease> {
        if now < self.next_expiry {
            return Vec::new();
        }
        let mut expired = Vec::new();
        let mut min_until = u64::MAX;
        for (&cell, h) in &self.holders {
            if now >= h.until {
                expired.push(cell);
            } else {
                min_until = min_until.min(h.until);
            }
        }
        self.next_expiry = min_until;
        expired
            .into_iter()
            .filter_map(|cell| self.remove_holder(cell).map(|h| h.lease))
            .collect()
    }
    /// Active lease holding `cell` at `now`, if any.
    pub fn holder(&self, cell: Cell, now: u64) -> Option<Lease> {
        self.holders
            .get(&cell)
            .filter(|h| now < h.until)
            .map(|h| h.lease)
    }
    /// Number of currently live cell leases at `now`.
    pub fn cells_held(&self, now: u64) -> usize {
        if now < self.next_expiry {
            return self.holders.len();
        }
        self.holders.values().filter(|h| now < h.until).count()
    }
    /// Number of tracked live entities in the registry.
    pub fn entity_count(&self) -> usize {
        self.entities.len()
    }
    /// Live cells currently held by `session` at `now`.
    pub fn held_by(&self, session: u64, now: u64) -> Vec<Cell> {
        let Some(cells) = self.session_cells.get(&session) else {
            return Vec::new();
        };
        cells
            .iter()
            .copied()
            .filter(|c| self.holders.get(c).is_some_and(|h| now < h.until))
            .collect()
    }
    /// Number of live cells currently held by `session` at `now`.
    pub fn held_count(&self, session: u64, now: u64) -> usize {
        let Some(cells) = self.session_cells.get(&session) else {
            return 0;
        };
        if now < self.next_expiry {
            return cells.len();
        }
        cells
            .iter()
            .filter(|c| self.holders.get(c).is_some_and(|h| now < h.until))
            .count()
    }
    /// Sessions that currently have at least one tracked cell entry.
    pub fn active_sessions(&self) -> Vec<u64> {
        self.session_cells.keys().copied().collect()
    }
    /// Does not transfer entities to another cell or drop them on owner loss.
    pub fn claim(&mut self, cell: Cell, session: u64, now: u64, ttl: u64) -> R<Lease> {
        let until = now
            .checked_add(ttl)
            .filter(|_| ttl != 0 && session != 0)
            .ok_or(Error::Invalid)?;
        if let Some(h) = self.holders.get_mut(&cell) {
            if now < h.until {
                if h.lease.session != session {
                    return Err(Error::Busy);
                }
                h.until = h.until.max(until);
                return Ok(h.lease);
            }
        }
        self.expire(now);
        if self.holders.len() >= self.lease_cap {
            return Err(Error::Limit);
        }
        let lease = Lease {
            boot: self.boot,
            cell,
            session,
            generation: self.serial()?,
        };
        self.insert_holder(
            cell,
            Holder {
                lease,
                until,
                high: [0; 2],
                receipts: BTreeMap::new(),
            },
        );
        Ok(lease)
    }
    fn valid(&self, l: Lease, now: u64) -> R<&Holder> {
        self.holders
            .get(&l.cell)
            .filter(|h| h.lease == l && now < h.until)
            .ok_or(Error::Stale)
    }
    pub fn release(&mut self, l: Lease, now: u64) -> R<()> {
        self.valid(l, now)?;
        self.remove_holder(l.cell);
        Ok(())
    }
    /// Releases `cell` if currently held by `session` at `now`. Leaves entities intact.
    pub fn release_cell(&mut self, cell: Cell, session: u64, now: u64) -> Option<Lease> {
        let live = self
            .holders
            .get(&cell)
            .is_some_and(|h| h.lease.session == session && now < h.until);
        if !live {
            return None;
        }
        self.remove_holder(cell).map(|h| h.lease)
    }
    /// Releases all cells held by `session`. Returns leases that were live at `now`.
    /// Leaves existing entities intact.
    pub fn release_session(&mut self, session: u64, now: u64) -> Vec<Lease> {
        let Some(cells) = self.session_cells.remove(&session) else {
            return Vec::new();
        };
        let mut released = Vec::new();
        for cell in cells {
            if let Some(h) = self.holders.remove(&cell) {
                if now < h.until {
                    released.push(h.lease);
                }
            }
        }
        released
    }
    /// Claims unclaimed cells within `radius` of `(x, y)` in `instance` for `session`,
    /// nearest-first, up to `max_per_session` total live cells held by `session`.
    /// Already-held cells in range are renewed; `eligible` gates new claims (e.g. hold-off).
    /// Returns only the newly acquired leases.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_around(
        &mut self,
        session: u64,
        instance: u32,
        x: f32,
        y: f32,
        radius: f32,
        max_per_session: usize,
        now: u64,
        ttl: u64,
        eligible: impl Fn(Cell) -> bool,
    ) -> Vec<Lease> {
        let mut acquired = Vec::new();
        let mut held = self.held_count(session, now);
        for cell in Cell::within_radius(instance, x, y, radius) {
            if let Some(existing) = self.holder(cell, now) {
                if existing.session == session {
                    let _ = self.claim(cell, session, now, ttl);
                }
                continue;
            }
            if held >= max_per_session || !eligible(cell) {
                continue;
            }
            if let Ok(lease) = self.claim(cell, session, now, ttl) {
                acquired.push(lease);
                held += 1;
            }
        }
        acquired
    }
    /// Releases all cells held by `leaving` and immediately assigns each released cell
    /// to the first eligible candidate in `candidates` `(session, instance, x, y)` within
    /// `radius` and below `max_per_session`. Leaves existing entities intact.
    /// Returns `(released_from_leaving, acquired_by_candidates)`.
    #[allow(clippy::too_many_arguments)]
    pub fn transfer_on_disconnect(
        &mut self,
        leaving: u64,
        candidates: &[(u64, u32, f32, f32)],
        radius: f32,
        max_per_session: usize,
        now: u64,
        ttl: u64,
        eligible: impl Fn(u64, Cell) -> bool,
    ) -> (Vec<Lease>, Vec<Lease>) {
        let released = self.release_session(leaving, now);
        if released.is_empty() || candidates.is_empty() || !radius.is_finite() || radius < 0.0 {
            return (released, Vec::new());
        }
        let r2 = f64::from(radius) * f64::from(radius);
        let mut acquired = Vec::new();
        for old in &released {
            for &(cand, instance, cx, cy) in candidates {
                if cand == leaving || instance != old.cell.instance {
                    continue;
                }
                if !cx.is_finite() || !cy.is_finite() || old.cell.dist_sq_to(cx, cy) > r2 {
                    continue;
                }
                if self.held_count(cand, now) >= max_per_session || !eligible(cand, old.cell) {
                    continue;
                }
                if let Ok(new_lease) = self.claim(old.cell, cand, now, ttl) {
                    acquired.push(new_lease);
                    break;
                }
            }
        }
        (released, acquired)
    }
    /// Submit exactly one original, or adopt an existing server ID from this
    /// cell's baseline after transfer. The caller must establish that mapping
    /// before admitting new births; proximity is not proof of identity.
    pub fn enroll(
        &mut self,
        l: Lease,
        now: u64,
        k: Kind,
        birth: u64,
        model: u64,
        existing: Option<Id>,
    ) -> R<Id> {
        let h = self.valid(l, now)?;
        if birth == 0 || model == 0 {
            return Err(Error::Invalid);
        }
        if let Some(&id) = h.receipts.get(&(k, birth)) {
            return if self.entities.get(&id).is_some_and(|e| e.model == model)
                && existing.is_none_or(|v| v == id)
            {
                Ok(id)
            } else {
                Err(Error::Invalid)
            };
        }
        if birth <= h.high[k as usize] {
            return Err(Error::Stale);
        }
        let id = if let Some(id) = existing {
            if !self
                .entities
                .get(&id)
                .is_some_and(|e| e.cell == l.cell && e.kind == k && e.model == model)
                || h.receipts.values().any(|&v| v == id)
            {
                return Err(Error::Invalid);
            }
            self.entities.get_mut(&id).unwrap().receipt = Some((l.generation, birth));
            id
        } else {
            if self.entities.len() >= self.entity_cap {
                return Err(Error::Limit);
            }
            let id = Id(self.boot, self.serial()?);
            self.entities.insert(
                id,
                Entity {
                    cell: l.cell,
                    kind: k,
                    model,
                    partner: None,
                    receipt: Some((l.generation, birth)),
                },
            );
            id
        };
        let h = self.holders.get_mut(&l.cell).unwrap();
        h.high[k as usize] = birth;
        h.receipts.insert((k, birth), id);
        Ok(id)
    }
    /// Shadow-only: records an ambient birth that happened without a valid lease
    /// (either another player holds the cell or nobody holds it). Bounded by `entity_cap`.
    pub fn record_shadow_entity(&mut self, cell: Cell, kind: Kind, model: u64) -> R<Id> {
        if self.entities.len() >= self.entity_cap {
            return Err(Error::Limit);
        }
        let id = Id(self.boot, self.serial()?);
        self.entities.insert(
            id,
            Entity {
                cell,
                kind,
                model,
                partner: None,
                receipt: None,
            },
        );
        Ok(id)
    }
    fn unlink(&mut self, id: Id) {
        if let Some(p) = self.entities.get_mut(&id).and_then(|e| e.partner.take()) {
            self.entities.get_mut(&p).unwrap().partner = None
        }
    }
    /// One driver edge per car; disembark keeps both IDs alive.
    pub fn driver(&mut self, l: Lease, now: u64, car: Id, ped: Option<Id>) -> R<()> {
        self.valid(l, now)?;
        let matches = |id, k| {
            self.entities
                .get(&id)
                .is_some_and(|e| e.cell == l.cell && e.kind == k)
        };
        if !matches(car, Kind::Car) || ped.is_some_and(|p| !matches(p, Kind::Ped)) {
            return Err(Error::Invalid);
        }
        self.unlink(car);
        if let Some(p) = ped {
            self.unlink(p);
            self.entities.get_mut(&car).unwrap().partner = Some(p);
            self.entities.get_mut(&p).unwrap().partner = Some(car)
        }
        Ok(())
    }
    pub fn retire(&mut self, l: Lease, now: u64, id: Id) -> R<()> {
        self.valid(l, now)?;
        if !self.entities.get(&id).is_some_and(|e| e.cell == l.cell) {
            return Err(Error::Invalid);
        }
        self.remove_entity(id);
        Ok(())
    }
    /// Removes an entity regardless of whether its birth lease is still active
    /// (for shadow death tracking after cell transfer, disconnect, or expiry).
    pub fn remove_entity(&mut self, id: Id) -> Option<Cell> {
        self.unlink(id);
        let e = self.entities.remove(&id)?;
        if let Some(h) = self.holders.get_mut(&e.cell) {
            if let Some((generation, birth)) = e.receipt {
                if h.lease.generation == generation {
                    h.receipts.remove(&(e.kind, birth));
                }
            }
        }
        Some(e.cell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cell() -> Cell {
        Cell::at(1, 0., 0.).unwrap()
    }
    #[test]
    fn boundaries() {
        assert_eq!(
            Cell::at(1, -0.1, 128.).unwrap(),
            Cell {
                instance: 1,
                x: -1,
                y: 1
            }
        );
        assert!(Cell::at(1, f32::NAN, 0.).is_none());
        assert!(Cell::at(1, f32::MAX, 0.).is_none())
    }
    #[test]
    fn producer_transfer() {
        let mut r = Registry::new(44, 4, 4);
        let l = r.claim(cell(), 1, 0, 5).unwrap();
        assert_eq!(r.claim(cell(), 2, 1, 5), Err(Error::Busy));
        let a = r.enroll(l, 0, Kind::Car, 1, 7, None).unwrap();
        let l2 = r.claim(cell(), 2, 5, 5).unwrap();
        assert_eq!(r.enroll(l, 5, Kind::Car, 1, 7, None), Err(Error::Stale));
        assert_eq!(r.enroll(l2, 5, Kind::Car, 1, 7, Some(a)), Ok(a));
        let other = r
            .claim(
                Cell {
                    instance: 2,
                    ..cell()
                },
                1,
                6,
                5,
            )
            .unwrap();
        assert_eq!(
            r.enroll(other, 6, Kind::Car, 1, 7, Some(a)),
            Err(Error::Invalid)
        );
        r.release(l2, 6).unwrap();
        let l3 = r.claim(cell(), 2, 6, 1).unwrap();
        assert_ne!(l2, l3);
        assert_eq!(r.retire(l2, 6, a), Err(Error::Stale));
    }
    #[test]
    fn births_and_seats() {
        let mut r = Registry::new(44, 3, 3);
        let l = r.claim(cell(), 1, 0, 9).unwrap();
        let a = r.enroll(l, 0, Kind::Car, 1, 44, None).unwrap();
        let b = r.enroll(l, 0, Kind::Car, 2, 44, None).unwrap();
        assert_ne!(a, b);
        assert_eq!(r.enroll(l, 0, Kind::Car, 1, 44, None), Ok(a));
        assert_eq!(r.enroll(l, 0, Kind::Car, 1, 45, None), Err(Error::Invalid));
        let p = r.enroll(l, 0, Kind::Ped, 1, 35, None).unwrap();
        r.driver(l, 0, a, Some(p)).unwrap();
        r.driver(l, 0, b, Some(p)).unwrap();
        assert_eq!(r.entities[&a].partner, None);
        assert_eq!(r.entities[&b].partner, Some(p));
        assert_eq!(r.enroll(l, 0, Kind::Ped, 2, 35, None), Err(Error::Limit));
        r.retire(l, 0, p).unwrap();
        assert_eq!(r.entities[&b].partner, None);
        assert_eq!(r.enroll(l, 0, Kind::Ped, 1, 35, None), Err(Error::Stale));
        assert!(r.enroll(l, 0, Kind::Ped, 2, 35, None).is_ok());
    }
    #[test]
    fn claim_around_respects_radius_nearest_order_and_cap() {
        let mut r = Registry::new(1, 64, 64);
        // At the centre of (0,0), 256 m covers 13 cells: (0,0), 4 cardinal, 4 diagonal, 4 at distance 2.
        let near = Cell::within_radius(0, 64., 64., 256.);
        assert_eq!(near.len(), 13);
        assert_eq!(near[0], Cell { instance: 0, x: 0, y: 0 });

        let got = r.claim_around(1, 0, 64., 64., 256., 5, 10, 50, |_| true);
        assert_eq!(got.len(), 5);
        assert_eq!(r.held_count(1, 10), 5);
        assert_eq!(got[0].cell, Cell { instance: 0, x: 0, y: 0 });
        // Re-claiming within TTL renews without returning new leases.
        let again = r.claim_around(1, 0, 64., 64., 256., 5, 20, 50, |_| true);
        assert!(again.is_empty());
        assert_eq!(r.held_count(1, 65), 5);
    }
    #[test]
    fn release_and_transfer_on_disconnect_keep_entities_intact() {
        let mut r = Registry::new(1, 64, 64);
        let c = Cell::at(0, 64., 64.).unwrap();
        let l1 = r.claim(c, 1, 0, 100).unwrap();
        let car = r.enroll(l1, 0, Kind::Car, 1, 44, None).unwrap();

        // Candidate 2 is in range and eligible; candidate 3 is in another instance.
        let candidates = [(3, 1, 64., 64.), (2, 0, 70., 64.)];
        let (released, acquired) =
            r.transfer_on_disconnect(1, &candidates, 256., 16, 10, 100, |_, _| true);
        assert_eq!(released, vec![l1]);
        assert_eq!(acquired.len(), 1);
        assert_eq!(acquired[0].session, 2);
        assert_eq!(acquired[0].cell, c);
        assert_ne!(acquired[0].generation, l1.generation);
        // Existing entity survived lease handoff and can still be removed later.
        assert_eq!(r.entity_count(), 1);
        assert_eq!(r.remove_entity(car), Some(c));
        assert_eq!(r.entity_count(), 0);
    }
    #[test]
    fn expiry_and_release_cell_clean_session_index() {
        let mut r = Registry::new(1, 64, 64);
        let c0 = Cell::at(0, 0., 0.).unwrap();
        let c1 = Cell::at(0, 128., 0.).unwrap();
        r.claim(c0, 1, 0, 10).unwrap();
        r.claim(c1, 1, 0, 20).unwrap();
        assert_eq!(r.cells_held(5), 2);
        assert_eq!(r.release_cell(c0, 2, 5), None);
        assert!(r.release_cell(c0, 1, 5).is_some());
        assert_eq!(r.cells_held(5), 1);
        assert!(r.expire(15).is_empty());
        let exp = r.expire(20);
        assert_eq!(exp.len(), 1);
        assert_eq!(exp[0].cell, c1);
        assert_eq!(r.cells_held(20), 0);
        assert!(r.active_sessions().is_empty());
    }
    #[test]
    fn separate_lease_and_entity_caps_enforce_independently() {
        let mut r = Registry::new(1, 1, 3);
        let c0 = Cell::at(0, 0., 0.).unwrap();
        let c1 = Cell::at(0, 128., 0.).unwrap();
        let l0 = r.claim(c0, 1, 0, 100).unwrap();
        assert_eq!(r.claim(c1, 1, 0, 100), Err(Error::Limit));
        assert!(r.enroll(l0, 0, Kind::Ped, 1, 10, None).is_ok());
        assert!(r.enroll(l0, 0, Kind::Ped, 2, 10, None).is_ok());
        assert!(r.record_shadow_entity(c1, Kind::Car, 20).is_ok());
        assert_eq!(r.enroll(l0, 0, Kind::Ped, 3, 10, None), Err(Error::Limit));
        assert_eq!(r.record_shadow_entity(c1, Kind::Car, 20), Err(Error::Limit));
    }
}
