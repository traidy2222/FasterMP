// SPDX-License-Identifier: GPL-3.0-or-later
//! The bridge updates itself: a PS5 player never downloads a new one by hand.
//!
//! When a server on a newer build turns the bridge away, the bridge fetches
//! that release's `sixm-bridge-ps5.elf` in the background. It takes it only
//! if the release key signed it: its hash is in the release's signed
//! `update.json` (`servers`), checked by [`larp_net::update::server_binary`],
//! the same check a server's own update goes through. It must be the very
//! build the server asked for.
//!
//! Then it hands over: it leaves the server, sends the new bridge to the
//! console's ELF loader (`--loader`, 127.0.0.1:9021 on a PS5) and stops. The
//! new one reads the same `args.txt` and key, waits for the ports this one
//! held ([`retry`]) and joins. A copy is kept as `sixm-bridge-ps5.elf` in the
//! bridge's folder. Nothing is ever run that the release key didn't sign.

use std::io::Write;
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The release file.
pub const ASSET: &str = "sixm-bridge-ps5.elf";
/// A download asked for and not yet taken by [`ready`].
type Outcome = Result<(u32, Vec<u8>), String>;

struct State {
    /// The build last tried: one try per build each run, so a release with
    /// no signed bridge isn't fetched again every minute.
    tried: Option<u32>,
    done: Option<Outcome>,
}

static STATE: Mutex<State> = Mutex::new(State { tried: None, done: None });

/// Starts fetching the bridge for build `want` (we are `ours`), unless that
/// build was tried already. Whether it started.
pub fn start(ours: u32, want: u32) -> bool {
    {
        let mut s = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if s.tried == Some(want) {
            return false;
        }
        s.tried = Some(want);
    }
    std::thread::spawn(move || {
        let got = fetch(ours, want);
        STATE.lock().unwrap_or_else(|e| e.into_inner()).done = Some(got);
    });
    true
}

/// A finished download, once.
pub fn ready() -> Option<Outcome> {
    STATE.lock().unwrap_or_else(|e| e.into_inner()).done.take()
}

fn fetch(ours: u32, want: u32) -> Outcome {
    let got = larp_net::update::server_binary(larp_net::update::FROM, larp_net::update::RELEASE_KEY, ours, ASSET)?
        .ok_or("the latest release is no newer than this bridge")?;
    accept(got.build, want, got.bytes)
}

/// The signed bridge, if it is the build the server asked for: the latest
/// release may already be newer than the server.
fn accept(build: u32, want: u32, bytes: Vec<u8>) -> Outcome {
    if build != want {
        return Err(format!("the latest release is build {build}, the server runs {want}"));
    }
    if !bytes.starts_with(b"\x7fELF") {
        return Err("the signed file is not an ELF".into());
    }
    Ok((build, bytes))
}

/// Sends `elf` to the ELF loader at `loader`, which runs it.
pub fn hand_over(loader: &str, elf: &[u8]) -> std::io::Result<()> {
    let addr = loader.parse().map_err(|_| std::io::Error::other(format!("bad loader address {loader}")))?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    s.write_all(elf)?;
    s.flush()?;
    s.shutdown(std::net::Shutdown::Write)
}

/// `open`, tried for up to 15 s while its port is in use: the bridge that
/// handed over may hold it a moment longer.
pub fn retry<T>(mut open: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        match open() {
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn only_the_asked_build_and_an_elf_is_taken() {
        assert_eq!(accept(195, 195, b"\x7fELF rest".to_vec()).map(|(b, _)| b), Ok(195));
        assert!(accept(196, 195, b"\x7fELF".to_vec()).unwrap_err().contains("196"));
        assert!(accept(195, 195, b"MZ windows".to_vec()).is_err());
    }

    #[test]
    fn one_try_per_build() {
        // A build nobody released: the fetch fails, and isn't tried again.
        STATE.lock().unwrap().tried = Some(9_999_999);
        assert!(!start(1, 9_999_999));
    }

    #[test]
    fn the_loader_gets_the_whole_file() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap().to_string();
        let elf: Vec<u8> = b"\x7fELF".iter().copied().chain((0..200_000u32).map(|i| i as u8)).collect();
        let sent = elf.clone();
        let t = std::thread::spawn(move || hand_over(&at, &sent));
        let (mut c, _) = l.accept().unwrap();
        let mut got = Vec::new();
        c.read_to_end(&mut got).unwrap();
        t.join().unwrap().unwrap();
        assert_eq!(got, elf);
        assert!(hand_over("not an address", b"x").is_err());
    }

    #[test]
    fn a_port_in_use_is_waited_for() {
        let mut n = 0;
        let got = retry(|| {
            n += 1;
            if n < 3 { Err(std::io::Error::from(std::io::ErrorKind::AddrInUse)) } else { Ok(n) }
        });
        assert_eq!(got.unwrap(), 3);
        let other = retry::<()>(|| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)));
        assert_eq!(other.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
    }
}
