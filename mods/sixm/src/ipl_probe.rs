//! Read-only lookup of IPL hashes and their cached map chunk bounds.
use crate::pool;
use larp_mod_api::{Mod, Vector3, game};
use std::sync::Mutex;

const IPL_TABLE: usize = 0x9df7928;
const MAP_STORE: usize = 0xa024230;
const SPATIAL_STORE: usize = 0xa0242f8;
const BUCKET_SIZE: usize = 0x210;
const SLOT_MASK: u32 = 0x003fffff;
const MAX_MAP_SLOTS: usize = 524_288;
const PREVIEW: usize = 15;
static LAST_SCAN: Mutex<Vec<u64>> = Mutex::new(Vec::new());

pub fn clear_scan() {
    LAST_SCAN.lock().unwrap().clear();
}

pub fn nearby_hash(number: usize) -> Option<String> {
    let index = number.checked_sub(1)?;
    LAST_SCAN
        .lock()
        .unwrap()
        .get(index)
        .map(|hash| format!("{hash:016X}"))
}

fn read<const N: usize>(address: usize) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    pool::copy(address, &mut bytes).then_some(bytes)
}

fn bytes(address: usize, len: usize) -> Option<Vec<u8>> {
    if !(0x10000..0x8000_0000_0000).contains(&address) {
        return None;
    }
    let mut buffer = vec![0; len];
    pool::copy(address, &mut buffer).then_some(buffer)
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn table_layout_matches() -> bool {
    pool::matches_code(0x23d7402, &[0x44, 0x8b, 0x0d, 0x1f, 0x05, 0xa2, 0x07])
}

pub fn registered(hash: u64) -> bool {
    let Some(base) = pool::title().filter(|_| table_layout_matches()) else {
        return false;
    };
    let Some(header) = read::<16>(base + IPL_TABLE) else {
        return false;
    };
    let count = u32_at(&header, 0) as usize;
    let table = u64_at(&header, 8) as usize;
    if !count.is_power_of_two() || count > 4096 || !(0x10000..0x8000_0000_0000).contains(&table) {
        return false;
    }
    // Same bucket selection and linear probing as the game's IPL hash lookup.
    let start = (hash as u32 >> 7) as usize;
    let tag = hash as u8 & 127;
    for offset in 0..count {
        let bucket = (start + offset) & (count - 1);
        let Some(data) = read::<BUCKET_SIZE>(table + bucket * BUCKET_SIZE) else {
            return false;
        };
        for (&control, entry) in data[..16].iter().zip(data[16..].chunks_exact(32)) {
            if control == tag && u64_at(entry, 0) == hash && u32_at(entry, 12) > 0 {
                return read::<16>(base + IPL_TABLE) == Some(header);
            }
        }
        if data[..16].contains(&0x80) {
            break;
        }
    }
    false
}

struct ChunkBounds {
    center: [f32; 3],
    half: [f32; 3],
}

impl ChunkBounds {
    fn decode(stream_center: [f32; 3], extents: &[u8]) -> Option<Self> {
        let center = std::array::from_fn(|axis| {
            let offset = axis * 4;
            stream_center[axis]
                + f32::from(i16::from_le_bytes(
                    extents[offset..offset + 2].try_into().unwrap(),
                ))
        });
        let half = std::array::from_fn(|axis| {
            let offset = axis * 4 + 2;
            f32::from(u16::from_le_bytes(
                extents[offset..offset + 2].try_into().unwrap(),
            ))
        });
        (center.iter().all(|v| v.is_finite() && v.abs() < 100_000.0)
            && half.iter().all(|v| *v > 0.0))
        .then_some(Self { center, half })
    }

    fn distances(&self, here: Vector3) -> (f32, f32) {
        let delta = [here.x, here.y, here.z]
            .into_iter()
            .zip(self.center)
            .map(|(here, center)| (here - center).abs());
        let mut bounds_squared = 0.0;
        let mut center_squared = 0.0;
        for (delta, half) in delta.zip(self.half) {
            let outside = (delta - half).max(0.0);
            bounds_squared += outside * outside;
            center_squared += delta * delta;
        }
        (bounds_squared.sqrt(), center_squared.sqrt())
    }
}

struct SpatialSnapshot {
    module: u32,
    occupied: Vec<u8>,
    extents: Vec<u8>,
    centers: [Vec<u8>; 3],
    slots: usize,
}

impl SpatialSnapshot {
    fn read(map: &[u8], spatial: &[u8]) -> Option<Self> {
        let module = u32_at(map, 0x0c);
        let slots = u32_at(map, 0x44) as usize;
        // This build stores three pairs of signed center offsets and unsigned
        // half sizes when the spatial store's compressed flag is clear.
        if !(1..=MAX_MAP_SLOTS).contains(&slots)
            || module >= 64
            || spatial[0x24] != 0
            || u32_at(map, 0x40) != 0x30
            || [0x4c, 0x5c, 0x6c, 0x7c]
                .iter()
                .any(|&off| u32_at(spatial, off) as usize != slots)
        {
            return None;
        }
        let occupied = bytes(u64_at(map, 0x60) as usize, slots.div_ceil(8))?;
        let extents = bytes(u64_at(spatial, 0x40) as usize, slots * 12)?;
        let centers = [
            bytes(u64_at(spatial, 0x50) as usize, slots * 4)?,
            bytes(u64_at(spatial, 0x60) as usize, slots * 4)?,
            bytes(u64_at(spatial, 0x70) as usize, slots * 4)?,
        ];
        Some(Self {
            module,
            occupied,
            extents,
            centers,
            slots,
        })
    }

    fn bounds(&self, chunk: u32) -> Option<ChunkBounds> {
        let slot = (chunk & SLOT_MASK) as usize;
        if chunk >> 22 != self.module
            || slot >= self.slots
            || self.occupied[slot / 8] & (1 << (slot % 8)) == 0
        {
            return None;
        }
        let center =
            std::array::from_fn(|axis| f32::from_bits(u32_at(&self.centers[axis], slot * 4)));
        ChunkBounds::decode(center, &self.extents[slot * 12..slot * 12 + 12])
    }
}

struct Nearby {
    hash: u64,
    chunk: u32,
    active: bool,
    center: [f32; 3],
    distance: f32,
    center_distance: f32,
}

impl Nearby {
    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        self.distance
            .total_cmp(&other.distance)
            .then_with(|| self.center_distance.total_cmp(&other.center_distance))
            .then_with(|| self.hash.cmp(&other.hash))
    }
}

fn nearest(base: usize, here: Vector3, radius: f32) -> Result<(Vec<Nearby>, usize), String> {
    // Verify the IPL lookup's table reference and the spatial writer's inputs.
    if !table_layout_matches()
        || !pool::matches_code(0x3e5cc37, &[0x48, 0x8d, 0x0d, 0xba, 0x76, 0x1c, 0x06])
        || !pool::matches_code(0x5483485, &[0x48, 0x8b, 0x4e, 0x40, 0x41, 0xc1, 0xe7, 0x10])
    {
        return Err("IPL spatial layout unsupported on this title build".into());
    }
    let header = read::<16>(base + IPL_TABLE).ok_or("IPL registry unavailable")?;
    let count = u32_at(&header, 0) as usize;
    if !count.is_power_of_two() || count > 4096 {
        return Err("IPL registry unavailable".into());
    }
    let table =
        bytes(u64_at(&header, 8) as usize, count * BUCKET_SIZE).ok_or("IPL table unavailable")?;
    let map = read::<0x68>(base + MAP_STORE).ok_or("map store unavailable")?;
    let spatial = read::<0x80>(base + SPATIAL_STORE).ok_or("spatial store unavailable")?;
    let snapshot =
        SpatialSnapshot::read(&map, &spatial).ok_or("map bounds unavailable or unsupported")?;
    let mut located = 0;
    let mut results = Vec::new();
    for bucket in table.chunks_exact(BUCKET_SIZE) {
        for (control, entry) in bucket[..16].iter().zip(bucket[16..].chunks_exact(32)) {
            if *control >= 128 {
                continue;
            }
            let hash = u64_at(entry, 0);
            let members = u32_at(entry, 12) as usize;
            if hash == 0 || (hash as u8 & 127) != *control || !(1..=8192).contains(&members) {
                continue;
            }
            let Some(chunks) = bytes(u64_at(entry, 16) as usize, members * 4) else {
                continue;
            };
            let best = chunks
                .chunks_exact(4)
                .filter_map(|data| {
                    let chunk = u32_at(data, 0);
                    let bounds = snapshot.bounds(chunk)?;
                    let (distance, center_distance) = bounds.distances(here);
                    // IS_IPL_ACTIVE_HASH treats registry state 3 as inactive.
                    Some(Nearby {
                        hash,
                        chunk,
                        active: entry[24] != 3,
                        center: bounds.center,
                        distance,
                        center_distance,
                    })
                })
                .min_by(Nearby::compare);
            if let Some(best) = best {
                located += 1;
                if best.distance <= radius {
                    results.push(best);
                }
            }
        }
    }
    if read::<16>(base + IPL_TABLE) != Some(header)
        || read::<0x68>(base + MAP_STORE) != Some(map)
        || read::<0x80>(base + SPATIAL_STORE) != Some(spatial)
    {
        return Err("IPL or map registry changed during the scan. Retry iplnear.".into());
    }
    results.sort_unstable_by(Nearby::compare);
    Ok((results, located))
}

pub fn report(m: &Mod, radius: Option<&str>) -> Result<String, String> {
    clear_scan();
    let radius = radius
        .map_or(Some(100_u16), |v| v.parse::<u16>().ok())
        .filter(|r| (1..=500).contains(r))
        .ok_or("usage: iplnear [metres 1..500]")?;
    let player = game::player_ped(m).ok_or("player unavailable")?;
    let here = game::coords(m, player).ok_or("position unavailable")?;
    if ![here.x, here.y, here.z].into_iter().all(f32::is_finite) {
        return Err("position unavailable".into());
    }
    let base = pool::title().ok_or("unsupported title")?;
    let (results, located) = nearest(base, here, f32::from(radius))?;
    *LAST_SCAN.lock().unwrap() = results.iter().map(|hit| hit.hash).collect();
    let mut lines = vec![format!(
        "{} IPLs within {radius}m of ({:.2}, {:.2}, {:.2}). {located} IPLs with cached map bounds.",
        results.len(),
        here.x,
        here.y,
        here.z,
    )];
    m.log(&format!("iplnear: {}", lines[0]));
    for (index, hit) in results.iter().enumerate() {
        let status = if hit.active { "active" } else { "inactive" };
        let line = format!(
            "#{} {:>6.1}m to bounds {:016X} {status}, center {:.1}m ({:.2}, {:.2}, {:.2}), chunk {:08X}",
            index + 1,
            hit.distance,
            hit.hash,
            hit.center_distance,
            hit.center[0],
            hit.center[1],
            hit.center[2],
            hit.chunk,
        );
        m.log(&format!("iplnear: {line}"));
        if index < PREVIEW {
            lines.push(line);
        }
    }
    if results.len() > PREVIEW {
        lines.push(format!(
            "Nearest {PREVIEW} shown. All {} logged.",
            results.len()
        ));
    }
    if !results.is_empty() {
        lines.push(
            "Use execute ipl status #1 or execute ipl remove #1 with this scan's numbers.".into(),
        );
    }
    Ok(lines.join("\n"))
}

#[test]
fn ipl_bounds_measure_distance_to_the_box_and_center() {
    let mut extents = Vec::new();
    for (offset, half) in [(-3_i16, 4_u16), (2, 3), (0, 2)] {
        extents.extend_from_slice(&offset.to_le_bytes());
        extents.extend_from_slice(&half.to_le_bytes());
    }
    let bounds = ChunkBounds::decode([10.0, 10.0, 3.0], &extents).unwrap();
    assert_eq!(bounds.center, [7.0, 12.0, 3.0]);
    assert_eq!(bounds.distances(Vector3::new(8.0, 12.0, 3.0)), (0.0, 1.0));
    assert_eq!(bounds.distances(Vector3::new(12.0, 12.0, 3.0)), (1.0, 5.0));
    assert!(ChunkBounds::decode([f32::NAN, 0.0, 0.0], &extents).is_none());
}
