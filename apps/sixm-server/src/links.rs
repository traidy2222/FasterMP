//! `sixm://` links: the server list's Join buttons.
//!
//! `links install` registers this program, for the current Windows user
//! only (`HKCU\Software\Classes\sixm`), as the opener of `sixm://` links.
//! A link runs `sixm-server open <link>`, which checks it and appends
//! `mod sixm join <address> <fingerprint>` to larp's control file (what the
//! running game reads commands from).
//!
//! A link comes from a web page, so it is taken apart strictly: an address
//! of host characters and a port, and a 64-hex-digit fingerprint, nothing
//! else; a link that is anything more is refused before the game sees it.

use std::io::Write;
use std::path::PathBuf;
use std::process::Command;

const KEY: &str = r"HKCU\Software\Classes\sixm";

pub fn links(what: &str) -> Result<String, String> {
    if !cfg!(windows) {
        return Err("links are for players' Windows PCs, where the game runs; a server on this system does not need them".into());
    }
    match what {
        "install" => install(),
        "uninstall" => {
            reg(&["delete", KEY, "/f"])?;
            Ok("sixm:// links no longer open here".into())
        }
        _ => Err("install | uninstall".into()),
    }
}

fn reg(args: &[&str]) -> Result<(), String> {
    let out = Command::new("reg").args(args).output().map_err(|e| format!("reg: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&out.stderr).trim().to_owned()) }
}

fn install() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_string_lossy();
    reg(&["add", KEY, "/ve", "/d", "URL:sixm", "/f"])?;
    reg(&["add", KEY, "/v", "URL Protocol", "/d", "", "/f"])?;
    let command = format!("\"{exe}\" open \"%1\"");
    reg(&["add", &format!(r"{KEY}\shell\open\command"), "/ve", "/d", &command, "/f"])?;
    Ok(format!("sixm:// links now open with {exe} (for this Windows user; `links uninstall` undoes it)"))
}

/// The address and fingerprint of a `sixm://join/<address>?fp=<hex>` link.
pub fn parse(link: &str) -> Result<(String, String), String> {
    let rest = link.trim().strip_prefix("sixm://join/").ok_or("not a sixm://join/ link")?;
    let (addr, query) = rest.split_once('?').ok_or("no fingerprint (?fp=)")?;
    let addr = addr.trim_end_matches('/').replace("%3A", ":").replace("%3a", ":").replace("%5B", "[").replace("%5D", "]").replace("%5b", "[").replace("%5d", "]");
    let host_ok = !addr.is_empty() && addr.len() <= 260 && addr.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c));
    let port_ok = addr.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok_and(|p| p > 0));
    if !host_ok || !port_ok {
        return Err(format!("`{addr}` is not host:port"));
    }
    let fp = query.split('&').find_map(|kv| kv.strip_prefix("fp=")).ok_or("no fingerprint (fp=)")?.to_ascii_lowercase();
    if fp.len() != 64 || !fp.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("the fingerprint is not 64 hex digits".into());
    }
    Ok((addr, fp))
}

fn control_file() -> PathBuf {
    if let Some(p) = std::env::var_os("LARP_CONTROL") {
        return PathBuf::from(p);
    }
    let home = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    home.join("larp").join("control.txt")
}

/// Opens a link (run by Windows for a clicked `sixm://` link): a console
/// window says what happened and stays a few seconds.
pub fn open(link: &str) {
    let said = match parse(link) {
        Ok((addr, fp)) => send(&addr, &fp),
        Err(e) => Err(format!("this link was not opened: {e}")),
    };
    match said {
        Ok(s) => println!("{s}"),
        Err(e) => eprintln!("{e}"),
    }
    std::thread::sleep(std::time::Duration::from_secs(4));
}

fn send(addr: &str, fp: &str) -> Result<String, String> {
    let path = control_file();
    if !path.parent().is_some_and(|d| d.exists()) {
        return Err(format!("larp isn't set up here ({} is missing): start the game with mods, then click Join again", path.display()));
    }
    let id = format!("link{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis()));
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    writeln!(f, "{id} mod sixm join {addr} {fp}").map_err(|e| e.to_string())?;
    Ok(format!("joining {addr}: sent to the game (it must be running, in free roam)"))
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[cfg(not(windows))]
    #[test]
    fn links_say_they_are_for_windows_elsewhere() {
        for what in ["install", "uninstall"] {
            assert!(super::links(what).is_err_and(|e| e.contains("Windows")), "{what}");
        }
    }

    #[test]
    fn links_are_taken_apart_strictly() {
        let fp = "ab".repeat(32);
        assert_eq!(parse(&format!("sixm://join/1.2.3.4:30120?fp={fp}")), Ok(("1.2.3.4:30120".into(), fp.clone())));
        assert_eq!(parse(&format!("sixm://join/host.example.net%3A4000/?fp={}", fp.to_uppercase())), Ok(("host.example.net:4000".into(), fp.clone())));
        assert_eq!(parse(&format!("sixm://join/%5B::1%5D:30120?fp={fp}")).map(|p| p.0), Ok("[::1]:30120".into()));
        assert!(parse(&format!("sixm://join/1.2.3.4:30120\nmod x?fp={fp}")).is_err(), "a second command");
        assert!(parse(&format!("sixm://join/1.2.3.4?fp={fp}")).is_err(), "no port");
        assert!(parse("sixm://join/1.2.3.4:30120?fp=abc").is_err(), "a short fingerprint");
        assert!(parse(&format!("http://join/1.2.3.4:30120?fp={fp}")).is_err());
    }
}
