//! Helicopters and planes: their copies fly the owner's path.
//!
//! A road car's copy is pushed along flat and left to its wheels, weight and
//! suspension for height, pitch and roll. An aircraft has no road: a copy in
//! level flight was taken for one on the ground, sank under its own weight
//! and tipped nose first (a seasparrow stood on its nose in the sea, then
//! drowned and showed as a wreck to everyone, 2026-12-11). Here the copy
//! follows all three axes of the owner's place and velocity, holds up its own
//! weight, and turns to the owner's whole rotation every tick (eased through
//! quaternions, so banks, loops and a helicopter on its side stay right).
//! Landed or floating and still, it is left alone within a small margin, so
//! the ground and the water hold it.

use std::collections::HashMap;
use std::sync::Mutex;

use larp_mod_api::{Args, Mod, natives as n};

/// What drives a model's copy.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Ground,
    Heli,
    Plane,
    /// Boats, jetskis and kayaks.
    Boat,
}

static KINDS: Mutex<Option<HashMap<u64, Kind>>> = Mutex::new(None);

/// Fail-closed vehicle model kind: returns `None` when the model is zero or
/// any native read fails without a confirmed air/water match, caching only
/// confirmed results.
pub fn try_kind(m: &Mod, model: u64) -> Option<Kind> {
    if model == 0 {
        return None;
    }
    if let Some(k) = KINDS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|k| k.get(&model).copied()) {
        return Some(k);
    }
    let ask = |native| m.call(native, &Args::new().u64(model)).map(|r| r.bool());
    let (heli, plane, boat) = (ask(n::IS_THIS_MODEL_A_HELI), ask(n::IS_THIS_MODEL_A_PLANE), ask(n::IS_THIS_MODEL_A_BOAT));
    let k = match (heli, plane, boat) {
        (Some(true), _, _) => Kind::Heli,
        (_, Some(true), _) => Kind::Plane,
        (_, _, Some(true)) => Kind::Boat,
        (Some(false), Some(false), Some(false)) => Kind::Ground,
        // Not answered (refused): asked again next time.
        _ => return None,
    };
    KINDS.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(model, k);
    Some(k)
}

/// A vehicle model's kind, asked of the game once per model.
pub fn kind(m: &Mod, model: u64) -> Kind {
    try_kind(m, model).unwrap_or(Kind::Ground)
}

pub fn try_flies(m: &Mod, model: u64) -> Option<bool> {
    try_kind(m, model).map(|k| matches!(k, Kind::Heli | Kind::Plane))
}

pub fn flies(m: &Mod, model: u64) -> bool {
    matches!(kind(m, model), Kind::Heli | Kind::Plane)
}

pub fn try_floats(m: &Mod, model: u64) -> Option<bool> {
    try_kind(m, model).map(|k| k == Kind::Boat)
}

pub fn floats(m: &Mod, model: u64) -> bool {
    kind(m, model) == Kind::Boat
}

/// Further off than this, the copy is put where the owner is.
pub const SNAP_M: f32 = 30.0;
/// How fast the gap is closed (per second), and the most it adds (m/s).
const GAIN: f32 = 1.6;
const MOST: f32 = 25.0;
/// Rotation is turned towards the owner's by spin with this time constant
/// (s), at most MOST_SPIN rad/s. A rotation written stops the copy dead for
/// the frame (its velocity reads zero after), so one is written only when
/// it is further off than WRITE_DEG.
const EASE_S: f32 = 0.15;
const MOST_SPIN: f32 = 4.0;
const WRITE_DEG: f32 = 10.0;
/// Still (landed, floating): no writes within these.
const REST_MPS: f32 = 0.6;
const REST_M: f32 = 0.4;
const REST_DEG: f32 = 3.0;
const G: f32 = 9.81;

type Quat = [f32; 4];

fn qmul(a: Quat, b: Quat) -> Quat {
    [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
    ]
}

/// (pitch, roll, yaw) degrees, rotation order 2: yaw about z, then pitch
/// about x, then roll about y.
pub fn quat(deg: [f32; 3]) -> Quat {
    let h = |d: f32| (d.to_radians() / 2.0).sin_cos();
    let (sx, cx) = h(deg[0]);
    let (sy, cy) = h(deg[1]);
    let (sz, cz) = h(deg[2]);
    qmul(qmul([0.0, 0.0, sz, cz], [sx, 0.0, 0.0, cx]), [0.0, sy, 0.0, cy])
}

/// Back to (pitch, roll, yaw) degrees, yaw in 0..360.
#[cfg_attr(not(test), allow(dead_code))]
pub fn euler(q: Quat) -> [f32; 3] {
    let [x, y, z, w] = q;
    // Rows of the matrix that are used: R21, R20, R22, R01, R11.
    let r21 = 2.0 * (y * z + w * x);
    let r20 = 2.0 * (x * z - w * y);
    let r22 = 1.0 - 2.0 * (x * x + y * y);
    let r01 = 2.0 * (x * y - w * z);
    let r11 = 1.0 - 2.0 * (x * x + z * z);
    let pitch = r21.clamp(-1.0, 1.0).asin();
    let (roll, yaw) = if r21.abs() < 0.9999 {
        ((-r20).atan2(r22), (-r01).atan2(r11))
    } else {
        // Straight up or down: roll folded into yaw.
        let r00 = 1.0 - 2.0 * (y * y + z * z);
        let r10 = 2.0 * (x * y + w * z);
        (0.0, r10.atan2(r00))
    };
    [pitch.to_degrees(), roll.to_degrees(), yaw.to_degrees().rem_euclid(360.0)]
}

fn dot(a: Quat, b: Quat) -> f32 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

/// Degrees between two rotations.
pub fn apart(a: Quat, b: Quat) -> f32 {
    2.0 * dot(a, b).abs().clamp(0.0, 1.0).acos().to_degrees()
}

pub fn slerp(a: Quat, b: Quat, t: f32) -> Quat {
    let d = dot(a, b);
    let (b, d) = if d < 0.0 { (b.map(|v| -v), -d) } else { (b, d) };
    let q: Quat = if d > 0.9995 {
        std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
    } else {
        let th = d.clamp(-1.0, 1.0).acos();
        let (wa, wb) = (((1.0 - t) * th).sin() / th.sin(), (t * th).sin() / th.sin());
        std::array::from_fn(|i| a[i] * wa + b[i] * wb)
    };
    let l = dot(q, q).sqrt().max(1e-6);
    q.map(|v| v / l)
}

/// One tick of a flying copy.
#[derive(Debug, PartialEq)]
pub struct Step {
    /// Put it where the owner is (with `rotation` and `velocity`).
    pub snap: bool,
    /// The rotation to write, (pitch, roll, yaw) degrees.
    pub rotation: Option<[f32; 3]>,
    /// Or the spin (rad/s, world axes) that turns it there.
    pub spin: Option<[f32; 3]>,
    pub velocity: Option<[f32; 3]>,
}

/// `at`/`turned`: the copy's place and rotation; `target`/`owner_turned`/
/// `owner_v`: the owner's; `dt` since the last tick; `fresh`: the owner's
/// states are coming.
pub fn step(at: [f32; 3], turned: [f32; 3], target: [f32; 3], owner_turned: [f32; 3], owner_v: [f32; 3], dt: f32, fresh: bool) -> Step {
    // Owner quiet: it hovers where it was last told, it does not drop.
    let owner_v = if fresh { owner_v } else { [0.0; 3] };
    let gap: [f32; 3] = std::array::from_fn(|i| target[i] - at[i]);
    let far = gap.iter().map(|v| v * v).sum::<f32>().sqrt();
    let (now_q, want_q) = (quat(turned), quat(owner_turned));
    if far > SNAP_M {
        return Step { snap: true, rotation: Some(owner_turned), spin: Some([0.0; 3]), velocity: Some(owner_v) };
    }
    let off = apart(now_q, want_q);
    let still = fresh && owner_v.iter().map(|v| v * v).sum::<f32>().sqrt() < REST_MPS;
    let (rotation, spin) = if still && off < REST_DEG {
        (None, None)
    } else if off > WRITE_DEG {
        (Some(owner_turned), Some([0.0; 3]))
    } else {
        (None, Some(spin_towards(now_q, want_q)))
    };
    let velocity = if still && far < REST_M {
        None
    } else {
        let scale = (MOST / (far * GAIN).max(1e-6)).min(1.0);
        let mut v: [f32; 3] = std::array::from_fn(|i| owner_v[i] + gap[i] * GAIN * scale);
        // Its weight pulls it down until the next tick; landed, the ground
        // holds it instead.
        if !still {
            v[2] += G * dt.clamp(0.0, 0.1);
        }
        Some(v)
    };
    Step { snap: false, rotation, spin, velocity }
}

/// The spin (rad/s, world axes) that turns `now` to `want` in about EASE_S.
pub fn spin_towards(now: Quat, want: Quat) -> [f32; 3] {
    let c = [-now[0], -now[1], -now[2], now[3]];
    let mut d = qmul(want, c);
    if d[3] < 0.0 {
        d = d.map(|v| -v);
    }
    let half = d[3].clamp(-1.0, 1.0).acos();
    let s = half.sin();
    if s < 1e-5 {
        return [0.0; 3];
    }
    let rate = (2.0 * half / EASE_S).min(MOST_SPIN);
    [d[0] / s * rate, d[1] / s * rate, d[2] / s * rate]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        apart(quat(a), quat(b)) < 0.2
    }

    #[test]
    fn rotations_come_back_as_they_went() {
        for r in [[0.0, 0.0, 0.0], [10.0, -20.0, 30.0], [-45.0, 80.0, 359.0], [89.0, 170.0, 200.0], [-30.0, -175.0, 5.0], [60.0, 120.0, 90.0]] {
            let back = euler(quat(r));
            assert!(close(r, back), "{r:?} -> {back:?}");
        }
        // Small angles keep their names: x is pitch, y is roll.
        let back = euler(quat([12.0, -7.0, 250.0]));
        assert!((back[0] - 12.0).abs() < 0.01 && (back[1] + 7.0).abs() < 0.01 && (back[2] - 250.0).abs() < 0.01, "{back:?}");
    }

    #[test]
    fn easing_takes_the_short_way_round_and_ends_on_the_owner() {
        let (a, b) = (quat([0.0, 0.0, 350.0]), quat([0.0, 0.0, 10.0]));
        let mid = euler(slerp(a, b, 0.5));
        assert!(close(mid, [0.0, 0.0, 0.0]), "{mid:?}");
        assert!(close(euler(slerp(a, b, 1.0)), [0.0, 0.0, 10.0]));
    }

    #[test]
    fn a_copy_in_level_flight_holds_its_height() {
        // Same place, owner flying level at 40 m/s: the copy gets the
        // owner's velocity and what holds up its weight, not a fall.
        let s = step([0.0, 0.0, 100.0], [0.0, 0.0, 0.0], [0.0, 0.0, 100.0], [0.0, 0.0, 0.0], [0.0, 40.0, 0.0], 1.0 / 30.0, true);
        let v = s.velocity.unwrap();
        assert!(!s.snap && (v[1] - 40.0).abs() < 0.01 && v[2] > 0.3 && v[2] < 0.4, "{v:?}");
    }

    #[test]
    fn a_tipped_copy_turns_to_the_owner_and_a_far_one_is_put_there() {
        // The seasparrow on its nose: put upright at once.
        let s = step([0.0; 3], [-85.0, 0.0, 0.0], [0.0, 0.0, 0.5], [0.0, 0.0, 90.0], [0.0; 3], 1.0 / 30.0, true);
        assert_eq!(s.rotation, Some([0.0, 0.0, 90.0]));
        // A small bank is turned into by spin about the forward (y) axis,
        // with no rotation write (one stops the copy for the frame).
        let s = step([0.0; 3], [0.0, 0.0, 0.0], [0.0; 3], [0.0, 6.0, 0.0], [0.0, 20.0, 0.0], 1.0 / 30.0, true);
        let w = s.spin.unwrap();
        assert!(s.rotation.is_none() && w[0].abs() < 1e-3 && w[2].abs() < 1e-3 && (w[1] - 6f32.to_radians() / EASE_S).abs() < 0.01, "{w:?}");
        // Yawing left (heading up) is spin about +z.
        let w = spin_towards(quat([0.0, 0.0, 10.0]), quat([0.0, 0.0, 15.0]));
        assert!(w[2] > 0.5 && w[0].abs() < 1e-3, "{w:?}");
        let s = step([0.0; 3], [0.0; 3], [0.0, 50.0, 80.0], [5.0, 0.0, 0.0], [0.0, 30.0, 0.0], 1.0 / 30.0, true);
        assert!(s.snap && s.rotation == Some([5.0, 0.0, 0.0]));
    }

    #[test]
    fn landed_or_floating_still_it_is_left_alone() {
        let s = step([0.0, 0.0, 0.2], [1.0, -1.0, 45.0], [0.0, 0.0, 0.0], [0.0, 0.0, 45.0], [0.1, 0.0, 0.0], 1.0 / 30.0, true);
        assert_eq!(s, Step { snap: false, rotation: None, spin: None, velocity: None });
        // Owner gone quiet in the air: it hovers where it was last told.
        let s = step([0.0, 0.0, 50.0], [0.0; 3], [0.0, 0.0, 50.0], [0.0; 3], [0.0, 40.0, 0.0], 1.0 / 30.0, false);
        let v = s.velocity.unwrap();
        assert!(v[0] == 0.0 && v[1] == 0.0 && v[2] > 0.3, "{v:?}");
    }
}

/// Every boat near the player: where, how deep, how fast, whose.
pub fn boats(m: &Mod) -> String {
    let here = crate::game::player_ped(m).and_then(|p| crate::game::coords(m, p)).unwrap_or_default();
    let mut out = Vec::new();
    for g in crate::pool::vehicles().unwrap_or_default() {
        let Some(model) = crate::world::model_of(m, g) else { continue };
        if !floats(m, model) { continue; }
        let Some(c) = crate::game::coords(m, g) else { continue };
        let far = c.distance(here);
        if far > 400.0 { continue; }
        let a = Args::new().guid(g);
        let sub = m.call(n::GET_ENTITY_SUBMERGED_LEVEL, &a).map_or(-1.0, |r| r.float());
        let wet = m.call(n::IS_ENTITY_IN_WATER, &a).is_some_and(|r| r.bool());
        let v = crate::world::velocity_read(m, g).unwrap_or_default();
        let r = crate::world::rotation(m, g).unwrap_or_default();
        let whose = if crate::puppets::is_puppet(g) { "puppet" } else if crate::objects::is_object(g) { "object" } else { "local" };
        let driver = crate::world::ped_in_seat(m, g, -1).map_or("none".to_string(), |d| format!("{d}"));
        out.push((far, format!("{model:016x} {whose} far {far:.0} at ({:.1},{:.1},{:.2}) sub {sub:.2} water {wet} v ({:.1},{:.1},{:.1}) rot ({:.0},{:.0},{:.0}) driver {driver}", c.x, c.y, c.z, v.x, v.y, v.z, r.x, r.y, r.z)));
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    if out.is_empty() { return "no boats within 400 m".into(); }
    out.into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n")
}
