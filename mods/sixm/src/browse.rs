//! The server list in the game: `site [url]` sets which list (the website,
//! `apps/sixm-list`; kept in the mod's data folder), `servers` reads it, and
//! `join <n>` joins the nth server shown, or `join <host:port> <fingerprint>`
//! one given (what the website's Join links and Copy button send). A join
//! from the list checks the server's certificate against the listed
//! fingerprint, on every connection to it.
//!
//! The list is read on a thread of its own (a request can take seconds);
//! what it found is shown and logged at the next tick.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use larp_mod_api::Mod;
use larp_net::list::{self, Listed};

use crate::net;

struct Browse {
    /// The last list read, and when.
    servers: Vec<Listed>,
    at: Option<Instant>,
    /// Why the last read failed.
    error: Option<String>,
    /// The read in flight was asked for by the browser: no notice.
    quiet: bool,
    /// A read in flight: its answer arrives here.
    answer: Option<std::sync::mpsc::Receiver<Result<Vec<Listed>, String>>>,
}

static BROWSE: Mutex<Browse> = Mutex::new(Browse { servers: Vec::new(), at: None, error: None, quiet: false, answer: None });

fn browse() -> std::sync::MutexGuard<'static, Browse> {
    BROWSE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A list read this recently is shown as it is (and read again).
const FRESH: Duration = Duration::from_secs(20);

/// Whether a kept list that is no longer read was already said so: said once.
static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn site(m: &Mod) -> String {
    let Some(kept) = std::fs::read_to_string(m.data_dir().join("site.txt")).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()) else {
        return list::DEFAULT_LIST.to_owned();
    };
    if site_allowed(&kept) {
        return kept;
    }
    // Said once, so that it can be found: the list was over http:// from somewhere else.
    if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
        m.log(&format!("list: not read from {kept}: over http:// a list is read from this machine or its own network only; the usual list is read instead (`site <https://...>` sets another)"));
    }
    list::DEFAULT_LIST.to_owned()
}

/// Whether the list may be read from `url`: over `https://` from anywhere; over `http://`, only from this
/// machine or from a private address on its own network (a list of one's own, for tests and for a LAN).
/// From anywhere else it passes in the clear, and can be taken away or cut off on the way.
fn site_allowed(url: &str) -> bool {
    match url.split_once("://") {
        Some(("https", _)) => true,
        Some(("http", rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            // What stands before an `@` is a user name, and the host is what comes after it: a list
            // is not asked for one, so such an address is not taken.
            if authority.contains('@') {
                return false;
            }
            // An IPv6 address stands in brackets, a port after them.
            let host = match authority.rsplit_once(']') {
                Some((address, _)) => address.trim_start_matches('['),
                None => authority.split(':').next().unwrap_or(""),
            };
            host == "localhost" || host.parse::<std::net::IpAddr>().is_ok_and(larp_net::nearby::is_private)
        }
        _ => false,
    }
}

pub fn set_site(m: &Mod, url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    if !url.contains("://") {
        return Err("site <https://...>".into());
    }
    if !site_allowed(url) {
        return Err("a list is read over http:// from this machine or its own network only; give an https:// address".into());
    }
    std::fs::create_dir_all(m.data_dir()).map_err(|e| e.to_string())?;
    std::fs::write(m.data_dir().join("site.txt"), url).map_err(|e| e.to_string())?;
    browse().at = None;
    Ok(format!("server list: {url}"))
}

/// Starts a read of `site`, unless one is in flight.
fn read(b: &mut Browse, site: &str) {
    if b.answer.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        let from = site.to_owned();
        std::thread::spawn(move || {
            let near = std::thread::spawn(|| larp_net::nearby::ask("*"));
            let listed = list::fetch(&from).map_err(|e| e.to_string());
            let _ = tx.send(with_near(listed, near.join().unwrap_or_default()));
        });
        b.answer = Some(rx);
    }
}

/// The tag of a server in this home (shown on its card).
pub const NEAR_TAG: &str = "your network";

/// The list, with the servers on this PC and in this home: those not on the
/// list are added, joined where they are. With one of those found, a list that
/// could not be read is no error.
fn with_near(listed: Result<Vec<Listed>, String>, near: Vec<Listed>) -> Result<Vec<Listed>, String> {
    let mut all = match listed {
        Err(e) if near.is_empty() => return Err(e),
        listed => listed.unwrap_or_default(),
    };
    for mut n in near {
        match all.iter_mut().find(|s| s.key == n.key) {
            Some(s) => s.listing.tags.insert(0, NEAR_TAG.into()),
            None => {
                n.listing.tags.insert(0, NEAR_TAG.into());
                all.push(n);
            }
        }
    }
    Ok(all)
}

/// For the browser: reads the list again, quietly.
pub fn refresh(m: &Mod) {
    let site = site(m);
    let mut b = browse();
    if b.answer.is_none() {
        b.quiet = true;
        read(&mut b, &site);
    }
}

/// The list as last read, whether a read is under way, and why the last
/// one failed.
pub fn now() -> (Vec<Listed>, bool, Option<String>) {
    let b = browse();
    (b.servers.clone(), b.answer.is_some(), b.error.clone())
}

/// `servers`: the list as last read if that was recent, and a new read.
pub fn servers(m: &Mod) -> String {
    let site = site(m);
    let mut b = browse();
    b.quiet = false;
    read(&mut b, &site);
    match b.at {
        Some(at) if at.elapsed() < FRESH => format!("{}\n(reading {site} again)", show(&b.servers)),
        _ => format!("reading the server list at {site}..."),
    }
}

fn show(servers: &[Listed]) -> String {
    if servers.is_empty() {
        return "no servers are listed".into();
    }
    let mut lines = vec![format!("{} servers (join <n>):", servers.len())];
    for (i, s) in servers.iter().enumerate() {
        let l = &s.listing;
        let tags = if l.tags.is_empty() { String::new() } else { format!(" [{}]", l.tags.join(", ")) };
        let old = if l.version == larp_net::proto::VERSION { "" } else { " (another protocol)" };
        lines.push(format!("{}. {} - {}/{}{tags}{old}", i + 1, l.name, l.occupancy(), l.max_players));
    }
    lines.join("\n")
}

/// Every tick: a list read that came back is shown.
pub fn tick(m: &Mod) {
    let got = {
        let mut b = browse();
        let Some(rx) = &b.answer else { return };
        match rx.try_recv() {
            Ok(got) => {
                b.answer = None;
                got
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                b.answer = None;
                Err("the read stopped".into())
            }
        }
    };
    let quiet = std::mem::take(&mut browse().quiet);
    match got {
        Ok(servers) if quiet => {
            let mut b = browse();
            b.servers = servers;
            b.error = None;
            b.at = Some(Instant::now());
        }
        Ok(servers) => {
            let text = show(&servers);
            for line in text.lines() {
                m.log(&format!("list: {line}"));
            }
            crate::ui::notify(&m, &format!("sixm: {}", text.lines().take(6).collect::<Vec<_>>().join("\n")), 8000);
            let mut b = browse();
            b.servers = servers;
            b.error = None;
            b.at = Some(Instant::now());
        }
        Err(e) => {
            m.log(&format!("list: not read: {e}"));
            browse().error = Some(e.clone());
            if !quiet {
                crate::ui::notify(&m, &format!("sixm: the server list: {e}"), 5000);
            }
        }
    }
}

/// `join <n>` or `join <host:port> <fingerprint>`.
pub fn join(m: &Mod, args: &[&str]) -> Result<String, String> {
    match args {
        [n] if n.parse::<usize>().is_ok() => {
            let i = n.parse::<usize>().unwrap_or(0);
            let s = {
                let b = browse();
                b.servers.get(i.wrapping_sub(1)).cloned().ok_or_else(|| format!("no server {n} (`servers` lists them)"))?
            };
            if s.listing.version != larp_net::proto::VERSION {
                return Err(format!("{} speaks protocol {}, this game {}", s.listing.name, s.listing.version, larp_net::proto::VERSION));
            }
            if let Some(prompt) = crate::menu::join_from_console(m, &s) {
                return Ok(prompt);
            }
            let said = net::connect_pinned(m, &s.join, Some(&s.listing.fingerprint))?;
            Ok(format!("joining {}: {said}", s.listing.name))
        }
        [addr, fp] => {
            let fp = fp.to_ascii_lowercase();
            if fp.len() != 64 || !fp.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("the fingerprint is 64 hex digits".into());
            }
            net::connect_pinned(m, addr, Some(&fp))
        }
        _ => Err("join <n> | join <host:port> <fingerprint>".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn servers_at_home_join_the_list() {
        let s = |key: &str, join: &str| Listed { key: key.into(), join: join.into(), listing: Default::default(), seen: 0 };
        let all = with_near(Ok(vec![s("a", "1.2.3.4:1"), s("b", "1.2.3.5:1")]), vec![s("b", "127.0.0.1:1"), s("c", "127.0.0.1:2")]).unwrap();
        // One on the list keeps its place; the join itself finds it at home.
        assert_eq!(all.iter().map(|s| (s.key.as_str(), s.join.as_str(), s.listing.tags.len())).collect::<Vec<_>>(), [("a", "1.2.3.4:1", 0), ("b", "1.2.3.5:1", 1), ("c", "127.0.0.1:2", 1)]);
        assert!(with_near(Err("down".into()), vec![]).is_err());
        assert_eq!(with_near(Err("down".into()), vec![s("c", "x")]).unwrap().len(), 1);
    }

    #[test]
    fn a_list_is_read_over_https_or_from_this_machine() {
        for good in ["https://sixm.example.com", "https://sixm.example.com/api", "http://127.0.0.1:3000", "http://localhost:3000/api", "http://[::1]:3000/", "http://192.168.1.4:3000", "http://10.0.0.5:3000", "https://"] {
            assert!(site_allowed(good), "{good}");
        }
        for bad in ["http://sixm.example.com", "http://8.8.8.8:3000", "http://172.32.0.1:3000", "http://[2001:db8::1]:3000", "http://localhost.sixm.example.com", "http://127.0.0.1:80@sixm.example.com", "ftp://sixm.example.com", "sixm.example.com", ""] {
            assert!(!site_allowed(bad), "{bad}");
        }
    }
}
