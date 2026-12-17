//! Early wheel driving. Only the tick grants authority; UI settings are requests.
//! Success-only consumer; no attempt to change history or clear a missing pass.
#[path = "force.rs"]
pub(super) mod force;
use super::title_hook::{self, Pad};
use super::title_policy::{
    Certification, Channels, Input, Recent, Slot, Snapshot, Threshold, Zone,
};
use super::*;
use larp_mod_api::{Args, Guid, Mod, game, natives as n};
use std::{
    cell::Cell,
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::SeqCst},
    },
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Car {
    ped: Guid,
    vehicle: Guid,
    model: u64,
}

#[derive(Clone, Copy)]
struct Sample {
    slot: usize,
    at: Instant,
    source: (u64, [u64; 3]),
    raw: [f32; 3],
    values: [f32; 3],
    buttons: [Option<(u64, bool)>; ACTIONS.len() - DIGITAL],
}

#[derive(Default)]
struct Buttons {
    targets: [Option<(Binding, u32)>; ACTIONS.len() - DIGITAL],
    released: [Option<u64>; ACTIONS.len() - DIGITAL],
}

impl Buttons {
    fn new(p: &Profile) -> Self {
        let mut buttons = Self::default();
        for (i, target) in buttons.targets.iter_mut().enumerate() {
            if let (Some(b), Some(bit)) = (&p.bindings[DIGITAL + i], p.pad[i])
                && b.button
                && b.id.local.starts_with("di:")
                && PAD_BUTTONS.iter().any(|&(mask, _)| mask == bit)
            {
                *target = Some((b.clone(), bit));
            }
        }
        buttons
    }

    // Require an observed release after opening, losing or replacing a device.
    // A missing button box does not interrupt the steering or pedals.
    fn read(&mut self, s: &Sample) -> u32 {
        let mut bits = 0;
        for ((target, armed), state) in self.targets.iter().zip(&mut self.released).zip(s.buttons) {
            match (target, state) {
                (Some(_), Some((epoch, false))) => *armed = Some(epoch),
                (Some((_, bit)), Some((epoch, true))) if *armed == Some(epoch) => bits |= *bit,
                _ => *armed = None,
            }
        }
        bits
    }
}

struct Controls([Binding; 3], Buttons);
impl Controls {
    fn new(p: &Profile) -> Option<Self> {
        let [Some(steer), Some(gas), Some(brake), ..] = &p.bindings else {
            return None;
        };
        for (i, b) in [steer, gas, brake].into_iter().enumerate() {
            if b.button || b.index >= b.id.axes || !b.id.local.starts_with("di:") {
                return None;
            }
            b.curve.map(b.curve.rest?, i == 0)?;
        }
        let same = |a: &Binding, b: &Binding| a.id == b.id && a.index == b.index;
        if same(steer, gas) || same(steer, brake) {
            return None;
        }
        if same(gas, brake) {
            let r = gas.curve.rest?;
            if r != brake.curve.rest? || (gas.curve.full? - r) * (brake.curve.full? - r) >= 0. {
                return None;
            }
        }
        Some(Self(
            [steer.clone(), gas.clone(), brake.clone()],
            Buttons::new(p),
        ))
    }

    fn sample(&self, f: &Frame) -> Option<Sample> {
        let mut s = Sample {
            slot: 0,
            at: f.at,
            source: (f.generation, [0; 3]),
            raw: [0.; 3],
            values: [0.; 3],
            buttons: self.1.targets.each_ref().map(|target| {
                let (binding, _) = target.as_ref()?;
                let d = f.device(&binding.id)?;
                Some((d.epoch, *d.buttons.get(binding.index)?))
            }),
        };
        for (i, b) in self.0.iter().enumerate() {
            let d = f.device(&b.id)?;
            s.source.1[i] = d.epoch;
            if i == 0 { s.slot = *d.slots.get(b.index)?; }
            s.raw[i] = *d.axes.get(b.index)?;
            s.values[i] = b.curve.map(s.raw[i], i == 0)?;
        }
        Some(s)
    }

    fn travel(&self, s: &Sample, i: usize) -> Option<(f32, f32)> {
        let b = &self.0.get(i)?.curve;
        let delta = *s.raw.get(i)? - b.rest?;
        Some((delta / (b.full? - b.rest?), delta.abs()))
    }
}

// Only the game tick resolves natives. Unverified inputs are not affirmative.
fn eligible(m: &Mod) -> Option<Car> {
    if crate::game_input::blocked()
        || crate::modeswitch::busy()
        || !crate::story::free(m)
        || !crate::net::joined()
        || crate::menu::is_open()
        || crate::console::is_open()
        || crate::resources::holding_input()
        || crate::resources::resource_typing()
        || crate::nui::captures_game_input()
        || crate::combat::dead()
        || !crate::live_pause::clock_running()
        || !crate::map_visibility::driving_clear()
    {
        return None;
    }
    let ped = game::player_ped(m)?;
    let vehicle = crate::world::vehicle_of(m, ped)?;
    for entity in [ped, vehicle] {
        if !entity.is_some()
            || !crate::world::existence(m, entity)?
            || m.call(n::IS_ENTITY_DEAD, &Args::new().guid(entity))?.bool()
        {
            return None;
        }
    }
    let driver = crate::world::seat_occupant(m, vehicle, -1)??;
    let model = crate::world::model_of(m, vehicle)?;
    let road = model != 0
        && m.call(n::IS_THIS_MODEL_A_CAR, &Args::new().u64(model))?
            .bool();
    confirmed(ped, vehicle, Some(driver), model, road)
}

fn confirmed(
    ped: Guid,
    vehicle: Guid,
    driver: Option<Guid>,
    model: u64,
    road: bool,
) -> Option<Car> {
    (ped.is_some() && vehicle.is_some() && driver == Some(ped) && model != 0 && road).then_some(
        Car {
            ped,
            vehicle,
            model,
        },
    )
}

// Same clock for tick, device frame timestamps and reads; no initialization
// or allocation on the input thread. Epoch is never reused on a later lease.
static ORIGIN: OnceLock<Instant> = OnceLock::new();
static VALUES: OnceLock<Slot> = OnceLock::new();
static RECENT: OnceLock<Recent> = OnceLock::new();
static EPOCH: AtomicU64 = AtomicU64::new(1);
static WINDOW: AtomicUsize = AtomicUsize::new(0);
static ENABLED: AtomicBool = AtomicBool::new(false);
static REQUEST: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicU8 = AtomicU8::new(0);
static OBSERVED: AtomicU64 = AtomicU64::new(0);
static BAD_ZONE: AtomicU64 = AtomicU64::new(0);
thread_local! {static CACHE:Cell<Option<Snapshot>>=const{Cell::new(None)};}

fn ms(at: Instant) -> u64 {
    ORIGIN
        .get()
        .and_then(|o| at.checked_duration_since(*o))
        .map_or(0, |d| (d.as_millis() as u64).saturating_add(1))
}
pub(crate) fn session_end() {
    force::stop();
    revoke();
}
pub(crate) fn revoke() {
    if ENABLED.load(SeqCst) {
        EPOCH.fetch_add(1, SeqCst);
    }
}

// Configured first; never read the fallback when the configured value is active.
// Source: title 1.0.2.1, owner publication trace, trigger and stick thresholds.
fn zones(mut read: impl FnMut(usize) -> Option<f32>) -> [Zone; 3] {
    let mut t = |a, b| {
        let configured = read(a);
        let fallback = if configured.is_some_and(|v| v.is_finite() && v < 0.) {
            read(b)
        } else {
            None
        };
        Threshold {
            configured,
            fallback,
        }
    };
    [
        Zone(t(0x470, 0x120), t(0x478, 0x1d0)),
        Zone(t(0x480, 0x270), t(0x488, 0x398)),
        Zone(t(0x484, 0x304), t(0x48c, 0x42c)),
    ]
}

fn stock(p: &Pad) -> Channels {
    Channels {
        buttons: p.buttons,
        lx: p.left_x,
        lt: p.left_trigger,
        rt: p.right_trigger,
    }
}
fn copy(p: &mut Pad, c: Channels) {
    p.buttons |= c.buttons;
    p.left_x = c.lx;
    p.left_trigger = c.lt;
    p.right_trigger = c.rt;
}

// REQUEST is cleared under SETTINGS before applying the command. Acquire that
// lock without waiting, so the UI observes the completed registration result.
pub(super) fn request_result() -> Option<bool> {
    let _settings = SETTINGS.try_lock().ok()?;
    (!REQUEST.load(SeqCst)).then(|| ENABLED.load(SeqCst))
}
extern "system" fn merge(receiver: usize, pad: *mut Pad, again: bool) {
    if !ENABLED.load(SeqCst) || pad.is_null() || !pad.is_aligned() {
        return;
    }
    let Some(slot) = VALUES.get() else {
        return;
    };
    let Some(recent) = RECENT.get() else {
        return;
    };
    let token = test_log::token();
    let now = ms(Instant::now());
    OBSERVED.fetch_max(now, SeqCst);
    let epoch = EPOCH.load(SeqCst);
    let window = WINDOW.load(SeqCst);
    if !direct::foreground(window) || crate::game_input::blocked() {
        revoke();
        return;
    }
    // SAFETY: owner Merge supplies exclusive access to a successful caller-owned
    // Pad for this call. Nothing escapes it, and no receiver state is written.
    let pad = unsafe { &mut *pad };
    let z = zones(|offset| {
        let mut bytes = [0; 4];
        crate::pool::copy(receiver.checked_add(offset)?, &mut bytes)
            .then(|| f32::from_ne_bytes(bytes))
    });
    if !z.iter().all(Zone::valid) {
        BAD_ZONE.fetch_max(now, SeqCst);
    }
    let input = Input {
        recent,
        slot,
        live: &EPOCH,
    };
    let _ = CACHE.try_with(|cell| {
        let mut cache = cell.get();
        let at = ms(Instant::now());
        let before = stock(pad);
        let value = input.read(!again, &mut cache, receiver, at, Some(before), z);
        let mut age = None;
        cell.set(cache);
        if let Some(mut channels) = value
            && ENABLED.load(SeqCst)
            && EPOCH.load(SeqCst) == epoch
            && !crate::game_input::blocked()
            && direct::foreground(window)
            && cache.is_some_and(|s| {
                s.epoch == epoch
                    && ms(Instant::now())
                        .checked_sub(s.oldest)
                        .is_some_and(|age| age < 200)
            })
        {
            // A release may have arrived since the first read. Never add
            // a new press here: stock-only paths must stay stock-only.
            channels.buttons &= slot
                .digital(epoch, ms(Instant::now()))
                .map_or(0, |(_, bits)| bits);
            copy(pad, channels);
            age = cache.and_then(|s| at.checked_sub(s.oldest));
        }
        if token != 0 {
            test_log::observe(token, at, before, stock(pad), z, age, recent.multiple(at), again);
        }
    });
}

// UI never touches lifecycle APIs. Registration, removal and unload are
// serialized by STATE. No callback takes STATE or the settings lock.
static SETTINGS: Mutex<Option<Profile>> = Mutex::new(None);
static STATE: Mutex<Runtime> = Mutex::new(Runtime {
    writer: None,
    log: None,
    stopping: false,
    drive: None,
    retired: Vec::new(),
});
struct Runtime {
    writer: Option<test_log::Writer>,
    log: Option<test_log::Log>,
    stopping: bool,
    drive: Option<Drive>,
    retired: Vec<reader::Reader>,
}
struct Drive {
    controls: Controls,
    reader: reader::Reader,
    cert: Certification,
    source: Option<(u64, [u64; 3])>,
    car: Option<Car>,
    epoch: u64,
}
const OFF: u8 = 0;
const WAIT: u8 = 1;
const ARM: u8 = 2;
const DEVICE: u8 = 3;
const MOVING: u8 = 4;
const PROFILE: u8 = 5;
const VERSION: u8 = 6;
const SETUP: u8 = 7;
const ZONE: u8 = 8;
const OTHER: u8 = 9;
const INPUT: u8 = 10;
/// After the first exercise: only a release is asked for.
const RELEASE: u8 = 11;

pub(super) fn status() -> &'static str {
    match STATUS.load(SeqCst) {
        WAIT => "Get into the driver’s seat of a car in free roam.",
        ARM => "Press gas and brake once, then release both.",
        RELEASE => "Release gas and brake.",
        DEVICE => "Check the wheel and pedal connections.",
        MOVING => "Wheel input is active.",
        PROFILE => "Calibrate steering, gas and brake first.",
        VERSION => "Wheel driving is unavailable with this input version.",
        SETUP => "Close settings and return to the game.",
        ZONE => "Check the controller dead zones.",
        OTHER => "Another controller is active.",
        INPUT => "Waiting for the game to read a controller.",
        _ => "Wheel driving is off.",
    }
}

pub(super) fn configure(p: &Profile) {
    force::apply(&p.force);
    let mut command = SETTINGS.lock().unwrap_or_else(|e| e.into_inner());
    if command.as_ref().map(Profile::driving) == Some(p.driving()) {
        *command = Some(p.clone());
        return;
    }
    force::stop();
    revoke();
    ENABLED.store(false, SeqCst);
    *command = Some(p.clone());
    REQUEST.store(true, SeqCst);
}

impl Runtime {
    fn report(&mut self, value: u8) {
        STATUS.store(value, SeqCst);
        if let Some(log) = &mut self.log { log.status(status()); }
    }
    fn detach(&mut self) {
        force::stop();
        ENABLED.store(false, SeqCst);
        EPOCH.fetch_add(1, SeqCst);
        WINDOW.store(0, SeqCst);
        title_hook::set(None);
        if let Some(d) = self.drive.take() {
            d.reader.stop();
            self.retired.push(d.reader);
        }
    }
    fn apply(&mut self, p: &Profile) -> u8 {
        self.detach();
        if let Some(mut previous) = self.log.take() {
            previous.status("Wheel driving is off.");
        }
        if !p.drive {
            return OFF;
        }
        ORIGIN.get_or_init(Instant::now);
        let mut edges = None;
        if let Some((log, observer)) = test_log::begin(&mut self.writer, p, ms(Instant::now())) {
            self.log = Some(log);
            edges = Some(observer);
        }
        let hook = |why: Result<&'static str, &str>| {
            if let Some(log) = &self.log { log.hook(why); }
        };
        let Some(controls) = Controls::new(p) else {
            hook(Ok("not attempted: calibration"));
            return PROFILE;
        };
        if self.retired.len() >= 32 {
            hook(Ok("not attempted: reader limit"));
            return VERSION;
        }
        VALUES.get_or_init(Slot::default);
        RECENT.get_or_init(Recent::default);
        if let Err(reason) = title_hook::start() {
            hook(Err(&reason));
            return VERSION;
        }
        let Some(reader) = reader::Reader::recording(polling::Pace::Driving, edges) else {
            hook(Ok("installed: reader failed"));
            return DEVICE;
        };
        if !title_hook::set(Some(merge)) {
            hook(Ok("installed: registration failed"));
            reader.stop();
            self.retired.push(reader);
            return VERSION;
        }
        hook(Ok("installed and registered"));
        if let Some(log) = &self.log { log.activate(); }
        self.drive = Some(Drive {
            reader,
            controls,
            cert: Certification::default(),
            car: None,
            epoch: 0,
            source: None,
        });
        ENABLED.store(true, SeqCst);
        WAIT
    }
}

impl Drive {
    fn arm(&self) -> u8 {
        if self.cert.proven() { RELEASE } else { ARM }
    }
    fn pause(&mut self, now: u64, keep: bool) {
        self.controls.1.released.fill(None);
        if self.car.take().is_some() {
            revoke();
        }
        self.cert.stop(now, keep);
    }
    fn update(&mut self, m: &Mod, car: Option<Car>, start: Instant, window: usize, expected: u64) -> u8 {
        let now = ms(start);
        let sample = match self.reader.latest() {
            reader::Reading::Fresh(frame, _) => self.controls.sample(&frame),
            reader::Reading::Busy if car.is_some() && car == self.car && self.epoch == expected => {
                return STATUS.load(SeqCst);
            }
            reader::Reading::Busy => {
                self.pause(now, true);
                return WAIT;
            }
            reader::Reading::Invalid => None,
        };
        let Some(s) = sample else {
            self.pause(now, false);
            self.source = None;
            return DEVICE;
        };
        // Menu/capture can preserve certification only while all three device
        // epochs and the reader generation remain uninterrupted. Foreground
        // loss currently invalidates the reader. A reopened device (even with
        // the same GUID) must repeat the full pedal exercise.
        if self.source.replace(s.source) != Some(s.source) {
            self.pause(now, false);
        }
        let Some(car) = car else {
            self.pause(now, true);
            return if crate::game_input::blocked() {
                SETUP
            } else {
                WAIT
            };
        };
        if self.car != Some(car) || self.epoch != expected || WINDOW.load(SeqCst) != window {
            self.pause(now, true);
            self.cert.resume(now);
            self.car = Some(car);
            WINDOW.store(window, SeqCst);
            self.epoch = EPOCH.load(SeqCst);
            return self.arm();
        }
        let (Some(brake), Some(gas)) = (self.controls.travel(&s, 2), self.controls.travel(&s, 1))
        else {
            self.pause(now, false);
            return PROFILE;
        };
        let mut rig = Channels {
            buttons: 0,
            lx: s.values[0],
            lt: s.values[2],
            rt: s.values[1],
        };
        let at = ms(s.at);
        let check = ms(Instant::now());
        if !self.cert.sample(expected, at, check, rig, [brake, gas]) {
            // A repeated frame is not a release. Only disarm on certification loss.
            if !self.cert.ready() {
                self.controls.1.released.fill(None);
            }
            return self.arm();
        }
        rig.buttons = self.controls.1.read(&s);
        let oldest = now.min(at);
        if !check.checked_sub(oldest).is_some_and(|a| a < 200)
            || !ENABLED.load(SeqCst)
            || EPOCH.load(SeqCst) != expected
            || !direct::foreground(window)
            || crate::game_input::blocked()
            || !VALUES.get().is_some_and(|slot| {
                slot.publish(Snapshot {
                    epoch: expected,
                    oldest,
                    rig,
                })
            })
        {
            self.pause(check, true);
            return WAIT;
        }
        if check.saturating_sub(OBSERVED.load(SeqCst)) >= 200 || OBSERVED.load(SeqCst) == 0 {
            return INPUT;
        }
        if BAD_ZONE.load(SeqCst) != 0 && check.saturating_sub(BAD_ZONE.load(SeqCst)) < 200 {
            return ZONE;
        }
        if RECENT.get().is_some_and(|r| r.multiple(check)) {
            return OTHER;
        }
        if force::interested() && force::publish(m, self, s, car, now, window).is_none() {
            force::invalid();
        }
        MOVING
    }
}

pub(crate) fn tick(m: &Mod) {
    if !REQUEST.load(SeqCst) && !ENABLED.load(SeqCst) {
        return;
    }
    let epoch = EPOCH.load(SeqCst);
    let at = Instant::now();
    let window = sixm_egui::status().window;
    let car = if ENABLED.load(SeqCst) && direct::foreground(window) {
        eligible(m)
    } else {
        None
    };
    let Ok(mut state) = STATE.try_lock() else {
        revoke();
        return;
    };
    if state.stopping {
        return;
    }
    if REQUEST.load(SeqCst) {
        let Ok(command) = SETTINGS.try_lock() else {
            return;
        };
        if REQUEST.swap(false, SeqCst)
            && let Some(p) = command.as_ref()
        {
            let result = state.apply(p);
            state.report(result);
        }
        return;
    }
    if let Some(d) = state.drive.as_mut() {
        if d.reader.finished() {
            state.detach();
            state.report(DEVICE);
            state.log.take();
            return;
        }
        if epoch != EPOCH.load(SeqCst) {
            d.pause(ms(at), true);
            return;
        }
        let result = d.update(m, car, at, window, epoch);
        if result == MOVING {
            force::keep();
        }
        if result != MOVING && force::interested() {
            force::suspend(result, window);
        }
        state.report(result);
        if let Some(log) = &mut state.log {
            log.force(force::facts());
            log.tick(m, car.map(|c| (c.vehicle, c.model)), result == MOVING, at);
        }
    }
}

// stop consumes its lifecycle handle even when draining times out.
// A false result is terminal and must not be retried.
fn drain(stop: impl FnOnce() -> bool) -> bool {
    stop()
}

pub(crate) fn unload() {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.stopping {
        return;
    }
    state.stopping = true;
    state.detach();
    let drained = drain(title_hook::stop);
    if let Some(mut log) = state.log.take() { log.status("Wheel driving is off."); }
    let writer = state.writer.take();
    let workers = std::mem::take(&mut state.retired);
    drop(state);
    force::unload();
    for r in workers {
        r.join();
    }
    if let Some(writer) = writer { writer.join(); }
    if !drained {
        // stop consumes the token. Retrying cannot prove anything. Keep this
        // DLL resident even if the platform refuses to pin it.
        use windows_sys::Win32::System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN,
            GetModuleHandleExW,
        };
        let mut module = std::ptr::null_mut();
        // SAFETY: own callback address is valid for the duration of unload.
        if unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                merge as *const () as *const u16,
                &mut module,
            )
        } == 0
        {
            loop {
                std::thread::park();
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn profile() -> (Profile, Frame) {
        let mut f = setup::simulated();
        for d in &mut f.devices {
            d.id.local = format!("di:{}", d.name);
        }
        let mut p = Profile::default();
        for (i, (device, index, rest, full)) in [(0, 0, 0.5, 1.), (1, 0, 1., 0.), (1, 1, 0., 1.)]
            .into_iter()
            .enumerate()
        {
            p.bindings[i] = Some(Binding {
                id: f.devices[device].id.clone(),
                index,
                button: false,
                curve: Curve {
                    rest: Some(rest),
                    full: Some(full),
                    left: Some(0.),
                    rotation: 900,
                    used: 900,
                    dead: 0.,
                    ..Curve::default()
                },
            });
        }
        (p, f)
    }

    #[test]
    fn paddle_profile_is_opt_in_and_requires_release_after_open_or_reconnect() {
        let (mut p, mut f) = profile();
        let mut box_device = f.devices[0].clone();
        box_device.id.local = "di:box".into();
        box_device.id.hats = 1;
        box_device.buttons.resize(10, false);
        f.devices.push(box_device);
        let base = f.clone();
        f.devices[2].buttons[2] = true;
        p.bindings[DIGITAL] = f.capture(&base, true).unwrap();
        let mut old = serde_json::to_value(&p).unwrap();
        old.as_object_mut().unwrap().remove("pad");
        let legacy: Profile = serde_json::from_value(old).unwrap();
        assert!(Buttons::new(&legacy).targets[0].is_none());
        for invalid in [1, 2, 12, u32::MAX] {
            p.pad[0] = Some(invalid);
            assert!(Buttons::new(&p).targets[0].is_none());
        }
        p.pad[0] = Some(0x0400);
        let saved = serde_json::to_vec(&p).unwrap();
        let loaded: Profile = serde_json::from_slice(&saved).unwrap();
        assert_eq!(loaded, p);
        let mut c = Controls::new(&loaded).unwrap();
        let mut read = |frame: &Frame| {
            let sample = c.sample(frame).unwrap();
            c.1.read(&sample)
        };
        assert_eq!(read(&f), 0);
        assert_eq!(read(&base), 0);
        assert_eq!(read(&f), 0x0400);
        assert_eq!(read(&f), 0x0400);
        f.devices[2].epoch += 1;
        assert_eq!(read(&f), 0);
        let mut off = f.clone();
        off.devices[2].buttons[2] = false;
        assert_eq!(read(&off), 0);
        assert_eq!(read(&f), 0x0400);
        let mut absent = f.clone();
        absent.devices.pop();
        assert_eq!(read(&absent), 0);
        assert_eq!(read(&f), 0);
        assert_eq!(read(&off), 0);
        assert_eq!(read(&f), 0x0400);
        assert_eq!(read(&off), 0);
    }

    #[test]
    fn bindings_preserve_separate_sources() {
        let (p, mut f) = profile();
        let c = Controls::new(&p).unwrap();
        let sample = c.sample(&f).unwrap();
        assert!(c.travel(&sample, 1).is_some());
        f.devices.pop();
        assert!(c.sample(&f).is_none());
    }
    #[test]
    fn thresholds_only_read_active_settings() {
        let z = zones(|at| match at {
            0x470 => Some(-1.),
            0x120 => Some(0.25),
            0x478 | 0x480 | 0x484 | 0x488 | 0x48c => Some(0.),
            _ => panic!("unused fallback"),
        });
        assert!(z.iter().all(Zone::valid));
        assert_eq!(z[0].0.fallback, Some(0.25));
        assert!(!zones(|_| None)[0].valid());
    }
    #[test]
    fn stock_copy_preserves_buttons_and_other_axes() {
        let mut pad = Pad {
            buttons: 0x1234,
            left_y: 0.3,
            right_x: 0.4,
            right_y: -0.5,
            ..Pad::default()
        };
        let mut expected = pad;
        expected.left_x = 0.25;
        expected.left_trigger = 0.5;
        expected.right_trigger = 0.75;
        copy(&mut pad, stock(&expected));
        assert_eq!(pad, expected);
    }
    #[test]
    fn road_models_not_whitelisted_by_name() {
        let p = Guid { low: 1, high: 2 };
        let car = Guid { low: 1, high: 3 };
        assert!(confirmed(p, car, Some(p), 123, true).is_some());
        assert!(confirmed(p, car, Some(car), 123, true).is_none());
        assert!(confirmed(p, car, Some(p), 123, false).is_none());
    }
    #[test]
    fn drain_failure_is_terminal() {
        let mut calls = 0;
        assert!(!drain(|| {
            calls += 1;
            calls > 1
        }));
        assert_eq!(calls, 1);
    }
    #[test]
    fn older_profiles_do_not_turn_on_driving() {
        let mut profile = serde_json::to_value(Profile::default()).unwrap();
        profile.as_object_mut().unwrap().remove("drive");
        assert!(!serde_json::from_value::<Profile>(profile).unwrap().drive);
    }
}
