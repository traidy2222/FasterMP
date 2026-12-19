//! How many map marks (`map.marks`) each resource may have. The game is given
//! at most [`MAX_MARKS`] (500), all resources together, and each resource at
//! most its own share of them: 100, or what the server's
//! `map_marks_per_resource` says ([`larp_net::proto::World::map_marks_each`]), so
//! one resource can't use up the rest. A list over either is refused with a
//! script error (the resource's last marks stay) and logged once for each
//! resource.
use std::collections::{BTreeMap, BTreeSet};

use crate::race::{MAX_MARKS, Mark};

/// One resource's share, as the server set it (`None`: the default).
pub(crate) fn each(asked: Option<u16>) -> usize {
    usize::from(asked.unwrap_or(larp_net::proto::MAP_MARKS_EACH)).clamp(1, MAX_MARKS)
}

/// Whether `owner` may have `count` marks, its share being `each`, while
/// the other resources keep theirs. The error says which limit it is.
pub(crate) fn check(owner: &str, count: usize, each: usize, by_resource: &BTreeMap<String, Vec<Mark>>) -> Result<(), String> {
    if count > each {
        return Err(format!(
            "at most {each} map marks for one resource ({count} given; the server's map_marks_per_resource sets it)"
        ));
    }
    let others: usize = by_resource.iter().filter(|(name, _)| *name != owner).map(|(_, marks)| marks.len()).sum();
    let left = MAX_MARKS.saturating_sub(others);
    if count > left {
        return Err(format!(
            "at most {left} map marks left of the map's {MAX_MARKS} ({count} given; other resources have the rest)"
        ));
    }
    Ok(())
}

/// The resources refused marks, each written to the log once.
#[derive(Default)]
pub(crate) struct Refused {
    seen: BTreeSet<String>,
    lines: Vec<String>,
}

impl Refused {
    /// `owner` was refused for `why`: a line for the log the first time.
    pub(crate) fn note(&mut self, owner: &str, why: &str) {
        if self.seen.insert(owner.to_owned()) {
            self.lines.push(format!("map.marks: [{owner}] refused: {why} (logged once)"));
        }
    }

    /// The lines not written yet.
    pub(crate) fn take(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marks(n: usize) -> Vec<Mark> {
        (0..n).map(|i| crate::race::mark(i as f32, 0.0, 0.0, "place", Some("Cam"), None).unwrap()).collect()
    }

    #[test]
    fn each_is_100_unless_the_server_says() {
        assert_eq!(MAX_MARKS, 500, "the shared total");
        assert_eq!(each(None), 100);
        assert_eq!(each(Some(250)), 250);
        assert_eq!(each(Some(500)), 500);
        // A server outside 1-500 can't get past the total, nor take all away.
        assert_eq!(each(Some(9000)), MAX_MARKS);
        assert_eq!(each(Some(0)), 1);
    }

    #[test]
    fn one_resource_keeps_to_its_share() {
        let by = BTreeMap::new();
        assert!(check("cams", 100, 100, &by).is_ok());
        let e = check("cams", 101, 100, &by).unwrap_err();
        assert!(e.starts_with("at most 100 map marks for one resource") && e.contains("map_marks_per_resource"), "{e}");
        // The server raised it.
        assert!(check("cams", 450, each(Some(450)), &by).is_ok());
        assert!(check("cams", 0, 100, &by).is_ok(), "taking them off is never refused");
    }

    #[test]
    fn all_resources_share_500() {
        let each = each(Some(200));
        let mut by = BTreeMap::new();
        by.insert("a".to_owned(), marks(200));
        by.insert("b".to_owned(), marks(200));
        // 100 left for a third resource.
        assert!(check("c", 100, each, &by).is_ok());
        let e = check("c", 101, each, &by).unwrap_err();
        assert!(e.starts_with("at most 100 map marks left of the map's 500"), "{e}");
        // A resource's own marks are replaced, not added to.
        assert!(check("a", 200, each, &by).is_ok());
        by.insert("c".to_owned(), marks(100));
        assert!(check("d", 1, each, &by).is_err(), "the map is full");
        by.remove("b");
        assert!(check("d", 200, each, &by).is_ok(), "a stopped resource's marks are free again");
    }

    #[test]
    fn a_refusal_is_logged_once_for_each_resource() {
        let mut r = Refused::default();
        assert!(r.take().is_empty());
        r.note("cams", "at most 100");
        r.note("cams", "at most 100");
        r.note("shops", "at most 3 left");
        let lines = r.take();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("map.marks: [cams] refused: at most 100"));
        assert!(lines[1].contains("[shops]"));
        r.note("cams", "again");
        assert!(r.take().is_empty(), "once");
    }
}
