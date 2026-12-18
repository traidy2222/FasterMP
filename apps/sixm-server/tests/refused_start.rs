//! A server that refuses to start says so with its exit code, so a supervisor
//! (systemd's `Restart=on-failure`) or a script (`sixm-server && ...`) sees it.
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
};

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn refused(name: &str, toml: &str) {
    let dir =
        Temp(std::env::temp_dir().join(format!("sixm-refused-{name}-{}", std::process::id())));
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(dir.0.join("bad.toml"), toml).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_sixm-server"))
        .args(["--config", "bad.toml"])
        .current_dir(&dir.0)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.trim().is_empty(), "{name}: the reason is printed");
    assert_eq!(out.status.code(), Some(1), "{name}: {err}");
}

#[test]
fn bad_setting_exits_with_1() {
    refused("color", "who = \"home\"\n[admin_tag]\ncolor = \"plaid\"\n");
}

#[test]
fn unknown_key_exits_with_1() {
    refused("key", "who = \"home\"\nbogus_key = 1\n");
}
