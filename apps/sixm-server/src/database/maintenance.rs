//! A live or starting generation holds one shared lease. Owner jobs reserve
//! the file before queueing and release only after worker cleanup. No disk under lock.
use super::*;
use std::sync::Mutex;
pub(super) type Gates = Arc<Mutex<State>>;
#[derive(Default)]
pub(super) struct State {
    users: BTreeMap<String, Vec<String>>,
    automatic: Option<(String, Arc<AtomicBool>)>,
    bad: std::collections::HashSet<String>,
}
pub(super) fn quarantine(gates: &Gates, file: &str) {
    if let Ok(mut state) = gates.lock() {
        state.bad.insert(file.to_owned());
        state.cancel(Some(file));
    }
}
impl State {
    pub(super) fn cancel(&self, only: Option<&str>) {
        if let Some((file, stop)) = &self.automatic
            && only.is_none_or(|f| f == file.as_str())
        {
            stop.store(true, Ordering::Release);
        }
    }
}
pub(super) struct Automatic(Gates);
impl Automatic {
    pub(super) fn take(gates: &Gates, file: &str, closing: &AtomicBool) -> Option<(Self, Arc<AtomicBool>)> {
        let mut state = gates.lock().ok()?;
        if closing.load(Ordering::Acquire) || state.automatic.is_some() || state.bad.contains(file)
            || state.users.get(file).is_some_and(|users| users.iter().any(String::is_empty))
        {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        state.automatic = Some((file.to_owned(), stop.clone()));
        Some((Self(gates.clone()), stop))
    }
}
impl Drop for Automatic {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.lock() {
            state.automatic = None;
        }
    }
}
pub(super) struct Lease(Gates, String, String);
impl Lease {
    // Exclusive token already prevents any replacement reader. Never wait under the mutex.
    pub(super) fn wait_reader(&self, closing: &AtomicBool) -> DatabaseResult<()> {
        loop {
            checkpoint(closing)?;
            let state = self.0.lock().map_err(|_| "database gate unavailable")?;
            if !state.automatic.as_ref().is_some_and(|(file, _)| file == &self.1) {
                return Ok(());
            }
            drop(state);
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    pub(super) fn take(gates: &Gates, file: &str, name: &str) -> DatabaseResult<Self> {
        let mut all = gates.lock().map_err(|_| "database gate unavailable")?;
        let users = all.users.entry(file.to_owned()).or_default();
        if users.iter().any(String::is_empty) {
            return Err(format!("{file} is under maintenance; retry when finished"));
        }
        if name.is_empty() && !users.is_empty() {
            let stops = users
                .iter()
                .map(|n| format!("stop {n}"))
                .collect::<std::collections::BTreeSet<_>>();
            return Err(format!(
                "{file} in use; first run: {}",
                stops.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        users.push(name.to_owned());
        if name.is_empty() {
            all.cancel(Some(file));
        }
        Ok(Self(gates.clone(), file.to_owned(), name.to_owned()))
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        if let Ok(mut all) = self.0.lock()
            && let Some(v) = all.users.get_mut(&self.1)
            && let Some(i) = v.iter().position(|n| n == &self.2)
        {
            v.swap_remove(i);
            if v.is_empty() {
                all.users.remove(&self.1);
            }
        }
    }
}
pub(super) struct Temporary(pub Option<PathBuf>);
impl Drop for Temporary {
    fn drop(&mut self) {
        // Only after create_new; SQLite releases its own journal before this drops.
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}
pub(super) fn checkpoint(stop: &AtomicBool) -> DatabaseResult<()> {
    if stop.load(Ordering::Acquire) {
        return Err("maintenance cancelled".into());
    }
    Ok(())
}
pub(super) fn publish(from: &Path, to: &Path) -> std::io::Result<bool> {
    match std::fs::hard_link(from, to) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(e),
        Err(_) => rename_new(from, to).map(|_| true),
    }
}
#[cfg(windows)]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileW(from: *const u16, to: *const u16) -> i32;
    }
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let (a, b) = (wide(from), wide(to));
    // SAFETY: both paths are local, NUL-terminated and live through the synchronous call.
    if unsafe { MoveFileW(a.as_ptr(), b.as_ptr()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(target_os = "linux")]
fn rename_new(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::ffi::{CString, c_char};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn renameat2(a: i32, old: *const c_char, b: i32, new: *const c_char, flags: u32) -> i32;
    }
    let a = CString::new(from.as_os_str().as_bytes())?;
    let b = CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: valid C strings. AT_FDCWD, RENAME_NOREPLACE; never fall back to replacing rename.
    if unsafe { renameat2(-100, a.as_ptr(), -100, b.as_ptr(), 1) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(any(windows, target_os = "linux")))]
fn rename_new(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A file whose last import is uncertain is not copied over the good
    /// daily ones, and a copy that is running stops.
    #[test]
    fn a_locked_file_gets_no_daily_copy() {
        let (gates, closing) = (Gates::default(), AtomicBool::new(false));
        let (copy, stop) = Automatic::take(&gates, "a.db", &closing).unwrap();
        quarantine(&gates, "a.db");
        assert!(stop.load(Ordering::Acquire));
        drop(copy);
        assert!(Automatic::take(&gates, "a.db", &closing).is_none());
        assert!(Automatic::take(&gates, "b.db", &closing).is_some());
    }
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn fallback_never_clobbers() {
        let d = std::env::temp_dir().join(format!("sixm-rename-{}", std::process::id()));
        std::fs::create_dir(&d).unwrap();
        let (a, b) = (d.join("a"), d.join("b"));
        std::fs::write(&a, "old").unwrap();
        rename_new(&a, &b).unwrap();
        std::fs::write(&a, "new").unwrap();
        assert!(rename_new(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"old");
        std::fs::remove_file(a).unwrap();
        std::fs::remove_file(b).unwrap();
        std::fs::remove_dir(d).unwrap();
    }
}
