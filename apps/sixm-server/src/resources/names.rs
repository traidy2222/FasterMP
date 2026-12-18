//! Models of a name of their own. A model file with a `name` and no stock fingerprints is given a
//! donor: a stock prop that the free-roam world never places ([`DONORS`], from a census of the
//! whole map). Its parts get the donor's fingerprints, and map entries that use the name get the
//! donor's key, so every player's game sees an ordinary model file and map. The donor is the free
//! one whose box is nearest the shape's, so its collision is about the shape's size.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Mutex;

/// The donor table: built in, written by `tools/model-donors.py` from the census.
const DONORS: &str = include_str!("donors.json");

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Donor {
    pub key: String,
    pub parts: Vec<DonorPart>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DonorPart {
    pub part: u16,
    pub lod: u8,
    pub low: [f32; 3],
    pub high: [f32; 3],
    pub points: (u32, String),
    pub triangles: (u32, String),
}

impl Donor {
    fn key(&self) -> u64 {
        self.key.strip_prefix("0x").and_then(|k| u64::from_str_radix(k, 16).ok()).unwrap_or(0)
    }
    /// The box of its first part at its finest detail: where its collision is.
    fn main_box(&self) -> Option<([f32; 3], [f32; 3])> {
        self.parts.iter().min_by_key(|p| (p.lod, p.part)).map(|p| (p.low, p.high))
    }
}

pub(super) fn table() -> &'static [Donor] {
    static TABLE: std::sync::OnceLock<Vec<Donor>> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        let list: Vec<Donor> = serde_json::from_str(DONORS).unwrap_or_default();
        list.into_iter().filter(|d| d.key() != 0 && d.main_box().is_some()).collect()
    })
}

/// A name a model file may take: 1-48 of a-z, 0-9 and `_`, not a key.
pub(super) fn valid(name: &str) -> bool {
    (1..=48).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !name.starts_with("0x")
}

/// Donors handed out: key -> (resource, name). A resource's own are handed out again each time
/// it loads, so a restart keeps them (the same free donors, in the same order).
static TAKEN: Mutex<BTreeMap<u64, (String, String)>> = Mutex::new(BTreeMap::new());

/// How far apart two boxes are: the sum of how far each face is from the other's (m).
fn mismatch(a: ([f32; 3], [f32; 3]), b: ([f32; 3], [f32; 3])) -> f32 {
    (0..3).map(|k| (a.0[k] - b.0[k]).abs() + (a.1[k] - b.1[k]).abs()).sum()
}

/// `resource`'s named models and the donor key each is on, by name.
pub(super) fn given(resource: &str) -> Vec<(String, u64)> {
    let taken = TAKEN.lock().unwrap_or_else(|e| e.into_inner());
    let mut v: Vec<_> = taken.iter().filter(|(_, (r, _))| r == resource).map(|(k, (_, n))| (n.clone(), *k)).collect();
    v.sort();
    v
}

/// Donors for `resource`'s named shapes (name, box), in order: each the free donor of the
/// nearest box. Any it had before are given back first.
pub(super) fn assign(resource: &str, shapes: &[(String, ([f32; 3], [f32; 3]))]) -> Result<Vec<&'static Donor>, String> {
    assign_from(table(), &TAKEN, resource, shapes)
}

fn assign_from<'a>(
    table: &'a [Donor],
    taken: &Mutex<BTreeMap<u64, (String, String)>>,
    resource: &str,
    shapes: &[(String, ([f32; 3], [f32; 3]))],
) -> Result<Vec<&'a Donor>, String> {
    let mut taken = taken.lock().unwrap_or_else(|e| e.into_inner());
    let before: BTreeMap<String, u64> =
        taken.iter().filter(|(_, (r, _))| r == resource).map(|(k, (_, n))| (n.clone(), *k)).collect();
    taken.retain(|_, (r, _)| r != resource);
    let mut out = Vec::new();
    let mut mine = Vec::new();
    for (name, shape) in shapes {
        let free = |d: &&Donor| !taken.contains_key(&d.key()) && !mine.contains(&d.key());
        // The donor it had, if still free: a restart changes nothing.
        let again = before.get(name).and_then(|k| table.iter().filter(free).find(|d| d.key() == *k));
        let best = again.or_else(|| {
            table.iter().filter(free).min_by(|a, b| {
                let (ma, mb) = (mismatch(a.main_box().unwrap_or(*shape), *shape), mismatch(b.main_box().unwrap_or(*shape), *shape));
                ma.partial_cmp(&mb).unwrap_or(std::cmp::Ordering::Equal).then(a.key().cmp(&b.key()))
            })
        });
        let Some(d) = best else {
            // Nothing handed out on a refusal.
            for k in mine {
                taken.remove(&k);
            }
            return Err(format!("no free donor left for model {name:?} ({} in the table)", table.len()));
        };
        mine.push(d.key());
        taken.insert(d.key(), (resource.to_owned(), name.clone()));
        out.push(d);
    }
    Ok(out)
}

#[cfg(test)]
pub(super) fn test_table() -> Vec<Donor> {
    let sha = |c: char| std::iter::repeat_n(c, 64).collect::<String>();
    let donor = |key: &str, high: f32, c: char| Donor {
        key: key.into(),
        parts: vec![
            DonorPart { part: 0, lod: 0, low: [-high, -high, 0.], high: [high, high, 2. * high], points: (2400, sha(c)), triangles: (672, sha(c)) },
            DonorPart { part: 0, lod: 1, low: [-high, -high, 0.], high: [high, high, 2. * high], points: (800, sha(c)), triangles: (96, sha(c)) },
        ],
    };
    vec![donor("0x00000000000000a1", 0.5, 'a'), donor("0x00000000000000b2", 2.0, 'b'), donor("0x00000000000000c3", 8.0, 'c')]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(h: f32) -> ([f32; 3], [f32; 3]) {
        ([-h, -h, 0.], [h, h, 2. * h])
    }

    #[test]
    fn the_nearest_free_box_is_given_and_kept_over_a_restart() {
        let t = test_table();
        let taken = Mutex::new(BTreeMap::new());
        let a = assign_from(&t, &taken, "r1", &[("bench".into(), bx(1.8)), ("post".into(), bx(0.4))]).unwrap();
        assert_eq!((a[0].key.as_str(), a[1].key.as_str()), ("0x00000000000000b2", "0x00000000000000a1"));
        // Another resource gets what is left.
        let b = assign_from(&t, &taken, "r2", &[("kiosk".into(), bx(1.9))]).unwrap();
        assert_eq!(b[0].key, "0x00000000000000c3");
        // A restart of r1 keeps its donors, even listed the other way round.
        let a2 = assign_from(&t, &taken, "r1", &[("post".into(), bx(0.4)), ("bench".into(), bx(1.8))]).unwrap();
        assert_eq!((a2[0].key.as_str(), a2[1].key.as_str()), ("0x00000000000000a1", "0x00000000000000b2"));
        // None left: refused, and nothing half handed out.
        assert!(assign_from(&t, &taken, "r3", &[("x".into(), bx(1.))]).is_err());
        assert_eq!(taken.lock().unwrap().len(), 3);
    }

    #[test]
    fn names_are_plain() {
        assert!(valid("my_bench_2"));
        for bad in ["", "0x29d36e3922988b3d", "Bench", "a-b", "a b", &"x".repeat(49)] {
            assert!(!valid(bad), "{bad}");
        }
    }

    #[test]
    fn the_built_in_table_reads() {
        assert!(table().len() >= 32, "a donor table of {}", table().len());
        assert!(table().iter().all(|d| d.key() != 0 && d.main_box().is_some()));
        let mut keys: Vec<u64> = table().iter().map(Donor::key).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), table().len(), "no donor twice");
        // A prop-sized shape (the docs' knot) gets a donor near its size.
        let knot = ([-1.04, -1.21, 0.83], [1.27, 1.21, 1.77]);
        let given = assign_from(table(), &Mutex::new(BTreeMap::new()), "built-in-table-test", &[("knot".into(), knot)]).unwrap();
        let (lo, hi) = given[0].main_box().unwrap();
        let side = (0..3).map(|i| hi[i] - lo[i]).fold(0f32, f32::max);
        assert!((1.0..6.0).contains(&side), "the knot's donor has a largest side of {side}");
    }
}
