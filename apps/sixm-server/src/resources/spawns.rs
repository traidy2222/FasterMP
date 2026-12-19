//! Shared objects coming and going: the `object_created` and
//! `object_removed` events, from the hub's objects looked at a few times a
//! second, and only while a resource listens for them. No game calls.
use super::{Host, Json, object_json};
use larp_net::ObjectKind;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

/// How often the objects are looked at.
const EVERY: Duration = Duration::from_millis(200);

/// The objects seen at the last look, while anyone listens. The first look
/// after nobody did only learns them: what was there before is not new.
#[derive(Default)]
pub(super) struct Spawns {
    last: Option<Instant>,
    known: Option<BTreeMap<u32, ObjectKind>>,
}

/// What came and what went between two looks.
fn diff(before: &BTreeMap<u32, ObjectKind>, now: &BTreeMap<u32, ObjectKind>) -> (Vec<u32>, Vec<(u32, ObjectKind)>) {
    let came = now.keys().filter(|id| !before.contains_key(id)).copied().collect();
    let went = before.iter().filter(|(id, _)| !now.contains_key(id)).map(|(id, k)| (*id, *k)).collect();
    (came, went)
}

fn kind_name(kind: ObjectKind) -> &'static str {
    if kind == ObjectKind::Ped { "ped" } else { "vehicle" }
}

impl Host {
    /// Fires `object_created(o)` for each shared object that came since the
    /// last look, and `object_removed(id, kind)` for each that went.
    pub(super) fn sample_objects(&mut self) {
        let wanted = self.running.values().any(|r| r.vm.handles("object_created") || r.vm.handles("object_removed"));
        if !wanted {
            self.spawns = Spawns::default();
            return;
        }
        if self.spawns.last.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.spawns.last = Some(Instant::now());
        let now: BTreeMap<u32, ObjectKind> = self.handle.object_kinds().into_iter().collect();
        let Some(before) = self.spawns.known.replace(now.clone()) else {
            return;
        };
        let (came, went) = diff(&before, &now);
        for id in came {
            // Gone again since the look: told as neither.
            if let Some(o) = self.handle.object(id) {
                self.fire_all("object_created", &[object_json(&o)]);
            }
        }
        for (id, kind) in went {
            self.fire_all("object_removed", &[Json::from(id), Json::from(kind_name(kind))]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_came_and_what_went_between_two_looks() {
        let before = BTreeMap::from([(1, ObjectKind::Vehicle), (2, ObjectKind::Ped)]);
        let now = BTreeMap::from([(2, ObjectKind::Ped), (3, ObjectKind::Vehicle)]);
        assert_eq!(diff(&before, &now), (vec![3], vec![(1, ObjectKind::Vehicle)]));
        assert_eq!(diff(&now, &now), (vec![], vec![]));
    }
}
