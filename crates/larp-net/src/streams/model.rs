//! A model a server sends: FasterMP's own `.s6mo` file, version 2. Plain numbers only: no game
//! structure, pointer or offset. The game never reads this file. The player's game reads it with
//! this code and writes the corners and triangles into the stock part it names, the way own
//! models do (`mods/sixm/src/own_models`).
//!
//! Version 2 is version 1 with each part's box. A server can check every corner against it, and
//! the player's game checks it again against the stock part when the part loads. All numbers are
//! little endian: `S6MO`, version u16 (2), part count u16, then for each part: detail level u8,
//! part u16, the stock corner block's and triangle block's fingerprints (SHA-256, then the length
//! as u32), low and high (3 x f32 each), corner count u32, triangle count u32, the corners
//! (position 3 x f32, unit normal 3 x f32, RGBA 4 x u8) and the triangles (3 x u32).
#![forbid(unsafe_code)]

/// The most a model file may take.
pub const MAX_BYTES: usize = 16 << 20;
pub const MAX_PARTS: usize = 64;
pub const MAX_CORNERS: usize = 65_535;
pub const MAX_TRIANGLES: usize = 131_072;
const VERSION: u16 = 2;
const CORNER: usize = 28;
const TRIANGLE: usize = 12;
const PART_HEAD: usize = 1 + 2 + 2 * 36 + 24 + 8;

type Checked<T> = Result<T, &'static str>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fingerprint {
    pub sha256: [u8; 32],
    pub len: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Corner {
    pub position: [f32; 3],
    pub normal: [f32; 3],
    pub rgba: [u8; 4],
}

#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    pub lod: u8,
    pub part: u16,
    pub vertices: Fingerprint,
    pub indices: Fingerprint,
    pub low: [f32; 3],
    pub high: [f32; 3],
    pub corners: Vec<Corner>,
    pub triangles: Vec<[u32; 3]>,
}

fn check_part(p: &Part, seen: &mut Vec<(u8, u16)>) -> Checked<()> {
    if p.lod > 3 || seen.contains(&(p.lod, p.part)) {
        return Err("a detail level above 3, or a part listed twice");
    }
    seen.push((p.lod, p.part));
    for fp in [p.vertices, p.indices] {
        if fp.len == 0 || fp.len as usize > MAX_BYTES {
            return Err("a stock block length out of range");
        }
    }
    if p.low
        .iter()
        .zip(&p.high)
        .any(|(lo, hi)| !lo.is_finite() || !hi.is_finite() || lo > hi)
    {
        return Err("a box that is not finite, or low above high");
    }
    if !(3..=MAX_CORNERS).contains(&p.corners.len())
        || !(1..=MAX_TRIANGLES).contains(&p.triangles.len())
    {
        return Err("a corner or triangle count out of range");
    }
    for c in &p.corners {
        if c.position
            .iter()
            .zip(p.low.iter().zip(&p.high))
            .any(|(v, (lo, hi))| !v.is_finite() || v < lo || v > hi)
        {
            return Err("a corner outside its part's box");
        }
        let norm = c.normal.iter().map(|v| v * v).sum::<f32>();
        if !(0.98..=1.02).contains(&norm) {
            return Err("a normal that is not a unit vector");
        }
    }
    let n = p.corners.len() as u32;
    if p.triangles.iter().flatten().any(|&i| i >= n) {
        return Err("a triangle that names a missing corner");
    }
    Ok(())
}

/// Writes a model, after the same checks [`read`] makes. For tools and tests.
pub fn encode(parts: &[Part]) -> Checked<Vec<u8>> {
    if !(1..=MAX_PARTS).contains(&parts.len()) {
        return Err("expected 1 to 64 parts");
    }
    let mut seen = Vec::new();
    let mut total = 8;
    for p in parts {
        check_part(p, &mut seen)?;
        total += PART_HEAD + CORNER * p.corners.len() + TRIANGLE * p.triangles.len();
    }
    if total > MAX_BYTES {
        return Err("larger than a model may be");
    }
    let mut out = Vec::with_capacity(total);
    out.extend(b"S6MO");
    out.extend(VERSION.to_le_bytes());
    out.extend((parts.len() as u16).to_le_bytes());
    for p in parts {
        out.push(p.lod);
        out.extend(p.part.to_le_bytes());
        for fp in [p.vertices, p.indices] {
            out.extend(fp.sha256);
            out.extend(fp.len.to_le_bytes());
        }
        for v in p.low.iter().chain(&p.high) {
            out.extend(v.to_le_bytes());
        }
        out.extend((p.corners.len() as u32).to_le_bytes());
        out.extend((p.triangles.len() as u32).to_le_bytes());
        for c in &p.corners {
            for v in c.position.iter().chain(&c.normal) {
                out.extend(v.to_le_bytes());
            }
            out.extend(c.rgba);
        }
        for i in p.triangles.iter().flatten() {
            out.extend(i.to_le_bytes());
        }
    }
    Ok(out)
}

struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Checked<&[u8]> {
        let (field, rest) = self
            .0
            .split_at_checked(n)
            .ok_or("shorter than its counts say")?;
        self.0 = rest;
        Ok(field)
    }
    fn array<const N: usize>(&mut self) -> Checked<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("N bytes"))
    }
    fn u16(&mut self) -> Checked<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Checked<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn f32s<const N: usize>(&mut self) -> Checked<[f32; N]> {
        let mut out = [0.; N];
        for v in &mut out {
            *v = f32::from_le_bytes(self.array()?);
        }
        Ok(out)
    }
    fn fingerprint(&mut self) -> Checked<Fingerprint> {
        Ok(Fingerprint {
            sha256: self.array()?,
            len: self.u32()?,
        })
    }
}

/// Reads a whole model file and checks all of it: the counts against the bytes there are before
/// anything is reserved, every number, every box and every triangle. Bytes past the last part are
/// refused too.
pub fn read(bytes: &[u8]) -> Checked<Vec<Part>> {
    if bytes.len() > MAX_BYTES {
        return Err("larger than a model may be");
    }
    let mut r = Reader(bytes);
    if r.array::<4>()? != *b"S6MO" || r.u16()? != VERSION {
        return Err("not a version 2 model file");
    }
    let n = r.u16()? as usize;
    if !(1..=MAX_PARTS).contains(&n) {
        return Err("expected 1 to 64 parts");
    }
    let mut parts = Vec::new();
    let mut seen = Vec::new();
    for _ in 0..n {
        let (lod, part) = (r.array::<1>()?[0], r.u16()?);
        let (vertices, indices) = (r.fingerprint()?, r.fingerprint()?);
        let (low, high) = (r.f32s::<3>()?, r.f32s::<3>()?);
        let (nc, nt) = (r.u32()? as usize, r.u32()? as usize);
        if nc > MAX_CORNERS || nt > MAX_TRIANGLES || CORNER * nc + TRIANGLE * nt > r.0.len() {
            return Err("a corner or triangle count out of range");
        }
        let mut corners = Vec::with_capacity(nc);
        for _ in 0..nc {
            corners.push(Corner {
                position: r.f32s()?,
                normal: r.f32s()?,
                rgba: r.array()?,
            });
        }
        let mut triangles = Vec::with_capacity(nt);
        for _ in 0..nt {
            triangles.push([r.u32()?, r.u32()?, r.u32()?]);
        }
        let p = Part {
            lod,
            part,
            vertices,
            indices,
            low,
            high,
            corners,
            triangles,
        };
        check_part(&p, &mut seen)?;
        parts.push(p);
    }
    if !r.0.is_empty() {
        return Err("bytes after the last part");
    }
    Ok(parts)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A small diamond in a 2 m box: six corners, eight triangles.
    pub(crate) fn diamond(lod: u8, part: u16) -> Part {
        let c = |position: [f32; 3], normal: [f32; 3]| Corner {
            position,
            normal,
            rgba: [255; 4],
        };
        let s = 0.57735;
        Part {
            lod,
            part,
            vertices: Fingerprint {
                sha256: [1; 32],
                len: 2400,
            },
            indices: Fingerprint {
                sha256: [2; 32],
                len: 672,
            },
            low: [-1., -1., 0.],
            high: [1., 1., 2.],
            corners: vec![
                c([0., 0., 2.], [0., 0., 1.]),
                c([0., 0., 0.], [0., 0., -1.]),
                c([1., 0., 1.], [1., 0., 0.]),
                c([0., 1., 1.], [0., 1., 0.]),
                c([-1., 0., 1.], [-1., 0., 0.]),
                c([0., -1., 1.], [s, -s, s]),
            ],
            triangles: vec![
                [0, 2, 3],
                [0, 3, 4],
                [0, 4, 5],
                [0, 5, 2],
                [1, 3, 2],
                [1, 4, 3],
                [1, 5, 4],
                [1, 2, 5],
            ],
        }
    }

    #[test]
    fn a_model_reads_back_as_written() {
        let parts = vec![diamond(0, 0), diamond(1, 0)];
        let bytes = encode(&parts).unwrap();
        assert_eq!(bytes.len(), 8 + 2 * (PART_HEAD + 6 * CORNER + 8 * TRIANGLE));
        assert_eq!(read(&bytes).unwrap(), parts);
    }

    #[test]
    fn every_cut_of_a_good_file_is_refused() {
        let bytes = encode(&[diamond(0, 3)]).unwrap();
        for n in 0..bytes.len() {
            assert!(read(&bytes[..n]).is_err(), "cut at {n}");
        }
        let mut long = bytes.clone();
        long.push(0);
        assert!(read(&long).is_err(), "a byte after the last part");
    }

    #[test]
    fn counts_larger_than_the_file_are_refused_before_anything_is_reserved() {
        let mut bytes = encode(&[diamond(0, 0)]).unwrap();
        let at = 8 + 1 + 2 + 72 + 24;
        bytes[at..at + 4].copy_from_slice(&(MAX_CORNERS as u32).to_le_bytes());
        assert_eq!(read(&bytes), Err("a corner or triangle count out of range"));
        bytes[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read(&bytes).is_err());
    }

    #[test]
    fn a_bad_number_anywhere_is_refused() {
        let bad = |change: &dyn Fn(&mut Part)| {
            let mut p = diamond(0, 0);
            change(&mut p);
            assert!(encode(std::slice::from_ref(&p)).is_err());
            // A file written by hand gets the same answer as one written by a tool.
            let mut good = encode(&[diamond(0, 0)]).unwrap();
            let raw = raw(&p);
            good.truncate(8);
            good.extend(raw);
            assert!(read(&good).is_err());
        };
        bad(&|p| p.corners[0].position[2] = 2.1);
        bad(&|p| p.corners[1].position[0] = f32::NAN);
        bad(&|p| p.corners[2].normal = [0.5, 0., 0.]);
        bad(&|p| p.triangles[3] = [0, 1, 6]);
        bad(&|p| p.low[0] = 2.);
        bad(&|p| p.high[1] = f32::INFINITY);
        bad(&|p| p.lod = 4);
        bad(&|p| p.vertices.len = 0);
        bad(&|p| p.indices.len = MAX_BYTES as u32 + 1);
        bad(&|p| p.corners.truncate(2));
        bad(&|p| p.triangles.clear());
    }

    #[test]
    fn a_part_listed_twice_or_a_wrong_header_is_refused() {
        assert!(encode(&[diamond(0, 1), diamond(0, 1)]).is_err());
        assert!(encode(&[]).is_err());
        let mut twice = encode(&[diamond(0, 1)]).unwrap();
        let part = twice[8..].to_vec();
        twice.extend(part);
        twice[6..8].copy_from_slice(&2u16.to_le_bytes());
        assert_eq!(
            read(&twice),
            Err("a detail level above 3, or a part listed twice")
        );
        let good = encode(&[diamond(0, 1)]).unwrap();
        for (at, byte) in [(0, b'X'), (4, 1), (4, 3), (6, 0)] {
            let mut bad = good.clone();
            bad[at] = byte;
            assert!(read(&bad).is_err(), "byte {at} = {byte}");
        }
    }

    /// One part's bytes, written without the checks, so that a bad one can be read.
    fn raw(p: &Part) -> Vec<u8> {
        let mut out = vec![p.lod];
        out.extend(p.part.to_le_bytes());
        for fp in [p.vertices, p.indices] {
            out.extend(fp.sha256);
            out.extend(fp.len.to_le_bytes());
        }
        for v in p.low.iter().chain(&p.high) {
            out.extend(v.to_le_bytes());
        }
        out.extend((p.corners.len() as u32).to_le_bytes());
        out.extend((p.triangles.len() as u32).to_le_bytes());
        for c in &p.corners {
            for v in c.position.iter().chain(&c.normal) {
                out.extend(v.to_le_bytes());
            }
            out.extend(c.rgba);
        }
        for i in p.triangles.iter().flatten() {
            out.extend(i.to_le_bytes());
        }
        out
    }
}
