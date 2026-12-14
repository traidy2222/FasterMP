//! Private debug fixture. This module has no title call, hook, control write or network sender.
//! Borrow the existing driver's send sample (50 ms), never a replica/loopback or cached seat.
//! The only extra reads of the title are pool::copy under an already-held native lock.
//! Do not persist pointers, GUIDs, button data, positions, hardware names or session IDs.
use crate::carinput::VehicleClass;
use larp_mod_api::{Guid, RawPad, Vector3};
use larp_net::DriverInputs;
use std::{
    cell::Cell,
    fs::{self, File},
    io::{self, Write},
    path::PathBuf,
    sync::{Mutex, mpsc::{self, Receiver, SyncSender}},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const MAX: usize = 32;
const GUARDS: [(usize, [u8; 75]); 3] = [
    (0x5056860, [
        0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3a, 0x81,
        0xe1, 0xff, 0xff, 0x01, 0x00, 0x0f, 0xaf, 0x0d, 0x69, 0x77, 0xb6, 0x05, 0x48, 0x8b, 0x05,
        0x6e, 0x77, 0xb6, 0x05, 0x83, 0xc1, 0x10, 0x0f, 0xb7, 0x04, 0x48, 0x48, 0x3d, 0xff, 0xff,
        0x00, 0x00, 0x74, 0x17, 0x48, 0x8b, 0x0d, 0x68, 0x77, 0xb6, 0x05, 0x48, 0x0f, 0xaf, 0x81,
        0x08, 0x01, 0x00, 0x00, 0x48, 0x03, 0x81, 0x00, 0x01, 0x00, 0x00, 0xc3, 0x31, 0xc0, 0xc3,
    ]),
    (0x50572a0, [
        0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3a, 0x81,
        0xe1, 0xff, 0xff, 0x01, 0x00, 0x0f, 0xaf, 0x0d, 0x29, 0x6d, 0xb6, 0x05, 0x48, 0x8b, 0x05,
        0x2e, 0x6d, 0xb6, 0x05, 0x83, 0xc1, 0x12, 0x0f, 0xb7, 0x04, 0x48, 0x48, 0x3d, 0xff, 0xff,
        0x00, 0x00, 0x74, 0x17, 0x48, 0x8b, 0x0d, 0x28, 0x6d, 0xb6, 0x05, 0x48, 0x0f, 0xaf, 0x81,
        0x28, 0x01, 0x00, 0x00, 0x48, 0x03, 0x81, 0x20, 0x01, 0x00, 0x00, 0xc3, 0x31, 0xc0, 0xc3,
    ]),
    (0x515d910, [
        0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3a, 0x81,
        0xe1, 0xff, 0xff, 0x01, 0x00, 0x0f, 0xaf, 0x0d, 0xb9, 0x06, 0xa6, 0x05, 0x48, 0x8b, 0x05,
        0xbe, 0x06, 0xa6, 0x05, 0x83, 0xc1, 0x32, 0x0f, 0xb7, 0x04, 0x48, 0x48, 0x3d, 0xff, 0xff,
        0x00, 0x00, 0x74, 0x17, 0x48, 0x8b, 0x0d, 0xb8, 0x06, 0xa6, 0x05, 0x48, 0x0f, 0xaf, 0x81,
        0x28, 0x03, 0x00, 0x00, 0x48, 0x03, 0x81, 0x20, 0x03, 0x00, 0x00, 0xc3, 0x31, 0xc0, 0xc3,
    ]),
];

fn address(base: usize, off: usize, n: usize) -> Option<usize> {
    let a = base.checked_add(off)?;
    (base > 0x10000 && a.checked_add(n)? <= 0x0000_8000_0000_0000).then_some(a)
}

fn bytes<const N: usize>(at: usize, off: usize) -> Option<[u8; N]> {
    let mut b = [0; N];
    crate::pool::copy(address(at, off, N)?, &mut b).then_some(b)
}

fn ptr(at: usize, off: usize) -> Option<usize> {
    let p = usize::from_le_bytes(bytes(at, off)?);
    (p & 7 == 0).then_some(())?;
    address(p, 0, 8)
}

fn component(at: usize, size: usize, index: u16, needed: usize) -> Option<usize> {
    if index == u16::MAX || !(needed..=0x100000).contains(&size) || size & 3 != 0 {
        return None;
    }
    address(at, usize::from(index).checked_mul(size)?, needed)
}

// The component stride in the descriptor is in bytes. The global map width is in u16s.
// No descriptor length assumed: the title uses a u16 subscript and FFFF as invalid.
// Also demand exact identity on T and re-resolve all roots around each observation.
#[derive(PartialEq)]
struct Roots {
    t: usize,
    m: usize,
    wheel: usize,
    table: usize,
    model: usize,
}

fn roots(base: usize, entity: usize, id: u32, ci: usize) -> Option<Roots> {
    if entity & 7 != 0 || id & 0x003e_0000 != 0x40000
        || bytes::<1>(entity, 0x30)? != [2]
        || u32::from_le_bytes(bytes(entity, 0x9c)?) != id
    {
        return None;
    }
    let model = ptr(entity, 0x20)?;
    if bytes::<1>(model, 0x1dc)? != [0] || bytes::<1>(entity, 0xfa)?[0] > 6 {
        return None;
    }
    let width = u32::from_le_bytes(bytes(base, 0xabb_dfe4)?);
    if !(0x33..=4096).contains(&width) { return None; }
    let map = ptr(base, 0xabb_dff0)?;
    let desc = ptr(base, 0xabb_e000)?;
    let row = (id & 0x1ffff).checked_mul(width)?;
    let get = |slot: u32, need: usize| {
        let offset = row.checked_add(slot)?.checked_mul(2)? as usize;
        let index = u16::from_le_bytes(bytes(map, offset)?);
        let d = address(desc, (slot as usize).checked_mul(16)?, 16)?;
        component(ptr(d, 0)?, usize::from_le_bytes(bytes(d, 8)?), index, need)
    };
    if get(0x0c, 0x30)? != ci { return None; }
    let t = address(get(0x10, 0xfc)?, 0x10, 0xec)?;
    if ptr(t, 0)? != entity { OWNER_MISMATCH.fetch_add(1, Relaxed); return None; }
    let m = ptr(get(0x12, 0xf8)?, 0xf0)?;
    let wheel = get(0x32, 0xf4)?; // +515D932 adds 32h: decimal 50, not hex 50.
    let table = ptr(t, 0x28)?;
    Some(Roots { t, m, wheel, table, model })
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Data {
    indices: [i32; 7],
    scalars: [f32; 7],
    ratios: [f32; MAX],
}

fn count([current, requested, n, high, low, _, _]: [i32; 7]) -> Option<usize> {
    ((1..=MAX as i32).contains(&n) && (0..n).contains(&current)
        && (0..n).contains(&requested) && (0..n).contains(&low)
        && (low..n).contains(&high)).then_some(n as usize)
}

fn indices(t: usize) -> Option<[i32; 7]> {
    let b = bytes::<40>(t, 0xc4)?;
    let mut values = [0; 7];
    for (v, off) in values.iter_mut().zip([0usize, 8, 16, 20, 24, 32, 36]) {
        *v = i32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?);
    }
    // E4 and E8 are signed observations only, never used to address memory.
    Some(values)
}

fn sample(base: usize, entity: usize, id: u32, ci: usize) -> Option<Data> {
    for (off, expected) in &GUARDS {
        if bytes::<75>(base, *off)? != *expected { GUARD_MISMATCH.fetch_add(1, Relaxed); return None; }
    }
    let r = roots(base, entity, id, ci)?;
    let ix = indices(r.t)?;
    let n = count(ix)?;
    let mut buf = [0u8; MAX * 4];
    let len = n.checked_mul(4)?;
    if !crate::pool::copy(address(r.table, 0, len)?, buf.get_mut(..len)?) { return None; }
    let mut ratios = [0.; MAX];
    for (v, b) in ratios.iter_mut().zip(buf[..len].chunks_exact(4)) {
        *v = f32::from_le_bytes(b.try_into().ok()?);
        if !v.is_finite() || v.abs() > 10000. { return None; }
    }
    let f = |a, o| {
        let v = f32::from_le_bytes(bytes(a, o)?);
        (v.is_finite() && v.abs() <= 1.0e7).then_some(v)
    };
    let scalars = [
        f(r.t, 0x58)?, f(r.t, 0x70)?, f(r.t, 0x74)?, f(r.t, 0x78)?,
        f(r.t, 0x84)?, f(r.m, 0x34)?, f(r.wheel, 0xf0)?,
    ];
    if ix != indices(r.t)? || r != roots(base, entity, id, ci)? { return None; }
    Some(Data { indices: ix, scalars, ratios })
}

// These cells hold copied values only. The drive tick follows net::tick; a wheel row
// therefore reports the age of the preceding successful Basic publication.
#[derive(Clone, Copy)]
struct Pending {
    car: Guid,
    start: Instant,
    pad: Option<[f32; 3]>,
    data: Option<Data>,
}

type Axes = [f32; 3]; // steer, gas, brake
type Wheel = (Guid, Guid, u64, Instant, Axes, Axes);
thread_local! {
    static PENDING: Cell<Option<Pending>> = const { Cell::new(None) };
    static WHEEL: Cell<Option<Wheel>> = const { Cell::new(None) };
}

pub(crate) fn wheel(ped: Guid, car: Guid, epoch: u64, time: Instant, raw: Axes, mapped: Axes) {
    WHEEL.set(Some((ped, car, epoch, time, raw, mapped)));
}

pub(crate) fn pad(p: Option<RawPad>) {
    if let Some(mut pending) = PENDING.get() {
        pending.pad = p.filter(|p| p.connected != 0)
            .map(|p| [p.left_x, p.right_trigger, p.left_trigger]).filter(valid);
        PENDING.set(Some(pending));
    }
}

fn valid(v: &Axes) -> bool {
    (-1.0..=1.0).contains(&v[0]) && (0.0..=1.0).contains(&v[1])
        && (0.0..=1.0).contains(&v[2])
}

// Only the existing vehicle control lookup can supply this argument set.
// No logging, allocation, blocking, or traversal via a pointer saved from another tick.
pub(crate) fn observe(base: usize, veh: Guid, entity: usize, id: u32, ci: usize, class: VehicleClass) {
    if let Some(mut pending) = PENDING.get()
        && pending.car == veh && class == VehicleClass::Road
    {
        CHECKED.fetch_add(1, Relaxed);
        pending.data = sample(base, entity, id, ci);
        if pending.data.is_some() { CAPTURED.fetch_add(1, Relaxed); }
        PENDING.set(Some(pending));
    }
}

pub(crate) fn begin(car: Guid, verified: bool) {
    PENDING.set(None);
    if verified && car.is_some() && let Ok(state) = RUN.try_lock()
        && let Some(run) = state.as_ref() && Instant::now() < run.end
    {
        PENDING.set(Some(Pending { car, start: run.start, pad: None, data: None }));
    }
}

fn along(heading: f32, v: Vector3) -> Option<f32> {
    if !(0.0..=360.0).contains(&heading) || ![v.x, v.y, v.z].iter().all(|n| n.abs() < 1000.) {
        return None;
    }
    // Horizontal projection, as for road_push. Not the 3D magnitude on a slope.
    let (s, c) = heading.to_radians().sin_cos();
    Some(-s * v.x + c * v.y)
}

pub(crate) fn finish(ped: Guid, velocity: Option<Vector3>, heading: f32, ci: Option<DriverInputs>) {
    let Some(Pending { car, start, pad, data: Some(data) }) = PENDING.take() else { return };
    let Some(speed) = velocity.and_then(|v| along(heading, v)) else { return };
    let Some(ci) = ci else { return };
    let now = Instant::now();
    let (source, age, raw, mapped) = if let Some(epoch) = crate::rig::drive::probe_epoch() {
        let Some((owner, id, recorded, at, raw, mapped)) = WHEEL.get() else { return };
        let Some(age) = now.checked_duration_since(at) else { return };
        if (ped, car, epoch) != (owner, id, recorded) || age >= Duration::from_millis(100)
            || !raw.iter().all(|n| (0.0..=1.0).contains(n)) || !valid(&mapped)
        {
            return;
        }
        ("wheel", age.as_millis(), raw, mapped)
    } else {
        let Some(p) = pad else { return };
        ("pad", 0, p, p)
    };
    let Ok(mut state) = RUN.try_lock() else { return };
    let Some(run) = state.as_mut() else { return };
    if start != run.start || now >= run.end { return; }
    // Use the existing 50ms send cadence, not a second 50ms grid: the two
    // would alias at a frame boundary and discard valid samples. Never replay.
    let elapsed = now.saturating_duration_since(run.start).as_millis() as u64;
    if !run.budget.allow(elapsed) { return; }
    let row = Row {
        elapsed, car, heading, speed, data, source, age, raw, mapped, pad,
        resolved: [ci.steer, ci.throttle, ci.brake],
    };
    if run.tx.try_send(row).is_err() { run.dropped += 1; }
}

struct Row {
    elapsed: u64,
    car: Guid,
    heading: f32,
    speed: f32,
    data: Data,
    source: &'static str,
    age: u128,
    raw: Axes,
    mapped: Axes,
    pad: Option<Axes>,
    resolved: Axes,
}

fn delta(a: f32, b: f32) -> f32 {
    (b - a + 180.).rem_euclid(360.) - 180.
}

fn write_log(mut file: File, rx: Receiver<Row>, end: Instant) -> io::Result<usize> {
    writeln!(file, "# v1 ms car source wheel_age_ms raw[steer,gas,brake] mapped[steer,gas,brake] pad[lx,rt,lt] resolved[steer,throttle,brake] speed_forward_xy_m_s heading_deg delta_deg dt_ms T[C4,CC,D4,D8,DC,E4,E8] floats[T58,T70,T74,T78,T84,M34,slot32h_F0]")?;
    let mut cars: Vec<(Guid, Vec<f32>)> = Vec::new();
    let mut last: Option<(usize, u64, f32)> = None;
    let mut rows = 0;
    let cutoff = end;
    while Instant::now() < cutoff {
        let Ok(row) = rx.recv_timeout(cutoff.saturating_duration_since(Instant::now())) else { break };
        let n = row.data.indices[2] as usize;
        let ratios = &row.data.ratios[..n];
        let id = if let Some(index) = cars.iter().position(|(g, _)| *g == row.car) {
            if cars[index].1 != ratios { continue; }
            index + 1
        } else {
            if cars.len() == 64 { continue; }
            cars.push((row.car, ratios.to_vec()));
            writeln!(file, "# car={} ratios={ratios:?}", cars.len())?;
            cars.len()
        };
        let (yaw, dt) = match last {
            Some((old, ms, heading)) if old == id && row.elapsed > ms && row.elapsed - ms <= 150 =>
                (delta(heading, row.heading).to_string(), row.elapsed - ms),
            _ => ("na".into(), 0),
        };
        last = Some((id, row.elapsed, row.heading));
        writeln!(file, "{} {} {} {} {:?} {:?} {:?} {:?} {:.5} {:.5} {} {} {:?} {:?}",
            row.elapsed, id, row.source, row.age, row.raw, row.mapped, row.pad,
            row.resolved, row.speed, row.heading, yaw, dt, row.data.indices, row.data.scalars)?;
        rows += 1;
    }
    writeln!(file, "# end rows={rows} checked={} complete_reads={} owner_mismatch={} guard_mismatch={}",
        CHECKED.load(Relaxed), CAPTURED.load(Relaxed), OWNER_MISMATCH.load(Relaxed), GUARD_MISMATCH.load(Relaxed))?;
    file.flush()?;
    Ok(rows)
}

use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
static OWNER_MISMATCH: AtomicUsize = AtomicUsize::new(0);
static GUARD_MISMATCH: AtomicUsize = AtomicUsize::new(0);
static CHECKED: AtomicUsize = AtomicUsize::new(0);
static CAPTURED: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Budget { second: u64, used: u8 }

impl Budget {
    fn allow(&mut self, ms: u64) -> bool {
        if self.second != ms / 1000 {
            self.second = ms / 1000;
            self.used = 0;
        }
        if self.used >= 20 { return false; }
        self.used += 1;
        true
    }
}

struct Run {
    start: Instant,
    budget: Budget,
    end: Instant,
    tx: SyncSender<Row>,
    writer: JoinHandle<io::Result<usize>>,
    dropped: usize,
}
static RUN: Mutex<Option<Run>> = Mutex::new(None);
static STOPPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn close(run: Run) -> Result<String, String> {
    drop(run.tx);
    match run.writer.join() {
        Ok(Ok(n)) => Ok(format!("wheelcar: {n} rows, {} queue drops; wheel-test/car.txt", run.dropped)),
        _ => Err("wheelcar: log write failed".into()),
    }
}

pub(crate) fn stop() {
    let mut state = RUN.lock().unwrap_or_else(|e| e.into_inner());
    STOPPING.store(true, Relaxed);
    if let Some(run) = state.take() { let _ = close(run); }
}

pub(crate) fn command(words: &[&str]) -> Result<String, String> {
    let [s] = words else { return Err("wheelcar <1..300 seconds | 0 to stop>".into()) };
    let seconds = s.parse::<u64>().ok().filter(|v| *v <= 300).ok_or("wheelcar: use 0..300")?;
    let mut state = RUN.lock().map_err(|_| "wheelcar: unavailable")?;
    if STOPPING.load(Relaxed) { return Err("wheelcar: unloading".into()); }
    if seconds == 0 {
        return state.take().map(close).unwrap_or_else(|| Ok("wheelcar: idle".into()));
    }
    if state.as_ref().is_some_and(|s| !s.writer.is_finished()) {
        return Err("wheelcar: capture active; use wheelcar 0 first".into());
    }
    if let Some(run) = state.take() { close(run)?; }
    let dir: PathBuf = crate::rig::test_log::probe_dir().ok_or("wheelcar: setup not loaded")?;
    fs::create_dir_all(&dir).map_err(|_| "wheelcar: no log folder")?;
    let file = File::create(dir.join("car.txt")).map_err(|_| "wheelcar: cannot open car.txt")?;
    for counter in [&OWNER_MISMATCH, &GUARD_MISMATCH, &CHECKED, &CAPTURED] { counter.store(0, Relaxed); }
    let (tx, rx) = mpsc::sync_channel(128);
    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let writer = thread::Builder::new().name("wheelcar".into())
        .spawn(move || write_log(file, rx, end)).map_err(|_| "wheelcar: writer unavailable")?;
    *state = Some(Run { start, budget: Budget::default(), end, tx, writer, dropped: 0 });
    Ok(format!("wheelcar: {seconds}s, local connected road driver only; wheel-test/car.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_jitter_does_not_halve_capture_rate() {
        let mut budget = Budget::default();
        for i in 0..20 { assert!(budget.allow(i * 50 + if i % 2 == 0 { 1 } else { 0 })); }
        assert!(!budget.allow(999));
        assert!(budget.allow(1001));
    }

    #[test]
    fn offsets_and_indices_fail_closed() {
        assert_eq!(address(usize::MAX, 9, 16), None);
        assert_eq!(address(0x0000_7fff_ffff_fff0, 0, 17), None);
        assert_eq!(component(0x20000, 0x100, 3, 0xfc), Some(0x20300));
        assert_eq!(component(0x20000, 0xf8, 3, 0xfc), None);
        assert_eq!(component(0x20000, 0x100, u16::MAX, 0xfc), None);
        let ix = [2, 3, 7, 6, 1, -1, 0];
        assert_eq!(count(ix), Some(7));
        for (at, bad) in [(0, -1), (1, 7), (2, 0), (2, 33), (3, 7), (4, 7)] {
            let mut changed = ix;
            changed[at] = bad;
            assert_eq!(count(changed), None);
        }
    }

    #[test]
    fn distinguish_braking_reverse_and_wrap() {
        assert_eq!(along(0., Vector3::new(0., -4., 2.)), Some(-4.));
        assert_eq!(along(90., Vector3::new(-4., 0., 0.)), Some(4.));
        assert_eq!(along(0., Vector3::new(0., f32::NAN, 0.)), None);
        assert_eq!(delta(359., 1.), 2.);
        assert_eq!(delta(1., 359.), -2.);
        assert!(!valid(&[0., 0., f32::INFINITY]));
    }

    #[test]
    fn probe_guards_cover_separate_component_slots() {
        assert_eq!(GUARDS.map(|(_, bytes)| bytes[36]), [0x10, 0x12, 0x32]);
        for (rva, b) in GUARDS {
            for (at, target) in [(23, 0xabb_dfe4), (30, 0xabb_dff0), (52, 0xabb_e000)] {
                let disp = u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
                assert_eq!(rva + at + 4 + disp, target);
            }
        }
    }
}
