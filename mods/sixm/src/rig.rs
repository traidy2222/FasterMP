//! Wheel setup and opt-in Basic driving.
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[cfg(windows)]
pub(crate) mod direct;
#[cfg(windows)]
mod test_log;
#[cfg(windows)]
pub(crate) mod drive;
#[cfg(any(windows,test))]
mod title_policy;
mod guide;
mod polling;
#[cfg(windows)]
mod reader;
#[cfg(windows)]
mod search;
#[cfg(windows)]
pub(crate) mod title_hook;
pub(crate) mod setup;
pub(crate) mod buttons;

const AGE: Duration = Duration::from_millis(200);
const LIMIT: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Id {
    // Backend-qualified instance and exact object order/ranges, never a name or list index.
    local: String,
    layout: Vec<u32>,
    vendor: u16,
    product: u16,
    hats: usize,
    axes: usize,
    buttons: usize,
}

#[derive(Clone, Debug)]
struct Device {
    id: Id,
    epoch: u64,
    counts: Vec<i32>,
    slots: Vec<usize>,
    omitted: Vec<usize>,
    name: String,
    axes: Vec<f32>,
    buttons: Vec<bool>,
}

impl Device {
    fn valid(&self) -> bool {
        !self.id.local.trim().is_empty()
            && self.id.local.len() <= 512
            && self.axes.len() == self.id.axes
            && self.counts.len() == self.id.axes
            && self.slots.len() == self.id.axes
            && self.axes.len() <= 64
            && self.id.hats <= 32
            && self.id.buttons <= 256
            && self.buttons.len() == self.id.buttons + self.id.hats * 8
            && self.buttons.len() <= 512
            && self.axes.iter().all(|x| (0.0..=1.0).contains(x))
    }
}

#[derive(Clone)]
struct Frame {
    at: Instant,
    generation: u64,
    skipped: Vec<String>,
    devices: Vec<Device>,
}

impl Frame {
    fn unique(&self, d: &Device) -> bool {
        d.valid()
            && self
                .devices
                .iter()
                .filter(|v| v.id.local == d.id.local)
                .count()
                == 1
    }

    fn device(&self, id: &Id) -> Option<&Device> {
        self.devices.iter().find(|d| &d.id == id && self.unique(d))
    }

    fn fresh(&self, now: Instant) -> bool {
        now.checked_duration_since(self.at).is_some_and(|t| t < AGE)
    }

    // A simultaneous change must never silently pick the first device.
    fn capture(&self, base: &Self, button: bool) -> Result<Option<Binding>, &'static str> {
        if self.generation != base.generation {
            return Err("Device change. Start again.");
        }
        let mut found = None;
        for d in &self.devices {
            if !self.unique(d) {
                return Err("Device change. Start again.");
            }
            let Some(before) = base.device(&d.id) else {
                continue;
            };
            if before.epoch != d.epoch {
                continue;
            }
            for i in 0..if button {
                d.buttons.len()
            } else {
                d.axes.len()
            } {
                let moved = if button {
                    d.buttons[i] && !before.buttons[i]
                } else {
                    (d.axes[i] - before.axes[i]).abs() >= 0.12
                };
                if moved {
                    if found.is_some() {
                        return Err("More than one control moved. Try again.");
                    }
                    found = Some(Binding {
                        id: d.id.clone(),
                        index: i,
                        button,
                        curve: Curve::default(),
                    });
                }
            }
        }
        Ok(found)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Curve {
    rest: Option<f32>,
    full: Option<f32>, // right stop on wheels; below rest for an inverted pedal
    left: Option<f32>,
    dead: f32,
    exponent: f32,
    rotation: u16,
    used: u16,
}
impl Default for Curve {
    fn default() -> Self {
        Self {
            rest: None,
            full: None,
            left: None,
            dead: 0.03,
            exponent: 1.,
            rotation: 0,
            used: 0,
        }
    }
}

impl Curve {
    fn map(&self, x: f32, wheel: bool) -> Option<f32> {
        let (r, f) = (self.rest?, self.full?);
        if ![x, r, f].into_iter().all(|n| (0.0..=1.).contains(&n))
            || (r - f).abs() < 0.05
            || !(0.0..=0.4).contains(&self.dead)
            || !(0.25..=4.).contains(&self.exponent)
        {
            return None;
        }
        let mut y = (x - r) / (f - r);
        if wheel {
            let l = self.left?;
            if !(0.0..=1.).contains(&l)
                || (l - r).abs() < 0.05
                || (l - r) * (f - r) >= 0.
                || !(90..=2520).contains(&self.rotation)
                || !(90..=self.rotation).contains(&self.used)
            {
                return None;
            }
            if y < 0. {
                y = -(x - r) / (l - r);
            }
            y *= self.rotation as f32 / self.used as f32;
        } else {
            // Two pedals may share one axis with opposite full stops.
            y = y.max(0.);
        }
        let magnitude = ((y.abs() - self.dead) / (1. - self.dead))
            .clamp(0., 1.)
            .powf(self.exponent);
        Some(y.signum() * magnitude)
    }
}

// GameInputGamepadButtons v0 (Microsoft GameInput.h), not XInput masks.
// No menu or view: never open system UI from a driving binding.
const PAD_BUTTONS: [(u32, &str); 12] = [
    (0x0004, "A"),
    (0x0008, "B"),
    (0x0010, "X"),
    (0x0020, "Y"),
    (0x0040, "D-pad up"),
    (0x0080, "D-pad down"),
    (0x0100, "D-pad left"),
    (0x0200, "D-pad right"),
    (0x0400, "Left bumper"),
    (0x0800, "Right bumper"),
    (0x1000, "Left stick click"),
    (0x2000, "Right stick click"),
];
const DIGITAL: usize = 5;
const ACTIONS: [&str; 18] = [
    "Steering",
    "Gas",
    "Brake",
    "Clutch",
    "Handbrake",
    "Shift up",
    "Shift down",
    "Reverse",
    "Gear 1",
    "Gear 2",
    "Gear 3",
    "Gear 4",
    "Gear 5",
    "Gear 6",
    "Gear 7",
    "Gear 8",
    "Look back",
    "Setup page",
];
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Profile {
    #[serde(default = "record_default")]
    record: bool,
    #[serde(default)]
    drive: bool,
    bindings: [Option<Binding>; ACTIONS.len()],
    // Independent opt-in per physical button. Old bindings stay preview-only.
    #[serde(default)]
    pad: [Option<u32>; ACTIONS.len() - DIGITAL],
    // Intent only; no keyboard polling or change to existing shortcuts.
    keys: [Option<u32>; ACTIONS.len()],
    #[serde(default)]
    force: ForceFeedback,
}

/// The wheel's force feedback, as the player set it. Changing it doesn't
/// restart wheel driving.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
struct ForceFeedback {
    #[serde(default)]
    on: bool,
    /// Per cent of what the wheel's own software allows, 10 to 100.
    #[serde(default = "force_strength")]
    strength: u8,
    /// For a wheel that turns the other way round.
    #[serde(default)]
    reverse: bool,
}
fn force_strength() -> u8 { 50 }
impl Default for ForceFeedback {
    fn default() -> Self {
        Self { on: false, strength: force_strength(), reverse: false }
    }
}
impl Profile {
    /// Everything but force feedback, which changes without a restart.
    fn driving(&self) -> Self {
        Self { force: ForceFeedback::default(), ..self.clone() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Binding {
    id: Id,
    index: usize,
    button: bool,
    curve: Curve,
}

fn record_default() -> bool { true }

impl Default for Profile {
    fn default() -> Self {
        Self { record: true, drive: false, bindings: Default::default(), pad: Default::default(), keys: Default::default(), force: ForceFeedback::default() }
    }
}

impl Binding {
    fn raw(&self, f: &Frame) -> Option<f32> {
        let d = f.device(&self.id)?;
        if self.button {
            Some(u8::from(*d.buttons.get(self.index)?) as f32)
        } else {
            d.axes.get(self.index).copied()
        }
    }
}

/// A pedal this close to its rest (part of its travel), and this low after
/// the dead zone, is released. Load-cell brakes rarely read exactly zero.
const RELEASED: f32 = 0.05;
const RELEASED_LEVEL: f32 = 0.03;

#[derive(Default, PartialEq, Debug)]
enum Stage {
    #[default]
    WaitRest,
    Travel,
    Return,
    Ready,
}

#[derive(Default)]
struct Preview {
    last: Option<(u64, u64, Instant, Binding, usize)>,
    stage: Stage,
}
impl Preview {
    fn read(&mut self, now: Instant, frame: &Frame, b: &Binding, action: usize) -> Option<f32> {
        let previous = self.last.take();
        if !frame.fresh(now) || action >= ACTIONS.len() || b.button != (action >= 5) {
            self.stage = Stage::WaitRest;
            return None;
        }
        let Some(x) = b.raw(frame) else {
            self.stage = Stage::WaitRest;
            return None;
        };
        let Some(y) = (if b.button {
            Some(x)
        } else {
            b.curve.map(x, action == 0)
        }) else {
            self.stage = Stage::WaitRest;
            return None;
        };
        let epoch = frame.device(&b.id)?.epoch;
        if !previous.is_some_and(|(g, e, t, old, a)| {
            e == epoch
                && g == frame.generation
                && a == action
                && old == *b
                && frame.at.checked_duration_since(t).is_some_and(|d| d < AGE)
        }) {
            self.stage = Stage::WaitRest;
        }
        self.last = Some((frame.generation, epoch, frame.at, b.clone(), action));
        if action == 0 || b.button {
            return Some(y);
        }
        let resting = (x - b.curve.rest?).abs() <= RELEASED && y <= RELEASED_LEVEL;
        match self.stage {
            Stage::WaitRest if resting => self.stage = Stage::Travel,
            Stage::Travel
                if (x - b.curve.rest?) / (b.curve.full? - b.curve.rest?) >= 0.2
                    && (x - b.curve.rest?).abs() >= 0.04 =>
            {
                self.stage = Stage::Return
            }
            Stage::Return if resting => self.stage = Stage::Ready,
            Stage::Ready => return Some(y),
            _ => {}
        }
        Some(0.)
    }
}

#[cfg(test)]
mod tests;
