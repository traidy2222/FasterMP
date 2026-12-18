//! Periodic vehicle and NPC census (`census on|off`) for comparing what two
//! games see on the same street at the same moments.
//!
//! Off by default. When enabled, writes one snapshot every 2 seconds to
//! `%LOCALAPPDATA%\larp\logs\sixm-census-<unix time>.txt` using wall-clock
//! timestamps (ms since Unix epoch) so two games on the same PC share a clock.
//! Read-only: uses the strict vehicle pool snapshot and cheap reads only (no
//! per-vehicle parts walk, nothing new on the wire).

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use larp_mod_api::natives as n;
use larp_mod_api::{Args, Guid, Mod, game};

use crate::{npcs, objects, paint_factory, pool, puppets, world};

/// Snapshot radius around the local player (m).
pub const RADIUS: f32 = 150.0;
/// Time between snapshots.
const EVERY: Duration = Duration::from_secs(2);
/// File size cap (bytes).
const MOST_BYTES: u64 = 64 * 1024 * 1024;

static ON: AtomicBool = AtomicBool::new(false);

struct Log {
    file: Option<BufWriter<File>>,
    path: Option<PathBuf>,
    stopped: Option<String>,
    bytes: u64,
    snapshots: u64,
    last_sample: Option<Instant>,
}

impl Log {
    const fn new() -> Self {
        Self {
            file: None,
            path: None,
            stopped: None,
            bytes: 0,
            snapshots: 0,
            last_sample: None,
        }
    }

    fn close(&mut self, reason: Option<String>) -> io::Result<()> {
        let mut old = std::mem::replace(self, Self::new());
        self.stopped = reason;
        if let Some(writer) = old.file.as_mut()
            && let Err(e) = writer.flush()
        {
            self.stopped = Some(match self.stopped.take() {
                Some(prev) => format!("{prev}; flush failed: {e}"),
                None => format!("flush failed: {e}"),
            });
            return Err(e);
        }
        Ok(())
    }

    fn open(&mut self, folder: &Path, wall: Duration) -> io::Result<()> {
        std::fs::create_dir_all(folder)?;
        let stamp = wall.as_secs();
        let mut suffix = 0u32;
        let (path, file) = loop {
            let name = if suffix == 0 {
                format!("sixm-census-{stamp}.txt")
            } else {
                format!("sixm-census-{stamp}-{suffix}.txt")
            };
            let full = folder.join(name);
            match File::create_new(&full) {
                Ok(file) => break (full, file),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && suffix < 999 => suffix += 1,
                Err(e) => return Err(e),
            }
        };
        self.open_file(path, file, wall)
    }

    fn open_file(&mut self, path: PathBuf, file: File, wall: Duration) -> io::Result<()> {
        let mut writer = BufWriter::with_capacity(32 * 1024, file);
        let head = format_start(wall.as_millis(), crate::update::BUILD);
        writer.write_all(head.as_bytes())?;
        writer.flush()?;
        self.file = Some(writer);
        self.path = Some(path);
        self.bytes = head.len() as u64;
        Ok(())
    }

    fn write_block(&mut self, block: &str, wall: Duration, limit: u64) -> io::Result<()> {
        if self.stopped.is_some() {
            return Ok(());
        }
        if self.file.is_none() {
            let folder = dir().ok_or_else(|| io::Error::other("no logs folder"))?;
            self.open(&folder, wall)?;
        }
        let next_bytes = self.bytes.saturating_add(block.len() as u64);
        if next_bytes <= limit {
            let f = self
                .file
                .as_mut()
                .ok_or_else(|| io::Error::other("no open log"))?;
            f.write_all(block.as_bytes())?;
            f.flush()?;
            self.bytes = next_bytes;
            self.snapshots += 1;
        }
        if next_bytes >= limit {
            self.close(Some("size limit reached".into()))?;
        }
        Ok(())
    }
}

static LOG: Mutex<Log> = Mutex::new(Log::new());

fn log() -> std::sync::MutexGuard<'static, Log> {
    LOG.lock().unwrap_or_else(PoisonError::into_inner)
}

fn dir() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("larp")
            .join("logs"),
    )
}

fn wall_now() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub fn on() -> bool {
    if cfg!(test) {
        return false;
    }
    ON.load(Ordering::Relaxed)
}

pub fn stop(m: &Mod) {
    let mut l = log();
    ON.store(false, Ordering::Relaxed);
    if let Err(e) = l.close(None) {
        drop(l);
        m.log(&format!("census: flush failed: {e}"));
    }
}

pub fn command(words: &[&str]) -> Result<String, String> {
    match words.first().copied() {
        Some("on") => {
            if cfg!(test) {
                return Err("census disabled in tests".into());
            }
            let mut l = log();
            ON.store(false, Ordering::Relaxed);
            l.close(None)
                .map_err(|e| format!("census: flush failed: {e}"))?;
            let folder = dir().ok_or_else(|| "census: no logs folder".to_owned())?;
            let wall = wall_now();
            l.open(&folder, wall)
                .map_err(|e| format!("census: open failed: {e}"))?;
            ON.store(true, Ordering::Relaxed);
            Ok(format!("census on: {}", status(&l)))
        }
        Some("off") => {
            if cfg!(test) {
                return Err("census disabled in tests".into());
            }
            let mut l = log();
            ON.store(false, Ordering::Relaxed);
            let snapshots = l.snapshots;
            let kb = l.bytes / 1024;
            let reason = l.stopped.take();
            let closed = l.close(None);
            closed.map_err(|e| format!("census: flush failed: {e}"))?;
            Ok(reason.map_or_else(
                || format!("census off ({snapshots} snapshots, {kb} KB written)"),
                |why| format!("census off: {why}"),
            ))
        }
        None => Ok(format!(
            "census {}: {}",
            if on() { "on" } else { "off" },
            status(&log())
        )),
        _ => Err("census [on|off]".into()),
    }
}

fn status(l: &Log) -> String {
    if let Some(reason) = &l.stopped {
        return reason.clone();
    }
    if let Some(path) = &l.path {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sixm-census-*.txt");
        format!(
            "{} snapshots ({} KB) in {name}",
            l.snapshots,
            l.bytes / 1024
        )
    } else {
        "no file open".into()
    }
}

/// Ownership / replication role of a vehicle in this game.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Own,
    Copy,
    Local,
}

impl Role {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Own => "own",
            Self::Copy => "copy",
            Self::Local => "local",
        }
    }
}

/// Replication source kind for a vehicle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Source {
    Obj,
    Npc,
    Player,
    Local,
}

impl Source {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Obj => "obj",
            Self::Npc => "npc",
            Self::Player => "player",
            Self::Local => "local",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VehicleRow {
    pub shared_id: Option<u32>,
    pub role: Role,
    pub src: Source,
    pub model: u64,
    pub version: Option<(u32, u32)>,
    pub pos: [f32; 3],
    pub speed: f32,
    pub has_driver: bool,
    pub cop_driver: bool,
    pub origin: String,
    pub player_owner: Option<u32>,
}

pub(crate) fn format_start(wall_ms: u128, build: u32) -> String {
    format!("{wall_ms} start unix_ms={wall_ms} build={build} v=1\n")
}

pub(crate) fn format_snap(
    wall_ms: u128,
    player_id: u32,
    pos: [f32; 3],
    pop_src: u32,
    wanted: u8,
    vehicles: usize,
    pool_ok: bool,
) -> String {
    format!(
        "{wall_ms} snap player={player_id} pos={:.2},{:.2},{:.2} pop_src={pop_src} wanted={wanted} vehicles={vehicles} pool_ok={}\n",
        pos[0],
        pos[1],
        pos[2],
        u8::from(pool_ok),
    )
}

pub(crate) fn format_peds(
    wall_ms: u128,
    own_foot: usize,
    copy_foot: usize,
    own_drv: usize,
    copy_drv: usize,
) -> String {
    format!(
        "{wall_ms} peds own_foot={own_foot} copy_foot={copy_foot} own_drv={own_drv} copy_drv={copy_drv}\n"
    )
}

pub(crate) fn origin_label(pop: Option<i32>, mission: Option<bool>) -> String {
    match (pop, mission) {
        (Some(p), Some(true)) => format!("pop{p}m"),
        (Some(p), _) => format!("pop{p}"),
        (None, Some(true)) => "pop?m".into(),
        (None, _) => "unknown".into(),
    }
}

pub(crate) fn format_vehicle(wall_ms: u128, v: &VehicleRow) -> String {
    let id = v
        .shared_id
        .map_or_else(|| "local".to_owned(), |id| id.to_string());
    let (preset, kit) = match v.version {
        Some((p, k)) => (format!("{p:08x}"), format!("{k:08x}")),
        None => ("none".to_owned(), "none".to_owned()),
    };
    let spd = if v.speed.is_finite() { v.speed } else { 0.0 };
    let mut line = format!(
        "{wall_ms} veh id={id} role={} src={} model={:016x} preset={preset} kit={kit} pos={:.2},{:.2},{:.2} spd={spd:.2} drv={} cop={} origin={}",
        v.role.as_str(),
        v.src.as_str(),
        v.model,
        v.pos[0],
        v.pos[1],
        v.pos[2],
        u8::from(v.has_driver),
        u8::from(v.cop_driver),
        v.origin,
    );
    if let Some(owner) = v.player_owner {
        use std::fmt::Write as _;
        let _ = write!(line, " owner={owner}");
    }
    line.push('\n');
    line
}

/// Takes a snapshot every 2 seconds while enabled.
pub fn tick(m: &Mod) {
    if !on() {
        return;
    }
    let now = Instant::now();
    {
        let mut l = log();
        if !ON.load(Ordering::Relaxed) || l.stopped.is_some() {
            return;
        }
        if l.last_sample
            .is_some_and(|at| now.saturating_duration_since(at) < EVERY)
        {
            return;
        }
        l.last_sample = Some(now);
    }

    let Some(player) = game::player_ped(m) else {
        return;
    };
    let Some(here) = game::coords(m, player) else {
        return;
    };
    if !here.x.is_finite() || !here.y.is_finite() || !here.z.is_finite() {
        return;
    }

    let wall = wall_now();
    let wall_ms = wall.as_millis();
    let view = crate::net::view();
    let my_id = view.as_ref().and_then(|v| v.id).unwrap_or(0);
    let pop_src = view
        .as_ref()
        .and_then(|v| v.population_source.or(v.population_leader))
        .unwrap_or(0);
    let wanted = world::wanted_level(m, player).unwrap_or(0);

    // Build shared-entity lookup tables once per snapshot (in-memory only).
    let mut veh_objs: HashMap<Guid, (u32, bool)> = HashMap::new();
    if let Some(v) = view.as_deref() {
        for (id, car) in objects::vehicle_ids(v) {
            let is_own = v.objects.get(&id).is_some_and(|o| Some(o.owner) == v.id);
            veh_objs.insert(car, (id, is_own));
        }
    }

    let own_npcs = npcs::owned_snapshot();
    let mut own_npc_by_ped: HashMap<Guid, u32> = HashMap::with_capacity(own_npcs.len());
    let mut own_foot = 0usize;
    let mut own_drv = 0usize;
    for (id, ped, driving) in own_npcs {
        own_npc_by_ped.insert(ped, id);
        if driving {
            own_drv += 1;
        } else {
            own_foot += 1;
        }
    }

    let copy_npcs = puppets::bound_npc_guids();
    let mut copy_npc_by_car: HashMap<Guid, u32> = HashMap::new();
    let mut copy_npc_by_ped: HashMap<Guid, u32> = HashMap::with_capacity(copy_npcs.len());
    let mut copy_foot = 0usize;
    let mut copy_drv = 0usize;
    for (id, ped, car) in copy_npcs {
        copy_npc_by_ped.insert(ped, id);
        if let Some(c) = car {
            copy_npc_by_car.insert(c, id);
            copy_drv += 1;
        } else {
            copy_foot += 1;
        }
    }

    let player_cars: HashMap<Guid, u32> = puppets::player_vehicles()
        .into_iter()
        .map(|(pid, car)| (car, pid))
        .collect();
    let local_player_car = world::vehicle_of(m, player);

    let (pool_ok, mut rows): (bool, Vec<(f32, VehicleRow)>) = match pool::vehicle_snapshot() {
        Some(all) => {
            let mut cars = Vec::new();
            let mut out = Vec::new();
            for car in all {
                if world::existence(m, car) != Some(true) {
                    continue;
                }
                let Some(at) = game::coords(m, car) else {
                    continue;
                };
                if !at.x.is_finite() || !at.y.is_finite() || !at.z.is_finite() {
                    continue;
                }
                let dist = here.distance(at);
                if !dist.is_finite() || dist > RADIUS {
                    continue;
                }
                let model = world::model_of(m, car).unwrap_or(0);
                let speed = world::speed(m, car);
                let driver = world::ped_in_seat(m, car, -1);
                let (shared_id, role, src, player_owner) = resolve_vehicle(
                    car,
                    driver,
                    local_player_car,
                    my_id,
                    &veh_objs,
                    &own_npc_by_ped,
                    &copy_npc_by_car,
                    &copy_npc_by_ped,
                    &player_cars,
                );
                let pop = m
                    .call(n::GET_ENTITY_POPULATION_TYPE, &Args::new().guid(car))
                    .map(|r| r.int());
                let mission = m
                    .call(n::IS_ENTITY_A_MISSION_ENTITY, &Args::new().guid(car))
                    .map(|r| r.bool());
                let cop_driver = driver.is_some_and(|d| {
                    m.call(n::GET_PED_RELATIONSHIP_GROUP_HASH, &Args::new().guid(d))
                        .is_some_and(|r| world::is_law_rel_group(r.0[0] as u32))
                });
                cars.push(car);
                out.push((
                    dist,
                    VehicleRow {
                        shared_id,
                        role,
                        src,
                        model,
                        version: None,
                        pos: [at.x, at.y, at.z],
                        speed,
                        has_driver: driver.is_some(),
                        cop_driver,
                        origin: origin_label(pop, mission),
                        player_owner,
                    },
                ));
            }
            let mut versions = vec![None; cars.len()];
            paint_factory::vehicle_versions(&cars, &mut versions);
            for ((_, row), version) in out.iter_mut().zip(versions) {
                row.version = version;
            }
            (true, out)
        }
        None => (false, Vec::new()),
    };

    rows.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut block = String::with_capacity(256 + rows.len() * 140);
    block.push_str(&format_snap(
        wall_ms,
        my_id,
        [here.x, here.y, here.z],
        pop_src,
        wanted,
        rows.len(),
        pool_ok,
    ));
    block.push_str(&format_peds(wall_ms, own_foot, copy_foot, own_drv, copy_drv));
    for (_, row) in &rows {
        block.push_str(&format_vehicle(wall_ms, row));
    }

    let stopped_reason = {
        let mut l = log();
        if !ON.load(Ordering::Relaxed) {
            return;
        }
        if let Err(e) = l.write_block(&block, wall, MOST_BYTES)
            && l.stopped.is_none()
        {
            let _ = l.close(Some(format!("write failed: {e}")));
        }
        if l.stopped.is_some() {
            ON.store(false, Ordering::Relaxed);
        }
        l.stopped.clone()
    };
    if let Some(why) = stopped_reason {
        m.log(&format!("census: stopped ({why})"));
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_vehicle(
    car: Guid,
    driver: Option<Guid>,
    local_player_car: Option<Guid>,
    my_id: u32,
    veh_objs: &HashMap<Guid, (u32, bool)>,
    own_npc_by_ped: &HashMap<Guid, u32>,
    copy_npc_by_car: &HashMap<Guid, u32>,
    copy_npc_by_ped: &HashMap<Guid, u32>,
    player_cars: &HashMap<Guid, u32>,
) -> (Option<u32>, Role, Source, Option<u32>) {
    if let Some(&(id, is_own)) = veh_objs.get(&car) {
        return (
            Some(id),
            if is_own { Role::Own } else { Role::Copy },
            Source::Obj,
            None,
        );
    }
    if let Some(&id) = copy_npc_by_car.get(&car) {
        return (Some(id), Role::Copy, Source::Npc, None);
    }
    if let Some(d) = driver {
        if let Some(&id) = own_npc_by_ped.get(&d) {
            return (Some(id), Role::Own, Source::Npc, None);
        }
        if let Some(&id) = copy_npc_by_ped.get(&d) {
            return (Some(id), Role::Copy, Source::Npc, None);
        }
    }
    if let Some(&pid) = player_cars.get(&car) {
        return (None, Role::Copy, Source::Player, Some(pid));
    }
    if local_player_car == Some(car) {
        return (
            None,
            Role::Own,
            Source::Player,
            (my_id != 0).then_some(my_id),
        );
    }
    (None, Role::Local, Source::Local, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_formats_match_expected_fields() {
        assert_eq!(
            format_start(1_700_000_000_123, 195),
            "1700000000123 start unix_ms=1700000000123 build=195 v=1\n"
        );
        assert_eq!(
            format_snap(1_700_000_002_000, 1, [10.5, -20.25, 3.0], 1, 2, 4, true),
            "1700000002000 snap player=1 pos=10.50,-20.25,3.00 pop_src=1 wanted=2 vehicles=4 pool_ok=1\n"
        );
        assert_eq!(
            format_peds(1_700_000_002_000, 5, 3, 7, 2),
            "1700000002000 peds own_foot=5 copy_foot=3 own_drv=7 copy_drv=2\n"
        );
        let row = VehicleRow {
            shared_id: Some(42),
            role: Role::Own,
            src: Source::Npc,
            model: 0xab8a_9425_d879_b1c4,
            version: Some((0xb621_3fb3, 0x3eb9_5635)),
            pos: [1.0, 2.0, 3.5],
            speed: 12.345,
            has_driver: true,
            cop_driver: true,
            origin: origin_label(Some(4), Some(false)),
            player_owner: None,
        };
        assert_eq!(
            format_vehicle(1_700_000_002_000, &row),
            "1700000002000 veh id=42 role=own src=npc model=ab8a9425d879b1c4 preset=b6213fb3 kit=3eb95635 pos=1.00,2.00,3.50 spd=12.35 drv=1 cop=1 origin=pop4\n"
        );
        let local_row = VehicleRow {
            shared_id: None,
            role: Role::Local,
            src: Source::Local,
            model: 0x1234,
            version: None,
            pos: [0.0, 0.0, 0.0],
            speed: f32::NAN,
            has_driver: false,
            cop_driver: false,
            origin: origin_label(Some(8), Some(true)),
            player_owner: None,
        };
        assert_eq!(
            format_vehicle(1_700_000_002_000, &local_row),
            "1700000002000 veh id=local role=local src=local model=0000000000001234 preset=none kit=none pos=0.00,0.00,0.00 spd=0.00 drv=0 cop=0 origin=pop8m\n"
        );
        let player_row = VehicleRow {
            shared_id: None,
            role: Role::Own,
            src: Source::Player,
            model: 0x1234,
            version: None,
            pos: [1.0, 2.0, 3.0],
            speed: 5.0,
            has_driver: true,
            cop_driver: false,
            origin: origin_label(Some(7), Some(true)),
            player_owner: Some(3),
        };
        assert_eq!(
            format_vehicle(1_700_000_002_000, &player_row),
            "1700000002000 veh id=local role=own src=player model=0000000000001234 preset=none kit=none pos=1.00,2.00,3.00 spd=5.00 drv=1 cop=0 origin=pop7m owner=3\n"
        );
    }

    #[test]
    fn resolve_vehicle_prioritizes_shared_objects_then_npc_then_player_then_local() {
        let car = Guid { low: 1, high: 0 };
        let drv = Guid { low: 2, high: 0 };
        let mut veh_objs = HashMap::new();
        let mut own_npc = HashMap::new();
        let mut copy_car = HashMap::new();
        let mut copy_ped = HashMap::new();
        let mut player_cars = HashMap::new();

        assert_eq!(
            resolve_vehicle(
                car,
                Some(drv),
                None,
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (None, Role::Local, Source::Local, None)
        );
        assert_eq!(
            resolve_vehicle(
                car,
                Some(drv),
                Some(car),
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (None, Role::Own, Source::Player, Some(5))
        );
        player_cars.insert(car, 9);
        assert_eq!(
            resolve_vehicle(
                car,
                Some(drv),
                Some(car),
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (None, Role::Copy, Source::Player, Some(9))
        );
        own_npc.insert(drv, 77);
        assert_eq!(
            resolve_vehicle(
                car,
                Some(drv),
                Some(car),
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (Some(77), Role::Own, Source::Npc, None)
        );
        copy_car.insert(car, 88);
        assert_eq!(
            resolve_vehicle(
                car,
                None,
                Some(car),
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (Some(88), Role::Copy, Source::Npc, None)
        );
        veh_objs.insert(car, (99, true));
        assert_eq!(
            resolve_vehicle(
                car,
                Some(drv),
                Some(car),
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (Some(99), Role::Own, Source::Obj, None)
        );
        copy_ped.insert(drv, 55);
        veh_objs.clear();
        copy_car.clear();
        own_npc.clear();
        assert_eq!(
            resolve_vehicle(
                car,
                Some(drv),
                None,
                5,
                &veh_objs,
                &own_npc,
                &copy_car,
                &copy_ped,
                &player_cars
            ),
            (Some(55), Role::Copy, Source::Npc, None)
        );
    }

    #[test]
    fn open_file_leaves_no_handle_when_header_write_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("readonly.txt");
        File::create(&path).unwrap();
        let ro = File::open(&path).unwrap();
        let mut l = Log::new();
        let err = l.open_file(path, ro, Duration::from_secs(1_700_000_000));
        assert!(err.is_err());
        assert!(l.file.is_none());
        assert!(l.path.is_none());
        assert_eq!(l.bytes, 0);
    }

    #[test]
    fn log_writes_distinct_files_and_respects_size_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path();
        let wall = Duration::from_secs(1_700_000_000);
        let mut l = Log::new();
        l.open(folder, wall).unwrap();
        l.write_block("1700000000000 snap test\n", wall, MOST_BYTES)
            .unwrap();
        assert_eq!(l.snapshots, 1);
        l.close(None).unwrap();
        let first = std::fs::read_to_string(folder.join("sixm-census-1700000000.txt")).unwrap();
        assert!(first.contains("start unix_ms=1700000000000"));
        assert!(first.ends_with("1700000000000 snap test\n"));

        l.open(folder, wall).unwrap();
        let row = "1700000002000 snap capped\n";
        let cap = l.bytes + row.len() as u64;
        l.write_block(row, wall, cap).unwrap();
        assert!(l.file.is_none());
        assert!(l.stopped.is_some());
        let second = std::fs::read_to_string(folder.join("sixm-census-1700000000-1.txt")).unwrap();
        assert!(second.ends_with(row));
    }
}
