//! Which servers the browser shows, and in what order.

use larp_net::list::Listed;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    /// Fullest first.
    #[default]
    Players,
    Name,
    /// Heard from most recently first.
    Seen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Any,
    Story,
    Free,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub search: String,
    pub sort: Sort,
    pub mode: Mode,
    pub hide_empty: bool,
    pub hide_full: bool,
    /// Hide servers that speak another protocol.
    pub hide_other: bool,
}

/// The mode a server's entry is for (`true`: story), and its name without that.
pub fn mode(name: &str) -> (Option<bool>, &str) {
    if let Some(n) = name.strip_suffix(" (story mode)") {
        (Some(true), n)
    } else if let Some(n) = name.strip_suffix(" (free roam)") {
        (Some(false), n)
    } else {
        (None, name)
    }
}

pub fn full(server: &Listed) -> bool {
    let l = &server.listing;
    l.max_players > 0 && l.occupancy() >= l.max_players as usize
}

fn matches(server: &Listed, filter: &Filter, version: u32) -> bool {
    let l = &server.listing;
    if filter.hide_empty && l.occupancy() == 0
        || filter.hide_full && full(server)
        || filter.hide_other && l.version != version
    {
        return false;
    }
    let story = mode(&l.name).0;
    if filter.mode == Mode::Story && story == Some(false)
        || filter.mode == Mode::Free && story == Some(true)
    {
        return false;
    }
    let words = filter.search.to_lowercase();
    words.split_whitespace().all(|word| {
        l.name.to_lowercase().contains(word)
            || l.description.to_lowercase().contains(word)
            || l.tags.iter().any(|t| t.to_lowercase().contains(word))
    })
}

/// The places in `servers` of those `filter` shows, in its order. `version`
/// is the protocol this game speaks.
pub fn shown(servers: &[Listed], filter: &Filter, version: u32) -> Vec<usize> {
    let mut places: Vec<usize> = (0..servers.len())
        .filter(|&i| matches(&servers[i], filter, version))
        .collect();
    places.sort_by(|&a, &b| {
        let (a, b) = (&servers[a], &servers[b]);
        let by_name = || {
            mode(&a.listing.name)
                .1
                .to_lowercase()
                .cmp(&mode(&b.listing.name).1.to_lowercase())
        };
        match filter.sort {
            Sort::Players => b
                .listing
                .occupancy()
                .cmp(&a.listing.occupancy())
                .then_with(by_name),
            Sort::Name => by_name(),
            Sort::Seen => b.seen.cmp(&a.seen).then_with(by_name),
        }
    });
    places
}

#[cfg(test)]
mod tests {
    use super::*;
    use larp_net::list::Listing;

    fn server(name: &str, players: usize, most: u32, version: u32, seen: u64) -> Listed {
        Listed {
            listing: Listing {
                name: name.into(),
                description: format!("{name} described"),
                tags: vec!["drift".into()],
                players: (0..players).map(|i| format!("p{i}")).collect(),
                max_players: most,
                version,
                ..Listing::default()
            },
            key: name.into(),
            join: "host:1".into(),
            seen,
        }
    }

    fn names(servers: &[Listed], filter: &Filter) -> Vec<String> {
        shown(servers, filter, 11)
            .into_iter()
            .map(|i| servers[i].listing.name.clone())
            .collect()
    }

    #[test]
    fn a_partial_roster_is_still_full() {
        let mut busy = server("Busy", 0, 64, 11, 20);
        busy.listing.player_count = Some(64);
        let servers = [busy, server("Quiet", 1, 64, 11, 20)];
        let mut filter = Filter {
            hide_empty: true,
            ..Filter::default()
        };
        assert!(full(&servers[0]));
        assert_eq!(names(&servers, &filter), ["Busy", "Quiet"]);
        filter.hide_full = true;
        assert_eq!(names(&servers, &filter), ["Quiet"]);
    }

    #[test]
    fn servers_are_searched_filtered_and_sorted() {
        let servers = [
            server("Beta (story mode)", 0, 8, 11, 30),
            server("alpha (free roam)", 8, 8, 11, 10),
            server("Gamma", 3, 8, 10, 20),
            server("delta", 5, 0, 11, 40),
        ];
        let all = Filter::default();
        assert_eq!(
            names(&servers, &all),
            ["alpha (free roam)", "delta", "Gamma", "Beta (story mode)"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    sort: Sort::Name,
                    ..all.clone()
                }
            ),
            ["alpha (free roam)", "Beta (story mode)", "delta", "Gamma"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    sort: Sort::Seen,
                    ..all.clone()
                }
            ),
            ["delta", "Beta (story mode)", "Gamma", "alpha (free roam)"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    hide_empty: true,
                    hide_full: true,
                    ..all.clone()
                }
            ),
            ["delta", "Gamma"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    hide_other: true,
                    ..all.clone()
                }
            ),
            ["alpha (free roam)", "delta", "Beta (story mode)"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    mode: Mode::Story,
                    ..all.clone()
                }
            ),
            ["delta", "Gamma", "Beta (story mode)"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    mode: Mode::Free,
                    ..all.clone()
                }
            ),
            ["alpha (free roam)", "delta", "Gamma"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    search: "GAM desc".into(),
                    ..all.clone()
                }
            ),
            ["Gamma"]
        );
        assert_eq!(
            names(
                &servers,
                &Filter {
                    search: "drift".into(),
                    ..all.clone()
                }
            )
            .len(),
            4
        );
        assert!(
            names(
                &servers,
                &Filter {
                    search: "nothing".into(),
                    ..all
                }
            )
            .is_empty()
        );
        // A server with no limit is never full.
        assert!(!full(&servers[3]));
        assert!(full(&servers[1]));
    }
}
