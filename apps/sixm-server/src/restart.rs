//! `restart` in the console: the server says it is going, leaves the list,
//! stops cleanly, takes the latest release of itself if that is a newer
//! build, and starts again with the same arguments, on the old build when
//! there is nothing newer or anything goes wrong.
//!
//! Where the new program goes, and who starts it again:
//!
//! - **As a plain process** (the default): beside the running program. The
//!   new one is downloaded as `sixm-server.new<n>[.exe]` (a name for each
//!   request) and must run (`--help`) before anything changes. Only a
//!   program whose SHA-256 the release key signed is taken. After the clean stop the running
//!   program is renamed `sixm-server.previous[.exe]` (Windows lets a running
//!   program be renamed, not replaced) and the new one takes its name. The
//!   server then starts itself again: on Linux in place (`exec`: the same
//!   process, terminal and service), on Windows as a new process in the same
//!   window. A new build that then fails to start puts the previous program
//!   back and starts that ([`failed_start`]).
//!   With `SIXM_RESTART=exit` (the release zip's `start.bat`, a service
//!   manager) it exits with [`EXIT_CODE`] instead, for that to start it
//!   again. A note beside the program (`sixm-server.unproven`) names the
//!   previous one until the new build has started; a new build that ends
//!   before that (a crash) is found out at the next start ([`starting`])
//!   and gives way the same way, so nothing starts it over and over.
//! - **In Docker** (`SIXM_UPDATE_DIR` and `SIXM_RESTART=exit`, set by the
//!   image): the image's own program can't be replaced, so the new one goes
//!   into the data volume, `SIXM_UPDATE_DIR/sixm-server`, with its build and
//!   original signed manifest in `build` beside it. The server exits with [`EXIT_CODE`]; the restart
//!   policy starts the container again, and the entrypoint asks the image's
//!   program which to run (`sixm-server pick-binary`, [`pick`]): the
//!   downloaded one only when it is newer than the image's, still has its
//!   signed hash, runs, and has not failed to start before.
//!
//! The signature guards against a bad download and a changed file, not against
//! somebody writing into the server's folder at that very moment: they could
//! change the program or its resources (code it runs) without any update.
//!
//! `SIXM_SERVER_UPDATE=off` restarts without looking for an update; a URL
//! there is another release folder to look in (for tests).

use larp_net::update::{RELEASE_KEY, ServerProof};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// The exit code that asks whoever started the server (Docker's restart
/// policy, a service manager) to start it again.
pub const EXIT_CODE: i32 = 75;
/// `exit`: leave restarting to whoever started the server.
const MODE_VAR: &str = "SIXM_RESTART";
/// A folder the server can write to, for a downloaded program (Docker).
const DIR_VAR: &str = "SIXM_UPDATE_DIR";
/// Set on a program that has just replaced another: where that one is.
const PREVIOUS_VAR: &str = "SIXM_PREVIOUS";
/// `off`, or another release folder.
const SOURCE_VAR: &str = "SIXM_SERVER_UPDATE";
/// The countdown when none is given.
pub const DEFAULT_WAIT: Duration = Duration::from_secs(30);
/// Seconds before the restart at which everyone is told again.
const TELL_AT: [u64; 9] = [600, 300, 120, 60, 30, 10, 5, 3, 1];

/// The program and the arguments it was started with, kept before anything
/// is renamed (Linux names a replaced program `... (deleted)`).
static STARTED_AS: LazyLock<(Option<PathBuf>, Vec<OsString>)> = LazyLock::new(|| {
    (
        std::env::current_exe().ok(),
        std::env::args_os().skip(1).collect(),
    )
});

/// Notes how the server was started; call first thing.
pub fn remember() {
    LazyLock::force(&STARTED_AS);
}

/// The resources folder, once the settings name it: going back to the
/// previous program puts its default resources back too.
static RESOURCES: std::sync::OnceLock<(PathBuf, bool, bool)> = std::sync::OnceLock::new();

pub fn resources_at(dir: &Path, defaults: bool, online: bool) {
    let _ = RESOURCES.set((dir.to_owned(), defaults, online));
}

/// Undoes this build's update of the default resources, going back.
fn restore_resources() {
    let Some((dir, defaults, online)) = RESOURCES.get() else { return };
    if *online && let Some(said) = crate::bundled::restore_optional(dir, larp_net::BUILD) {
        eprintln!("optional: {said}");
    }
    if *defaults && let Some(said) = crate::bundled::restore(dir, larp_net::BUILD) {
        eprintln!("{said}");
    }
}

/// What the release calls this system's server program.
pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("sixm-server.exe"),
        ("linux", "x86_64") => Some("sixm-server-linux-x86_64"),
        ("linux", "aarch64") => Some("sixm-server-linux-aarch64"),
        _ => None,
    }
}

/// What `restart ...` asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Asked {
    /// Restart after this long.
    In(Duration),
    Cancel,
}

/// `restart`'s words: none (the usual wait), `now`, `cancel`, or a wait in
/// seconds (`90`) or minutes (`5m`), at most an hour. Anything else is a
/// resource's name.
pub fn parse(rest: &str) -> Option<Asked> {
    let rest = rest.trim();
    let secs = |n: &str, unit: u64| {
        n.parse::<u64>()
            .ok()
            .map(|n| Asked::In(Duration::from_secs((n * unit).min(3600))))
    };
    match rest {
        "" => Some(Asked::In(DEFAULT_WAIT)),
        "now" => Some(Asked::In(Duration::ZERO)),
        "cancel" => Some(Asked::Cancel),
        _ if rest.bytes().all(|b| b.is_ascii_digit()) => secs(rest, 1),
        _ => rest
            .strip_suffix('m')
            .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| secs(n, 60)),
    }
}

/// Whether to tell everyone again with `left` seconds to go, having last
/// told them at `told` seconds.
pub fn tell_now(left: u64, told: Option<u64>) -> bool {
    match told {
        None => true,
        Some(t) => left < t && TELL_AT.contains(&left),
    }
}

/// "30 seconds", "2 minutes".
pub fn wait_words(secs: u64) -> String {
    match secs {
        0 => "now".into(),
        1 => "in 1 second".into(),
        s if s < 120 => format!("in {s} seconds"),
        s if s % 60 == 0 => format!("in {} minutes", s / 60),
        s => format!("in {} minutes {} seconds", s / 60, s % 60),
    }
}

/// A countdown under way.
pub struct Pending {
    pub at: Instant,
    pub told: Option<u64>,
    /// The update being fetched and checked.
    pub update: Option<tokio::task::JoinHandle<Prepared>>,
    pub waiting_said: bool,
}

impl Pending {
    pub fn left(&self, now: Instant) -> u64 {
        let d = self.at.saturating_duration_since(now);
        d.as_secs() + u64::from(d.subsec_nanos() > 0)
    }
}

/// Where a downloaded program goes, and what is kept beside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    /// What the server runs as, once installed.
    pub current: PathBuf,
    /// The checked download, waiting for the clean stop.
    pub staged: PathBuf,
    /// The program it replaced, to go back to.
    pub previous: PathBuf,
    /// A build that failed to start (in place), or the mark that it did (a folder).
    pub failed: PathBuf,
    /// In a folder, the build of `current` is written here.
    pub build_file: Option<PathBuf>,
}

/// `dir/sixm-server.exe` → `dir/sixm-server.<tag>.exe`; no extension: `dir/sixm-server.<tag>`.
fn sibling(exe: &Path, tag: &str) -> PathBuf {
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sixm-server".into());
    let name = match exe.extension() {
        Some(ext) => format!("{stem}.{tag}.{}", ext.to_string_lossy()),
        None => format!("{stem}.{tag}"),
    };
    exe.with_file_name(name)
}

impl Place {
    /// Beside the running program.
    pub fn beside(exe: &Path) -> Place {
        Place {
            current: exe.to_owned(),
            staged: sibling(exe, "new"),
            previous: sibling(exe, "previous"),
            failed: sibling(exe, "failed"),
            build_file: None,
        }
    }

    /// In a folder of its own (`SIXM_UPDATE_DIR`).
    pub fn folder(dir: &Path) -> Place {
        let program = dir.join(if cfg!(windows) {
            "sixm-server.exe"
        } else {
            "sixm-server"
        });
        Place {
            staged: sibling(&program, "new"),
            previous: sibling(&program, "previous"),
            current: program,
            failed: dir.join("failed"),
            build_file: Some(dir.join("build")),
        }
    }

    /// The same place, with a staged name of its own: a restart called off
    /// while its download runs cleans up only its own file, never the next
    /// request's.
    pub fn for_request(mut self) -> Place {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.staged = sibling(&self.current, &format!("new{n}"));
        self
    }

    /// Where this server's updates go.
    pub fn here() -> Result<Place, String> {
        if let Some(dir) = std::env::var_os(DIR_VAR).filter(|d| !d.is_empty()) {
            return Ok(Place::folder(Path::new(&dir)));
        }
        STARTED_AS
            .0
            .as_deref()
            .map(Place::beside)
            .ok_or_else(|| "where this program is isn't known".into())
    }
}

/// A checked new build, staged.
#[derive(Debug)]
pub struct Staged {
    pub build: u32,
    pub place: Place,
    pub proof: ServerProof,
}

impl Staged {
    fn verify(&self, have: u32) -> Result<(), String> {
        let asset = asset_name().ok_or("unsupported server platform")?;
        let build = self.proof.verify_file(RELEASE_KEY, have, asset, &self.place.staged)?;
        if build != self.build {
            return Err("unexpected staged build".into());
        }
        Ok(())
    }

    /// A restart that was called off: the download goes.
    pub fn discard(self) {
        let _ = std::fs::remove_file(&self.place.staged);
    }
}

/// What the restart starts on.
#[derive(Debug)]
pub enum Prepared {
    Update(Staged),
    /// The same build, and why.
    Same(String),
}

/// Runs `program --help`: a download that can't do that (another system's,
/// cut short, a folder that may not run programs) is not installed.
pub fn runs(program: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(program, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| e.to_string())?;
    }
    let mut child = std::process::Command::new(program)
        .arg("--help")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .env_remove(PREVIOUS_VAR)
        .spawn()
        .map_err(|e| format!("it doesn't start: {e}"))?;
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(s)) => return Err(format!("it ended with {s}")),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                return Err("it didn't answer in 15 seconds".into());
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Looks for a newer release, downloads it beside where it goes and checks
/// it, without touching what runs. Blocking: the countdown runs meanwhile.
pub fn prepare(have: u32) -> Prepared {
    let from = std::env::var(SOURCE_VAR).unwrap_or_else(|_| larp_net::update::FROM.to_owned());
    if from.trim().eq_ignore_ascii_case("off") {
        return Prepared::Same(format!("updates are off ({SOURCE_VAR}=off)"));
    }
    let Some(asset) = asset_name() else {
        return Prepared::Same(format!(
            "releases have no server for {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        ));
    };
    let place = match Place::here() {
        Ok(p) => p.for_request(),
        Err(e) => return Prepared::Same(e),
    };
    let found = match larp_net::update::server_binary(
        from.trim_end_matches('/'),
        larp_net::update::RELEASE_KEY,
        have,
        asset,
    ) {
        Ok(Some(f)) => f,
        Ok(None) => return Prepared::Same(format!("build {have} is the latest")),
        Err(e) => return Prepared::Same(format!("no update: {e}")),
    };
    if let Some(dir) = place.staged.parent()
        && let Err(e) = std::fs::create_dir_all(dir)
    {
        return Prepared::Same(format!("no update: {}: {e}", dir.display()));
    }
    if let Err(e) = std::fs::write(&place.staged, &found.bytes) {
        return Prepared::Same(format!(
            "no update: couldn't write {}: {e}",
            place.staged.display()
        ));
    }
    let staged = Staged { build: found.build, place, proof: found.proof };
    if let Err(e) = staged.verify(have).and_then(|()| runs(&staged.place.staged)) {
        staged.discard();
        return Prepared::Same(format!("no update: build {} won't run here: {e}", found.build));
    }
    Prepared::Update(staged)
}

/// Puts `new` where `current` is, keeping `current` as `previous` (in place
/// of an earlier one). Gives whether there was a `current` to keep. If `new`
/// can't take its place, `current` stays or is put back.
pub fn swap(current: &Path, new: &Path, previous: &Path) -> std::io::Result<bool> {
    if !new.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{} is gone", new.display()),
        ));
    }
    let had = current.exists();
    if had {
        // Replaces an earlier `previous` (Windows, too, unless that one runs).
        std::fs::rename(current, previous)?;
    }
    if let Err(e) = std::fs::rename(new, current) {
        if had {
            let _ = std::fs::rename(previous, current);
        }
        return Err(e);
    }
    Ok(had)
}


/// Installs a staged build, after the clean stop. `Err`: the old program is
/// in place again, with its own build number.
pub fn install(staged: &Staged) -> Result<bool, String> {
    let p = &staged.place;
    // In a folder, the build and hash are written beside first and put in
    // place with the program, so the two always go together.
    let pending = p.build_file.as_ref().map(|f| (f, sibling(f, "new")));
    if let Some((_, next)) = &pending {
        let bytes = serde_json::to_vec(&staged.proof).map_err(|e| e.to_string())?;
        std::fs::write(next, bytes)
            .map_err(|e| format!("couldn't write {}: {e}", next.display()))?;
    }
    let had = match swap(&p.current, &p.staged, &p.previous) {
        Ok(had) => had,
        Err(e) => {
            if let Some((_, next)) = &pending {
                let _ = std::fs::remove_file(next);
            }
            return Err(format!("couldn't put build {} in place: {e}", staged.build));
        }
    };
    if let Some((file, next)) = pending {
        if let Err(e) = std::fs::rename(&next, file) {
            let _ = std::fs::remove_file(&next);
            // Without its build the folder's program is never picked: the
            // previous one goes back, and the build file was never changed.
            let undone = std::fs::rename(&p.current, &p.staged).and_then(|()| {
                if had {
                    std::fs::rename(&p.previous, &p.current)
                } else {
                    Ok(())
                }
            });
            let _ = std::fs::remove_file(&p.staged);
            return Err(match undone {
                Ok(()) => format!("couldn't write {}: {e}", file.display()),
                Err(u) => format!(
                    "couldn't write {}: {e}; and couldn't put the previous program back: {u}",
                    file.display()
                ),
            });
        }
        let _ = std::fs::remove_file(&p.failed);
    }
    Ok(had)
}

/// Says why, and ends this process: what starts the server again.
fn starts_again(program: &Path, previous: Option<&Path>) -> ! {
    let args = &STARTED_AS.1;
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    match previous {
        Some(p) => cmd.env(PREVIOUS_VAR, p),
        None => cmd.env_remove(PREVIOUS_VAR),
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("couldn't start {} again: {e}", program.display());
        std::process::exit(1);
    }
    #[cfg(not(unix))]
    match cmd.spawn() {
        Ok(_) => std::process::exit(0),
        Err(e) => {
            eprintln!("couldn't start {} again: {e}", program.display());
            std::process::exit(1);
        }
    }
}

fn leave_to_supervisor() -> bool {
    std::env::var(MODE_VAR).is_ok_and(|m| m.trim().eq_ignore_ascii_case("exit"))
}

/// After the clean stop: installs the update, if any, and starts again.
pub fn relaunch(prepared: Prepared, log: impl Fn(String)) -> ! {
    let mut previous = None;
    let mut installed = false;
    let mut program = STARTED_AS.0.clone();
    match prepared {
        Prepared::Same(why) => log(format!("restarting on build {} ({why})", larp_net::BUILD)),
        Prepared::Update(staged) => match staged.verify(larp_net::BUILD).and_then(|()| install(&staged)) {
            Ok(had) => {
                log(format!(
                    "restarting on build {} (signed; the previous program is kept as {})",
                    staged.build,
                    staged.place.previous.display()
                ));
                previous = had.then(|| staged.place.previous.clone());
                program = Some(staged.place.current.clone());
                installed = true;
            }
            Err(e) => {
                let _ = std::fs::remove_file(&staged.place.staged);
                log(format!("restarting on build {}: {e}", larp_net::BUILD));
            }
        },
    }
    // Until the new build has started, a note beside it says what to go back
    // to (if anything): for a start without `SIXM_PREVIOUS`, and to find out
    // a build that ended before it started.
    if installed
        && let Some(exe) = &program
        && let Err(e) = std::fs::write(
            unproven(exe),
            previous
                .as_ref()
                .map(|p| p.as_os_str().as_encoded_bytes())
                .unwrap_or_default(),
        )
    {
        log(format!("couldn't note the previous program: {e}"));
    }
    if leave_to_supervisor() {
        log(format!(
            "exiting with code {EXIT_CODE} for start.bat or the restart policy to start it again"
        ));
        std::process::exit(EXIT_CODE);
    }
    match program {
        Some(p) => starts_again(&p, previous.as_deref()),
        None => {
            log("where this program is isn't known: start it again by hand".into());
            std::process::exit(EXIT_CODE);
        }
    }
}

/// A server that could not start. If it is a build `restart` has just put
/// in, the previous one goes back and starts (in place), or the download is
/// marked so the entrypoint goes back to the image's (Docker: then gives
/// true). Returns only when it didn't start anything.
pub fn failed_start() -> bool {
    let Some(exe) = STARTED_AS.0.clone() else {
        return false;
    };
    let note = unproven(&exe);
    // In Docker the image's program is what to go back to.
    if let Some(dir) = std::env::var_os(DIR_VAR).filter(|d| !d.is_empty()) {
        let place = Place::folder(Path::new(&dir));
        if same_file(&exe, &place.current) {
            let _ = std::fs::write(&place.failed, format!("{}\n", larp_net::BUILD));
            let _ = std::fs::remove_file(&note);
            restore_resources();
            eprintln!(
                "build {} didn't start: the next start uses the image's own program",
                larp_net::BUILD
            );
            return true;
        }
    }
    let noted = std::fs::read(&note)
        .ok()
        .and_then(|b| String::from_utf8(b).ok())
        .and_then(|t| t.lines().next().map(str::to_owned))
        .filter(|l| !l.is_empty())
        .map(PathBuf::from);
    let Some(previous) = std::env::var_os(PREVIOUS_VAR).map(PathBuf::from).or(noted) else {
        return false;
    };
    if !previous.is_file() {
        return false;
    }
    let place = Place::beside(&exe);
    eprintln!(
        "build {} didn't start: going back to {}",
        larp_net::BUILD,
        previous.display()
    );
    // Keep the failed one aside (a running program can be renamed, not deleted, on Windows).
    let _ = std::fs::remove_file(&place.failed);
    if std::fs::rename(&exe, &place.failed).is_err() || std::fs::rename(&previous, &exe).is_err() {
        eprintln!("couldn't put {} back: start it by hand", previous.display());
        return false;
    }
    let _ = std::fs::remove_file(&note);
    restore_resources();
    if leave_to_supervisor() {
        std::process::exit(EXIT_CODE);
    }
    starts_again(&exe, None);
}

/// What the note says once a start of the new build has begun.
const TRIED: &str = "started once";

/// Whether the build the note is about began a start before and never
/// finished it (it crashed, or was killed); else marks that this start
/// has begun.
fn ended_before_starting(note: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(note) else {
        return false;
    };
    if text.lines().any(|l| l == TRIED) {
        return true;
    }
    let _ = std::fs::write(
        note,
        format!("{}\n{TRIED}\n", text.lines().next().unwrap_or("")),
    );
    false
}

/// Call before the server starts: a new build `restart` put in that ended
/// before it had started last time gives way to the previous program (or,
/// in Docker, to the image's), rather than being started over and over.
pub fn starting() {
    let Some(exe) = STARTED_AS.0.clone() else {
        return;
    };
    let note = unproven(&exe);
    if !ended_before_starting(&note) {
        return;
    }
    eprintln!(
        "build {} ended before it had started, last time",
        larp_net::BUILD
    );
    if failed_start() {
        // Docker: the entrypoint picks again.
        std::process::exit(EXIT_CODE);
    }
    // Nothing to go back to: try this one again.
    let _ = std::fs::remove_file(&note);
}

/// `sixm-server.exe` → `sixm-server.unproven`: names the previous program
/// while a new build hasn't started yet, when no `SIXM_PREVIOUS` is passed.
fn unproven(exe: &Path) -> PathBuf {
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sixm-server".into());
    exe.with_file_name(format!("{stem}.unproven"))
}

/// The server is up: a new build has proven itself.
pub fn started() {
    if let Some(exe) = &STARTED_AS.0 {
        let _ = std::fs::remove_file(unproven(exe));
    }
    // No restart is asked for yet: downloads left by one called off (its
    // cleanup ends with the process) go.
    if let Ok(place) = Place::here() {
        for stale in left_downloads(&place.current) {
            let _ = std::fs::remove_file(stale);
        }
    }
}

/// The downloads beside `program` that requests left: `<stem>.new<n>[.<ext>]`.
fn left_downloads(program: &Path) -> Vec<PathBuf> {
    let (Some(dir), Some(stem)) = (program.parent(), program.file_stem()) else {
        return Vec::new();
    };
    let prefix = format!("{}.new", stem.to_string_lossy());
    let ext = program
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()));
    let Ok(entries) = std::fs::read_dir(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    }) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix(&prefix).unwrap_or("");
            let n = match &ext {
                Some(ext) => rest.strip_suffix(ext.as_str()).unwrap_or(""),
                None => rest,
            };
            !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
        })
        .map(|e| e.path())
        .collect()
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Which program the entrypoint should run: the downloaded one in `place`
/// when it is newer than `own` (this program's build), hasn't failed to
/// start, and `check` finds it runs; else `this`. Gives the program and
/// what to say about the choice ("" for nothing to say).
fn pick(
    key: &str,
    this: &Path,
    own: u32,
    place: &Place,
    check: impl Fn(&Path) -> Result<(), String>,
) -> (PathBuf, String) {
    let keep = |why: String| (this.to_owned(), why);
    if !place.current.is_file() {
        return keep(String::new());
    }
    let proof = place.build_file.as_ref().and_then(|f| {
        use std::io::Read;
        let mut bytes = Vec::new();
        std::fs::File::open(f).ok()?.take(65537).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 65536 { return None; }
        serde_json::from_slice::<ServerProof>(&bytes).ok()
    });
    let (Some(proof), Some(asset)) = (proof, asset_name()) else {
        return keep(format!("no signed server manifest: running the image's build {own}"));
    };
    let build = match proof.verify_file(key, own, asset, &place.current) {
        Ok(build) => build,
        Err(e) => return keep(format!("{e}: running the image's build {own}")),
    };
    if place.failed.exists() {
        return keep(format!(
            "the downloaded build {build} failed to start: running the image's build {own}"
        ));
    }
    // Checked again on every start: the volume may have been changed since.

    match check(&place.current) {
        Ok(()) => (
            place.current.clone(),
            format!("running the downloaded build {build}"),
        ),
        Err(e) => keep(format!(
            "the downloaded build {build} doesn't run ({e}): running the image's build {own}"
        )),
    }
}

/// `sixm-server pick-binary [folder]`: prints the program to run.
pub fn pick_command(dir: Option<String>) {
    let this = STARTED_AS
        .0
        .clone()
        .unwrap_or_else(|| PathBuf::from("sixm-server"));
    let dir = dir.map(PathBuf::from).or_else(|| {
        std::env::var_os(DIR_VAR)
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
    });
    let (program, why) = match dir {
        Some(d) => pick(RELEASE_KEY, &this, larp_net::BUILD, &Place::folder(&d), runs),
        None => (this, String::new()),
    };
    if !why.is_empty() {
        eprintln!("{why}");
    }
    println!("{}", program.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> ServerProof {
        ServerProof { manifest: vec![1], signature: "fixture".into() }
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sixm-restart-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn words() {
        assert_eq!(parse(""), Some(Asked::In(DEFAULT_WAIT)));
        assert_eq!(parse("now"), Some(Asked::In(Duration::ZERO)));
        assert_eq!(parse(" cancel "), Some(Asked::Cancel));
        assert_eq!(parse("90"), Some(Asked::In(Duration::from_secs(90))));
        assert_eq!(parse("5m"), Some(Asked::In(Duration::from_secs(300))));
        assert_eq!(
            parse("999m"),
            Some(Asked::In(Duration::from_secs(3600))),
            "an hour at most"
        );
        for resource in ["chat", "m", "car-tools", "5x", "-1"] {
            assert_eq!(parse(resource), None, "{resource} is a resource");
        }
    }

    #[test]
    fn countdown_tells_at_the_start_then_at_round_numbers() {
        assert!(tell_now(42, None));
        assert!(!tell_now(41, Some(42)));
        assert!(tell_now(30, Some(42)));
        assert!(!tell_now(30, Some(30)), "once each");
        assert!(tell_now(1, Some(3)));
        assert_eq!(wait_words(0), "now");
        assert_eq!(wait_words(30), "in 30 seconds");
        assert_eq!(wait_words(300), "in 5 minutes");
        assert_eq!(wait_words(150), "in 2 minutes 30 seconds");
    }

    #[test]
    fn places_keep_the_extension_runnable() {
        let p = Place::beside(Path::new("srv/sixm-server.exe"));
        assert_eq!(p.staged, Path::new("srv/sixm-server.new.exe"));
        assert_eq!(p.previous, Path::new("srv/sixm-server.previous.exe"));
        assert_eq!(p.failed, Path::new("srv/sixm-server.failed.exe"));
        let p = Place::beside(Path::new("/opt/sixm/sixm-server"));
        assert_eq!(p.previous, Path::new("/opt/sixm/sixm-server.previous"));
        let f = Place::folder(Path::new("/data/server-update"));
        assert_eq!(
            f.build_file.as_deref(),
            Some(Path::new("/data/server-update/build"))
        );
        assert!(f.current.starts_with("/data/server-update"));
    }

    #[test]
    fn a_swap_keeps_the_previous_program_and_undoes_itself() {
        let d = temp("swap");
        let place = Place::beside(&d.join("sixm-server.exe"));
        std::fs::write(&place.current, "old").unwrap();
        std::fs::write(&place.previous, "older").unwrap();
        std::fs::write(&place.staged, "new").unwrap();
        let staged = Staged {
            build: 9,
            place: place.clone(),
            proof: fixture(),
        };
        assert!(install(&staged).unwrap());
        assert_eq!(std::fs::read_to_string(&place.current).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&place.previous).unwrap(), "old");
        assert!(!place.staged.exists());
        // Nothing staged: the swap fails and the program stays as it was.
        assert!(install(&staged).is_err());
        assert_eq!(std::fs::read_to_string(&place.current).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&place.previous).unwrap(), "old");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_folder_gets_its_first_program_and_a_build() {
        let d = temp("folder");
        let place = Place::folder(&d);
        std::fs::write(&place.staged, "new").unwrap();
        std::fs::write(&place.failed, "8").unwrap();
        assert!(
            !install(&Staged {
                build: 9,
                place: place.clone(),
                proof: fixture()
            })
            .unwrap(),
            "nothing before it"
        );
        assert_eq!(
            std::fs::read_to_string(place.build_file.as_ref().unwrap())
                .unwrap()
                .trim(),
            serde_json::to_string(&fixture()).unwrap()
        );
        assert!(!place.failed.exists(), "a new download gets a new chance");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_entrypoint_runs_a_download_only_when_newer_working_and_not_failed() {
        let d = temp("pick");
        let image = Path::new("/usr/local/bin/sixm-server");
        let place = Place::folder(&d);
        let Some(asset) = asset_name() else { return };
        let key = larp_net::Identity::generate().unwrap();
        let public = key.public_hex();
        let marker = place.build_file.as_ref().unwrap();
        let never = |_: &Path| -> Result<(), String> { panic!("unexpected probe") };
        std::fs::write(&place.current, "program").unwrap();
        let hash = larp_net::update::sha256_hex(b"program");
        assert_eq!(pick(&public, image, 188, &place, never).0, image);
        std::fs::write(marker, format!("190 {hash}")).unwrap();
        assert_eq!(pick(&public, image, 188, &place, never).0, image);
        let publish = |name: &str| {
            let manifest = serde_json::to_vec(&serde_json::json!({
                "build": 190, "sha256": "dll", "servers": {(name): hash}
            })).unwrap();
            let proof = ServerProof { signature: key.sign_hex(&manifest), manifest };
            std::fs::write(marker, serde_json::to_vec(&proof).unwrap()).unwrap();
        };
        publish("other");
        assert_eq!(pick(&public, image, 188, &place, never).0, image);
        publish(asset);
        let other = larp_net::Identity::generate().unwrap().public_hex();
        assert_eq!(pick(&other, image, 188, &place, never).0, image);
        assert_eq!(pick(&public, image, 190, &place, never).0, image);
        std::fs::write(&place.current, "changed").unwrap();
        assert_eq!(pick(&public, image, 188, &place, never).0, image);
        std::fs::write(&place.current, "program").unwrap();
        assert_eq!(pick(&public, image, 188, &place, |_| Ok(())).0, place.current);
        assert_eq!(pick(&public, image, 188, &place, |_| Err("failed".into())).0, image);
        std::fs::write(&place.failed, "190").unwrap();
        assert_eq!(pick(&public, image, 188, &place, never).0, image);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_failed_build_file_write_puts_the_previous_program_and_build_back() {
        let d = temp("buildfile");
        let place = Place::folder(&d).for_request();
        let build_file = place.build_file.clone().unwrap();
        std::fs::write(&place.current, "188 program").unwrap();
        std::fs::write(&build_file, "188 aa").unwrap();
        std::fs::write(&place.staged, "190 program").unwrap();
        // The build file can't be replaced: a folder is in the way of the rename.
        std::fs::remove_file(&build_file).unwrap();
        std::fs::create_dir(&build_file).unwrap();
        std::fs::write(build_file.join("x"), "").unwrap();
        let staged = Staged {
            build: 190,
            place: place.clone(),
            proof: fixture(),
        };
        let e = install(&staged).unwrap_err();
        assert!(e.contains("couldn't write"), "{e}");
        assert!(!e.contains("couldn't put the previous"), "{e}");
        assert_eq!(
            std::fs::read_to_string(&place.current).unwrap(),
            "188 program"
        );
        assert!(!place.staged.exists() && !place.previous.exists());
        assert!(!sibling(&build_file, "new").exists());
        // The same with nothing before it: no program is left in place.
        std::fs::remove_file(&place.current).unwrap();
        std::fs::write(&place.staged, "190 program").unwrap();
        assert!(install(&staged).is_err());
        assert!(!place.current.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_cancelled_request_cleans_up_only_its_own_download() {
        let d = temp("cancel");
        let base = Place::beside(&d.join("sixm-server.exe"));
        let (first, second) = (base.clone().for_request(), base.for_request());
        assert_ne!(first.staged, second.staged);
        std::fs::write(&first.staged, "first").unwrap();
        std::fs::write(&second.staged, "second").unwrap();
        // The cancelled request's cleanup runs after the next one's download.
        Staged {
            build: 9,
            place: first.clone(),
            proof: fixture(),
        }
        .discard();
        assert!(!first.staged.exists());
        assert_eq!(std::fs::read_to_string(&second.staged).unwrap(), "second");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_downloads_left_by_requests_are_cleaned_up() {
        let d = temp("left");
        let program = d.join("sixm-server.exe");
        for name in [
            "sixm-server.exe",
            "sixm-server.new3.exe",
            "sixm-server.new12.exe",
            "sixm-server.previous.exe",
            "sixm-server.new.exe",
            "sixm-server.newer.exe",
            "other.new1.exe",
        ] {
            std::fs::write(d.join(name), "").unwrap();
        }
        let mut left: Vec<_> = left_downloads(&program)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["sixm-server.new12.exe", "sixm-server.new3.exe"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_build_that_ends_before_it_starts_is_found_out_at_the_next_start() {
        let d = temp("crash");
        let note = d.join("sixm-server.unproven");
        assert!(!ended_before_starting(&note), "no note: nothing new");
        std::fs::write(&note, "C:/servers/sixm-server.previous.exe").unwrap();
        assert!(
            !ended_before_starting(&note),
            "the first start of a new build"
        );
        assert_eq!(
            std::fs::read_to_string(&note).unwrap().lines().next(),
            Some("C:/servers/sixm-server.previous.exe"),
            "still names the previous program"
        );
        // That start crashed before `started` removed the note.
        assert!(ended_before_starting(&note));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_program_that_runs_passes_and_one_that_does_not_fails() {
        let d = temp("runs");
        let junk = d.join(if cfg!(windows) { "junk.exe" } else { "junk" });
        std::fs::write(&junk, b"not a program").unwrap();
        assert!(runs(&junk).is_err());
        // This test program answers --help and exits 0.
        let me = std::env::current_exe().unwrap();
        assert!(runs(&me).is_ok(), "{:?}", runs(&me));
        let _ = std::fs::remove_dir_all(&d);
    }
}
